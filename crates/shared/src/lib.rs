use serde::{Deserialize, Serialize};
use sqlx::prelude::FromRow;
use uuid::Uuid;

#[derive(Deserialize, Serialize, sqlx::Type, Debug, Clone)]
#[sqlx(type_name = "app_status", rename_all = "UPPERCASE")]
pub enum AppStatus {
    PENDING,
    RUNNING,
    STOPPED,
    FAILED,
    CRASHED,
}

#[derive(Deserialize, Serialize, sqlx::Type, Debug, Clone, PartialEq)]
#[sqlx(type_name = "agent_status", rename_all = "UPPERCASE")]
pub enum AgentStatus {
    ONLINE,
    OFFLINE,
    UNHEALTHY,
}

#[derive(Deserialize, Serialize, Debug, Clone, FromRow)]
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

#[derive(Deserialize, Serialize, Debug, Clone, FromRow)]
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

#[derive(Deserialize, Serialize, Debug, FromRow)]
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

#[derive(Deserialize, Serialize, Debug, FromRow)]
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
