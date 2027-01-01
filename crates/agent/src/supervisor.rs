//! One task per app that keeps the app in the state the server asked for.
//!
//! A deploy never takes a working app away. The new release is built while
//! the old one keeps answering. Where the port is the agent's to choose, the
//! new release is started beside the old one and traffic moves over once it
//! answers; only then is the old one stopped. A release that does not build
//! or does not come up is reported as failed and the old one stays.

use crate::launch::Running;
use crate::logs::LogSink;
use crate::release::{Releases, Saved};
use shared::{AppReport, AppSpec, AppStatus, DesiredState};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Exits in a row after which an app is reported as crashed. It is still
/// started again: what broke it may come back, like a database.
const CRASHED_AFTER: u32 = 5;
/// Tries a new release gets to come up before the deploy is called failed.
const START_TRIES: u32 = 3;
/// A run this long counts as stable and resets the exit counter.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// How long a release gets to start listening, unless it says otherwise.
const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(120);
/// A worker listens on nothing: staying up this long counts as started.
const WORKER_SETTLE: Duration = Duration::from_secs(5);
/// Longest wait between two starts of an app that keeps exiting.
const MAX_BACKOFF: u64 = 60;
/// Time between health checks of a running app.
pub const HEALTH_INTERVAL: Duration = Duration::from_secs(10);
/// Failed health checks in a row before the app is restarted.
const HEALTH_FAILURES: u32 = 3;
/// Ports for releases started beside the one they replace. They sit apart
/// from the ports the server hands out and from the ones the system uses
/// for outgoing connections.
const SPARE_PORTS: std::ops::Range<i64> = 20_000..30_000;

/// What an app's supervisor should converge on.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// Run or keep stopped according to the spec.
    Spec(Box<AppSpec>),
    /// The app was deleted or moved away: stop it and delete its files.
    Removed,
    /// The agent is shutting down.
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
        let mut apps = self.apps.lock().unwrap();
        if apps.get(&report.app_id) != Some(&report) {
            apps.insert(report.app_id, report);
            self.changed.notify_one();
        }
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

/// The port each app answers on right now. The proxy sends traffic there.
pub struct Routes {
    ports: Mutex<HashMap<Uuid, i64>>,
    wanted: watch::Sender<u64>,
    applied: watch::Sender<u64>,
    /// Whether anything applies the routes. Without a proxy nobody does,
    /// and nobody is waited for.
    proxied: bool,
    /// The apps people reach through the proxy and not on their port.
    behind_proxy: Mutex<HashSet<Uuid>>,
}

impl Routes {
    pub fn new(proxied: bool) -> Self {
        Self {
            ports: Mutex::new(HashMap::new()),
            wanted: watch::channel(0).0,
            applied: watch::channel(0).0,
            proxied,
            behind_proxy: Mutex::new(HashSet::new()),
        }
    }

    /// Note which apps are reached through the proxy: those with a domain
    /// and those another app's site serves under a path.
    pub fn note(&self, specs: &[AppSpec]) {
        let mounted: HashSet<&str> = specs
            .iter()
            .flat_map(|spec| spec.mounts.iter().map(|mount| mount.app.as_str()))
            .collect();
        *self.behind_proxy.lock().unwrap() = specs
            .iter()
            // And those the app's first server asks this one for.
            .filter(|spec| {
                !spec.domains.is_empty() || mounted.contains(spec.name.as_str()) || spec.instance
            })
            .map(|spec| spec.app_id)
            .collect();
    }

    /// Whether the port an app listens on may change from one release to
    /// the next. It may when the proxy is how the app is reached; an app
    /// people reach at `server:port` has to stay where it is.
    pub fn may_move(&self, app_id: Uuid) -> bool {
        self.proxied && self.behind_proxy.lock().unwrap().contains(&app_id)
    }

    pub fn snapshot(&self) -> HashMap<Uuid, i64> {
        self.ports.lock().unwrap().clone()
    }

    /// Changes to the routes, for the task that applies them.
    pub fn watch(&self) -> watch::Receiver<u64> {
        self.wanted.subscribe()
    }

    /// Say that every change up to `version` is in effect.
    pub fn mark_applied(&self, version: u64) {
        self.applied.send_if_modified(|applied| {
            let newer = version > *applied;
            if newer {
                *applied = version;
            }
            newer
        });
    }

    /// Point an app at `port` (or nowhere) and wait until the proxy has
    /// taken the change, so that what is stopped next gets no more traffic.
    pub async fn switch(&self, app_id: Uuid, port: Option<i64>) {
        let version = {
            let mut ports = self.ports.lock().unwrap();
            let changed = match port {
                Some(port) => ports.insert(app_id, port) != Some(port),
                None => ports.remove(&app_id).is_some(),
            };
            if !changed {
                return;
            }
            let mut version = 0;
            self.wanted.send_modify(|wanted| {
                *wanted += 1;
                version = *wanted;
            });
            version
        };
        if !self.proxied {
            return;
        }
        let mut applied = self.applied.subscribe();
        let reached = applied.wait_for(|applied| *applied >= version);
        let _ = tokio::time::timeout(Duration::from_secs(20), reached).await;
    }
}

/// Everything a supervisor needs from the rest of the agent.
pub struct Context {
    pub releases: Releases,
    pub logs: LogSink,
    pub reports: Arc<Reports>,
    pub routes: Arc<Routes>,
    pub health_interval: Duration,
    /// Whether a port must be free before a release is started on it.
    /// Tests stand in for the app with a listener of their own.
    pub claim_ports: bool,
    /// How long a release that was taken out of the proxy keeps running, so
    /// that the requests the proxy had already handed it are answered.
    pub drain: Duration,
    /// What the agent's parts tell each other about scheduled jobs.
    pub jobs: Arc<crate::jobs::Board>,
}

/// `GET path` on the app's port. Healthy means an answer that is not an
/// error within 5 seconds: a redirect counts, since the app is serving.
async fn http_healthy(port: i64, path: &str, host: &str) -> bool {
    let check = async {
        let mut stream = None;
        for address in ["127.0.0.1", "::1"] {
            if let Ok(connected) = TcpStream::connect((address, port as u16)).await {
                stream = Some(connected);
                break;
            }
        }
        let mut stream = stream?;
        let request = format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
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
        Some((200..400).contains(&code))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(5), check).await,
        Ok(Some(true))
    )
}

/// The health path as it may go into a request line, or `None` when it
/// holds anything that could break out of it.
fn safe_path(path: &str) -> Option<&str> {
    (path.starts_with('/') && path.chars().all(|c| c.is_ascii_graphic())).then_some(path)
}

/// Seconds to wait before start number `failures` (1, 2, 4, … up to a minute).
fn backoff(failures: u32) -> Duration {
    Duration::from_secs((1u64 << failures.saturating_sub(1).min(6)).min(MAX_BACKOFF))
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

/// A port nothing listens on, for a release started beside another.
async fn spare_port(avoid: i64) -> Option<i64> {
    let span = (SPARE_PORTS.end - SPARE_PORTS.start) as u128;
    for _ in 0..200 {
        let port = SPARE_PORTS.start + (Uuid::new_v4().as_u128() % span) as i64;
        if port != avoid
            && std::net::TcpListener::bind(("127.0.0.1", port as u16)).is_ok()
            && !port_open(port).await
        {
            return Some(port);
        }
    }
    None
}

/// What one started release is doing.
#[derive(Debug, Clone, PartialEq)]
enum RunState {
    Starting {
        pid: Option<u32>,
    },
    Ready {
        pid: u32,
        health: Option<&'static str>,
        note: Option<String>,
    },
    /// Not running; it is started again after a pause.
    Down {
        reason: String,
        failures: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct Status {
    state: RunState,
    restarts: u32,
}

enum Signal {
    /// Stop the process.
    Stop,
    /// Leave the process running and stop watching it.
    Detach,
}

/// One release of an app, kept running: started, watched, started again
/// when it exits.
struct Runner {
    spec: Arc<AppSpec>,
    port: i64,
    unit: Option<String>,
    status: watch::Receiver<Status>,
    signal: Option<oneshot::Sender<Signal>>,
    task: JoinHandle<()>,
}

impl Runner {
    fn launch(
        ctx: Arc<Context>,
        spec: Arc<AppSpec>,
        dir: PathBuf,
        port: i64,
        unit: Option<String>,
        adopted: Option<Running>,
    ) -> Self {
        let (status_tx, status) = watch::channel(Status {
            state: RunState::Starting { pid: None },
            restarts: 0,
        });
        let (signal, signal_rx) = oneshot::channel();
        let run = Run {
            ctx,
            spec: spec.clone(),
            dir,
            port,
            unit: unit.clone(),
            status: status_tx,
        };
        let task = tokio::spawn(run.keep_running(adopted, signal_rx));
        Self {
            spec,
            port,
            unit,
            status,
            signal: Some(signal),
            task,
        }
    }

    fn state(&self) -> Status {
        self.status.borrow().clone()
    }

    fn serving(&self) -> bool {
        matches!(self.status.borrow().state, RunState::Ready { .. })
    }

    /// Wait until the release answers, or has failed to often enough.
    async fn came_up(&mut self) -> Result<(), String> {
        loop {
            match &self.status.borrow_and_update().state {
                RunState::Ready { .. } => return Ok(()),
                RunState::Down { reason, failures } if *failures >= START_TRIES => {
                    return Err(reason.clone());
                }
                _ => {}
            }
            if self.status.changed().await.is_err() {
                return Err("its supervisor ended".to_string());
            }
        }
    }

    async fn end(mut self, signal: Signal) {
        if let Some(sender) = self.signal.take() {
            let _ = sender.send(signal);
        }
        let _ = self.task.await;
    }

    async fn stop(self) {
        self.end(Signal::Stop).await;
    }
}

struct Run {
    ctx: Arc<Context>,
    spec: Arc<AppSpec>,
    dir: PathBuf,
    port: i64,
    unit: Option<String>,
    status: watch::Sender<Status>,
}

/// How one run of the process ended.
enum Exit {
    Ended(crate::launch::Ended),
    /// Still running, but not answering.
    Unhealthy {
        reason: String,
        hopeless: bool,
    },
}

impl Run {
    fn set(&self, state: RunState, restarts: u32) {
        self.status.send_if_modified(|status| {
            let next = Status { state, restarts };
            let changed = *status != next;
            if changed {
                *status = next;
            }
            changed
        });
    }

    fn log(&self, message: impl Into<String>) {
        self.ctx.logs.system(self.spec.app_id, message);
    }

    async fn keep_running(
        self,
        mut adopted: Option<Running>,
        mut signal: oneshot::Receiver<Signal>,
    ) {
        let spec = &self.spec;
        let config = &spec.config;
        let version = spec.release_version;
        let stop_timeout =
            Duration::from_secs(config.stop_timeout.unwrap_or(10).clamp(1, 600) as u64);
        let start_timeout = config
            .start_timeout
            .map(|secs| Duration::from_secs(secs.clamp(5, 3600) as u64))
            .unwrap_or(DEFAULT_START_TIMEOUT);
        let health_path = config.health_path.as_deref().and_then(safe_path);
        let host = spec
            .domains
            .first()
            .map(String::as_str)
            .unwrap_or("localhost");
        let port = self.port;
        let mut restarts: u32 = 0;
        let mut failures: u32 = 0;
        // Whether this release ever answered. One that never did is given
        // up on after a few tries by whoever deployed it.
        let mut served = adopted.is_some();

        loop {
            let was_adopted = adopted.is_some();
            let mut running = match adopted.take() {
                Some(running) => running,
                None => {
                    self.log(match &config.static_dir {
                        Some(static_dir) => {
                            format!("Serving the files in {static_dir} (v{version})")
                        }
                        None if config.contained().is_some()
                            && config.command.trim().is_empty() =>
                        {
                            format!("Starting v{version}: a container of its image")
                        }
                        None => format!("Starting v{version}: {}", config.command),
                    });
                    let started = self
                        .ctx
                        .releases
                        .start(spec, &self.dir, port, self.unit.as_deref())
                        .await;
                    match started {
                        Ok(running) => running,
                        Err(e) => {
                            failures += 1;
                            let reason = format!("could not start: {e:#}");
                            self.log(format!("v{version} {reason}"));
                            self.set(RunState::Down { reason, failures }, restarts);
                            tokio::select! {
                                _ = tokio::time::sleep(backoff(failures)) => continue,
                                _ = &mut signal => return,
                            }
                        }
                    }
                }
            };
            let pid = running.pid();
            self.set(RunState::Starting { pid: Some(pid) }, restarts);

            let started = Instant::now();
            let mut ready_since: Option<Instant> = None;
            let mut bad_checks: u32 = 0;
            let mut last_check = Instant::now();
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            let exit = loop {
                tokio::select! {
                    ended = running.exited() => break Exit::Ended(ended),
                    asked = &mut signal => {
                        if matches!(asked, Ok(Signal::Detach)) && running.unit().is_some() {
                            // The unit lives on without the agent.
                            return;
                        }
                        self.log(format!("Stopping v{version}"));
                        running.stop(stop_timeout).await;
                        return;
                    }
                    _ = tick.tick(), if ready_since.is_none() || health_path.is_some() => {
                        if ready_since.is_none() {
                            let passing = if config.worker {
                                was_adopted || started.elapsed() >= WORKER_SETTLE
                            } else {
                                port_open(port).await && match health_path {
                                    Some(path) => http_healthy(port, path, host).await,
                                    None => true,
                                }
                            };
                            if passing {
                                ready_since = Some(Instant::now());
                                served = true;
                                last_check = Instant::now();
                                if !was_adopted {
                                    self.log(match (config.worker, health_path) {
                                        (true, _) => format!("v{version} is running"),
                                        (false, Some(path)) => format!("v{version} is listening on port {port}, health check {path} passed"),
                                        (false, None) => format!("v{version} is listening on port {port}"),
                                    });
                                }
                                self.set(RunState::Ready { pid, health: health_path.map(|_| "healthy"), note: None }, restarts);
                            } else if started.elapsed() > start_timeout {
                                let listening = port_open(port).await;
                                break match health_path {
                                    Some(path) if listening => Exit::Unhealthy {
                                        reason: format!("the health check {path} did not pass within {} seconds", start_timeout.as_secs()),
                                        hopeless: false,
                                    },
                                    _ => Exit::Unhealthy {
                                        reason: format!(
                                            "nothing listened on port {port} within {} seconds. The app must listen on the port in the PORT environment variable",
                                            start_timeout.as_secs()
                                        ),
                                        hopeless: true,
                                    },
                                };
                            }
                        } else if let Some(path) = health_path
                            && last_check.elapsed() >= self.ctx.health_interval
                        {
                            last_check = Instant::now();
                            if http_healthy(port, path, host).await {
                                if bad_checks > 0 {
                                    self.log("Health check is passing again");
                                    self.set(RunState::Ready { pid, health: Some("healthy"), note: None }, restarts);
                                }
                                bad_checks = 0;
                            } else {
                                bad_checks += 1;
                                let note = format!("health check {path} failed ({bad_checks}/{HEALTH_FAILURES})");
                                self.log(format!("Warning: {note}"));
                                if bad_checks >= HEALTH_FAILURES {
                                    break Exit::Unhealthy {
                                        reason: format!("failed {bad_checks} health checks in a row"),
                                        hopeless: false,
                                    };
                                }
                                self.set(RunState::Ready { pid, health: Some("unhealthy"), note: Some(note) }, restarts);
                            }
                        }
                    }
                }
            };

            let (reason, hopeless) = match exit {
                Exit::Ended(ended) if ended.clean => (
                    "it exited by itself (exit code 0). A server must keep running: check `command`".to_string(),
                    false,
                ),
                Exit::Ended(ended) => (format!("it crashed ({})", ended.text), false),
                Exit::Unhealthy { reason, hopeless } => {
                    // Alive but not serving: stop it before starting again.
                    running.stop(stop_timeout).await;
                    (reason, hopeless)
                }
            };
            // Only time spent answering counts towards a stable run.
            if ready_since.is_some_and(|since| since.elapsed() >= STABLE_AFTER) {
                failures = 0;
            }
            failures += 1;
            if hopeless && ready_since.is_none() {
                // Trying again would only wait out the same timeout.
                failures = failures.max(START_TRIES);
            }
            restarts += 1;
            let delay = backoff(failures);
            if served || failures < START_TRIES {
                self.log(format!(
                    "v{version}: {reason}. Starting it again in {}s",
                    delay.as_secs()
                ));
            } else {
                self.log(format!("v{version}: {reason}"));
            }
            self.set(RunState::Down { reason, failures }, restarts);
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = &mut signal => return,
            }
        }
    }
}

/// Why a deploy step returned.
enum Outcome {
    /// New instructions arrived: act on them.
    TargetChanged,
    /// The app is where it can get; `Some` says why the deploy failed.
    Done(Option<String>),
}

/// Supervise one app until it is removed or the agent shuts down.
pub async fn run_app(app_id: Uuid, mut target: watch::Receiver<Target>, ctx: Arc<Context>) {
    let mut live: Option<Runner> = None;
    // The app's scheduled jobs run beside it, in the release that serves.
    // They end with this supervisor.
    let (serving, jobs_in) = watch::channel(None);
    let jobs = tokio::spawn(crate::jobs::run(app_id, jobs_in, ctx.clone()));
    let _jobs = EndWith(jobs);
    // What was serving the app when the agent was last here.
    let mut saved = ctx.releases.saved(app_id).await;
    let mut failure: Option<String>;

    loop {
        let current = target.borrow_and_update().clone();
        match current {
            Target::Shutdown => {
                if let Some(runner) = live.take() {
                    runner.end(Signal::Detach).await;
                }
                return;
            }
            Target::Removed => {
                if let Some(runner) = live.take() {
                    ctx.routes.switch(app_id, None).await;
                    runner.stop().await;
                }
                ctx.routes.switch(app_id, None).await;
                ctx.releases.remove_app(app_id).await;
                ctx.reports.remove(app_id);
                return;
            }
            Target::Spec(spec) if spec.desired != DesiredState::Running => {
                ctx.routes.switch(app_id, None).await;
                if let Some(runner) = live.take() {
                    runner.stop().await;
                }
                saved = None;
                ctx.releases.launcher().stop_others(app_id, &[]).await;
                ctx.releases.forget(app_id).await;
                failure = None;
                report(&ctx, &spec, None, None, Some(AppStatus::STOPPED));
            }
            Target::Spec(spec) => {
                if live.is_none()
                    && let Some(was) = saved.take()
                {
                    live = resume(&ctx, was).await;
                }
                let keep: Vec<&str> = live.iter().filter_map(|r| r.unit.as_deref()).collect();
                ctx.releases.launcher().stop_others(app_id, &keep).await;

                match deploy(&spec, &mut live, &mut target, &ctx).await {
                    Outcome::TargetChanged => continue,
                    Outcome::Done(result) => failure = result,
                }
            }
        }

        // Nothing more to do for this target: keep the report current and
        // wait for new instructions.
        loop {
            announce(&serving, live.as_ref(), &ctx);
            if let Target::Spec(spec) = &*target.borrow()
                && spec.desired == DesiredState::Running
            {
                report(&ctx, spec, live.as_ref(), failure.as_deref(), None);
            }
            let moved = async {
                match live.as_mut() {
                    Some(runner) => {
                        let _ = runner.status.changed().await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                changed = target.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break;
                }
                _ = moved => {}
            }
        }
    }
}

/// Ends a task when it goes out of scope.
struct EndWith(JoinHandle<()>);

impl Drop for EndWith {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Tell the app's jobs which release they run in, when that changed.
fn announce(
    serving: &watch::Sender<Option<Arc<crate::jobs::Serving>>>,
    live: Option<&Runner>,
    ctx: &Context,
) {
    serving.send_if_modified(|current| {
        let same = match (current.as_ref(), live) {
            (None, None) => true,
            // The same settings object: nothing about the release changed.
            (Some(told), Some(runner)) => {
                Arc::ptr_eq(&told.spec, &runner.spec) && told.port == runner.port
            }
            _ => false,
        };
        if !same {
            *current = live.map(|runner| {
                Arc::new(crate::jobs::Serving {
                    spec: runner.spec.clone(),
                    dir: ctx
                        .releases
                        .release_dir(runner.spec.app_id, runner.spec.release_id),
                    port: runner.port,
                })
            });
        }
        !same
    });
}

/// Take up the release that was serving before the agent restarted: adopt
/// its process when that is still running, start it when it is not.
async fn resume(ctx: &Arc<Context>, saved: Saved) -> Option<Runner> {
    let app_id = saved.spec.app_id;
    if !ctx.releases.is_ready(app_id, saved.spec.release_id) {
        return None;
    }
    let adopted = match &saved.unit {
        Some(unit) => ctx.releases.launcher().adopt(unit).await,
        None => None,
    };
    let dir = ctx.releases.release_dir(app_id, saved.spec.release_id);
    let runner = Runner::launch(
        ctx.clone(),
        Arc::new(saved.spec),
        dir,
        saved.port,
        saved.unit,
        adopted,
    );
    ctx.routes.switch(app_id, Some(runner.port)).await;
    Some(runner)
}

/// Bring the app to the release and settings in `spec`.
async fn deploy(
    spec: &AppSpec,
    live: &mut Option<Runner>,
    target: &mut watch::Receiver<Target>,
    ctx: &Arc<Context>,
) -> Outcome {
    let app_id = spec.app_id;
    let version = spec.release_version;
    if live
        .as_ref()
        .is_some_and(|runner| runner.spec.generation == spec.generation)
    {
        // Already running exactly this: the agent restarted, nothing else.
        return Outcome::Done(None);
    }
    let old_version = live.as_ref().map(|runner| runner.spec.release_version);
    let waiting = match old_version {
        Some(old) if old != version => format!("preparing v{version}; v{old} keeps running"),
        _ => format!("preparing v{version}"),
    };
    report_pending(ctx, spec, live.as_ref(), &waiting);

    // Build while the old release keeps answering.
    let previous = live.as_ref().map(|runner| runner.spec.release_id);
    let dir = {
        let prepare = ctx.releases.prepare(spec, previous);
        tokio::pin!(prepare);
        loop {
            let moved = async {
                match live.as_mut() {
                    Some(runner) => {
                        let _ = runner.status.changed().await;
                    }
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                prepared = &mut prepare => match prepared {
                    Ok(dir) => break dir,
                    Err(e) => {
                        let reason = format!("{e:#}");
                        ctx.logs.system(app_id, format!("Deploy of v{version} failed: {reason}"));
                        return Outcome::Done(Some(reason));
                    }
                },
                // Dropping the prepare future ends a build in progress.
                _ = target.changed() => return Outcome::TargetChanged,
                _ = moved => report_pending(ctx, spec, live.as_ref(), &waiting),
            }
        }
    };

    let unit = ctx
        .releases
        .launcher()
        .isolates()
        .then(|| crate::launch::unit_name(app_id));
    let spec = Arc::new(spec.clone());
    // A worker has no port to share, so two of it can run for a moment.
    let beside = live.is_some()
        && (spec.config.worker || (spec.config.flexible_port && ctx.routes.may_move(app_id)));

    // Where the old release goes back to when the new one does not come up
    // and had to be stopped to free the port.
    let mut fallback: Option<(Arc<AppSpec>, i64)> = None;
    let port = if spec.config.worker {
        spec.config.port
    } else if beside {
        let taken = live.as_ref().map(|runner| runner.port).unwrap_or(0);
        match spare_port(taken).await {
            Some(port) => port,
            None => {
                return Outcome::Done(Some("no free port to start the new release on".to_string()));
            }
        }
    } else {
        if let Some(old) = live.take() {
            // The port is fixed, so the old release has to leave it first.
            fallback = Some((old.spec.clone(), old.port));
            ctx.logs.system(
                app_id,
                format!(
                    "Stopping v{} to free port {}",
                    old.spec.release_version, old.port
                ),
            );
            old.stop().await;
        }
        let port = spec.config.port;
        let mut waited = 0;
        while ctx.claim_ports && port_open(port).await && waited < 10 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            waited += 1;
        }
        if ctx.claim_ports && port_open(port).await {
            if spec.config.flexible_port && ctx.routes.may_move(app_id) {
                match spare_port(port).await {
                    Some(port) => port,
                    None => return Outcome::Done(Some("no free port to start on".to_string())),
                }
            } else {
                let reason =
                    format!("port {port} is already used by another program on the server");
                ctx.logs
                    .system(app_id, format!("Deploy of v{version} failed: {reason}"));
                restore(ctx, live, fallback).await;
                return Outcome::Done(Some(reason));
            }
        } else {
            port
        }
    };

    if beside && let Some(old) = old_version {
        ctx.logs
            .system(app_id, format!("Starting v{version} beside v{old}"));
    }
    let mut candidate = Runner::launch(ctx.clone(), spec.clone(), dir, port, unit, None);
    let came_up = tokio::select! {
        came_up = candidate.came_up() => came_up,
        _ = target.changed() => {
            candidate.stop().await;
            restore(ctx, live, fallback).await;
            return Outcome::TargetChanged;
        }
    };
    if let Err(reason) = came_up {
        candidate.stop().await;
        let reason = format!("v{version} did not start: {reason}");
        ctx.logs.system(app_id, format!("Deploy failed: {reason}"));
        restore(ctx, live, fallback).await;
        return Outcome::Done(Some(reason));
    }

    // The new release answers: send traffic to it, then let the old one go.
    ctx.routes.switch(app_id, Some(port)).await;
    let old = live.replace(candidate);
    let mut keep = vec![spec.release_id];
    if let Some(old) = old {
        keep.push(old.spec.release_id);
        ctx.logs.system(
            app_id,
            format!(
                "v{version} is taking the traffic; stopping v{}",
                old.spec.release_version
            ),
        );
        // The proxy has the new address, but requests it accepted a moment
        // before are still on their way to the old one.
        if !spec.config.worker {
            tokio::time::sleep(ctx.drain).await;
        }
        old.stop().await;
    } else if let Some((old, _)) = &fallback {
        keep.push(old.release_id);
    }
    // A job that is still running in an older release keeps it.
    for release in ctx.jobs.busy(app_id) {
        if !keep.contains(&release) {
            keep.push(release);
        }
    }
    let runner = live
        .as_ref()
        .expect("the new release was just put in place");
    ctx.releases
        .save(&Saved {
            spec: (*spec).clone(),
            port,
            unit: runner.unit.clone(),
        })
        .await;
    ctx.releases
        .prune(app_id, keep, runner.unit.iter().cloned().collect())
        .await;
    Outcome::Done(None)
}

/// Start the old release again after the new one failed on its port.
async fn restore(
    ctx: &Arc<Context>,
    live: &mut Option<Runner>,
    fallback: Option<(Arc<AppSpec>, i64)>,
) {
    let Some((spec, port)) = fallback else {
        return;
    };
    let app_id = spec.app_id;
    ctx.logs
        .system(app_id, format!("Going back to v{}", spec.release_version));
    let dir = ctx.releases.release_dir(app_id, spec.release_id);
    let unit = ctx
        .releases
        .launcher()
        .isolates()
        .then(|| crate::launch::unit_name(app_id));
    let runner = Runner::launch(ctx.clone(), spec.clone(), dir, port, unit, None);
    ctx.routes.switch(app_id, Some(port)).await;
    ctx.releases
        .save(&Saved {
            spec: (*spec).clone(),
            port,
            unit: runner.unit.clone(),
        })
        .await;
    *live = Some(runner);
}

/// Report an app that is on its way to what the server asked for.
fn report_pending(ctx: &Context, spec: &AppSpec, live: Option<&Runner>, message: &str) {
    let state = live.map(Runner::state);
    let pid = match state.as_ref().map(|status| &status.state) {
        Some(RunState::Ready { pid, .. }) => Some(*pid),
        _ => None,
    };
    ctx.reports.set(AppReport {
        app_id: spec.app_id,
        generation: spec.generation,
        status: AppStatus::PENDING,
        pid: pid.map(i64::from),
        restarts: state.map(|status| i64::from(status.restarts)).unwrap_or(0),
        health: None,
        message: Some(message.to_string()),
        serving: live
            .filter(|runner| runner.serving())
            .map(|runner| runner.spec.release_version),
        port: live_port(live),
    });
}

/// Report where an app stands once there is nothing left to do for it.
fn report(
    ctx: &Context,
    spec: &AppSpec,
    live: Option<&Runner>,
    failure: Option<&str>,
    forced: Option<AppStatus>,
) {
    let state = live.map(Runner::state);
    let serving = live
        .filter(|runner| runner.serving())
        .map(|runner| runner.spec.release_version);
    let restarts = state
        .as_ref()
        .map(|status| i64::from(status.restarts))
        .unwrap_or(0);
    let (status, pid, health, message) =
        standing(forced, failure, state.map(|status| status.state), serving);
    ctx.reports.set(AppReport {
        app_id: spec.app_id,
        generation: spec.generation,
        status,
        pid: pid.map(i64::from),
        restarts,
        health: health.map(str::to_string),
        message,
        serving,
        port: live_port(live),
    });
}

/// How an app stands: its status, the process that serves it, its health
/// and what there is to say. `failure` is why the last deploy failed,
/// `state` what the release that is in place is doing, and `serving` the
/// release that answers.
fn standing(
    forced: Option<AppStatus>,
    failure: Option<&str>,
    state: Option<RunState>,
    serving: Option<i64>,
) -> (AppStatus, Option<u32>, Option<&'static str>, Option<String>) {
    match (forced, failure, state) {
        (Some(status), _, _) => (status, None, None, None),
        // The deploy failed and the release before it had to leave its
        // port: while that one is on its way back up the app is neither
        // down nor back, and nobody is told that it is down.
        (None, Some(reason), Some(RunState::Starting { .. })) => (
            AppStatus::PENDING,
            None,
            None,
            Some(format!("{reason}. Going back to the release before")),
        ),
        (None, Some(reason), Some(RunState::Down { failures, .. })) if failures < CRASHED_AFTER => {
            (
                AppStatus::PENDING,
                None,
                None,
                Some(format!("{reason}. Going back to the release before")),
            )
        }
        (None, Some(reason), _) => {
            let message = match serving {
                Some(version) => format!("{reason}. v{version} is still running"),
                None => reason.to_string(),
            };
            (AppStatus::FAILED, None, None, Some(message))
        }
        (None, None, Some(RunState::Ready { pid, health, note })) => {
            (AppStatus::RUNNING, Some(pid), health, note)
        }
        (None, None, Some(RunState::Starting { pid })) => {
            (AppStatus::PENDING, pid, None, Some("starting".to_string()))
        }
        (None, None, Some(RunState::Down { reason, failures })) if failures >= CRASHED_AFTER => (
            AppStatus::CRASHED,
            None,
            None,
            Some(format!("{reason}. It is started again every minute")),
        ),
        (None, None, Some(RunState::Down { reason, .. })) => (
            AppStatus::PENDING,
            None,
            None,
            Some(format!("{reason}; starting it again")),
        ),
        (None, None, None) => (AppStatus::PENDING, None, None, None),
    }
}

/// The port the running release listens on. A worker listens on none.
fn live_port(live: Option<&Runner>) -> Option<i64> {
    live.filter(|runner| !runner.spec.config.worker)
        .map(|runner| runner.port)
}

#[cfg(test)]
pub mod test_support {
    use shared::{AppSpec, DesiredState, ReleaseConfig};
    use uuid::Uuid;

    /// A worker: it listens nowhere, so it counts as started once it stays up.
    pub fn spec(command: &str, generation: i64) -> AppSpec {
        AppSpec {
            app_id: Uuid::new_v4(),
            name: "test".to_string(),
            generation,
            desired: DesiredState::Running,
            release_id: Uuid::new_v4(),
            release_version: generation,
            config: ReleaseConfig {
                command: command.to_string(),
                port: 1,
                stop_timeout: Some(1),
                worker: true,
                ..ReleaseConfig::default()
            },
            domains: Vec::new(),
            mounts: Vec::new(),
            released: false,
            backup_first: None,
            more_backups_first: Vec::new(),
            instance: false,
            peers: Vec::new(),
            spread: false,
            registries: Vec::new(),
            others: Vec::new(),
            first: None,
            behind: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::spec;
    use super::*;
    use crate::launch::Launcher;
    use crate::release::test_support::prepared_release;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-sup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn context(
        root: &std::path::Path,
    ) -> (Arc<Context>, tokio::sync::mpsc::Receiver<shared::LogLine>) {
        let (logs, rx) = LogSink::capture();
        let ctx = Arc::new(Context {
            releases: Releases::new(root.to_path_buf(), None, logs.clone(), Launcher::children()),
            logs,
            reports: Arc::new(Reports::default()),
            routes: Arc::new(Routes::new(false)),
            health_interval: Duration::from_millis(200),
            claim_ports: false,
            drain: Duration::ZERO,
            jobs: Arc::default(),
        });
        (ctx, rx)
    }

    async fn wait_for(
        reports: &Reports,
        app_id: Uuid,
        check: impl Fn(&AppReport) -> bool,
    ) -> AppReport {
        let deadline = Instant::now() + Duration::from_secs(40);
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

    /// A listener standing in for the app's own, answering with `status`.
    async fn fake_app(status: Arc<std::sync::atomic::AtomicU16>) -> i64 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = i64::from(listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let code = status.load(std::sync::atomic::Ordering::SeqCst);
                let mut request = [0u8; 512];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await;
            }
        });
        port
    }

    #[test]
    fn a_failed_deploy_is_not_an_app_that_is_down_while_the_old_release_comes_back() {
        let why = Some("v2 did not start: exit code 3");
        let down = |failures| RunState::Down {
            reason: "exit code 1".to_string(),
            failures,
        };
        // The old release is being started again, or just fell over once.
        for state in [
            RunState::Starting { pid: Some(7) },
            RunState::Starting { pid: None },
            down(1),
            down(CRASHED_AFTER - 1),
        ] {
            let (status, pid, _, message) = standing(None, why, Some(state.clone()), None);
            assert_eq!(status, AppStatus::PENDING, "{state:?}");
            assert_eq!(pid, None);
            assert_eq!(
                message.as_deref(),
                Some("v2 did not start: exit code 3. Going back to the release before")
            );
        }
        // It answers again: the deploy failed, and the app is served.
        let ready = RunState::Ready {
            pid: 7,
            health: None,
            note: None,
        };
        let (status, _, _, message) = standing(None, why, Some(ready), Some(1));
        assert_eq!(status, AppStatus::FAILED);
        assert_eq!(
            message.as_deref(),
            Some("v2 did not start: exit code 3. v1 is still running")
        );
        // It does not come back either, or there was none: the app is down.
        for state in [Some(down(CRASHED_AFTER)), None] {
            let (status, _, _, message) = standing(None, why, state, None);
            assert_eq!(status, AppStatus::FAILED);
            assert_eq!(message.as_deref(), Some("v2 did not start: exit code 3"));
        }
        // Without a failed deploy nothing changed.
        assert_eq!(
            standing(None, None, Some(RunState::Starting { pid: Some(7) }), None).0,
            AppStatus::PENDING
        );
        assert_eq!(
            standing(None, None, Some(down(CRASHED_AFTER)), None).0,
            AppStatus::CRASHED
        );
        assert_eq!(
            standing(
                None,
                None,
                Some(RunState::Ready {
                    pid: 7,
                    health: Some("healthy"),
                    note: None
                }),
                Some(1)
            ),
            (AppStatus::RUNNING, Some(7), Some("healthy"), None)
        );
        assert_eq!(
            standing(Some(AppStatus::STOPPED), why, None, None).0,
            AppStatus::STOPPED
        );
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn health_paths_cannot_break_the_request() {
        assert_eq!(safe_path("/healthz?deep=1"), Some("/healthz?deep=1"));
        assert_eq!(safe_path("/a b"), None);
        assert_eq!(safe_path("/a\r\nHost: x"), None);
        assert_eq!(safe_path("nope"), None);
    }

    #[tokio::test]
    async fn starts_then_stops_when_asked() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let running = spec(long_running(), 1);
        prepared_release(&root, running.app_id, running.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(running.clone())));
        let task = tokio::spawn(run_app(running.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, running.app_id, |r| {
            r.status == AppStatus::RUNNING
        })
        .await;
        assert!(report.pid.is_some());
        assert_eq!(report.generation, 1);
        assert_eq!(report.serving, Some(1));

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
    async fn a_crashing_app_is_started_again_and_never_given_up_on() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let crashing = spec("exit 3", 1);
        prepared_release(&root, crashing.app_id, crashing.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(crashing.clone())));
        let task = tokio::spawn(run_app(crashing.app_id, rx, ctx.clone()));

        // A release that never comes up is a failed deploy.
        let report = wait_for(&ctx.reports, crashing.app_id, |r| {
            r.status == AppStatus::FAILED
        })
        .await;
        let message = report.message.unwrap();
        assert!(message.contains("exit code 3"), "{message}");
        assert_eq!(report.serving, None);

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_release_that_does_not_start_leaves_the_old_one_running() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let first = spec(long_running(), 1);
        prepared_release(&root, first.app_id, first.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(first.clone())));
        let task = tokio::spawn(run_app(first.app_id, rx, ctx.clone()));
        let before = wait_for(&ctx.reports, first.app_id, |r| {
            r.status == AppStatus::RUNNING
        })
        .await;

        let mut second = first.clone();
        second.generation = 2;
        second.release_version = 2;
        second.release_id = Uuid::new_v4();
        second.config.command = "exit 9".to_string();
        prepared_release(&root, second.app_id, second.release_id);
        tx.send(Target::Spec(Box::new(second))).unwrap();

        let report = wait_for(&ctx.reports, first.app_id, |r| {
            r.generation == 2 && r.status == AppStatus::FAILED && r.serving == Some(1)
        })
        .await;
        let message = report.message.unwrap();
        assert!(message.contains("v2 did not start"), "{message}");
        assert!(message.contains("v1 is still running"), "{message}");
        // A worker has no port to free, so the old process was never touched.
        let saved = ctx.releases.saved(first.app_id).await.unwrap();
        assert_eq!(saved.spec.release_version, 1);
        assert!(before.pid.is_some());

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn a_release_that_cannot_be_prepared_fails_and_the_old_one_stays() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let first = spec(long_running(), 1);
        prepared_release(&root, first.app_id, first.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(first.clone())));
        let task = tokio::spawn(run_app(first.app_id, rx, ctx.clone()));
        wait_for(&ctx.reports, first.app_id, |r| {
            r.status == AppStatus::RUNNING
        })
        .await;

        // Not on disk, and there is no server to fetch it from.
        let mut second = first.clone();
        second.generation = 2;
        second.release_version = 2;
        second.release_id = Uuid::new_v4();
        tx.send(Target::Spec(Box::new(second))).unwrap();

        let report = wait_for(&ctx.reports, first.app_id, |r| {
            r.generation == 2 && r.status == AppStatus::FAILED
        })
        .await;
        assert_eq!(report.serving, Some(1));

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn an_app_that_listens_nowhere_is_a_failed_deploy() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let mut silent = spec(long_running(), 1);
        silent.config.worker = false;
        silent.config.start_timeout = Some(5);
        prepared_release(&root, silent.app_id, silent.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(silent.clone())));
        let task = tokio::spawn(run_app(silent.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, silent.app_id, |r| {
            r.status == AppStatus::FAILED
        })
        .await;
        let message = report.message.unwrap();
        assert!(message.contains("PORT"), "{message}");

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn removal_deletes_the_app_files_and_report() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let running = spec(long_running(), 1);
        let dir = prepared_release(&root, running.app_id, running.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(running.clone())));
        let task = tokio::spawn(run_app(running.app_id, rx, ctx.clone()));
        wait_for(&ctx.reports, running.app_id, |r| r.pid.is_some()).await;

        tx.send(Target::Removed).unwrap();
        task.await.unwrap();
        assert!(!dir.exists());
        assert!(ctx.reports.snapshot().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn health_check_reads_the_status_code() {
        let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let port = fake_app(status.clone()).await;
        assert!(http_healthy(port, "/healthz", "localhost").await);
        // A redirect is an app that answers.
        status.store(301, std::sync::atomic::Ordering::SeqCst);
        assert!(http_healthy(port, "/healthz", "localhost").await);
        status.store(503, std::sync::atomic::Ordering::SeqCst);
        assert!(!http_healthy(port, "/healthz", "localhost").await);
        assert!(!http_healthy(1, "/healthz", "localhost").await);
    }

    #[tokio::test]
    async fn an_unhealthy_app_is_reported_then_restarted() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let status = Arc::new(std::sync::atomic::AtomicU16::new(200));
        let port = fake_app(status.clone()).await;

        let mut checked = spec(long_running(), 1);
        checked.config.worker = false;
        checked.config.port = port;
        checked.config.health_path = Some("/healthz".to_string());
        prepared_release(&root, checked.app_id, checked.release_id);

        let (tx, rx) = watch::channel(Target::Spec(Box::new(checked.clone())));
        let task = tokio::spawn(run_app(checked.app_id, rx, ctx.clone()));

        let report = wait_for(&ctx.reports, checked.app_id, |r| {
            r.status == AppStatus::RUNNING
        })
        .await;
        assert_eq!(report.health.as_deref(), Some("healthy"));

        status.store(500, std::sync::atomic::Ordering::SeqCst);
        wait_for(&ctx.reports, checked.app_id, |r| {
            r.health.as_deref() == Some("unhealthy")
        })
        .await;
        let report = wait_for(&ctx.reports, checked.app_id, |r| r.restarts >= 1).await;
        assert!(report.restarts >= 1);

        tx.send(Target::Shutdown).unwrap();
        task.await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }
}
