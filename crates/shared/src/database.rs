//! Databases merkeb creates on a server, and their backups.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// PostgreSQL: one server, a database and a user for each.
pub const POSTGRES: &str = "postgres";
/// MariaDB, which speaks MySQL's protocol: one server, a database and a
/// user for each.
pub const MYSQL: &str = "mysql";

/// Redis: an instance of its own for each database, with its own port,
/// password and files.
pub const REDIS: &str = "redis";

/// MongoDB: one server, a database and a user for each.
pub const MONGODB: &str = "mongodb";

/// The engines a database can be made with, the ones `DATABASE_URL` may
/// speak of first.
pub const ENGINES: &[&str] = &[POSTGRES, MYSQL, MONGODB, REDIS];

/// The engine a word stands for: its name, or another name people use.
pub fn engine_named(word: &str) -> Option<&'static str> {
    match word.trim().to_ascii_lowercase().as_str() {
        "postgres" | "postgresql" | "pg" => Some(POSTGRES),
        "mysql" | "mariadb" => Some(MYSQL),
        "mongodb" | "mongo" => Some(MONGODB),
        "redis" | "valkey" => Some(REDIS),
        _ => None,
    }
}

/// What an engine is called when it is spoken of.
pub fn engine_title(engine: &str) -> &'static str {
    match engine {
        MYSQL => "MySQL (MariaDB)",
        REDIS => "Redis",
        MONGODB => "MongoDB",
        _ => "PostgreSQL",
    }
}

/// The port an engine listens on when the agent has not said.
pub fn default_port(engine: &str) -> i64 {
    match engine {
        MYSQL => 3306,
        REDIS => 6379,
        MONGODB => 27017,
        _ => 5432,
    }
}

/// Environment variable an attached app finds its database address in.
pub const URL_ENV: &str = "DATABASE_URL";

/// The names apps look for the parts of their database's address under,
/// whatever the engine. An app with two databases finds the first of
/// them there: PostgreSQL before MySQL.
const GENERAL: &[&str] = &[
    "DATABASE_URL",
    "DB_HOST",
    "DB_PORT",
    "DB_USER",
    "DB_USERNAME",
    "DB_PASSWORD",
    "DB_NAME",
    "DB_DATABASE",
    "DATABASE_HOST",
    "DATABASE_PORT",
    "DATABASE_USER",
    "DATABASE_PASSWORD",
    "DATABASE_NAME",
];

/// Whether an app looks for a database of this engine under the names
/// that belong to no engine, `DATABASE_URL` first. Redis is kept beside
/// a database, not in the place of one: it has its own names only.
pub fn general(engine: &str) -> bool {
    engine != REDIS
}

/// The names that belong to one engine alone.
fn own_names(engine: &str) -> &'static [&'static str] {
    match engine {
        REDIS => &[
            "REDIS_URL",
            "REDIS_HOST",
            "REDIS_PORT",
            "REDIS_PASSWORD",
            "REDISHOST",
            "REDISPORT",
            "REDISPASSWORD",
        ],
        MONGODB => &[
            "MONGODB_URI",
            "MONGODB_URL",
            "MONGO_URI",
            "MONGO_URL",
            "MONGODB_HOST",
            "MONGODB_PORT",
            "MONGODB_USER",
            "MONGODB_PASSWORD",
            "MONGODB_DATABASE",
            "MONGOHOST",
            "MONGOPORT",
            "MONGOUSER",
            "MONGOPASSWORD",
        ],
        MYSQL => &[
            "MYSQL_URL",
            "MYSQL_HOST",
            "MYSQL_PORT",
            "MYSQL_USER",
            "MYSQL_PASSWORD",
            "MYSQL_DATABASE",
            "MYSQLHOST",
            "MYSQLPORT",
            "MYSQLUSER",
            "MYSQLPASSWORD",
            "MYSQLDATABASE",
        ],
        _ => &[
            "POSTGRES_URL",
            "PGHOST",
            "PGPORT",
            "PGUSER",
            "PGPASSWORD",
            "PGDATABASE",
            "POSTGRES_HOST",
            "POSTGRES_PORT",
            "POSTGRES_USER",
            "POSTGRES_PASSWORD",
            "POSTGRES_DB",
        ],
    }
}

/// Every variable an app may be given for a database of any engine.
pub fn provided_names() -> Vec<&'static str> {
    let mut names = GENERAL.to_vec();
    for engine in ENGINES {
        names.extend(own_names(engine));
    }
    names
}

/// The address apps on the same server reach a database at.
pub fn url(engine: &str, name: &str, password: &str, host: &str, port: i64) -> String {
    match engine {
        MYSQL => format!("mysql://{name}:{password}@{host}:{port}/{name}"),
        // `default` is the user a password alone logs in as: named, the
        // address is one every client and `redis-cli -u` take.
        REDIS => format!("redis://default:{password}@{host}:{port}"),
        // The user is kept in the database it is for, which is where a
        // client looks for it when the address names no other.
        MONGODB => format!("mongodb://{name}:{password}@{host}:{port}/{name}"),
        _ => format!("postgresql://{name}:{password}@{host}:{port}/{name}"),
    }
}

/// Every variable an app connected to a database is given, with its
/// value. Apps read the address of their database under many names; these
/// are the usual ones.
pub fn provided(
    engine: &str,
    name: &str,
    password: &str,
    host: &str,
    port: i64,
) -> Vec<(&'static str, String)> {
    let url = url(engine, name, password, host, port);
    let general: &[&str] = if general(engine) { GENERAL } else { &[] };
    general
        .iter()
        .chain(own_names(engine))
        .map(|variable| {
            let value = if variable.ends_with("_URL") || variable.ends_with("_URI") {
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

/// Where an engine stands when an app has databases of several: the one
/// that comes first is the one `DATABASE_URL` and the like speak of.
pub fn rank(engine: &str) -> usize {
    ENGINES
        .iter()
        .position(|known| *known == engine)
        .unwrap_or(ENGINES.len())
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
    // Whatever the engine: a name is free or taken for all of them.
    const KEPT: &[&str] = &[
        "postgres",
        "merkeb",
        "template0",
        "template1",
        "mysql",
        "mariadb",
        "root",
        "sys",
        "information_schema",
        "performance_schema",
    ];
    // What a restore makes beside a database while it works.
    if ["_mkb_new", "_mkb_old", "_mkb_load"]
        .iter()
        .any(|ending| name.ends_with(ending))
    {
        return Err(format!(
            "'{name}' ends the way merkeb's own working copies do. Choose another name."
        ));
    }
    if name.starts_with("pg_") || KEPT.contains(&name) {
        return Err(format!(
            "'{name}' is a name the database servers keep for themselves"
        ));
    }
    Ok(())
}

/// The name of an app's database of an engine: `shop-backend` has
/// `shop_backend` in PostgreSQL, and `shop_backend_mysql` in MySQL.
pub fn name_for(app: &str, engine: &str) -> String {
    if engine == POSTGRES {
        return name_for_app(app);
    }
    let ending = format!("_{engine}");
    let mut name = name_for_app(app);
    name.truncate(MAX_NAME - ending.len());
    name + &ending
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
    /// `postgres` when left out.
    #[serde(default)]
    pub engine: Option<String>,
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
    /// The team it is in, whose members can use it too.
    #[serde(default)]
    pub team: Option<String>,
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
        let given: std::collections::BTreeMap<_, _> =
            provided(POSTGRES, "shop", "pw", "127.0.0.1", 5432)
                .into_iter()
                .collect();
        assert_eq!(given.len(), 24);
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
    fn a_mysql_database_is_announced_under_the_names_of_mysql() {
        let given: std::collections::BTreeMap<_, _> =
            provided(MYSQL, "shop", "pw", "127.0.0.1", 3306)
                .into_iter()
                .collect();
        assert_eq!(given["DATABASE_URL"], "mysql://shop:pw@127.0.0.1:3306/shop");
        assert_eq!(given["MYSQL_URL"], given["DATABASE_URL"]);
        for (name, value) in [
            ("MYSQL_HOST", "127.0.0.1"),
            ("MYSQLPORT", "3306"),
            ("MYSQL_USER", "shop"),
            ("MYSQL_PASSWORD", "pw"),
            ("MYSQL_DATABASE", "shop"),
            ("DB_DATABASE", "shop"),
            ("DB_USERNAME", "shop"),
            ("DB_PORT", "3306"),
        ] {
            assert_eq!(given[name], value, "{name}");
        }
        // Nothing of PostgreSQL's is set for it.
        assert!(
            !given
                .keys()
                .any(|name| name.starts_with("PG") || name.starts_with("POSTGRES"))
        );
        // Every name of every engine is known, each once.
        let names = provided_names();
        let mut once = names.clone();
        once.sort_unstable();
        once.dedup();
        assert_eq!(names.len(), once.len());
        assert!(
            names.contains(&"PGHOST")
                && names.contains(&"MYSQL_URL")
                && names.contains(&"DATABASE_URL")
        );
    }

    #[test]
    fn mongodb_is_found_under_the_names_its_apps_read() {
        let given: std::collections::BTreeMap<_, _> =
            provided(MONGODB, "shop_mongodb", "pw", "127.0.0.1", 27017)
                .into_iter()
                .collect();
        let address = "mongodb://shop_mongodb:pw@127.0.0.1:27017/shop_mongodb";
        for name in [
            "MONGODB_URI",
            "MONGO_URL",
            "MONGO_URI",
            "MONGODB_URL",
            URL_ENV,
        ] {
            assert_eq!(given[name], address, "{name}");
        }
        assert_eq!(given["MONGODB_HOST"], "127.0.0.1");
        assert_eq!(given["MONGOPORT"], "27017");
        assert_eq!(given["MONGODB_USER"], "shop_mongodb");
        assert_eq!(given["MONGODB_DATABASE"], "shop_mongodb");
        assert_eq!(given["MONGOPASSWORD"], "pw");
        assert_eq!(engine_named("Mongo"), Some(MONGODB));
        assert_eq!(name_for("shop", MONGODB), "shop_mongodb");
        // Beside a PostgreSQL or MySQL database it comes second, and
        // before Redis, which DATABASE_URL never speaks of.
        assert!(rank(POSTGRES) < rank(MONGODB) && rank(MYSQL) < rank(MONGODB));
        assert!(rank(MONGODB) < rank(REDIS) && general(MONGODB));
    }

    #[test]
    fn redis_is_announced_under_its_own_names_only() {
        let given: std::collections::BTreeMap<_, _> =
            provided(REDIS, "shop_redis", "pw", "127.0.0.1", 30123)
                .into_iter()
                .collect();
        assert_eq!(given["REDIS_URL"], "redis://default:pw@127.0.0.1:30123");
        assert_eq!(given["REDIS_HOST"], "127.0.0.1");
        assert_eq!(given["REDISPORT"], "30123");
        assert_eq!(given["REDIS_PASSWORD"], "pw");
        assert_eq!(given.len(), 7);
        // An app with Redis alone has no DATABASE_URL: Redis is not where
        // its framework would look for tables.
        assert!(!given.contains_key(URL_ENV));
        assert!(!given.keys().any(|name| name.starts_with("DB_")));
        assert!(!general(REDIS) && general(POSTGRES) && general(MYSQL));
        assert_eq!(engine_named("Valkey"), Some(REDIS));
        assert_eq!(name_for("shop-backend", REDIS), "shop_backend_redis");
        assert!(provided_names().contains(&"REDIS_URL"));
    }

    #[test]
    fn engines_are_known_by_the_names_people_use() {
        for (word, engine) in [
            ("postgres", POSTGRES),
            ("PostgreSQL", POSTGRES),
            (" pg ", POSTGRES),
            ("mysql", MYSQL),
            ("MariaDB", MYSQL),
        ] {
            assert_eq!(engine_named(word), Some(engine), "{word}");
        }
        assert_eq!(engine_named("oracle"), None);
        assert_eq!(engine_named(""), None);
        assert_eq!(default_port(POSTGRES), 5432);
        assert_eq!(default_port(MYSQL), 3306);
        assert!(rank(POSTGRES) < rank(MYSQL));
        assert!(rank(MYSQL) < rank("unknown"));
        assert_eq!(name_for("shop-backend", POSTGRES), "shop_backend");
        assert_eq!(name_for("shop-backend", MYSQL), "shop_backend_mysql");
        let long = name_for(&"x".repeat(80), MYSQL);
        assert!(long.len() <= MAX_NAME && long.ends_with("_mysql"), "{long}");
        assert!(validate_name(&long).is_ok());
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
            "mysql",
            "information_schema",
            "root",
            "shop_mkb_new",
            "shop_mkb_old",
            "shop_mkb_load",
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
        assert_eq!(name_for_app("mysql"), "db_mysql");
        let long = name_for_app(&"x".repeat(80));
        assert!(validate_name(&long).is_ok());
    }
}
