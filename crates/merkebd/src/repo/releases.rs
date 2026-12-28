use crate::db::Db;
use chrono::Utc;
use shared::{ReleaseConfig, ReleaseInfo};
use sqlx::{Error, Row};
use uuid::Uuid;

/// Record a new release for an app. It is not usable until its archive has
/// been uploaded and [`mark_ready`] is called.
pub async fn create(db: &Db, app_id: Uuid, config: &ReleaseConfig) -> Result<(Uuid, i64), Error> {
    let id = Uuid::new_v4();
    let env = serde_json::to_string(&config.env).unwrap_or_else(|_| "{}".to_string());

    // One statement picks the next version and inserts it. Reading the
    // version first and inserting afterwards would fail whenever an agent
    // wrote to the database in between, because SQLite refuses to turn a
    // read transaction into a write one once the data has moved on.
    let next: (i64,) = sqlx::query_as(
        "INSERT INTO releases (id, app_id, version, command, build, port, env, health_path, stop_timeout, runtime, release_command, static_dir, settings, created_at)
         VALUES ($1, $2, (SELECT COALESCE(MAX(version), 0) + 1 FROM releases WHERE app_id = $2),
                 $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         RETURNING version",
    )
    .bind(id)
    .bind(app_id)
    .bind(&config.command)
    .bind(&config.build)
    .bind(config.port)
    .bind(env)
    .bind(&config.health_path)
    .bind(config.stop_timeout)
    .bind(&config.runtime)
    .bind(&config.release_command)
    .bind(&config.static_dir)
    .bind(serde_json::to_string(&config.settings()).unwrap_or_else(|_| "{}".to_string()))
    .bind(Utc::now())
    .fetch_one(db)
    .await?;

    Ok((id, next.0))
}

pub async fn mark_ready(db: &Db, release_id: Uuid, size: i64) -> Result<(), Error> {
    sqlx::query("UPDATE releases SET ready = 1, size = $2 WHERE id = $1")
        .bind(release_id)
        .bind(size)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether `release_id` exists, belongs to `app_id` and has not been uploaded yet.
pub async fn is_pending(db: &Db, app_id: Uuid, release_id: Uuid) -> Result<bool, Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM releases WHERE id = $1 AND app_id = $2 AND ready = 0")
            .bind(release_id)
            .bind(app_id)
            .fetch_one(db)
            .await?;
    Ok(row.0 > 0)
}

pub async fn port_of(db: &Db, release_id: Uuid) -> Result<i64, Error> {
    let row = sqlx::query("SELECT port FROM releases WHERE id = $1")
        .bind(release_id)
        .fetch_one(db)
        .await?;
    row.try_get("port")
}

/// Releases of an app, newest first.
pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<ReleaseInfo>, Error> {
    let rows = sqlx::query(
        "SELECT r.id, r.version, r.command, r.build, r.port, r.ready, r.size, r.created_at,
                (a.current_release_id = r.id) AS is_current
         FROM releases r JOIN apps a ON a.id = r.app_id
         WHERE r.app_id = $1 ORDER BY r.version DESC",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;

    rows.iter()
        .map(|row| {
            Ok(ReleaseInfo {
                id: row.try_get("id")?,
                version: row.try_get("version")?,
                command: row.try_get("command")?,
                build: row.try_get("build")?,
                port: row.try_get("port")?,
                ready: row.try_get("ready")?,
                current: row
                    .try_get::<Option<bool>, _>("is_current")?
                    .unwrap_or(false),
                size: row.try_get("size")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

/// The release to roll back to: the given version, or the newest ready release
/// older than the current one.
pub async fn rollback_target(
    db: &Db,
    app_id: Uuid,
    version: Option<i64>,
) -> Result<Option<(Uuid, i64)>, Error> {
    let row =
        match version {
            Some(version) => sqlx::query(
                "SELECT id, version FROM releases WHERE app_id = $1 AND version = $2 AND ready = 1",
            )
            .bind(app_id)
            .bind(version)
            .fetch_optional(db)
            .await?,
            None => {
                sqlx::query(
                    "SELECT r.id, r.version FROM releases r
                 JOIN apps a ON a.id = r.app_id
                 JOIN releases cur ON cur.id = a.current_release_id
                 WHERE r.app_id = $1 AND r.ready = 1 AND r.version < cur.version
                 ORDER BY r.version DESC LIMIT 1",
                )
                .bind(app_id)
                .fetch_optional(db)
                .await?
            }
        };

    row.map(|row| Ok((row.try_get("id")?, row.try_get("version")?)))
        .transpose()
}

/// The app a ready release belongs to, if `agent_id` is the agent running it.
pub async fn app_for_agent(
    db: &Db,
    release_id: Uuid,
    agent_id: Uuid,
) -> Result<Option<Uuid>, Error> {
    let row = sqlx::query(
        "SELECT r.app_id FROM releases r JOIN apps a ON a.id = r.app_id
         WHERE r.id = $1 AND a.agent_id = $2 AND r.ready = 1",
    )
    .bind(release_id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    row.map(|row| row.try_get("app_id")).transpose()
}

/// Delete all but the newest `keep` releases of an app, never touching the
/// current one. Returns the ids removed so their archives can be deleted.
pub async fn prune(db: &Db, app_id: Uuid, keep: i64) -> Result<Vec<Uuid>, Error> {
    let rows = sqlx::query(
        "SELECT r.id FROM releases r JOIN apps a ON a.id = r.app_id
         WHERE r.app_id = $1 AND (a.current_release_id IS NULL OR a.current_release_id != r.id)
         ORDER BY r.version DESC LIMIT -1 OFFSET $2",
    )
    .bind(app_id)
    .bind((keep - 1).max(0))
    .fetch_all(db)
    .await?;

    let mut removed = Vec::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        sqlx::query("DELETE FROM releases WHERE id = $1")
            .bind(id)
            .execute(db)
            .await?;
        removed.push(id);
    }
    Ok(removed)
}
