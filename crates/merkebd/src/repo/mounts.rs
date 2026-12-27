use crate::db::Db;
use chrono::Utc;
use shared::Mount;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Replace the mounts of `host` with `mounts`: pairs of path and mounted app.
pub async fn replace(db: &Db, host: Uuid, mounts: &[(String, Uuid)]) -> Result<(), Error> {
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("DELETE FROM mounts WHERE host_app_id = $1")
        .bind(host)
        .execute(&mut *tx)
        .await?;
    for (path, app_id) in mounts {
        sqlx::query(
            "INSERT INTO mounts (host_app_id, path, app_id, created_at) VALUES ($1, $2, $3, $4)",
        )
        .bind(host)
        .bind(path)
        .bind(app_id)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// The mounts of `host` whose app is deployed and meant to be running on the
/// same server, with the port each one listens on.
pub async fn for_host(db: &Db, host: Uuid) -> Result<Vec<Mount>, Error> {
    let rows = sqlx::query(
        "SELECT m.path, a.name, r.port
         FROM mounts m
         JOIN apps h ON h.id = m.host_app_id
         JOIN apps a ON a.id = m.app_id AND a.agent_id = h.agent_id
         JOIN releases r ON r.id = a.current_release_id AND r.ready = 1
         WHERE m.host_app_id = $1 AND a.desired = 'RUNNING'
         ORDER BY length(m.path) DESC, m.path",
    )
    .bind(host)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Mount {
                path: row.try_get("path")?,
                app: row.try_get("name")?,
                port: row.try_get("port")?,
            })
        })
        .collect()
}
