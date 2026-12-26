use crate::db::Db;
use chrono::{DateTime, Duration, Utc};
use shared::{AppLog, NewAppLog};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Logs older than this are deleted by the cleanup task.
const RETENTION_DAYS: i64 = 7;
/// At most this many lines are kept per app.
const MAX_LOGS_PER_APP: i64 = 1000;

fn log_from_row(row: &SqliteRow) -> Result<AppLog, Error> {
    Ok(AppLog {
        id: row.try_get("id")?,
        app_id: row.try_get("app_id")?,
        stream: row.try_get("stream")?,
        message: row.try_get("message")?,
        created_at: row.try_get("created_at")?,
    })
}

pub async fn insert_log(pool: &Db, log: &NewAppLog) -> Result<(), Error> {
    sqlx::query("INSERT INTO logs (app_id, stream, message, created_at) VALUES ($1, $2, $3, $4)")
        .bind(log.app_id)
        .bind(&log.stream)
        .bind(&log.message)
        .bind(Utc::now())
        .execute(pool)
        .await?;
    Ok(())
}

/// The most recent `limit` lines, oldest first.
pub async fn get_logs(pool: &Db, app_id: Uuid, limit: i64) -> Result<Vec<AppLog>, Error> {
    let rows = sqlx::query(
        "SELECT id, app_id, stream, message, created_at FROM (
             SELECT id, app_id, stream, message, created_at FROM logs
             WHERE app_id = $1 ORDER BY id DESC LIMIT $2
         ) ORDER BY id ASC",
    )
    .bind(app_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(log_from_row).collect()
}

pub async fn get_logs_since(
    pool: &Db,
    app_id: Uuid,
    since: DateTime<Utc>,
) -> Result<Vec<AppLog>, Error> {
    let rows = sqlx::query(
        "SELECT id, app_id, stream, message, created_at FROM logs
         WHERE app_id = $1 AND created_at > $2 ORDER BY id ASC",
    )
    .bind(app_id)
    .bind(since)
    .fetch_all(pool)
    .await?;
    rows.iter().map(log_from_row).collect()
}

pub async fn delete_old_logs(pool: &Db) -> Result<u64, Error> {
    let cutoff = Utc::now() - Duration::days(RETENTION_DAYS);
    let result = sqlx::query("DELETE FROM logs WHERE created_at < $1")
        .bind(cutoff)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn trim_logs_per_app(pool: &Db) -> Result<u64, Error> {
    let result = sqlx::query(
        "DELETE FROM logs WHERE id IN (
             SELECT id FROM (
                 SELECT id, ROW_NUMBER() OVER (PARTITION BY app_id ORDER BY id DESC) AS rn
                 FROM logs
             ) WHERE rn > $1
         )",
    )
    .bind(MAX_LOGS_PER_APP)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

pub async fn cleanup_logs(pool: &Db) {
    match delete_old_logs(pool).await {
        Ok(n) if n > 0 => println!("Log cleanup: deleted {n} logs older than {RETENTION_DAYS} days"),
        Ok(_) => {}
        Err(e) => eprintln!("Log cleanup error (old logs): {e}"),
    }
    match trim_logs_per_app(pool).await {
        Ok(n) if n > 0 => println!("Log cleanup: trimmed {n} logs (keeping {MAX_LOGS_PER_APP} per app)"),
        Ok(_) => {}
        Err(e) => eprintln!("Log cleanup error (trim): {e}"),
    }
}
