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

/// The version of the release the app runs, when it is a later one than
/// `release_id`.
pub async fn newer_is_live(db: &Db, app_id: Uuid, release_id: Uuid) -> Result<Option<i64>, Error> {
    sqlx::query_scalar(
        "SELECT live.version FROM apps a
         JOIN releases live ON live.id = a.current_release_id
         JOIN releases mine ON mine.id = $2
         WHERE a.id = $1 AND live.version > mine.version",
    )
    .bind(app_id)
    .bind(release_id)
    .fetch_optional(db)
    .await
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

/// The version of a release that has a release command it has not run
/// yet, with the name of its app.
pub async fn about_to_run(db: &Db, release_id: Uuid) -> Result<Option<(i64, String)>, Error> {
    let row = sqlx::query(
        "SELECT r.version, a.name FROM releases r JOIN apps a ON a.id = r.app_id
         WHERE r.id = $1 AND r.released = 0 AND TRIM(COALESCE(r.release_command, '')) != ''",
    )
    .bind(release_id)
    .fetch_optional(db)
    .await?;
    row.map(|row| Ok((row.try_get("version")?, row.try_get("name")?)))
        .transpose()
}

/// Note the backup of another of the app's databases made before a
/// release runs: `set_backup` names the first.
pub async fn add_backup(db: &Db, release_id: Uuid, backup_id: Uuid) -> Result<(), Error> {
    sqlx::query("INSERT OR IGNORE INTO release_backups (release_id, backup_id) VALUES ($1, $2)")
        .bind(release_id)
        .bind(backup_id)
        .execute(db)
        .await
        .map(|_| ())
}

/// The backups `add_backup` noted for a release that still exist.
pub async fn more_backups(db: &Db, release_id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT l.backup_id FROM release_backups l JOIN backups b ON b.id = l.backup_id
         WHERE l.release_id = $1 ORDER BY b.created_at, l.backup_id",
    )
    .bind(release_id)
    .fetch_all(db)
    .await
}

/// Note the backup made before a release runs.
pub async fn set_backup(db: &Db, release_id: Uuid, backup_id: Uuid) -> Result<(), Error> {
    sqlx::query("UPDATE releases SET backup_id = $2 WHERE id = $1")
        .bind(release_id)
        .bind(backup_id)
        .execute(db)
        .await
        .map(|_| ())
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
         WHERE r.id = $1 AND r.ready = 1
           AND (a.agent_id = $2 OR EXISTS (SELECT 1 FROM app_instances i
                                             WHERE i.app_id = a.id AND i.agent_id = $2))",
    )
    .bind(release_id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    row.map(|row| row.try_get("app_id")).transpose()
}

/// How long a release may wait for its archive before it is given up on.
const ABANDONED_AFTER_HOURS: i64 = 2;

/// Delete all but the newest `keep` usable releases of an app, never
/// touching the current one, and those whose archive never arrived.
/// Returns the ids removed so their archives can be deleted.
///
/// Only releases that can be gone back to count towards `keep`: uploads
/// that failed must not push the good ones out.
pub async fn prune(db: &Db, app_id: Uuid, keep: i64) -> Result<Vec<Uuid>, Error> {
    let rows = sqlx::query(
        "SELECT id FROM (
             SELECT r.id, r.version FROM releases r JOIN apps a ON a.id = r.app_id
             WHERE r.app_id = $1 AND r.ready = 1
               AND (a.current_release_id IS NULL OR a.current_release_id != r.id)
               AND r.id NOT IN (SELECT release_id FROM app_instances
                                 WHERE app_id = $1 AND release_id IS NOT NULL)
             ORDER BY r.version DESC LIMIT -1 OFFSET $2
         )
         UNION
         SELECT r.id FROM releases r JOIN apps a ON a.id = r.app_id
         WHERE r.app_id = $1 AND r.ready = 0 AND r.created_at < $3
           AND (a.current_release_id IS NULL OR a.current_release_id != r.id)",
    )
    .bind(app_id)
    .bind((keep - 1).max(0))
    .bind(Utc::now() - chrono::Duration::hours(ABANDONED_AFTER_HOURS))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, users};

    fn config() -> ReleaseConfig {
        ReleaseConfig {
            command: "node server.js".to_string(),
            port: 3000,
            ..ReleaseConfig::default()
        }
    }

    #[tokio::test]
    async fn uploads_that_failed_do_not_push_good_releases_out() {
        let db = connect_in_memory().await;
        let user = users::create(&db, "ada", "hash", true).await.unwrap();
        let agent = agents::create(&db, "main", "key").await.unwrap();
        let app = apps::create(&db, user, "web", agent).await.unwrap();

        // Three good releases, the last of them live.
        let mut good = Vec::new();
        for _ in 0..3 {
            let (id, _) = create(&db, app, &config()).await.unwrap();
            mark_ready(&db, id, 1).await.unwrap();
            apps::activate_release(&db, app, id).await.unwrap();
            good.push(id);
        }
        // Then many uploads that never finished.
        let mut failed = Vec::new();
        for _ in 0..9 {
            failed.push(create(&db, app, &config()).await.unwrap().0);
        }

        // Keeping three: nothing good goes, and nothing that may still be
        // uploading either.
        assert!(prune(&db, app, 3).await.unwrap().is_empty());
        assert_eq!(list(&db, app).await.unwrap().len(), 12);

        // Once they are old, the failed ones are cleared away.
        sqlx::query("UPDATE releases SET created_at = $1 WHERE ready = 0")
            .bind(Utc::now() - chrono::Duration::hours(ABANDONED_AFTER_HOURS + 1))
            .execute(&db)
            .await
            .unwrap();
        let mut removed = prune(&db, app, 3).await.unwrap();
        removed.sort();
        failed.sort();
        assert_eq!(removed, failed);

        // Keeping two: the oldest good one goes, never the live one.
        assert_eq!(prune(&db, app, 2).await.unwrap(), vec![good[0]]);
        let left: Vec<Uuid> = list(&db, app).await.unwrap().iter().map(|r| r.id).collect();
        assert_eq!(left, vec![good[2], good[1]]);
    }
}
