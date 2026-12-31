//! Where alerts go, what is still to be delivered, and what was last said
//! about each app and server.

use crate::db::Db;
use chrono::{DateTime, Utc};
use shared::{AlertInfo, AppStatus, DesiredState};
use sqlx::{Error, Row};
use uuid::Uuid;

/// A destination with its sealed address.
pub struct Destination {
    pub id: Uuid,
    pub name: String,
    pub kind: String,
    pub url: Vec<u8>,
    /// Whether it belongs to an administrator, who may post anywhere.
    pub admin: bool,
}

/// Add a destination. `None` when the user already has one of that name.
#[allow(clippy::too_many_arguments)]
pub async fn add(
    db: &Db,
    user_id: Uuid,
    name: &str,
    kind: &str,
    host: &str,
    sealed_url: &[u8],
    everything: bool,
    now: DateTime<Utc>,
) -> Result<Option<Uuid>, Error> {
    let id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT OR IGNORE INTO alert_destinations
            (id, user_id, name, kind, host, url, everything, created_at, last_ok)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(user_id)
    .bind(name)
    .bind(kind)
    .bind(host)
    .bind(sealed_url)
    .bind(everything)
    .bind(now)
    .execute(db)
    .await?;
    Ok((result.rows_affected() > 0).then_some(id))
}

pub async fn count(db: &Db, user_id: Uuid) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM alert_destinations WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(db)
        .await
}

pub async fn list(db: &Db, user_id: Uuid) -> Result<Vec<AlertInfo>, Error> {
    let rows = sqlx::query(
        "SELECT d.name, d.kind, d.host, d.everything, d.created_at, d.last_ok, d.last_error,
                (SELECT COUNT(*) FROM alert_outbox o WHERE o.destination_id = d.id) AS waiting
           FROM alert_destinations d WHERE d.user_id = $1 ORDER BY d.created_at, d.name",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(AlertInfo {
                name: row.try_get("name")?,
                kind: row.try_get("kind")?,
                host: row.try_get("host")?,
                everything: row.try_get("everything")?,
                created_at: row.try_get("created_at")?,
                last_ok: row.try_get("last_ok")?,
                last_error: row.try_get("last_error")?,
                waiting: row.try_get("waiting")?,
            })
        })
        .collect()
}

const DESTINATION: &str = "SELECT d.id, d.name, d.kind, d.url, u.is_admin
       FROM alert_destinations d JOIN users u ON u.id = d.user_id";

fn destination(row: &sqlx::sqlite::SqliteRow) -> Result<Destination, Error> {
    Ok(Destination {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        kind: row.try_get("kind")?,
        url: row.try_get("url")?,
        admin: row.try_get("is_admin")?,
    })
}

pub async fn find(db: &Db, user_id: Uuid, name: &str) -> Result<Option<Destination>, Error> {
    let row = sqlx::query(&format!(
        "{DESTINATION} WHERE d.user_id = $1 AND d.name = $2"
    ))
    .bind(user_id)
    .bind(name)
    .fetch_optional(db)
    .await?;
    row.as_ref().map(destination).transpose()
}

pub async fn remove(db: &Db, user_id: Uuid, name: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM alert_destinations WHERE user_id = $1 AND name = $2")
        .bind(user_id)
        .bind(name)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Note how the last delivery to a destination went.
pub async fn delivered(
    db: &Db,
    id: Uuid,
    outcome: Result<DateTime<Utc>, &str>,
) -> Result<(), Error> {
    let query = match outcome {
        Ok(at) => sqlx::query(
            "UPDATE alert_destinations SET last_ok = $2, last_error = NULL WHERE id = $1",
        )
        .bind(id)
        .bind(at),
        Err(why) => sqlx::query("UPDATE alert_destinations SET last_error = $2 WHERE id = $1")
            .bind(id)
            .bind(why.to_string()),
    };
    query.execute(db).await?;
    Ok(())
}

/// Who is told about an app: its owner, the members of the team it is
/// in, and administrators who asked to hear of everybody's apps.
pub async fn for_app(db: &Db, owner: Uuid, app_id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT d.id FROM alert_destinations d JOIN users u ON u.id = d.user_id
          WHERE d.user_id = $1 OR (d.everything = 1 AND u.is_admin = 1)
             OR d.user_id IN (SELECT m.user_id FROM team_members m
                                JOIN apps a ON a.team_id = m.team_id WHERE a.id = $2)",
    )
    .bind(owner)
    .bind(app_id)
    .fetch_all(db)
    .await
}

/// Who is told about a server: administrators, and whoever has an app on it.
pub async fn for_server(db: &Db, agent_id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT d.id FROM alert_destinations d JOIN users u ON u.id = d.user_id
          WHERE u.is_admin = 1
             OR EXISTS (SELECT 1 FROM apps a
                         WHERE (a.agent_id = $1 OR EXISTS (
                                SELECT 1 FROM app_instances i
                                 WHERE i.app_id = a.id AND i.agent_id = $1))
                           AND (a.user_id = d.user_id
                        OR a.team_id IN (SELECT team_id FROM team_members
                                          WHERE user_id = d.user_id)))",
    )
    .bind(agent_id)
    .fetch_all(db)
    .await
}

/// Put a message in line for each of the destinations.
pub async fn queue(
    db: &Db,
    destinations: &[Uuid],
    event: &str,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    for destination in destinations {
        sqlx::query(
            "INSERT INTO alert_outbox (destination_id, event, next_try, created_at)
             VALUES ($1, $2, $3, $3)",
        )
        .bind(destination)
        .bind(event)
        .bind(now)
        .execute(db)
        .await?;
    }
    Ok(())
}

/// A message that is due.
pub struct Due {
    pub id: i64,
    pub event: String,
    pub attempts: i64,
    pub destination: Destination,
}

pub async fn due(db: &Db, now: DateTime<Utc>) -> Result<Vec<Due>, Error> {
    let rows = sqlx::query(
        "SELECT o.id AS outbox_id, o.event, o.attempts, d.id, d.name, d.kind, d.url, u.is_admin
           FROM alert_outbox o
           JOIN alert_destinations d ON d.id = o.destination_id
           JOIN users u ON u.id = d.user_id
          WHERE o.next_try <= $1 ORDER BY o.id LIMIT 50",
    )
    .bind(now)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Due {
                id: row.try_get("outbox_id")?,
                event: row.try_get("event")?,
                attempts: row.try_get("attempts")?,
                destination: destination(row)?,
            })
        })
        .collect()
}

/// The message was delivered, or given up on.
pub async fn done(db: &Db, id: i64) -> Result<(), Error> {
    sqlx::query("DELETE FROM alert_outbox WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The message was refused: try again at `next_try`.
pub async fn retry(db: &Db, id: i64, next_try: DateTime<Utc>) -> Result<(), Error> {
    sqlx::query("UPDATE alert_outbox SET attempts = attempts + 1, next_try = $2 WHERE id = $1")
        .bind(id)
        .bind(next_try)
        .execute(db)
        .await?;
    Ok(())
}

/// An app as the watcher sees it.
#[derive(Debug, Clone)]
pub struct Watched {
    pub id: Uuid,
    /// The server this is about, when it is not the app's first.
    pub on: Option<Uuid>,
    pub owner: Uuid,
    pub name: String,
    pub server: String,
    pub desired: DesiredState,
    pub status: AppStatus,
    pub message: Option<String>,
    /// The release that answers, when one does.
    pub serving: Option<i64>,
    /// The release that was deployed last.
    pub release: Option<i64>,
    pub restarts: i64,
    pub alerted: Option<String>,
    pub alerted_restarts: i64,
    pub alerted_restart_at: Option<DateTime<Utc>>,
}

/// The apps on servers that are online. Of an app on a server that is not
/// heard from, nothing new is known.
pub async fn watched(db: &Db) -> Result<Vec<Watched>, Error> {
    let rows = sqlx::query(
        "SELECT a.id, a.user_id, a.name, g.name AS server, a.desired, a.status, a.message,
                a.serving, r.version AS release, a.restarts, a.alerted, a.alerted_restarts,
                a.alerted_restart_at, NULL AS at_server
           FROM apps a
           JOIN agents g ON g.id = a.agent_id
           LEFT JOIN releases r ON r.id = a.current_release_id
          WHERE g.status = 'ONLINE' AND a.reported_generation = a.generation
            AND a.preview_of IS NULL
          UNION ALL
         SELECT a.id, a.user_id, a.name, g.name AS server, i.desired, i.status, i.message,
                i.serving, r.version AS release, i.restarts, i.alerted, i.alerted_restarts,
                i.alerted_restart_at, i.agent_id AS at_server
           FROM app_instances i
           JOIN apps a ON a.id = i.app_id
           JOIN agents g ON g.id = i.agent_id
           JOIN releases r ON r.id = i.release_id
          WHERE g.status = 'ONLINE'",
    )
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Watched {
                id: row.try_get("id")?,
                on: row.try_get("at_server")?,
                owner: row.try_get("user_id")?,
                name: row.try_get("name")?,
                server: row.try_get("server")?,
                desired: super::parse_column(row.try_get("desired")?)?,
                status: super::parse_column(row.try_get("status")?)?,
                message: row.try_get("message")?,
                serving: row.try_get("serving")?,
                release: row.try_get("release")?,
                restarts: row.try_get("restarts")?,
                alerted: row.try_get("alerted")?,
                alerted_restarts: row.try_get("alerted_restarts")?,
                alerted_restart_at: row.try_get("alerted_restart_at")?,
            })
        })
        .collect()
}

/// Note what was said about an app.
pub async fn set_alerted(db: &Db, app: &Watched, alerted: Option<&str>) -> Result<(), Error> {
    let query = match app.on {
        None => "UPDATE apps SET alerted = $2 WHERE id = $1 AND $3 IS NULL",
        Some(_) => "UPDATE app_instances SET alerted = $2 WHERE app_id = $1 AND agent_id = $3",
    };
    sqlx::query(query)
        .bind(app.id)
        .bind(alerted)
        .bind(app.on)
        .execute(db)
        .await?;
    Ok(())
}

/// Note how many restarts of an app are known, and when they were told of.
pub async fn set_restarts(
    db: &Db,
    app: &Watched,
    restarts: i64,
    told: Option<DateTime<Utc>>,
) -> Result<(), Error> {
    let table = match app.on {
        None => {
            "UPDATE apps SET alerted_restarts = $2,
                    alerted_restart_at = COALESCE($3, alerted_restart_at)
              WHERE id = $1 AND $4 IS NULL"
        }
        Some(_) => {
            "UPDATE app_instances SET alerted_restarts = $2,
                    alerted_restart_at = COALESCE($3, alerted_restart_at)
              WHERE app_id = $1 AND agent_id = $4"
        }
    };
    sqlx::query(table)
        .bind(app.id)
        .bind(restarts)
        .bind(told)
        .bind(app.on)
        .execute(db)
        .await?;
    Ok(())
}

/// A server as the watcher sees it.
pub struct WatchedServer {
    pub id: Uuid,
    pub name: String,
    pub online: bool,
    pub last_heartbeat: Option<DateTime<Utc>>,
    pub alerted: bool,
    /// The apps on it that are meant to run.
    pub apps: Vec<String>,
}

pub async fn watched_servers(db: &Db) -> Result<Vec<WatchedServer>, Error> {
    let rows = sqlx::query(
        "SELECT id, name, status, last_heartbeat, alerted FROM agents ORDER BY created_at",
    )
    .fetch_all(db)
    .await?;
    let mut servers = Vec::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let status: String = row.try_get("status")?;
        let apps = sqlx::query_scalar(
            "SELECT name FROM apps WHERE desired = 'RUNNING' AND (agent_id = $1 OR id IN
                (SELECT app_id FROM app_instances WHERE agent_id = $1)) ORDER BY name",
        )
        .bind(id)
        .fetch_all(db)
        .await?;
        servers.push(WatchedServer {
            id,
            name: row.try_get("name")?,
            online: status == "ONLINE",
            last_heartbeat: row.try_get("last_heartbeat")?,
            alerted: row.try_get("alerted")?,
            apps,
        });
    }
    Ok(servers)
}

pub async fn set_server_alerted(db: &Db, agent_id: Uuid, alerted: bool) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET alerted = $2 WHERE id = $1")
        .bind(agent_id)
        .bind(alerted)
        .execute(db)
        .await?;
    Ok(())
}
