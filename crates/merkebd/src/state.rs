use crate::config::Config;
use crate::db::Db;
use crate::throttle::Throttle;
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
    /// Counts failed logins.
    pub throttle: Throttle,
    /// What the first account has to present when it is created from
    /// another machine. Only matters until there is an administrator.
    pub setup_token: String,
    /// Held while a release is recorded, made current or pruned, so that
    /// two of those at once cannot each decide on what the other changes.
    pub changes: tokio::sync::Mutex<()>,
    /// Bumped whenever anything an agent should act on changes. Agents wait on
    /// it so they learn about deploys, stops and restarts immediately.
    revision: watch::Sender<u64>,
    /// Bumped when there is something new to copy off the server.
    pub offsite_wake: watch::Sender<u64>,
    /// Set when the server's records changed since they were last copied
    /// off the server.
    pub changed: std::sync::atomic::AtomicBool,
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
        // From the installer, which hands it to the person setting up; or
        // made up here and printed where only the server's owner can read.
        let config_setup_token = config
            .setup_token
            .clone()
            .unwrap_or_else(|| format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()));
        Self {
            db,
            config,
            vault,
            throttle: Throttle::default(),
            setup_token: config_setup_token,
            changes: tokio::sync::Mutex::new(()),
            revision,
            offsite_wake: watch::channel(0).0,
            // Whatever changed just before the last stop was never copied.
            changed: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// Tell waiting agents that the desired state changed.
    pub fn notify_agents(&self) {
        self.changed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.revision.send_modify(|r| *r += 1);
    }

    /// Have what is new copied off the server now, not at the next look.
    pub fn wake_offsite(&self) {
        self.offsite_wake.send_modify(|n| *n += 1);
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
