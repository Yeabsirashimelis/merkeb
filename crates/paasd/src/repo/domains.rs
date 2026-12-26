use crate::db::Db;
use chrono::Utc;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Attach a domain to an app. Returns false when the domain is already in
/// use, by this app or any other.
pub async fn add(db: &Db, app_id: Uuid, domain: &str) -> Result<bool, Error> {
    let result = sqlx::query(
        "INSERT INTO domains (domain, app_id, created_at) VALUES ($1, $2, $3)
         ON CONFLICT (domain) DO NOTHING",
    )
    .bind(domain)
    .bind(app_id)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn remove(db: &Db, app_id: Uuid, domain: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM domains WHERE app_id = $1 AND domain = $2")
        .bind(app_id)
        .bind(domain)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<String>, Error> {
    let rows =
        sqlx::query("SELECT domain FROM domains WHERE app_id = $1 ORDER BY created_at, domain")
            .bind(app_id)
            .fetch_all(db)
            .await?;
    rows.iter().map(|row| row.try_get("domain")).collect()
}

/// Whether `domain` already belongs to `app_id`.
pub async fn belongs_to(db: &Db, app_id: Uuid, domain: &str) -> Result<bool, Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM domains WHERE app_id = $1 AND domain = $2")
            .bind(app_id)
            .bind(domain)
            .fetch_one(db)
            .await?;
    Ok(row.0 > 0)
}
