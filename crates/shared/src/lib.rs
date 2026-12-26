//! Types shared by the server (`paasd`), the agent and the CLI.
//!
//! This crate is deliberately free of any database dependency so the CLI and
//! the agent stay small.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use uuid::Uuid;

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

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Agent {
    pub id: Option<Uuid>,
    pub name: String,
    pub host: String,
    pub port: i32,
    pub status: AgentStatus,
    pub api_key_hash: String,
    pub last_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    pub capabilities: Option<serde_json::Value>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct AgentRegistration {
    pub name: String,
    pub host: String,
    pub port: i32,
    pub capabilities: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct AgentHeartbeat {
    pub capabilities: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct Application {
    pub id: Option<Uuid>,
    pub name: String,
    pub command: String,
    pub status: AppStatus,
    pub port: i32,
    pub working_dir: String,
    pub pid: Option<i32>,
    pub env_vars: Option<serde_json::Value>,
    pub agent_id: Option<Uuid>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct PatchApplication {
    pub name: Option<String>,
    pub command: Option<String>,
    pub status: Option<AppStatus>,
    pub port: Option<i32>,
    pub working_dir: Option<String>,
    pub pid: Option<i32>,
    pub env_vars: Option<serde_json::Value>,
    pub agent_id: Option<Uuid>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct AppLog {
    pub id: i64,
    pub app_id: Uuid,
    pub stream: String,
    pub message: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct NewAppLog {
    pub app_id: Uuid,
    pub stream: String,
    pub message: String,
}
