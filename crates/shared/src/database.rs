//! Databases merkeb creates on a server, and their backups.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The only engine so far.
pub const POSTGRES: &str = "postgres";

/// Environment variable an attached app finds its database address in.
pub const URL_ENV: &str = "DATABASE_URL";

/// Every variable an app connected to a database is given. Apps read the
/// address of their database under many names; these are the usual ones.
pub const PROVIDED: &[&str] = &[
    "DATABASE_URL",
    "POSTGRES_URL",
    "PGHOST",
    "PGPORT",
    "PGUSER",
    "PGPASSWORD",
    "PGDATABASE",
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_USERNAME",
    "DB_PASSWORD",
    "DB_NAME",
    "DB_DATABASE",
    "POSTGRES_HOST",
    "POSTGRES_PORT",
    "POSTGRES_USER",
    "POSTGRES_PASSWORD",
    "POSTGRES_DB",
    "DATABASE_HOST",
    "DATABASE_PORT",
    "DATABASE_USER",
    "DATABASE_PASSWORD",
    "DATABASE_NAME",
];

/// The value of each of [`PROVIDED`] for a database.
pub fn provided(name: &str, password: &str, host: &str, port: i64) -> Vec<(&'static str, String)> {
    let url = format!("postgresql://{name}:{password}@{host}:{port}/{name}");
    PROVIDED
        .iter()
        .map(|variable| {
            let value = if variable.ends_with("_URL") {
                url.clone()
            } else if variable.ends_with("HOST") {
                host.to_string()
            } else if variable.ends_with("PORT") {
                port.to_string()
            } else if variable.ends_with("PASSWORD") {
                password.to_string()
            } else {
                // The user and the database have the same name.
                name.to_string()
            };
            (*variable, value)
        })
        .collect()
}

// What the agent last reported about a database.
pub const CREATING: &str = "CREATING";
pub const READY: &str = "READY";
pub const FAILED: &str = "FAILED";
pub const DELETING: &str = "DELETING";
/// Sent by the agent once a database is gone. Never stored.
pub const DELETED: &str = "DELETED";

/// A backup or restore the agent has not finished yet.
pub const PENDING: &str = "PENDING";

// Why a backup exists.
pub const MANUAL: &str = "manual";
pub const AUTOMATIC: &str = "automatic";
pub const UPLOADED: &str = "uploaded";
pub const BEFORE_RESTORE: &str = "before-restore";
/// Made before the release command of a new release ran.
pub const BEFORE_RELEASE: &str = "before-release";

/// Longest database name. PostgreSQL allows 63 bytes.
pub const MAX_NAME: usize = 48;

/// Check a database name: lowercase letters, digits and underscores,
/// starting with a letter. The name is also the name of the database's user,
/// and is written into SQL as is, so nothing else may get through.
pub fn validate_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_lowercase());
    if !starts_with_letter
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(format!(
            "'{name}' is not a usable database name: use lowercase letters, digits and underscores, starting with a letter"
        ));
    }
    if name.len() > MAX_NAME {
        return Err(format!(
            "A database name can be at most {MAX_NAME} characters"
        ));
    }
    if name.starts_with("pg_") || ["postgres", "merkeb", "template0", "template1"].contains(&name) {
        return Err(format!("'{name}' is a name PostgreSQL keeps for itself"));
    }
    Ok(())
}

/// The database name used for an app: `shop-backend` → `shop_backend`.
pub fn name_for_app(app: &str) -> String {
    let mut name: String = app
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if !name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        name.insert_str(0, "db_");
    }
    name.truncate(MAX_NAME);
    if validate_name(&name).is_err() {
        name = format!("db_{name}");
        name.truncate(MAX_NAME);
    }
    name
}

#[derive(Deserialize, Serialize, Debug)]
pub struct CreateDatabase {
    pub name: String,
    /// Server to create it on. Optional when `app` is given or exactly one
    /// server exists.
    #[serde(default)]
    pub server: Option<String>,
    /// App to connect to the database. It is created on that app's server.
    #[serde(default)]
    pub app: Option<Uuid>,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct DatabaseInfo {
    pub id: Uuid,
    pub name: String,
    pub engine: String,
    pub server: String,
    pub status: String,
    /// Why it failed, when it did.
    pub message: Option<String>,
    /// Names of the apps given its address.
    pub apps: Vec<String>,
    /// When the newest finished backup was made.
    pub last_backup: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct DatabaseUrl {
    pub url: String,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct BackupInfo {
    pub id: Uuid,
    pub reason: String,
    pub status: String,
    pub message: Option<String>,
    pub size: i64,
    pub created_at: DateTime<Utc>,
    /// Whether a copy of it is kept outside the server.
    #[serde(default)]
    pub offsite: bool,
    /// What it was made for, such as the release it was made before.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Deserialize, Serialize, Debug)]
pub struct RestoreRequest {
    pub backup: Uuid,
}

#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct RestoreInfo {
    pub id: Uuid,
    pub backup: Uuid,
    /// The backup of what the database held before the restore.
    pub safety_backup: Uuid,
    pub status: String,
    pub message: Option<String>,
}

// ── Agent protocol ──────────────────────────────────────────────────────────

/// One database the agent must have, with the work waiting on it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct DatabaseSpec {
    pub id: Uuid,
    pub name: String,
    pub engine: String,
    pub password: String,
    /// CREATING and DELETING ask the agent to act; READY and FAILED do not.
    pub status: String,
    /// Backups to make and upload.
    #[serde(default)]
    pub backups: Vec<Uuid>,
    #[serde(default)]
    pub restores: Vec<RestoreJob>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
pub struct RestoreJob {
    pub id: Uuid,
    /// The backup to load.
    pub backup: Uuid,
    /// Where to upload the contents the database had before.
    pub safety_backup: Uuid,
    /// When the restore was asked for. One that could not be started for
    /// a long time is not run: the person who asked has moved on.
    #[serde(default)]
    pub requested_at: Option<DateTime<Utc>>,
}

/// The agent's news about a database.
#[derive(Deserialize, Serialize, Debug)]
pub struct DatabaseReport {
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
    /// Port the database server listens on.
    #[serde(default)]
    pub port: Option<i64>,
}

/// How far a backup is, as the agent is told when it asks.
#[derive(Deserialize, Serialize, Debug)]
pub struct BackupState {
    pub status: String,
    #[serde(default)]
    pub message: Option<String>,
}

/// How a backup or restore ended.
#[derive(Deserialize, Serialize, Debug)]
pub struct JobResult {
    pub ok: bool,
    #[serde(default)]
    pub message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_is_announced_under_the_usual_names() {
        let given: std::collections::BTreeMap<_, _> = provided("shop", "pw", "127.0.0.1", 5432)
            .into_iter()
            .collect();
        assert_eq!(given.len(), PROVIDED.len());
        assert_eq!(
            given["DATABASE_URL"],
            "postgresql://shop:pw@127.0.0.1:5432/shop"
        );
        assert_eq!(given["POSTGRES_URL"], given["DATABASE_URL"]);
        for (name, value) in [
            ("PGHOST", "127.0.0.1"),
            ("DB_PORT", "5432"),
            ("POSTGRES_USER", "shop"),
            ("DB_USERNAME", "shop"),
            ("PGPASSWORD", "pw"),
            ("DATABASE_PASSWORD", "pw"),
            ("POSTGRES_DB", "shop"),
            ("DB_NAME", "shop"),
            ("PGDATABASE", "shop"),
        ] {
            assert_eq!(given[name], value, "{name}");
        }
    }

    #[test]
    fn names_are_safe_to_put_in_sql() {
        assert!(validate_name("shop").is_ok());
        assert!(validate_name("shop_backend2").is_ok());
        for bad in [
            "",
            "Shop",
            "2shop",
            "shop-backend",
            "shop;drop",
            "shop\"",
            "a b",
            "postgres",
            "pg_catalog",
            "merkeb",
        ] {
            assert!(validate_name(bad).is_err(), "{bad}");
        }
        assert!(validate_name(&"a".repeat(MAX_NAME + 1)).is_err());
    }

    #[test]
    fn app_names_become_database_names() {
        assert_eq!(name_for_app("shop-backend"), "shop_backend");
        assert_eq!(name_for_app("JobTrack.Pro"), "jobtrack_pro");
        assert_eq!(name_for_app("2048"), "db_2048");
        assert_eq!(name_for_app("postgres"), "db_postgres");
        let long = name_for_app(&"x".repeat(80));
        assert!(validate_name(&long).is_ok());
    }
}
