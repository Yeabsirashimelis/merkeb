//! One task per app that keeps the app in the state the server asked for.

use crate::logs::LogSink;
use crate::process::{ProcessTree, describe_exit};
use crate::release::Releases;
use shared::{AppReport, AppSpec, AppStatus, DesiredState};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

/// Give up after this many exits in a row without a stable run in between.
const MAX_CONSECUTIVE_EXITS: u32 = 5;
/// A run this long counts as stable and resets the exit counter.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long to wait for the app to start listening before calling it running anyway.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// Default time between SIGTERM and SIGKILL.
const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// Time between health checks of a running app.
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(10);
/// Failed health checks in a row before the app is restarted.
const HEALTH_FAILURES: u32 = 3;

/// What an app's supervisor should converge on.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// Run or keep stopped according to the spec.
    Spec(Box<AppSpec>),
    /// The app was deleted or moved away: stop it and delete its files.
    Removed,
    /// The agent is shutting down: stop the process, keep the files.
    Shutdown,
}

/// The latest observation of every app, shared with the reporting task.
#[derive(Default)]
pub struct Reports {
    apps: Mutex<HashMap<Uuid, AppReport>>,
    changed: Notify,
}

impl Reports {
    pub fn set(&self, report: AppReport) {
        self.apps.lock().unwrap().insert(report.app_id, report);
        self.changed.notify_one();
    }

    pub fn remove(&self, app_id: Uuid) {
        self.apps.lock().unwrap().remove(&app_id);
        self.changed.notify_one();
    }

    pub fn snapshot(&self) -> Vec<AppReport> {
        self.apps.lock().unwrap().values().cloned().collect()
    }

    /// Resolves the next time any report changes.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }
}

/// Everything a supervisor needs from the rest of the agent.
pub struct Context {
    pub releases: Releases,
    pub logs: LogSink,
    pub reports: Arc<Reports>,
    pub health_interval: Duration,
}

impl Context {
    fn report(
        &self,
        spec: &AppSpec,
        status: AppStatus,
        pid: Option<u32>,
        restarts: u32,
        message: impl Into<Option<String>>,
    ) {
        self.report_health(spec, status, pid, restarts, None, message);
    }

    fn report_health(
        &self,
        spec: &AppSpec,
        status: AppStatus,
        pid: Option<u32>,
        restarts: u32,
        health: Option<&str>,
        message: impl Into<Option<String>>,
    ) {
        self.reports.set(AppReport {
            app_id: spec.app_id,
            generation: spec.generation,
            status,
            pid: pid.map(i64::from),
            restarts: i64::from(restarts),
            health: health.map(str::to_string),
            message: message.into(),
        });
    }
}

/// How one run of the process ended.
enum Exit {
    Exited(std::io::Result<std::process::ExitStatus>),
    /// Still running, but not answering its health check.
    Unhealthy(String),
}

/// `GET path` on the app's port. Healthy means any 2xx answer within 5 seconds.
async fn http_healthy(port: i64, path: &str) -> bool {
    let check = async {
        let mut stream = None;
        for host in ["127.0.0.1", "::1"] {
            if let Ok(connected) = TcpStream::connect((host, port as u16)).await {
                stream = Some(connected);
                break;
            }
        }
        let mut stream = stream?;
        let request =
            format!("GET {path} HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;

        // Only the status line matters: "HTTP/1.1 200 OK".
        let mut head = Vec::new();
        let mut chunk = [0u8; 64];
        while head.len() < 32 && !head.contains(&b'\n') {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(&chunk[..read]);
        }
        let line = String::from_utf8_lossy(&head);
        let code: u16 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some((200..300).contains(&code))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), check).await,
        Ok(Some(true))
    )
}

/// Seconds to wait before restart number `consecutive` (1, 2, 4, … capped at 30).
fn backoff(consecutive: u32) -> Duration {
    Duration::from_secs((1u64 << consecutive.saturating_sub(1).min(5)).min(30))
}

async fn port_open(port: i64) -> bool {
    for host in ["127.0.0.1", "::1"] {
        let attempt = TcpStream::connect((host, port as u16));
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_millis(400), attempt).await {
            return true;
        }
    }
    false
}

/// Supervise one app until it is removed or the agent shuts down.
pub async fn run_app(app_id: Uuid, mut target: watch::Receiver<Target>, ctx: Arc<Context>) {
    loop {
        let current = target.borrow_and_update().clone();
        match current {
            Target::Shutdown => return,
            Target::Removed => {
                ctx.releases.remove_app(app_id).await;
                ctx.reports.remove(app_id);
                return;
            }
            Target::Spec(spec) => {
                if spec.desired == DesiredState::Running {
                    if run_generation(&spec, &mut target, &ctx).await == Next::TargetChanged {
                        // The change was already consumed: act on it right away.
                        continue;
                    }
                } else {
                    ctx.report(&spec, AppStatus::STOPPED, None, 0, None);
                }
            }
        }

        // Nothing more to do for this target: wait for new instructions.
        if target.changed().await.is_err() {
            return;
        }
    }
}

/// Why `run_generation` returned.
#[derive(PartialEq)]
enum Next {
    /// New instructions arrived and the process has been stopped.
    TargetChanged,
    /// The app reached a state that only new instructions can change.
    Settled,
}

/// Run one generation of an app: prepare the release, start the process and
/// restart it when it exits. Returns when the target changes (after stopping
/// the process) or when the app reaches a state only a new deploy can fix.
async fn run_generation(
    spec: &AppSpec,
    target: &mut watch::Receiver<Target>,
    ctx: &Context,
) -> Next {
    ctx.report(
        spec,
        AppStatus::PENDING,
        None,
        0,
        "preparing release".to_string(),
    );

    let dir = tokio::select! {
        prepared = ctx.releases.prepare(spec) => match prepared {
            Ok(dir) => dir,
            Err(e) => {
                let reason = format!("{e:#}");
                ctx.logs.system(spec.app_id, format!("Deploy failed: {reason}"));
                ctx.report(spec, AppStatus::FAILED, None, 0, reason);
                return Next::Settled;
            }
        },
        // Dropping the prepare future kills a build in progress.
        _ = target.changed() => return Next::TargetChanged,
    };

    let env = match ctx.releases.env(spec).await {
        Ok(env) => env,
        Err(e) => {
            let reason = format!("{e:#}");
            ctx.logs
                .system(spec.app_id, format!("Deploy failed: {reason}"));
            ctx.report(spec, AppStatus::FAILED, None, 0, reason);
            return Next::Settled;
        }
    };
    let stop_timeout = spec
        .config
        .stop_timeout
        .map(|secs| Duration::from_secs(secs.max(0) as u64))
        .unwrap_or(DEFAULT_STOP_TIMEOUT);
    let command = match ctx.releases.start_command(spec, &dir).await {
        Ok(command) => command,
        Err(e) => {
            let reason = format!("{e:#}");
            ctx.logs
                .system(spec.app_id, format!("Deploy failed: {reason}"));
            ctx.report(spec, AppStatus::FAILED, None, 0, reason);
            return Next::Settled;
        }
    };
    let mut restarts: u32 = 0;
    let mut consecutive: u32 = 0;

    loop {
        let starting = match &spec.config.static_dir {
            Some(static_dir) => format!("Serving the files in {static_dir}"),
            None => format!("Starting: {command}"),
        };
        ctx.logs.system(spec.app_id, starting);
        let mut tree = match ProcessTree::spawn(&command, &dir, &env) {
            Ok(tree) => tree,
            Err(e) => {
                let reason = format!("could not start `{command}`: {e}");
                ctx.logs.system(spec.app_id, reason.clone());
                ctx.report(spec, AppStatus::FAILED, None, restarts, reason);
                return Next::Settled;
            }
        };
        let pid = tree.pid();
        if let Some(out) = tree.take_stdout() {
            ctx.logs.pipe(spec.app_id, "stdout", out);
        }
        if let Some(err) = tree.take_stderr() {
            ctx.logs.pipe(spec.app_id, "stderr", err);
        }
        ctx.report(
            spec,
            AppStatus::PENDING,
            Some(pid),
            restarts,
            "starting".to_string(),
        );

        let started = Instant::now();
        let port = spec.config.port;
        let health_path = spec.config.health_path.as_deref();
        let mut ready = false;
        let mut failures: u32 = 0;
        let mut last_check = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_millis(500));

        let exit = loop {
            tokio::select! {
                status = tree.wait() => break Exit::Exited(status),
                _ = target.changed() => {
                    ctx.logs.system(spec.app_id, "Stopping");
                    tree.stop(stop_timeout).await;
                    return Next::TargetChanged;
                }
                _ = tick.tick(), if !ready || health_path.is_some() => {
                    if !ready {
                        let listening = port_open(port).await;
                        let passing = listening && match health_path {
                            Some(path) => http_healthy(port, path).await,
                            None => true,
                        };
                        if passing {
                            ready = true;
                            last_check = Instant::now();
                            ctx.logs.system(spec.app_id, match health_path {
                                Some(path) => format!("Listening on port {port}, health check {path} passed"),
                                None => format!("Listening on port {port}"),
                            });
                            ctx.report_health(spec, AppStatus::RUNNING, Some(pid), restarts, health_path.map(|_| "healthy"), None);
                        } else if started.elapsed() > READY_TIMEOUT {
                            match health_path {
                                Some(path) if listening => break Exit::Unhealthy(format!("health check {path} never passed")),
                                Some(_) => break Exit::Unhealthy(format!("nothing is listening on port {port}")),
                                None => {
                                    ready = true;
                                    let note = format!("running, but nothing is listening on port {port}");
                                    ctx.logs.system(spec.app_id, note.clone());
                                    ctx.report(spec, AppStatus::RUNNING, Some(pid), restarts, note);
                                }
                            }
                        }
                    } else if let Some(path) = health_path
                        && last_check.elapsed() >= ctx.health_interval
                    {
                        last_check = Instant::now();
                        if http_healthy(port, path).await {
                            if failures > 0 {
                                ctx.logs.system(spec.app_id, "Health check is passing again");
                                ctx.report_health(spec, AppStatus::RUNNING, Some(pid), restarts, Some("healthy"), None);
                            }
                            failures = 0;
                        } else {
                            failures += 1;
                            let note = format!("health check {path} failed ({failures}/{HEALTH_FAILURES})");
                            ctx.logs.system(spec.app_id, format!("Warning: {note}"));
                            if failures >= HEALTH_FAILURES {
                                break Exit::Unhealthy(format!("failed {failures} health checks in a row"));
                            }
                            ctx.report_health(spec, AppStatus::RUNNING, Some(pid), restarts, Some("unhealthy"), note);
                        }
                    }
                }
            }
        };

        let (verb, outcome) = match exit {
            Exit::Exited(Ok(status)) if status.success() => {
                drop(tree);
                ctx.logs.system(spec.app_id, "Process exited normally");
                ctx.report(
                    spec,
                    AppStatus::STOPPED,
                    None,
                    restarts,
                    "exited normally".to_string(),
                );
                return Next::Settled;
            }
            Exit::Exited(Ok(status)) => {
                drop(tree);
                ("crashed", describe_exit(&status))
            }
            Exit::Exited(Err(e)) => {
                drop(tree);
                ("crashed", format!("wait failed: {e}"))
            }
            Exit::Unhealthy(reason) => {
                // The process is alive but not serving: stop it before restarting.
                tree.stop(stop_timeout).await;
                ("unhealthy", reason)
            }
        };

        if started.elapsed() >= STABLE_AFTER {
            consecutive = 0;
        }
        consecutive += 1;

        if consecutive >= MAX_CONSECUTIVE_EXITS {
            let reason = format!("crashed {consecutive} times in a row (last: {outcome})");
            ctx.logs.system(spec.app_id, format!("Giving up: {reason}"));
            ctx.report(spec, AppStatus::CRASHED, None, restarts, reason);
            return Next::Settled;
        }

        restarts += 1;
        let delay = backoff(consecutive);
        let note = format!("{verb} ({outcome}), restarting in {}s", delay.as_secs());
        ctx.logs.system(spec.app_id, format!("Process {note}"));
        ctx.report(spec, AppStatus::PENDING, None, restarts, note);

        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = target.changed() => return Next::TargetChanged,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::test_support::prepared_release;
    use shared::ReleaseConfig;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-sup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn spec(command: &str, generation: i64, desired: DesiredState) -> AppSpec {
        AppSpec {
            app_id: Uuid::new_v4(),
            name: "test".to_string(),
            generation,
            desired,
            release_id: Uuid::new_v4(),
            release_version: 1,
            config: ReleaseConfig {
                command: command.to_string(),
                build: None,
                // Nothing listens here, so the app stays PENDING ("starting").
                port: 1,
                env: BTreeMap::new(),
                health_path: None,
                stop_timeout: Some(1),
                runtime: None,
                release_command: None,
                static_dir: None,
            },
            domains: Vec::new(),
            mounts: Vec::new(),
        }
    }

    fn context(
        root: &std::path::Path,
    ) -> (
        Arc<Context>,
        tokio::sync::mpsc::UnboundedReceiver<shared::LogLine>,
    ) {
        let (logs, rx) = LogSink::capture();
        let ctx = Arc::new(Context {
            releases: Releases::new(root.to_path_buf(), None, logs.clone()),
            logs,
            reports: Arc::new(Reports::default()),
            health_interval: Duration::from_millis(200),
        });
        (ctx, rx)
    }

    async fn wait_for(
        reports: &Reports,
        app_id: Uuid,
        check: impl Fn(&AppReport) -> bool,
    ) -> AppReport {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(report) = reports.snapshot().into_iter().find(|r| r.app_id == app_id)
                && check(&report)
            {
                return report;
            }
            assert!(
                Instant::now() < deadline,
                "timed out; reports: {:?}",
                reports.snapshot()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn long_running() -> &'static str {
        if cfg!(windows) {
            "ping -n 300 127.0.0.1 > NUL"
        } else {
            "sleep 300"
        }
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[tokio::test]
    async fn starts_then_stops_when_asked() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let running = spec(long_running(), 1, DesiredState::Running);
        prepared_release(&root, running.app_id, running.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(running.clone())));
        let task = tokio::spawn(run_app(running.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, running.app_id, |r| r.pid.is_some()).await;
        assert_eq!(report.status, AppStatus::PENDING);
        assert_eq!(report.generation, 1);

        let mut stopped = running.clone();
        stopped.generation = 2;
        stopped.desired = DesiredState::Stopped;
        tx.send(Target::Spec(Box::new(stopped))).unwrap();

        let report = wait_for(&ctx.reports, running.app_id, |r| {
            r.status == AppStatus::STOPPED
        })
        .await;
        assert_eq!(report.generation, 2);
        assert_eq!(report.pid, None);

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn restarts_a_crashing_app_and_counts_it() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let crashing = spec("exit 7", 1, DesiredState::Running);
        prepared_release(&root, crashing.app_id, crashing.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(crashing.clone())));
        let task = tokio::spawn(run_app(crashing.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, crashing.app_id, |r| r.restarts >= 1).await;
        assert_eq!(report.status, AppStatus::PENDING);
        assert!(report.message.unwrap().contains("exit code 7"));

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_missing_release_fails_instead_of_looping() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let missing = spec(long_running(), 1, DesiredState::Running);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(missing.clone())));
        let task = tokio::spawn(run_app(missing.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, missing.app_id, |r| {
            r.status == AppStatus::FAILED
        })
        .await;
        assert!(report.message.unwrap().contains("not available locally"));

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn removal_deletes_the_app_files_and_report() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let app = spec(long_running(), 1, DesiredState::Running);
        let dir = prepared_release(&root, app.app_id, app.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(app.clone())));
        let task = tokio::spawn(run_app(app.app_id, rx, ctx.clone()));
        wait_for(&ctx.reports, app.app_id, |r| r.pid.is_some()).await;

        tx.send(Target::Removed).unwrap();
        task.await.unwrap();

        assert!(!dir.exists());
        assert!(ctx.reports.snapshot().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// A tiny HTTP server whose answer to every request is the current status.
    async fn fake_app(status: Arc<std::sync::atomic::AtomicU16>) -> i64 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let code = status.load(std::sync::atomic::Ordering::SeqCst);
                let mut request = [0u8; 512];
                let _ = socket.read(&mut request).await;
                let _ = socket
                    .write_all(format!("HTTP/1.0 {code} X\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        i64::from(port)
    }

    #[tokio::test]
    async fn health_check_reads_the_status_code() {
        let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let port = fake_app(status.clone()).await;
        assert!(http_healthy(port, "/healthz").await);
        status.store(204, std::sync::atomic::Ordering::SeqCst);
        assert!(http_healthy(port, "/healthz").await);
        status.store(503, std::sync::atomic::Ordering::SeqCst);
        assert!(!http_healthy(port, "/healthz").await);
        status.store(302, std::sync::atomic::Ordering::SeqCst);
        assert!(!http_healthy(port, "/healthz").await);
        // Nothing listening at all.
        assert!(!http_healthy(1, "/healthz").await);
    }

    #[tokio::test]
    async fn an_unhealthy_app_is_reported_then_restarted() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let mut app = spec(long_running(), 1, DesiredState::Running);
        app.config.port = fake_app(status.clone()).await;
        app.config.health_path = Some("/healthz".to_string());
        prepared_release(&root, app.app_id, app.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(app.clone())));
        let task = tokio::spawn(run_app(app.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, app.app_id, |r| r.status == AppStatus::RUNNING).await;
        assert_eq!(report.health.as_deref(), Some("healthy"));
        assert_eq!(report.restarts, 0);

        status.store(500, std::sync::atomic::Ordering::SeqCst);
        let report = wait_for(&ctx.reports, app.app_id, |r| {
            r.health.as_deref() == Some("unhealthy")
        })
        .await;
        assert_eq!(report.status, AppStatus::RUNNING);

        let report = wait_for(&ctx.reports, app.app_id, |r| r.restarts == 1).await;
        assert!(report.message.unwrap().contains("health checks in a row"));

        // Once it answers again the restarted process is healthy.
        status.store(200, std::sync::atomic::Ordering::SeqCst);
        let report = wait_for(&ctx.reports, app.app_id, |r| {
            r.status == AppStatus::RUNNING && r.health.as_deref() == Some("healthy")
        })
        .await;
        assert_eq!(report.restarts, 1);

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }
}
