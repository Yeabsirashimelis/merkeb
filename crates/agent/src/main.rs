mod client;
mod config;
mod database;
mod logs;
mod process;
mod proxy;
mod release;
mod runtime;
mod supervisor;

use crate::client::ServerClient;
use crate::config::AgentConfig;
use crate::logs::LogSink;
use crate::release::Releases;
use crate::supervisor::{Context, Reports, Target, run_app};
use anyhow::{Context as _, Result};
use clap::Parser;
use shared::{AgentReport, AppSpec};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

/// How long a spec request may be held open by the server.
const SPEC_WAIT_SECS: u64 = 25;
/// Reports are re-sent this often even when nothing changed.
const REPORT_INTERVAL: Duration = Duration::from_secs(20);
/// Time given to apps to stop when the agent shuts down.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);

struct Supervised {
    target: watch::Sender<Target>,
    task: JoinHandle<()>,
}

/// Send the state of this machine and its apps whenever it changes.
async fn report_loop(client: ServerClient, reports: Arc<Reports>, proxy: bool) {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    loop {
        let report = AgentReport {
            hostname: Some(hostname.clone()),
            os: Some(std::env::consts::OS.to_string()),
            arch: Some(std::env::consts::ARCH.to_string()),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            proxy,
            apps: reports.snapshot(),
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
fn reconcile(specs: Vec<AppSpec>, apps: &mut HashMap<Uuid, Supervised>, ctx: &Arc<Context>) {
    let wanted: HashMap<Uuid, AppSpec> = specs.into_iter().map(|s| (s.app_id, s)).collect();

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
                let task = tokio::spawn(run_app(app_id, rx, ctx.clone()));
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

async fn run(config: AgentConfig) -> Result<()> {
    std::fs::create_dir_all(&config.data_dir)
        .with_context(|| format!("Failed to create {}", config.data_dir.display()))?;

    let client = ServerClient::new(&config)?;
    let (logs, log_shipper) = LogSink::start(client.clone());
    let reports = Arc::new(Reports::default());
    let ctx = Arc::new(Context {
        releases: Releases::new(config.data_dir.clone(), Some(client.clone()), logs.clone()),
        logs,
        reports: reports.clone(),
        health_interval: supervisor::HEALTH_INTERVAL,
    });

    let proxy = config
        .caddy_dir
        .clone()
        .map(|dir| proxy::Proxy::new(dir, config.caddy_reload.clone()));
    tokio::spawn(report_loop(client.clone(), reports, proxy.is_some()));
    let databases = database::Databases::new(client.clone(), &config.data_dir);

    let mut apps: HashMap<Uuid, Supervised> = HashMap::new();
    let mut revision: Option<u64> = None;
    let mut connected = false;
    let mut failures: u32 = 0;

    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        let response = tokio::select! {
            response = client.spec(revision, SPEC_WAIT_SECS) => response,
            _ = &mut shutdown => break,
        };

        match response {
            Ok(spec) => {
                if !connected {
                    println!("Connected to {}", config.server);
                    connected = true;
                }
                failures = 0;
                revision = Some(spec.revision);
                if let Some(proxy) = &proxy {
                    proxy.apply(&spec.apps).await;
                }
                databases.apply(spec.databases);
                reconcile(spec.apps, &mut apps, &ctx);
            }
            Err(e) => {
                if connected || failures == 0 {
                    eprintln!("Lost contact with {}: {e:#}", config.server);
                }
                connected = false;
                failures += 1;
                // Running apps are left alone while the server is unreachable.
                let delay = Duration::from_secs(u64::from(failures.min(6)) * 2);
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = &mut shutdown => break,
                }
            }
        }
    }

    println!("Shutting down: stopping {} app(s)", apps.len());
    for app in apps.values() {
        let _ = app.target.send(Target::Shutdown);
    }
    let stop_all = async {
        for (_, app) in apps.drain() {
            let _ = app.task.await;
        }
    };
    if tokio::time::timeout(SHUTDOWN_GRACE, stop_all)
        .await
        .is_err()
    {
        eprintln!("Some apps did not stop in time and were killed");
    }

    // Let the apps' final output reach the server before exiting.
    drop(ctx);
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
