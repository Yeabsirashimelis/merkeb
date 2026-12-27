use crate::config::Config;
use crate::db::Db;
use crate::vault::Vault;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use uuid::Uuid;

/// Shared server state handed to every request handler.
pub struct AppState {
    pub db: Db,
    pub config: Config,
    /// Encrypts and decrypts app secrets.
    pub vault: Vault,
    /// Bumped whenever anything an agent should act on changes. Agents wait on
    /// it so they learn about deploys, stops and restarts immediately.
    revision: watch::Sender<u64>,
}

impl AppState {
    pub fn new(db: Db, config: Config, vault: Vault) -> Self {
        // Start from the clock so a restarted server never hands out a
        // revision an agent already holds.
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(1);
        let (revision, _) = watch::channel(start);
        Self {
            db,
            config,
            vault,
            revision,
        }
    }

    /// Tell waiting agents that the desired state changed.
    pub fn notify_agents(&self) {
        self.revision.send_modify(|r| *r += 1);
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    pub fn artifact_path(&self, app_id: Uuid, release_id: Uuid) -> PathBuf {
        self.config
            .data_dir
            .join("releases")
            .join(app_id.to_string())
            .join(format!("{release_id}.tar.gz"))
    }

    /// Where the backups of a database are stored.
    pub fn backup_dir(&self, database_id: Uuid) -> PathBuf {
        self.config
            .data_dir
            .join("backups")
            .join(database_id.to_string())
    }

    pub fn backup_path(&self, database_id: Uuid, backup_id: Uuid) -> PathBuf {
        self.backup_dir(database_id)
            .join(format!("{backup_id}.dump"))
    }

    pub fn app_artifact_dir(&self, app_id: Uuid) -> PathBuf {
        self.config
            .data_dir
            .join("releases")
            .join(app_id.to_string())
    }
}
