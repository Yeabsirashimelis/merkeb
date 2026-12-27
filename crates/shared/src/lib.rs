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
    pub domains: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Everything needed to build and run one release of an app.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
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

#[derive(Deserialize, Serialize, Debug)]
pub struct DomainRequest {
    pub domain: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct DomainChange {
    pub domains: Vec<String>,
    /// False when the app's server has no reverse proxy to serve them.
    pub proxy: bool,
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
}

/// Another app on the same server, reachable under `path` of the domains
/// of the app that lists it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct Mount {
    /// Path prefix such as `/api`. Requests keep it when forwarded.
    pub path: String,
    /// Name of the mounted app.
    pub app: String,
    pub port: i64,
}

/// One entry of [`MountsRequest`].
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct MountTarget {
    pub path: String,
    /// Id of the app to serve under the path.
    pub app: Uuid,
}

/// The complete list of mounts an app should have.
#[derive(Deserialize, Serialize, Debug, Default)]
pub struct MountsRequest {
    pub mounts: Vec<MountTarget>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct SpecResponse {
    /// Opaque marker. Passing it back makes the next request wait for a change.
    pub revision: u64,
    pub apps: Vec<AppSpec>,
    /// Databases this agent looks after.
    #[serde(default)]
    pub databases: Vec<database::DatabaseSpec>,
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
    pub apps: Vec<AppReport>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct LogLine {
    pub app_id: Uuid,
    pub stream: String,
    pub message: String,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct LogEntry {
    pub id: i64,
    pub stream: String,
    pub message: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct ErrorBody {
    pub error: String,
}
