//! Scheduled jobs: commands of an app that are run when their time comes,
//! in the release that is serving and with the app's environment.
//!
//! The agent keeps the time itself, so jobs run while the control server
//! cannot be reached. How each run ended is written down before it is
//! reported, and reported until the server has it, so a run is not lost
//! when the server is away or the agent is restarted in between.

use crate::client::ServerClient;
use crate::sandbox;
use crate::supervisor::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shared::schedule::Schedule;
use shared::{AppSpec, JobRequest, JobRunReport, JobSpec};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use uuid::Uuid;

/// How often the time is looked at when no job is due sooner. A clock that
/// was set is noticed within this.
const LOOK_EVERY: Duration = Duration::from_secs(30);
/// How long a report waits before it is sent again after the server did
/// not take it.
const SEND_AGAIN: Duration = Duration::from_secs(15);

/// The release of an app that jobs run in.
pub struct Serving {
    pub spec: Arc<AppSpec>,
    pub dir: PathBuf,
    pub port: i64,
}

/// A run that is under way or over, as it is kept on disk until the server
/// has its report.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct Marker {
    app_id: Uuid,
    job: String,
    request: Option<Uuid>,
    started_at: DateTime<Utc>,
    release_version: i64,
    /// How it ended; `None` while it runs.
    done: Option<JobRunReport>,
}

impl Marker {
    fn failed(&self, outcome: impl Into<String>) -> JobRunReport {
        JobRunReport {
            app_id: self.app_id,
            job: self.job.clone(),
            request: self.request,
            started_at: self.started_at,
            finished_at: Utc::now(),
            ok: false,
            outcome: outcome.into(),
            release_version: self.release_version,
        }
    }
}

struct Outgoing {
    marker: PathBuf,
    report: JobRunReport,
}

#[derive(Default)]
struct Asked {
    /// Requests that were handed on, so that the server telling of them
    /// again does not run them again.
    seen: HashSet<Uuid>,
    waiting: Vec<JobRequest>,
}

/// What the agent's parts tell each other about jobs.
pub struct Board {
    asked: Mutex<Asked>,
    news: watch::Sender<u64>,
    outbox: Mutex<Vec<Outgoing>>,
    ready: Notify,
    /// The app and release of every run that is under way.
    busy: Mutex<Vec<(Uuid, Uuid)>>,
}

impl Default for Board {
    fn default() -> Self {
        Board {
            asked: Mutex::default(),
            news: watch::channel(0).0,
            outbox: Mutex::default(),
            ready: Notify::new(),
            busy: Mutex::default(),
        }
    }
}

impl Board {
    /// Take in the runs the server asks for.
    pub fn note(&self, requests: Vec<JobRequest>) {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let current: HashSet<Uuid> = requests.iter().map(|request| request.id).collect();
        // One the server no longer lists was reported; its id can go.
        asked.seen.retain(|id| current.contains(id));
        let mut new = false;
        for request in requests {
            if asked.seen.insert(request.id) {
                asked.waiting.push(request);
                new = true;
            }
        }
        drop(asked);
        if new {
            self.news.send_modify(|count| *count += 1);
        }
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.news.subscribe()
    }

    /// The requests for one app, which are then its to answer.
    fn take(&self, app_id: Uuid) -> Vec<JobRequest> {
        let mut asked = self.asked.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, others) = std::mem::take(&mut asked.waiting)
            .into_iter()
            .partition(|request| request.app_id == app_id);
        asked.waiting = others;
        mine
    }

    /// The releases of an app that a run is using: they must not be
    /// cleaned up.
    pub fn busy(&self, app_id: Uuid) -> Vec<Uuid> {
        self.busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(app, _)| *app == app_id)
            .map(|(_, release)| *release)
            .collect()
    }

    /// Write down how a run ended and put it in line for the server.
    fn finish(&self, path: &Path, mut marker: Marker, report: JobRunReport) {
        marker.done = Some(report.clone());
        save(path, &marker);
        self.queue(path.to_path_buf(), report);
    }

    fn queue(&self, marker: PathBuf, report: JobRunReport) {
        self.outbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Outgoing { marker, report });
        self.ready.notify_one();
    }

    /// A report for which there is nothing on disk: the run never began.
    fn refuse(&self, report: JobRunReport) {
        self.queue(PathBuf::new(), report);
    }

    fn pending(&self) -> Vec<(PathBuf, JobRunReport)> {
        self.outbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|out| (out.marker.clone(), out.report.clone()))
            .collect()
    }

    fn sent(&self, marker: &Path, report: &JobRunReport) {
        self.outbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|out| {
                !(out.marker == marker
                    && out.report.job == report.job
                    && out.report.started_at == report.started_at)
            });
    }

    /// The reports that are not with the server yet.
    #[cfg(test)]
    pub fn reports(&self) -> Vec<JobRunReport> {
        self.pending()
            .into_iter()
            .map(|(_, report)| report)
            .collect()
    }
}

/// Marks a release as in use for as long as a run lasts.
struct Using {
    board: Arc<Board>,
    entry: (Uuid, Uuid),
}

impl Using {
    fn new(board: &Arc<Board>, app_id: Uuid, release_id: Uuid) -> Self {
        let entry = (app_id, release_id);
        board
            .busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry);
        Using {
            board: board.clone(),
            entry,
        }
    }
}

impl Drop for Using {
    fn drop(&mut self) {
        let mut busy = self.board.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = busy.iter().position(|entry| *entry == self.entry) {
            busy.remove(index);
        }
    }
}

fn save(path: &Path, marker: &Marker) {
    let written = serde_json::to_vec(marker)
        .map_err(std::io::Error::other)
        .and_then(|bytes| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            sandbox::write_private(path, &bytes)
        });
    if let Err(e) = written {
        eprintln!("Could not note the run of a job in {}: {e}", path.display());
    }
}

/// The jobs whose time came after `checked` and no later than `now`. One
/// that came due several times in between is listed once.
pub fn due(jobs: &[JobSpec], checked: DateTime<Utc>, now: DateTime<Utc>) -> Vec<&JobSpec> {
    jobs.iter()
        .filter(|job| {
            Schedule::parse(&job.schedule)
                .ok()
                .and_then(|schedule| schedule.next_after(checked))
                .is_some_and(|at| at <= now)
        })
        .collect()
}

/// When the next of the jobs is due.
fn soonest(jobs: &[JobSpec], now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    jobs.iter()
        .filter_map(|job| Schedule::parse(&job.schedule).ok()?.next_after(now))
        .min()
}

/// A length of time, as it is said in the log.
pub fn length(seconds: i64) -> String {
    let seconds = seconds.max(0);
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min {} s", seconds / 60, seconds % 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

struct Going {
    started: DateTime<Utc>,
    abort: AbortHandle,
    path: PathBuf,
    marker: Marker,
}

/// Run the jobs of one app for as long as its supervisor lives. `serving`
/// says which release they run in; `None` while the app does not run.
pub async fn run(
    app_id: Uuid,
    mut serving: watch::Receiver<Option<Arc<Serving>>>,
    ctx: Arc<Context>,
) {
    let dir = ctx.releases.jobs_dir(app_id);
    recover(&dir, &ctx.jobs);
    let mut asked = ctx.jobs.subscribe();
    let mut runs: JoinSet<()> = JoinSet::new();
    let mut going: HashMap<String, Going> = HashMap::new();
    let mut checked = Utc::now();

    loop {
        let now = Utc::now();
        let current = serving.borrow_and_update().clone();
        asked.borrow_and_update();
        while runs.try_join_next().is_some() {}
        going.retain(|_, run| !run.abort.is_finished());

        let requests = ctx.jobs.take(app_id);
        let refuse = |request: &JobRequest, version: i64, outcome: String| {
            ctx.jobs.refuse(JobRunReport {
                app_id,
                job: request.job.clone(),
                request: Some(request.id),
                started_at: now,
                finished_at: now,
                ok: false,
                outcome,
                release_version: version,
            });
        };
        match &current {
            None => {
                // The app was stopped: so is what ran beside it.
                for (name, run) in going.drain() {
                    run.abort.abort();
                    ctx.logs.system(
                        app_id,
                        format!("Job {name} was stopped, as the app is not running"),
                    );
                    let report = run.marker.failed("stopped, as the app was stopped");
                    ctx.jobs.finish(&run.path, run.marker, report);
                }
                for request in &requests {
                    refuse(
                        request,
                        0,
                        "not started: the app is not running".to_string(),
                    );
                }
            }
            Some(serving) => {
                let jobs = &serving.spec.config.jobs;
                let version = serving.spec.release_version;
                let mut start: Vec<(&JobSpec, Option<Uuid>)> = due(jobs, checked, now)
                    .into_iter()
                    .map(|job| (job, None))
                    .collect();
                for request in &requests {
                    match jobs.iter().find(|job| job.name == request.job) {
                        Some(job) => start.push((job, Some(request.id))),
                        None => refuse(
                            request,
                            version,
                            format!("not started: v{version} has no job named {}", request.job),
                        ),
                    }
                }
                for (job, request) in start {
                    let marker = Marker {
                        app_id,
                        job: job.name.clone(),
                        request,
                        started_at: now,
                        release_version: version,
                        done: None,
                    };
                    if let Some(earlier) = going.get(&job.name) {
                        let outcome = format!(
                            "not started: the run that began at {} UTC is still going",
                            earlier.started.format("%H:%M")
                        );
                        ctx.logs
                            .system(app_id, format!("Job {} was {outcome}", job.name));
                        ctx.jobs.refuse(marker.failed(outcome));
                        continue;
                    }
                    let path = dir.join(format!("{}-{}.json", job.name, now.timestamp_millis()));
                    save(&path, &marker);
                    let abort = runs.spawn(run_once(
                        ctx.clone(),
                        serving.clone(),
                        job.clone(),
                        path.clone(),
                        marker.clone(),
                    ));
                    going.insert(
                        job.name.clone(),
                        Going {
                            started: now,
                            abort,
                            path,
                            marker,
                        },
                    );
                }
            }
        }
        checked = now;

        let wait = current
            .as_ref()
            .and_then(|serving| soonest(&serving.spec.config.jobs, now))
            .map(|at| (at - Utc::now()).to_std().unwrap_or_default())
            .unwrap_or(LOOK_EVERY)
            .min(LOOK_EVERY);
        tokio::select! {
            changed = serving.changed() => {
                if changed.is_err() {
                    // The supervisor is gone, and with it what ran.
                    return;
                }
            }
            _ = asked.changed() => {}
            _ = runs.join_next(), if !runs.is_empty() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// One run, from its first line in the log to its report.
async fn run_once(
    ctx: Arc<Context>,
    serving: Arc<Serving>,
    job: JobSpec,
    path: PathBuf,
    marker: Marker,
) {
    let spec = &serving.spec;
    let _using = Using::new(&ctx.jobs, spec.app_id, spec.release_id);
    ctx.logs
        .system(spec.app_id, format!("Job {}: {}", job.name, job.command));
    let result = ctx
        .releases
        .run_job(spec, &serving.dir, serving.port, &job)
        .await;
    let finished = Utc::now();
    let took = length((finished - marker.started_at).num_seconds());
    let (ok, outcome) = match result {
        Ok(ended) if ended.clean => (true, format!("finished in {took}")),
        Ok(ended) => (false, ended.text),
        Err(e) => (false, format!("could not be run: {e:#}")),
    };
    ctx.logs.system(
        spec.app_id,
        if ok {
            format!("Job {} {outcome}", job.name)
        } else {
            format!("Job {} failed after {took}: {outcome}", job.name)
        },
    );
    let report = JobRunReport {
        finished_at: finished,
        ok,
        outcome,
        ..marker.failed("")
    };
    ctx.jobs.finish(&path, marker, report);
}

/// Take up what an earlier agent left: reports the server may not have,
/// and runs that were under way when it went.
fn recover(dir: &Path, board: &Board) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let marker = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Marker>(&bytes).ok());
        match marker {
            Some(marker) => match marker.done.clone() {
                Some(report) => board.queue(path, report),
                None => {
                    let report = marker.failed("stopped: the agent was restarted while it ran");
                    board.finish(&path, marker, report);
                }
            },
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Send the reports to the server, each until it is taken.
pub async fn deliver(board: Arc<Board>, client: ServerClient) {
    loop {
        for (marker, report) in board.pending() {
            if let Err(e) = client.job_run(&report).await {
                eprintln!(
                    "Could not report the run of the job {}: {e:#}. It is tried again",
                    report.job
                );
                break;
            }
            if !marker.as_os_str().is_empty() {
                let _ = tokio::fs::remove_file(&marker).await;
            }
            board.sent(&marker, &report);
        }
        tokio::select! {
            _ = board.ready.notified() => {}
            _ = tokio::time::sleep(SEND_AGAIN) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::Launcher;
    use crate::logs::LogSink;
    use crate::release::Releases;
    use crate::release::test_support::prepared_release;
    use crate::supervisor::test_support::spec;
    use crate::supervisor::{Reports, Routes};
    use std::time::Instant;

    fn at(text: &str) -> DateTime<Utc> {
        format!("{text}:00Z").parse().unwrap()
    }

    fn job(name: &str, schedule: &str, command: &str) -> JobSpec {
        JobSpec {
            name: name.to_string(),
            schedule: schedule.to_string(),
            command: command.to_string(),
            timeout: None,
        }
    }

    #[test]
    fn a_job_is_due_once_its_minute_has_begun() {
        let jobs = [
            job("nightly", "0 3 * * *", "x"),
            job("often", "*/5 * * * *", "x"),
        ];
        let names = |checked: &str, now: &str| -> Vec<String> {
            due(&jobs, at(checked), at(now))
                .into_iter()
                .map(|job| job.name.clone())
                .collect()
        };
        assert!(names("2030-01-02T02:58", "2030-01-02T02:59").is_empty());
        assert_eq!(
            names("2030-01-02T02:59", "2030-01-02T03:00"),
            ["nightly", "often"]
        );
        // Looked at again within the same minute: not twice.
        assert!(names("2030-01-02T03:00", "2030-01-02T03:00").is_empty());
        assert_eq!(names("2030-01-02T03:04", "2030-01-02T03:05"), ["often"]);
        // The agent was held up for an hour: once, not twelve times.
        assert_eq!(names("2030-01-02T04:00", "2030-01-02T05:00"), ["often"]);
        // The clock was set back.
        assert!(names("2030-01-02T05:00", "2030-01-02T04:00").is_empty());
        // Seconds into the minute.
        let checked: DateTime<Utc> = "2030-01-02T02:59:40Z".parse().unwrap();
        let now: DateTime<Utc> = "2030-01-02T03:00:00.2Z".parse().unwrap();
        assert_eq!(due(&jobs, checked, now).len(), 2);
        assert_eq!(
            due(&jobs, now, now + chrono::Duration::seconds(30)).len(),
            0
        );
        assert_eq!(
            soonest(&jobs, at("2030-01-02T03:01")),
            Some(at("2030-01-02T03:05"))
        );
        assert_eq!(soonest(&[], at("2030-01-02T03:01")), None);
    }

    #[test]
    fn lengths_are_said_in_words() {
        assert_eq!(length(0), "0 s");
        assert_eq!(length(59), "59 s");
        assert_eq!(length(61), "1 min 1 s");
        assert_eq!(length(3600), "1 h 0 min");
        assert_eq!(length(7384), "2 h 3 min");
        assert_eq!(length(-4), "0 s");
    }

    #[test]
    fn a_request_is_handed_on_once() {
        let board = Board::default();
        let app = Uuid::new_v4();
        let other = Uuid::new_v4();
        let first = JobRequest {
            id: Uuid::new_v4(),
            app_id: app,
            job: "cleanup".to_string(),
        };
        let second = JobRequest {
            id: Uuid::new_v4(),
            app_id: other,
            job: "mail".to_string(),
        };
        let mut news = board.subscribe();
        board.note(vec![first.clone(), second.clone()]);
        assert!(news.has_changed().unwrap());
        news.borrow_and_update();
        assert_eq!(board.take(app), vec![first.clone()]);
        assert!(board.take(app).is_empty());
        // The server lists it until the run is reported.
        board.note(vec![first.clone(), second.clone()]);
        assert!(!news.has_changed().unwrap());
        assert!(board.take(app).is_empty());
        assert_eq!(board.take(other), vec![second.clone()]);
        // Reported and gone from the list; a later request is a new one.
        board.note(vec![]);
        let again = JobRequest {
            id: Uuid::new_v4(),
            ..first.clone()
        };
        board.note(vec![again.clone()]);
        assert_eq!(board.take(app), vec![again]);
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-jobs-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn context(root: &Path) -> (Arc<Context>, tokio::sync::mpsc::Receiver<shared::LogLine>) {
        let (logs, rx) = LogSink::capture();
        let ctx = Arc::new(Context {
            releases: Releases::new(root.to_path_buf(), None, logs.clone(), Launcher::children()),
            logs,
            reports: Arc::new(Reports::default()),
            routes: Arc::new(Routes::new(false)),
            health_interval: Duration::from_millis(200),
            claim_ports: false,
            drain: Duration::ZERO,
            jobs: Arc::new(Board::default()),
        });
        (ctx, rx)
    }

    /// An app with jobs, its release on disk, and its jobs being run.
    struct World {
        ctx: Arc<Context>,
        logs: tokio::sync::mpsc::Receiver<shared::LogLine>,
        app: Arc<AppSpec>,
        dir: PathBuf,
        serving: watch::Sender<Option<Arc<Serving>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl World {
        fn start(jobs: Vec<JobSpec>) -> World {
            let root = scratch();
            let (ctx, logs) = context(&root);
            let mut app = spec("unused", 1);
            app.config.jobs = jobs;
            app.config
                .env
                .insert("GREETING".to_string(), "selam".to_string());
            let dir = prepared_release(&root, app.app_id, app.release_id);
            let app = Arc::new(app);
            let (serving, rx) = watch::channel(Some(Arc::new(Serving {
                spec: app.clone(),
                dir: dir.clone(),
                port: 1,
            })));
            let task = tokio::spawn(run(app.app_id, rx, ctx.clone()));
            World {
                ctx,
                logs,
                app,
                dir,
                serving,
                task,
            }
        }

        fn ask(&self, job: &str) -> Uuid {
            let id = Uuid::new_v4();
            self.ctx.jobs.note(vec![JobRequest {
                id,
                app_id: self.app.app_id,
                job: job.to_string(),
            }]);
            id
        }

        async fn report(&self, request: Uuid) -> JobRunReport {
            let deadline = Instant::now() + Duration::from_secs(40);
            loop {
                if let Some(report) = self
                    .ctx
                    .jobs
                    .reports()
                    .into_iter()
                    .find(|report| report.request == Some(request))
                {
                    return report;
                }
                assert!(Instant::now() < deadline, "no report of the run");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        fn log(&mut self) -> Vec<String> {
            let mut lines = Vec::new();
            while let Ok(line) = self.logs.try_recv() {
                lines.push(line.message);
            }
            lines
        }
    }

    fn long_running() -> &'static str {
        if cfg!(windows) {
            "ping -n 300 127.0.0.1 > NUL"
        } else {
            "sleep 300"
        }
    }

    fn show(variable: &str) -> String {
        if cfg!(windows) {
            format!("echo %{variable}%")
        } else {
            format!("echo ${variable}")
        }
    }

    #[tokio::test]
    async fn a_run_that_is_asked_for_runs_in_the_release_with_the_app_s_environment() {
        let mut world = World::start(vec![
            job(
                "hello",
                "0 0 1 1 *",
                &format!("{} && {} && cd", show("GREETING"), show("MERKEB_JOB")),
            ),
            job("broken", "0 0 1 1 *", "exit 3"),
        ]);
        let asked = world.ask("hello");
        let report = world.report(asked).await;
        assert!(report.ok, "{report:?}");
        assert!(report.outcome.starts_with("finished in "), "{report:?}");
        assert_eq!(report.job, "hello");
        assert_eq!(report.app_id, world.app.app_id);
        assert_eq!(report.release_version, 1);
        assert!(report.finished_at >= report.started_at);
        let log = world.log().join("\n");
        assert!(log.contains("Job hello: "), "{log}");
        assert!(log.contains("selam"), "{log}");
        assert!(log.contains("\nhello"), "{log}");
        assert!(log.contains("Job hello finished in "), "{log}");
        if cfg!(windows) {
            let dir = world.dir.to_string_lossy().to_string();
            assert!(log.to_lowercase().contains(&dir.to_lowercase()), "{log}");
        }

        let asked = world.ask("broken");
        let report = world.report(asked).await;
        assert!(!report.ok);
        assert_eq!(report.outcome, "exit code 3");
        let log = world.log().join("\n");
        assert!(log.contains("Job broken failed after "), "{log}");
        assert!(log.contains("exit code 3"), "{log}");

        // What is written down is there until the server has the report.
        let kept = std::fs::read_dir(world.ctx.releases.jobs_dir(world.app.app_id))
            .unwrap()
            .count();
        assert_eq!(kept, 2);
        // Nothing of the release is in use any more.
        assert!(world.ctx.jobs.busy(world.app.app_id).is_empty());
        world.task.abort();
    }

    #[tokio::test]
    async fn what_cannot_be_run_is_said() {
        let world = World::start(vec![job("slow", "0 0 1 1 *", long_running())]);
        let unknown = world.ask("nothing");
        let report = world.report(unknown).await;
        assert!(!report.ok);
        assert_eq!(report.outcome, "not started: v1 has no job named nothing");

        // A second run of a job that is still going is not started.
        let first = world.ask("slow");
        let deadline = Instant::now() + Duration::from_secs(20);
        while world.ctx.jobs.busy(world.app.app_id).is_empty() {
            assert!(Instant::now() < deadline, "the job did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            world.ctx.jobs.busy(world.app.app_id),
            vec![world.app.release_id]
        );
        let second = world.ask("slow");
        let report = world.report(second).await;
        assert!(!report.ok);
        assert!(
            report
                .outcome
                .starts_with("not started: the run that began at ")
                && report.outcome.ends_with(" UTC is still going"),
            "{report:?}"
        );

        // The app is stopped: the run ends with it, and nothing new starts.
        world.serving.send(None).unwrap();
        let report = world.report(first).await;
        assert!(!report.ok);
        assert_eq!(report.outcome, "stopped, as the app was stopped");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !world.ctx.jobs.busy(world.app.app_id).is_empty() {
            assert!(Instant::now() < deadline, "the run was not ended");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let stopped = world.ask("slow");
        let report = world.report(stopped).await;
        assert_eq!(report.outcome, "not started: the app is not running");
        world.task.abort();
    }

    #[tokio::test]
    async fn a_run_that_takes_too_long_is_stopped() {
        let mut slow = job("slow", "0 0 1 1 *", long_running());
        slow.timeout = Some(1);
        let mut world = World::start(vec![slow]);
        let asked = world.ask("slow");
        let report = world.report(asked).await;
        assert!(!report.ok);
        assert_eq!(report.outcome, "stopped after 1 s without finishing");
        assert!(world.log().join("\n").contains("Job slow failed after "));
        world.task.abort();
    }

    #[tokio::test]
    async fn a_job_runs_when_its_time_comes() {
        // Every minute: at most a minute's wait.
        let world = World::start(vec![job("tick", "* * * * *", &show("MERKEB_JOB"))]);
        let deadline = Instant::now() + Duration::from_secs(75);
        let report = loop {
            if let Some(report) = world.ctx.jobs.reports().into_iter().next() {
                break report;
            }
            assert!(Instant::now() < deadline, "the job did not run on time");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert!(report.ok, "{report:?}");
        assert_eq!(report.job, "tick");
        assert_eq!(report.request, None);
        // It began as its minute did.
        assert!(
            report.started_at.format("%S").to_string().as_str() < "05",
            "{report:?}"
        );
        world.task.abort();
    }

    #[tokio::test]
    async fn runs_an_earlier_agent_left_are_reported() {
        let root = scratch();
        let (ctx, _logs) = context(&root);
        let app = spec("unused", 4);
        prepared_release(&root, app.app_id, app.release_id);
        let dir = ctx.releases.jobs_dir(app.app_id);
        let marker = |job: &str| Marker {
            app_id: app.app_id,
            job: job.to_string(),
            request: None,
            started_at: at("2030-01-02T03:00"),
            release_version: 4,
            done: None,
        };
        // One that was under way, one that ended without being reported,
        // and what is not a note at all.
        save(&dir.join("cleanup-1.json"), &marker("cleanup"));
        let ended = marker("mail");
        let report = JobRunReport {
            ok: true,
            outcome: "finished in 2 s".to_string(),
            ..ended.failed("")
        };
        ctx.jobs.finish(&dir.join("mail-1.json"), ended, report);
        std::fs::write(dir.join("torn.json"), b"{").unwrap();
        std::fs::write(dir.join("half.partial"), b"{").unwrap();

        let fresh = Board::default();
        recover(&dir, &fresh);
        let mut reports = fresh.reports();
        reports.sort_by(|a, b| a.job.cmp(&b.job));
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].job, "cleanup");
        assert!(!reports[0].ok);
        assert_eq!(
            reports[0].outcome,
            "stopped: the agent was restarted while it ran"
        );
        assert_eq!(reports[0].started_at, at("2030-01-02T03:00"));
        assert_eq!(reports[0].release_version, 4);
        assert_eq!(reports[1].job, "mail");
        assert!(reports[1].ok);
        assert_eq!(reports[1].outcome, "finished in 2 s");
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        left.sort();
        assert_eq!(left, ["cleanup-1.json", "mail-1.json"]);
        // Found again by the next agent, it is the same report: the server
        // takes it once.
        let next = Board::default();
        recover(&dir, &next);
        let mut again = next.reports();
        again.sort_by(|a, b| a.job.cmp(&b.job));
        assert_eq!(again[0].finished_at, reports[0].finished_at);

        // Sent, a report is out of the line.
        let (path, first) = fresh.pending().remove(0);
        fresh.sent(&path, &first);
        assert_eq!(fresh.reports().len(), 1);
    }
}
