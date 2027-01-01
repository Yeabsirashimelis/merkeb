//! Types shared by the server (`merkebd`), the agent and the CLI.
//!
//! This crate is deliberately free of any database dependency so the CLI and
//! the agent stay small.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

pub mod database;
pub mod runtime;
pub mod schedule;

/// Header carrying the agent API key on every agent request.
pub const AGENT_KEY_HEADER: &str = "X-Agent-Key";

/// Environment variable injected into every app with the port it must listen on.
pub const PORT_ENV: &str = "PORT";

// ── App state ───────────────────────────────────────────────────────────────

/// What the agent last observed about an app.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppStatus {
    PENDING,
    RUNNING,
    STOPPED,
    FAILED,
    CRASHED,
}

impl AppStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AppStatus::PENDING => "PENDING",
            AppStatus::RUNNING => "RUNNING",
            AppStatus::STOPPED => "STOPPED",
            AppStatus::FAILED => "FAILED",
            AppStatus::CRASHED => "CRASHED",
        }
    }
}

impl fmt::Display for AppStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AppStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "PENDING" => Ok(AppStatus::PENDING),
            "RUNNING" => Ok(AppStatus::RUNNING),
            "STOPPED" => Ok(AppStatus::STOPPED),
            "FAILED" => Ok(AppStatus::FAILED),
            "CRASHED" => Ok(AppStatus::CRASHED),
            other => Err(format!("unknown app status '{other}'")),
        }
    }
}

/// Whether a server's agent is in contact with merkebd.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    ONLINE,
    OFFLINE,
    UNHEALTHY,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentStatus::ONLINE => "ONLINE",
            AgentStatus::OFFLINE => "OFFLINE",
            AgentStatus::UNHEALTHY => "UNHEALTHY",
        }
    }
}

impl fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ONLINE" => Ok(AgentStatus::ONLINE),
            "OFFLINE" => Ok(AgentStatus::OFFLINE),
            "UNHEALTHY" => Ok(AgentStatus::UNHEALTHY),
            other => Err(format!("unknown agent status '{other}'")),
        }
    }
}

/// What the user asked for, as opposed to [`AppStatus`], which is what the
/// agent last observed.
#[derive(Deserialize, Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum DesiredState {
    Running,
    Stopped,
}

impl DesiredState {
    pub fn as_str(&self) -> &'static str {
        match self {
            DesiredState::Running => "RUNNING",
            DesiredState::Stopped => "STOPPED",
        }
    }
}

impl fmt::Display for DesiredState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for DesiredState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "RUNNING" => Ok(DesiredState::Running),
            "STOPPED" => Ok(DesiredState::Stopped),
            other => Err(format!("unknown desired state '{other}'")),
        }
    }
}

// ── Accounts ────────────────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct AuthResponse {
    pub token: String,
    pub user_id: Uuid,
    pub username: String,
    pub is_admin: bool,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct UserInfo {
    pub id: Uuid,
    pub username: String,
    pub is_admin: bool,
    pub created_at: DateTime<Utc>,
    /// The servers the user may deploy to. An administrator may use all.
    #[serde(default)]
    pub servers: Vec<String>,
}

/// Header carrying the setup token when the first account is created.
/// Carries the version of whoever sends it: the CLI on its requests, the
/// control server on its answers. Each side uses the other's to explain a
/// failure that comes from the two being different versions.
pub const VERSION_HEADER: &str = "X-Merkeb-Version";
/// Sent when a release is announced: how large its archive is, so that
/// one the server will not take is refused before it is uploaded.
pub const ARCHIVE_SIZE_HEADER: &str = "X-Merkeb-Archive-Size";
pub const SETUP_TOKEN_HEADER: &str = "X-Merkeb-Setup-Token";
/// What an access token starts with, to tell it from a login token.
pub const ACCESS_TOKEN_PREFIX: &str = "merkeb_token_";

/// A new account an administrator adds.
#[derive(Deserialize, Serialize, Debug)]
pub struct NewUser {
    pub username: String,
    pub password: String,
    /// Servers the account may deploy to.
    #[serde(default)]
    pub servers: Vec<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct PasswordChange {
    pub current: String,
    pub new: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct NewPassword {
    pub password: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct CreateToken {
    pub name: String,
}

/// A place to be told when an app or a server goes down.
#[derive(Deserialize, Serialize, Debug)]
pub struct NewAlert {
    /// What to call it. Without one it is called after its kind.
    #[serde(default)]
    pub name: Option<String>,
    /// The address that takes the messages: a webhook.
    pub url: String,
    /// What it is sent: slack, discord, telegram, ntfy or json.
    /// Without one it is told from the address.
    #[serde(default)]
    pub format: Option<String>,
    /// For an administrator: the apps of everybody, not only their own.
    #[serde(default)]
    pub everything: bool,
}

/// An alert as it is listed: without its address, which is a secret.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AlertInfo {
    pub name: String,
    pub kind: String,
    /// The host of the address.
    pub host: String,
    pub everything: bool,
    pub created_at: DateTime<Utc>,
    /// When a message last arrived there.
    pub last_ok: Option<DateTime<Utc>>,
    /// Why the last one did not, if it did not.
    pub last_error: Option<String>,
    /// Messages that are still being tried.
    pub waiting: i64,
}

/// An access token as it is listed: without the token itself.
#[derive(Deserialize, Serialize, Debug)]
pub struct TokenInfo {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// A new access token. This is the only time the token is shown.
#[derive(Deserialize, Serialize, Debug)]
pub struct NewToken {
    pub name: String,
    pub token: String,
}

// ── Servers (a machine running the agent) ───────────────────────────────────

#[derive(Deserialize, Serialize, Debug)]
pub struct CreateServer {
    pub name: String,
}

/// Returned once when a server is created. The key cannot be read back later.
#[derive(Deserialize, Serialize, Debug)]
pub struct ServerKey {
    pub id: Uuid,
    pub name: String,
    pub api_key: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct ServerInfo {
    pub id: Uuid,
    pub name: String,
    pub status: AgentStatus,
    pub last_seen: Option<DateTime<Utc>>,
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
    pub apps: i64,
    /// Whether the agent manages a reverse proxy, which domains need.
    #[serde(default)]
    pub proxy: bool,
    /// Whether the agent can build a Dockerfile and run containers.
    #[serde(default)]
    pub containers: bool,
    /// Public IPv4 address of the server, when merkebd could work it out.
    #[serde(default)]
    pub address: Option<String>,
    pub created_at: DateTime<Utc>,
}

// ── Apps and releases ───────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug)]
pub struct CreateApp {
    pub name: String,
    /// Server to run on. Optional when exactly one server exists.
    pub server: Option<String>,
    /// Give the app a working address on the server's own IP when it has one.
    /// Defaults to yes.
    #[serde(default)]
    pub auto_domain: Option<bool>,
    /// The app this one is a preview of. With it, `name` and `server` are
    /// not read: a preview is named after its app and runs beside it.
    #[serde(default)]
    pub preview_of: Option<Uuid>,
    /// What the preview is called, such as `pr-12`.
    #[serde(default)]
    pub preview: Option<String>,
}

/// How many previews one app can have at a time.
pub const MAX_PREVIEWS: i64 = 30;

/// Whether a preview can be called this: it becomes part of the name of
/// an app, of its databases and of its address.
pub fn preview_label_ok(label: &str) -> bool {
    (1..=20).contains(&label.len())
        && label.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && label.ends_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// What the preview `label` of the app `name` is called. The name of an
/// app has 48 characters at most, so a long one is cut to leave room.
pub fn preview_name(name: &str, label: &str) -> String {
    let room = 48usize.saturating_sub(label.len() + 1);
    let kept: String = name.chars().take(room).collect();
    format!("{}-{label}", kept.trim_end_matches(['-', '_']))
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct AppInfo {
    pub id: Uuid,
    pub name: String,
    pub server: Option<String>,
    pub server_online: bool,
    pub desired: DesiredState,
    pub status: AppStatus,
    /// Extra detail from the agent, e.g. "building" or the reason for a failure.
    pub message: Option<String>,
    pub pid: Option<i64>,
    pub port: Option<i64>,
    pub command: Option<String>,
    /// Version number of the release that should be running.
    pub release: Option<i64>,
    pub restarts: i64,
    pub health: Option<String>,
    /// Version of the release that is answering requests right now.
    #[serde(default)]
    pub serving: Option<i64>,
    /// The fingerprint of what the current release was made from.
    #[serde(default)]
    pub source: Option<String>,
    pub domains: Vec<String>,
    /// The app this one is a preview of, and what it is called there.
    #[serde(default)]
    pub preview_of: Option<Uuid>,
    #[serde(default)]
    pub preview: Option<String>,
    /// The account the app belongs to.
    #[serde(default)]
    pub owner: Option<String>,
    /// The team it is in, whose members can use it too.
    #[serde(default)]
    pub team: Option<String>,
    /// What the one who asks can do with it: `owner`, `developer` or
    /// `viewer`.
    #[serde(default)]
    pub role: Option<String>,
    /// The app on the servers it runs on besides its first.
    #[serde(default)]
    pub instances: Vec<InstanceInfo>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The settings of a release that are stored together rather than each in
/// a column of its own.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ReleaseSettings {
    #[serde(default)]
    pub install: Option<String>,
    #[serde(default)]
    pub persist: Vec<String>,
    #[serde(default)]
    pub memory: Option<i64>,
    #[serde(default)]
    pub start_timeout: Option<i64>,
    #[serde(default)]
    pub worker: bool,
    #[serde(default)]
    pub flexible_port: bool,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub jobs: Vec<JobSpec>,
    #[serde(default)]
    pub dockerfile: Option<String>,
}

impl ReleaseConfig {
    pub fn settings(&self) -> ReleaseSettings {
        ReleaseSettings {
            install: self.install.clone(),
            persist: self.persist.clone(),
            memory: self.memory,
            start_timeout: self.start_timeout,
            worker: self.worker,
            flexible_port: self.flexible_port,
            source: self.source.clone(),
            jobs: self.jobs.clone(),
            dockerfile: self.dockerfile.clone(),
        }
    }

    pub fn apply_settings(&mut self, settings: ReleaseSettings) {
        self.install = settings.install;
        self.persist = settings.persist;
        self.memory = settings.memory;
        self.start_timeout = settings.start_timeout;
        self.worker = settings.worker;
        self.flexible_port = settings.flexible_port;
        self.source = settings.source;
        self.jobs = settings.jobs;
        self.dockerfile = settings.dockerfile;
    }

    /// The Dockerfile the release is built from and run as a container
    /// of, when it is one.
    pub fn contained(&self) -> Option<&str> {
        self.dockerfile
            .as_deref()
            .map(str::trim)
            .filter(|file| !file.is_empty())
    }
}

/// Whether `path` names a file inside a project: nothing absolute, nothing
/// that climbs out, nothing a shell or a configuration would read as more
/// than a name.
pub fn inside_project(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with(['/', '\\', '-'])
        && !path.contains(':')
        && !path.split(['/', '\\']).any(|part| part == "..")
        && !path.contains(['"', '\'', '\n', '{', '}', '$', '`'])
}

/// Whether `path` can be kept for a container: a directory inside it,
/// written in full, such as `/app/uploads`.
pub fn container_path_ok(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && path.len() <= 200
        && !path.split('/').any(|part| part == ".." || part == ".")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
}

/// Everything needed to build and run one release of an app.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ReleaseConfig {
    pub command: String,
    #[serde(default)]
    pub build: Option<String>,
    /// Port the app listens on. 0 asks the server to choose a free one.
    pub port: i64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub health_path: Option<String>,
    /// Seconds to wait after SIGTERM before killing the process.
    #[serde(default)]
    pub stop_timeout: Option<i64>,
    /// Language runtimes to install before building, e.g. `node@22`.
    /// See [`runtime::parse`]. `None` runs with what the server has.
    #[serde(default)]
    pub runtime: Option<String>,
    /// Command run after the build and before the first start of a release,
    /// such as database migrations.
    #[serde(default)]
    pub release_command: Option<String>,
    /// Directory inside the release to serve as static files. When set,
    /// `command` is empty and the agent serves the files itself.
    #[serde(default)]
    pub static_dir: Option<String>,
    /// Command that installs dependencies. It runs before `build`, and is
    /// skipped when nothing it depends on changed since the last release.
    #[serde(default)]
    pub install: Option<String>,
    /// Files and directories, relative to the project, that are kept from
    /// one release to the next: uploads, a SQLite file.
    #[serde(default)]
    pub persist: Vec<String>,
    /// Most memory the app may use, in megabytes.
    #[serde(default)]
    pub memory: Option<i64>,
    /// Seconds a new release gets to start listening before the deploy fails.
    #[serde(default)]
    pub start_timeout: Option<i64>,
    /// A background worker: it listens on no port and gets no address.
    #[serde(default)]
    pub worker: bool,
    /// The server chose the port, so the agent may run a new release on
    /// another one beside the old release and switch traffic over.
    #[serde(default)]
    pub flexible_port: bool,
    /// A fingerprint of what the release was made from: its files and its
    /// settings as the CLI sent them. A deploy that would make the same
    /// release again can tell, and leave the app alone.
    #[serde(default)]
    pub source: Option<String>,
    /// Commands that are run on a schedule, beside the app.
    #[serde(default)]
    pub jobs: Vec<JobSpec>,
    /// A Dockerfile inside the project. When set, the server builds an
    /// image from it and runs the app as a container of that image;
    /// `command`, when given, is run in place of what the image starts.
    #[serde(default)]
    pub dockerfile: Option<String>,
}

// ── Scheduled jobs ──────────────────────────────────────────────────────────

/// How long a job may run when it does not say: an hour.
pub const JOB_TIMEOUT_SECS: i64 = 3600;

/// A command of an app that its server runs on a schedule, in the release
/// that is serving and with the app's environment.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct JobSpec {
    pub name: String,
    /// Five cron fields. See [`schedule`].
    pub schedule: String,
    pub command: String,
    /// Seconds after which a run is stopped.
    #[serde(default)]
    pub timeout: Option<i64>,
    /// The time zone whose clock the schedule is read on, by its name in
    /// the tz database. UTC without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

/// What an agent can do that one before it could not, as it says in its
/// report. The control server refuses what a server cannot do.
pub mod knows {
    /// Read a job's schedule on the clock of a time zone.
    pub const TIMEZONES: &str = "timezones";
    /// All of them, for an agent of this version to report.
    /// Log in at a registry for the images a build starts from.
    pub const REGISTRIES: &str = "registries";
    /// Answer for the domains of an app whose first server is another.
    pub const FAILOVER: &str = "failover";
    pub const ALL: &[&str] = &[TIMEZONES, REGISTRIES, FAILOVER];
}

/// Whether a job can be called this: it is written in commands, in the
/// log and in addresses.
pub fn job_name_ok(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

impl JobSpec {
    pub fn timeout_secs(&self) -> i64 {
        self.timeout.unwrap_or(JOB_TIMEOUT_SECS)
    }

    /// When it runs, or why its schedule cannot be read.
    pub fn when(&self) -> Result<schedule::Schedule, String> {
        schedule::Schedule::parse_in(&self.schedule, self.timezone.as_deref())
    }
}

/// A run somebody asked for with `merkeb jobs run`.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct JobRequest {
    pub id: Uuid,
    pub app_id: Uuid,
    pub job: String,
}

/// What an agent says when a run is over, or could not be made.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct JobRunReport {
    pub app_id: Uuid,
    pub job: String,
    /// The request this run answers; `None` for a run on schedule.
    #[serde(default)]
    pub request: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub ok: bool,
    /// How it ended, in words.
    pub outcome: String,
    pub release_version: i64,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct JobRun {
    pub id: i64,
    pub job: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub ok: bool,
    pub outcome: String,
    pub release_version: i64,
    pub request: Option<Uuid>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct JobInfo {
    pub name: String,
    pub schedule: String,
    /// The time zone of the schedule. UTC without one.
    #[serde(default)]
    pub timezone: Option<String>,
    pub command: String,
    pub timeout: i64,
    /// When it runs next; `None` while the app is stopped.
    pub next_run: Option<DateTime<Utc>>,
    pub last: Option<JobRun>,
    /// Whether a run that was asked for has not ended yet.
    pub waiting: bool,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct JobStarted {
    pub request: Uuid,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct ReleaseInfo {
    pub id: Uuid,
    pub version: i64,
    pub command: String,
    pub build: Option<String>,
    pub port: i64,
    pub ready: bool,
    pub current: bool,
    pub size: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize, Debug, Default)]
pub struct RollbackRequest {
    /// Release version to go back to. Defaults to the one before the current.
    pub version: Option<i64>,
}

// ── Secrets and domains ─────────────────────────────────────────────────────

#[derive(Deserialize, Serialize, Debug)]
pub struct SecretValue {
    pub value: String,
}

/// A secret as shown to users: the value is never returned.
#[derive(Deserialize, Serialize, Debug)]
pub struct SecretInfo {
    pub name: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct SecretChange {
    /// Whether the app was restarted to pick the change up.
    pub restarted: bool,
}

/// A login at a container registry as shown to users: never the password.
#[derive(Deserialize, Serialize, Debug)]
pub struct RegistryInfo {
    pub host: String,
    pub username: String,
    pub updated_at: DateTime<Utc>,
}

/// What logs an app in at a registry.
#[derive(Deserialize, Serialize, Debug)]
pub struct RegistryLogin {
    pub username: String,
    /// A password, or the access token the registry gives in place of one.
    pub password: String,
}

/// A login as a server is given it, for the images a build starts from.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Registry {
    pub host: String,
    pub username: String,
    pub password: String,
}

/// The host of a registry as logins are kept under: `ghcr.io`,
/// `registry.example.com:5000`. Docker Hub is `docker.io` whichever of its
/// names is given. `None` for what is not the host of a registry.
pub fn registry_host(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_lowercase();
    let text = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .unwrap_or(&text)
        .trim_end_matches('/');
    let (name, port) = match text.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (text, None),
    };
    if let Some(port) = port
        && !port.parse::<u16>().is_ok_and(|port| port != 0)
    {
        return None;
    }
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    if name.is_empty() || name.len() > 253 || !name.split('.').all(label) {
        return None;
    }
    if port.is_none()
        && matches!(
            name,
            "docker.io"
                | "index.docker.io"
                | "registry-1.docker.io"
                | "registry.hub.docker.com"
                | "hub.docker.com"
                | "docker.com"
        )
    {
        return Some("docker.io".to_string());
    }
    Some(text.to_string())
}

#[derive(Deserialize, Serialize, Debug)]
pub struct DomainRequest {
    pub domain: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct DomainChange {
    pub domains: Vec<String>,
    /// False when the app's server has no reverse proxy to serve them.
    pub proxy: bool,
    /// The servers of an app that runs on several, the first one first.
    /// A domain that leads to all of them works while any of them is up.
    #[serde(default)]
    pub servers: Vec<DomainServer>,
}

/// One server of an app, as far as the app's domains go.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct DomainServer {
    pub name: String,
    /// The address a DNS record of the domain has to hold for it.
    pub address: Option<String>,
    /// False for a server that does not answer for the app's domains:
    /// its merkeb is from before that, or it has no reverse proxy.
    pub answers: bool,
}

// ── Agent protocol ──────────────────────────────────────────────────────────

/// One app the agent must converge on.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AppSpec {
    pub app_id: Uuid,
    pub name: String,
    /// Bumped on every deploy, restart, start and stop. The agent restarts the
    /// process whenever the generation it is running differs from this.
    pub generation: i64,
    pub desired: DesiredState,
    pub release_id: Uuid,
    pub release_version: i64,
    pub config: ReleaseConfig,
    #[serde(default)]
    pub domains: Vec<String>,
    /// Other apps served under a path of this app's domains.
    #[serde(default)]
    pub mounts: Vec<Mount>,
    /// This release has run before: its release command is not run again
    /// when the release has to be built a second time.
    #[serde(default)]
    pub released: bool,
    /// A backup of the app's database to wait for before the release
    /// command runs.
    #[serde(default)]
    pub backup_first: Option<Uuid>,
    /// The backups of its other databases to wait for as well, when it has
    /// several.
    #[serde(default)]
    pub more_backups_first: Vec<Uuid>,
    /// This server is not the app's first: the app has no address of its
    /// own here, no jobs and no release command, and takes the requests
    /// the first server sends it.
    #[serde(default)]
    pub instance: bool,
    /// On the app's first server: the other servers that run it now, by
    /// address. Requests are shared out between this server and them.
    #[serde(default)]
    pub peers: Vec<String>,
    /// The app runs on more servers than this one, whether or not any of
    /// the others is up.
    #[serde(default)]
    pub spread: bool,
    /// Where to log in for the images the app's Dockerfile starts from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub registries: Vec<Registry>,
    /// Every other server of the app, whether it answers now or not.
    /// Each of them answers for the app's domains, so what a certificate
    /// authority asks one of them may be for another.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<String>,
    /// On a server that is not the app's first: where the first one is,
    /// for the apps mounted under this one's address, which run there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<String>,
    /// This server runs another release than the app's servers agree on:
    /// while any of them answers, requests that arrive here go to them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub behind: bool,
}

/// In place of a server's address among those of an app's servers: the
/// machine of the control server, which the one that is told reaches
/// where it asks for its work. An agent on that machine connects from
/// within it, so the control server has no address of it to give.
pub const CONTROL_MACHINE: &str = "control";

/// The name an app is asked for under between its servers. It is in no
/// DNS: a server asks another for it by address, and each proves to the
/// other that it belongs to the same merkeb.
pub fn inner_host(app_id: Uuid) -> String {
    format!("{}.{INNER_DOMAIN}", app_id.simple())
}
pub const INNER_DOMAIN: &str = "merkeb.internal";

/// The name a server takes connections to its databases under, from the
/// other servers of the apps that use them.
pub const DOOR_HOST: &str = "door.merkeb.internal";

/// What a connection through a server's door asks to be turned into.
pub const DOOR_PROTOCOL: &str = "merkeb-database";

/// A database on this server that other servers reach.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Door {
    pub database: Uuid,
    /// Where the database listens, on 127.0.0.1.
    pub port: i64,
    /// What a server that asks for it has to know.
    pub token: String,
}

/// A database on another server that apps here reach on a port of
/// 127.0.0.1.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Tunnel {
    pub database: Uuid,
    /// The port on this server.
    pub listen: i64,
    /// The server the database is on. Without one it is the machine of
    /// the control server.
    #[serde(default)]
    pub to: Option<String>,
    pub token: String,
}

/// What a server proves itself to the others with, and checks them by.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Mesh {
    /// The certificate every server's own was signed with.
    pub ca: String,
    pub cert: String,
    pub key: String,
}

/// An app on one of its servers besides the first.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct InstanceInfo {
    pub server: String,
    pub online: bool,
    pub status: AppStatus,
    pub message: Option<String>,
    pub health: Option<String>,
    pub restarts: i64,
    pub serving: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

/// `PUT /apps/{id}/servers`: every server the app runs on. The first is
/// the one it was created on and cannot change.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SetServers {
    pub servers: Vec<String>,
}

/// Another app on the same server, reachable under `path` of the domains
/// of the app that lists it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Mount {
    /// Path prefix such as `/api`. Requests keep it when forwarded,
    /// unless `strip` is set.
    pub path: String,
    /// Name of the mounted app.
    pub app: String,
    pub port: i64,
    /// Forward `/api/users` as `/users`.
    #[serde(default)]
    pub strip: bool,
}

/// One entry of [`MountsRequest`].
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct MountTarget {
    pub path: String,
    /// Id of the app to serve under the path.
    pub app: Uuid,
    /// Forward requests without the path: `/api/users` as `/users`.
    #[serde(default)]
    pub strip: bool,
}

/// The complete list of mounts an app should have.
#[derive(Deserialize, Serialize, Debug, Default)]
pub struct MountsRequest {
    pub mounts: Vec<MountTarget>,
}

/// One line of the record of who did what on a server.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct AuditEntry {
    pub id: i64,
    pub at: DateTime<Utc>,
    /// Who did it. `None` when the request never said who it was from.
    pub user: Option<String>,
    /// What was done, in words.
    pub action: String,
    /// The request as it was made.
    pub request: String,
    /// How the server answered: 2xx for done, anything else for refused.
    pub status: i64,
    pub address: Option<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct SpecResponse {
    /// Opaque marker. Passing it back makes the next request wait for a change.
    pub revision: u64,
    pub apps: Vec<AppSpec>,
    /// Databases this agent looks after.
    #[serde(default)]
    pub databases: Vec<database::DatabaseSpec>,
    /// Runs of jobs that were asked for and are not reported yet.
    #[serde(default)]
    pub job_requests: Vec<JobRequest>,
    /// Given when an app here runs on other servers too.
    #[serde(default)]
    pub mesh: Option<Mesh>,
    /// Databases here that the other servers of an app reach.
    #[serde(default)]
    pub doors: Vec<Door>,
    /// Databases on other servers that apps here reach.
    #[serde(default)]
    pub tunnels: Vec<Tunnel>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AppReport {
    pub app_id: Uuid,
    pub generation: i64,
    pub status: AppStatus,
    pub pid: Option<i64>,
    pub restarts: i64,
    pub health: Option<String>,
    pub message: Option<String>,
    /// Version of the release that is answering requests right now. It
    /// differs from the deployed one while a deploy is under way or failed.
    #[serde(default)]
    pub serving: Option<i64>,
    /// The port it answers on. An app reached through the proxy may be on
    /// another port than its release asked for.
    #[serde(default)]
    pub port: Option<i64>,
}

/// What an app uses, as an agent read it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct AppUsage {
    pub app_id: Uuid,
    /// The share of one processor it kept busy since the reading before:
    /// 100 is one processor, 200 two. `None` when there is no reading
    /// before to measure from.
    pub cpu: Option<f64>,
    /// Its memory, in bytes.
    pub memory: i64,
}

/// What an app used in one minute: the highest of that minute's readings.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct MetricPoint {
    pub at: DateTime<Utc>,
    pub cpu: Option<f64>,
    pub memory: i64,
}

#[derive(Deserialize, Serialize, Debug, Default)]
pub struct AgentReport {
    pub hostname: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
    /// Whether this agent manages a reverse proxy for app domains.
    #[serde(default)]
    pub proxy: bool,
    /// Whether this agent can build a Dockerfile and run containers.
    #[serde(default)]
    pub containers: bool,
    /// Whether this agent can run an app that is on other servers too:
    /// take its requests from them, or share them out to them.
    #[serde(default)]
    pub shares: bool,
    /// What else it can do: see [`knows`].
    #[serde(default)]
    pub knows: Vec<String>,
    pub apps: Vec<AppReport>,
    /// What the apps use, of those it can be read for.
    #[serde(default)]
    pub usage: Vec<AppUsage>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct LogLine {
    pub app_id: Uuid,
    pub stream: String,
    pub message: String,
    /// When the line was written, so a late delivery keeps its real time.
    #[serde(default)]
    pub at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct LogEntry {
    pub id: i64,
    pub stream: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
    /// The server the line is from, when the app is on several.
    #[serde(default)]
    pub server: Option<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct ErrorBody {
    pub error: String,
}

/// Where copies of backups go: a bucket at a storage service that speaks
/// the S3 protocol.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct OffsiteSettings {
    pub endpoint: String,
    #[serde(default)]
    pub region: Option<String>,
    pub bucket: String,
    #[serde(default)]
    pub prefix: Option<String>,
    pub access_key: String,
    pub secret_key: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct OffsiteStatus {
    pub configured: bool,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: Option<String>,
    pub prefix: Option<String>,
    pub access_key: Option<String>,
    /// Finished backups that have a copy outside the server.
    pub copied: i64,
    /// Finished backups that have none yet.
    pub waiting: i64,
    /// Why the last copy of a backup failed.
    pub error: Option<String>,
    /// When the server's own data was last copied.
    pub snapshot_at: Option<DateTime<Utc>>,
    pub snapshot_error: Option<String>,
}

/// The key that opens snapshots of a server.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct RecoveryKey {
    pub recovery_key: String,
}

/// Teams: what a member can be in one.
pub mod team {
    pub const VIEWER: &str = "viewer";
    pub const DEVELOPER: &str = "developer";
    pub const OWNER: &str = "owner";
    pub const ROLES: [&str; 3] = [VIEWER, DEVELOPER, OWNER];

    /// How much a role allows: more with a higher number, nothing with 0.
    pub fn rank(role: &str) -> u8 {
        match role {
            VIEWER => 1,
            DEVELOPER => 2,
            OWNER => 3,
            _ => 0,
        }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct CreateTeam {
    pub name: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SetMember {
    pub role: String,
}

/// The team to put an app into, or none to take it out of its team.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct SetTeam {
    pub team: Option<String>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct TeamInfo {
    pub name: String,
    /// What the one who asks is in it.
    pub role: String,
    pub members: i64,
    pub apps: i64,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct TeamMember {
    pub username: String,
    pub role: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct TeamApp {
    pub name: String,
    pub owner: String,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct TeamDetail {
    pub name: String,
    pub role: String,
    pub members: Vec<TeamMember>,
    pub apps: Vec<TeamApp>,
    pub databases: Vec<String>,
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[test]
    fn previews_are_named_after_their_app_and_fit_a_name() {
        assert_eq!(preview_name("shop", "pr-12"), "shop-pr-12");
        let long = "a".repeat(48);
        let name = preview_name(&long, "pr-1234");
        assert_eq!(name.len(), 48);
        assert!(name.ends_with("a-pr-1234"));
        // No two separators in a row where the name was cut.
        assert_eq!(
            preview_name(&format!("{}-web", "a".repeat(40)), "pr-9"),
            format!("{}-we-pr-9", "a".repeat(40))
        );
        assert_eq!(
            preview_name(&format!("{}-web", "a".repeat(42)), "pr-9"),
            format!("{}-pr-9", "a".repeat(42))
        );
        for good in ["pr-12", "7", "staging", "a-b-c"] {
            assert!(preview_label_ok(good), "{good}");
        }
        for bad in [
            "",
            "PR-1",
            "-pr",
            "pr-",
            "pr_1",
            "pr 1",
            "a.b",
            &"x".repeat(21),
        ] {
            assert!(!preview_label_ok(bad), "{bad}");
        }
    }

    #[test]
    fn a_registry_is_known_by_its_host() {
        for (given, kept) in [
            ("ghcr.io", "ghcr.io"),
            (" GHCR.IO ", "ghcr.io"),
            (
                "https://registry.example.com:5000/",
                "registry.example.com:5000",
            ),
            ("localhost:18500", "localhost:18500"),
            ("10.0.0.7:5000", "10.0.0.7:5000"),
            ("docker.io", "docker.io"),
            ("index.docker.io", "docker.io"),
            ("https://index.docker.io/", "docker.io"),
            ("registry-1.docker.io", "docker.io"),
            ("hub.docker.com", "docker.io"),
            ("quay.io", "quay.io"),
        ] {
            assert_eq!(registry_host(given).as_deref(), Some(kept), "{given}");
        }
        for bad in [
            "",
            "ghcr.io/team",
            "ghcr.io/team/image:1",
            "ghcr.io:0",
            "ghcr.io:port",
            "ghcr.io:99999",
            "-bad.io",
            "a..b",
            "user@ghcr.io",
            "two words",
        ] {
            assert_eq!(registry_host(bad), None, "{bad}");
        }
    }
}
