mod certs;
mod client;
mod config;
mod containers;
mod database;
mod jobs;
mod launch;
mod logs;
mod metrics;
mod process;
mod proxy;
mod release;
mod runtime;
mod sandbox;
mod supervisor;
mod tunnel;

use crate::client::ServerClient;
use crate::config::AgentConfig;
use crate::launch::Launcher;
use crate::logs::LogSink;
use crate::release::Releases;
use crate::supervisor::{Context, Reports, Routes, Target, run_app};
use anyhow::{Context as _, Result};
use clap::Parser;
use shared::{AgentReport, AppSpec};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// How long a spec request may be held open by the server.
const SPEC_WAIT_SECS: u64 = 25;
/// Reports are re-sent this often even when nothing changed.
const REPORT_INTERVAL: Duration = Duration::from_secs(20);
/// Time given to apps to stop when the agent shuts down. Only apps that are
/// children of the agent are stopped; apps in units of their own stay up.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
/// How often installed runtimes that nothing uses are looked for.
const RUNTIME_PRUNE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// The first look after a start: late enough for the apps to be up.
const RUNTIME_PRUNE_FIRST: Duration = Duration::from_secs(15 * 60);

struct Supervised {
    target: watch::Sender<Target>,
    task: JoinHandle<()>,
}

/// Send the state of this machine and its apps whenever it changes.
async fn report_loop(client: ServerClient, reports: Arc<Reports>, proxy: bool, containers: bool) {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    let mut sampler = metrics::Sampler::new();
    loop {
        let apps = reports.snapshot();
        let now = Instant::now();
        let usage = apps
            .iter()
            .filter_map(|app| sampler.sample(app.app_id, app.pid, now))
            .collect();
        let report = AgentReport {
            hostname: Some(hostname.clone()),
            os: Some(std::env::consts::OS.to_string()),
            arch: Some(std::env::consts::ARCH.to_string()),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            proxy,
            containers,
            // The proxy is what requests pass between servers through.
            shares: proxy,
            knows: shared::knows::ALL
                .iter()
                .map(|what| what.to_string())
                .collect(),
            apps,
            usage,
        };
        if let Err(e) = client.report(&report).await {
            eprintln!("Could not send status report: {e:#}");
            tokio::time::sleep(Duration::from_secs(3)).await;
            continue;
        }
        tokio::select! {
            _ = reports.changed() => {
                // Let a burst of changes settle into one report.
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            _ = tokio::time::sleep(REPORT_INTERVAL) => {}
        }
    }
}

/// Bring the set of supervisors in line with what the server wants.
fn reconcile(
    specs: Vec<AppSpec>,
    apps: &mut HashMap<Uuid, Supervised>,
    leaving: &mut HashMap<Uuid, JoinHandle<()>>,
    ctx: &Arc<Context>,
) {
    let wanted: HashMap<Uuid, AppSpec> = specs.into_iter().map(|s| (s.app_id, s)).collect();
    leaving.retain(|_, task| !task.is_finished());

    // Apps that were deleted or moved to another server.
    let gone: Vec<Uuid> = apps
        .keys()
        .filter(|id| !wanted.contains_key(id))
        .copied()
        .collect();
    for app_id in gone {
        if let Some(app) = apps.remove(&app_id) {
            println!("Removing app {app_id}");
            let _ = app.target.send(Target::Removed);
            leaving.insert(app_id, app.task);
        }
    }

    for (app_id, spec) in wanted {
        let target = Target::Spec(Box::new(spec.clone()));
        match apps.get(&app_id) {
            Some(app) if !app.task.is_finished() => {
                let changed = app.target.send_if_modified(|current| {
                    // Only a new generation needs the process touched.
                    let same =
                        matches!(current, Target::Spec(old) if old.generation == spec.generation);
                    if !same {
                        *current = target.clone();
                    }
                    !same
                });
                if changed {
                    println!(
                        "App '{}': generation {} ({})",
                        spec.name, spec.generation, spec.desired
                    );
                }
            }
            _ => {
                println!(
                    "App '{}': generation {} ({})",
                    spec.name, spec.generation, spec.desired
                );
                let (tx, rx) = watch::channel(target);
                // An app that came back while it was still being removed
                // waits for the removal: two supervisors must never work on
                // the same files.
                let before = leaving.remove(&app_id);
                let ctx = ctx.clone();
                let task = tokio::spawn(async move {
                    if let Some(before) = before {
                        let _ = before.await;
                    }
                    run_app(app_id, rx, ctx).await;
                });
                apps.insert(app_id, Supervised { target: tx, task });
            }
        }
    }
}

/// Resolves when the process is asked to stop (Ctrl-C, or SIGTERM on Unix).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Tell the apps whose addresses are affected that the proxy did not take
/// a change, in the place they look for trouble: their own log.
fn report_proxy_failure(logs: &LogSink, specs: &[AppSpec], failure: &str) {
    for spec in specs
        .iter()
        .filter(|spec| !spec.domains.is_empty() || spec.spread)
    {
        logs.system(
            spec.app_id,
            format!(
                "The proxy did not take the new settings, so addresses and traffic are as they were before: {failure}"
            ),
        );
    }
}

async fn run(config: AgentConfig) -> Result<()> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("Failed to create {}", config.data_dir.display()))?;

    let launcher = Launcher::detect().await;
    if launcher.isolates() {
        println!("  Apps:   each runs as its own user, in its own systemd unit");
        launcher.stop_stale_builds().await;
    } else {
        println!("  Apps:   run as this user, as children of the agent");
    }

    let client = ServerClient::new(&config)?;
    let (logs, log_shipper) = LogSink::start(client.clone());
    if launcher.isolates() {
        logs.follow_journal(config.data_dir.join("journal.cursor"));
    }
    let reports = Arc::new(Reports::default());
    let proxy = config.caddy_dir.clone().map(|dir| {
        proxy::Proxy::new(dir, config.caddy_reload.clone()).asking(tunnel::host_of(&config.server))
    });
    // The ways between servers to the databases of apps on several.
    let mut passages = match &config.caddy_dir {
        Some(dir) => Some(
            tunnel::Passages::start(
                &config.server,
                proxy::MeshFiles::within(dir),
                config.data_dir.join("passages.json"),
            )
            .await,
        ),
        None => None,
    };
    if let (Some(proxy), Some(passages)) = (&proxy, &passages) {
        proxy.open(passages.door_port());
    }
    let routes = Arc::new(Routes::new(proxy.is_some()));
    let ctx = Arc::new(Context {
        releases: Releases::new(
            config.data_dir.clone(),
            Some(client.clone()),
            logs.clone(),
            launcher,
        ),
        logs: logs.clone(),
        reports: reports.clone(),
        routes: routes.clone(),
        health_interval: supervisor::HEALTH_INTERVAL,
        claim_ports: true,
        drain: Duration::from_secs(3),
        jobs: Arc::default(),
    });
    tokio::spawn(jobs::deliver(ctx.jobs.clone(), client.clone()));

    // A Dockerfile is built where apps run in units and the installer
    // left what installs Podman.
    let containers = launcher.isolates() && containers::offered();
    tokio::spawn(report_loop(
        client.clone(),
        reports,
        proxy.is_some(),
        containers,
    ));
    let databases = database::Databases::new(client.clone(), &config.data_dir, launcher);

    let mut apps: HashMap<Uuid, Supervised> = HashMap::new();
    let mut leaving: HashMap<Uuid, JoinHandle<()>> = HashMap::new();
    let mut specs: Vec<AppSpec> = Vec::new();
    let mut certificates = certs::Certificates::default();
    let mut runtimes_pruned = Instant::now() + RUNTIME_PRUNE_FIRST - RUNTIME_PRUNE_EVERY;
    let last_spec = config.data_dir.join("last-spec.json");
    // What the server last asked for. After a reboot the apps start from
    // it at once, also when the control server cannot be reached.
    if let Some(remembered) = std::fs::read(&last_spec)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<AppSpec>>(&bytes).ok())
        .filter(|remembered| !remembered.is_empty())
    {
        println!(
            "Starting {} app(s) as last asked for, until the server says otherwise",
            remembered.len()
        );
        specs = remembered.clone();
        routes.note(&specs);
        reconcile(remembered, &mut apps, &mut leaving, &ctx);
    }
    let mut moved = routes.watch();
    let mut revision: Option<u64> = None;
    let mut connected = false;
    let mut failures: u32 = 0;
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        let response = tokio::select! {
            response = client.spec(revision, SPEC_WAIT_SECS) => Some(response),
            // A release came up on a new port: the proxy has to follow now,
            // not when the server next has news.
            _ = moved.changed() => None,
            _ = &mut shutdown => break,
        };
        match response {
            Some(Ok(spec)) => {
                if !connected {
                    println!("Connected to {}", config.server);
                    connected = true;
                }
                failures = 0;
                revision = Some(spec.revision);
                if specs != spec.apps
                    && let Ok(bytes) = serde_json::to_vec(&containers::without_logins(&spec.apps))
                    && let Err(e) = sandbox::write_private(&last_spec, &bytes)
                {
                    eprintln!("Could not remember what the server asked for: {e}");
                }
                specs = spec.apps.clone();
                routes.note(&specs);
                if let Some(proxy) = &proxy
                    && let Err(e) = proxy.trust(spec.mesh.as_ref())
                {
                    eprintln!("Could not store what the servers know each other by: {e}");
                }
                if let (Some(proxy), Some(passages)) = (&proxy, &mut passages) {
                    passages.apply(spec.doors, spec.tunnels).await;
                    proxy.open(passages.door_port());
                }
                databases.apply(spec.databases);
                ctx.jobs.note(spec.job_requests);
                reconcile(spec.apps, &mut apps, &mut leaving, &ctx);
            }
            Some(Err(e)) => {
                if connected || failures == 0 {
                    eprintln!("Lost contact with {}: {e:#}", config.server);
                }
                connected = false;
                failures += 1;
                // Running apps are left alone while the server is unreachable.
                let delay = Duration::from_secs(u64::from(failures.min(6)) * 2);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = moved.changed() => {}
                    _ = &mut shutdown => break,
                }
            }
            None => {}
        }
        let version = *moved.borrow_and_update();
        if let Some(proxy) = &proxy
            && let Some(failure) = proxy.apply(&specs, &routes.snapshot()).await
        {
            report_proxy_failure(&logs, &specs, &failure);
        }
        if proxy.is_some() {
            certificates.look(&specs, &logs).await;
        }
        routes.mark_applied(version);
        if runtimes_pruned.elapsed() >= RUNTIME_PRUNE_EVERY {
            runtimes_pruned = Instant::now();
            let ctx = ctx.clone();
            tokio::spawn(async move { ctx.releases.prune_runtimes().await });
        }
    }

    println!("Shutting down");
    for app in apps.values() {
        let _ = app.target.send(Target::Shutdown);
    }
    let stop_all = async {
        for (_, app) in apps.drain() {
            let _ = app.task.await;
        }
    };
    // As long as the app that was given the longest to stop.
    let longest = specs
        .iter()
        .filter_map(|spec| spec.config.stop_timeout)
        .max()
        .unwrap_or(0)
        .clamp(0, 3600) as u64;
    let grace = SHUTDOWN_GRACE.max(Duration::from_secs(longest + 5));
    if tokio::time::timeout(grace, stop_all).await.is_err() {
        eprintln!("Some apps did not stop in time and were killed");
    }

    // Let the apps' final output reach the server before exiting.
    drop(ctx);
    drop(logs);
    let _ = tokio::time::timeout(Duration::from_secs(3), log_shipper).await;
    Ok(())
}

#[tokio::main]
async fn main() {
    let args = config::Args::parse();
    let config = match config::load(args) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(2);
        }
    };

    println!("merkeb-agent {}", env!("CARGO_PKG_VERSION"));
    println!("  Server: {}", config.server);
    println!("  Data:   {}", config.data_dir.display());
    if let Some(dir) = &config.caddy_dir {
        println!("  Proxy:  Caddy, site files in {}", dir.display());
    }

    if let Err(e) = run(config).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
