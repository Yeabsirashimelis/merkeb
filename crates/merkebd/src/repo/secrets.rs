use crate::db::Db;
use chrono::Utc;
use shared::SecretInfo;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Store an already encrypted value, replacing any previous one.
pub async fn set(db: &Db, app_id: Uuid, name: &str, sealed: &[u8]) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO secrets (app_id, name, value, updated_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT (app_id, name) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(name)
    .bind(sealed)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn remove(db: &Db, app_id: Uuid, name: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM secrets WHERE app_id = $1 AND name = $2")
        .bind(app_id)
        .bind(name)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Names only: values are never sent back to users.
pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<SecretInfo>, Error> {
    let rows = sqlx::query("SELECT name, updated_at FROM secrets WHERE app_id = $1 ORDER BY name")
        .bind(app_id)
        .fetch_all(db)
        .await?;
    rows.iter()
        .map(|row| {
            Ok(SecretInfo {
                name: row.try_get("name")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .collect()
}

/// Encrypted values, for building what the agent should run.
pub async fn sealed_for_app(db: &Db, app_id: Uuid) -> Result<Vec<(String, Vec<u8>)>, Error> {
    let rows = sqlx::query("SELECT name, value FROM secrets WHERE app_id = $1 ORDER BY name")
        .bind(app_id)
        .fetch_all(db)
        .await?;
    rows.iter()
        .map(|row| Ok((row.try_get("name")?, row.try_get("value")?)))
        .collect()
}

/// How many values the database holds that the master key has sealed:
/// app secrets, database passwords and registry logins.
pub async fn count_sealed(db: &Db) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT (SELECT COUNT(*) FROM secrets) + (SELECT COUNT(*) FROM databases) + (SELECT COUNT(*) FROM registries)")
        .fetch_one(db)
        .await
}
