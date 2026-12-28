use crate::db::Db;
use chrono::{Duration, Utc};
use shared::{LogEntry, LogLine};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Logs older than this are deleted by the cleanup task.
const RETENTION_DAYS: i64 = 7;
/// At most this many lines are kept per app.
const MAX_LOGS_PER_APP: i64 = 5000;

fn entry_from_row(row: &SqliteRow) -> Result<LogEntry, Error> {
    Ok(LogEntry {
        id: row.try_get("id")?,
        stream: row.try_get("stream")?,
        message: row.try_get("message")?,
        created_at: row.try_get("created_at")?,
    })
}

/// Store a batch of lines sent by `agent_id`. Lines for apps that are not
/// assigned to that agent are dropped. Returns how many were stored.
pub async fn insert_batch(db: &Db, agent_id: Uuid, lines: &[LogLine]) -> Result<usize, Error> {
    if lines.is_empty() {
        return Ok(0);
    }

    // Take the write lock up front. A transaction that starts by only
    // reading cannot become a writer if another connection writes meanwhile.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    let now = Utc::now();
    let mut stored = 0;
    for line in lines {
        let result = sqlx::query(
            "INSERT INTO logs (app_id, stream, message, created_at)
             SELECT $1, $2, $3, $4 WHERE EXISTS (SELECT 1 FROM apps WHERE id = $1 AND agent_id = $5)",
        )
        .bind(line.app_id)
        .bind(&line.stream)
        .bind(&line.message)
        // The time the line was written, when the agent says. Never the
        // future: a wrong clock on a server must not hide lines.
        .bind(line.at.filter(|at| *at <= now).unwrap_or(now))
        .bind(agent_id)
        .execute(&mut *tx)
        .await?;
        stored += result.rows_affected() as usize;
    }
    tx.commit().await?;
    Ok(stored)
}

/// The most recent `limit` lines, oldest first.
pub async fn recent(db: &Db, app_id: Uuid, limit: i64) -> Result<Vec<LogEntry>, Error> {
    let rows = sqlx::query(
        "SELECT id, stream, message, created_at FROM (
             SELECT id, stream, message, created_at FROM logs
             WHERE app_id = $1 ORDER BY id DESC LIMIT $2
         ) ORDER BY id ASC",
    )
    .bind(app_id)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.iter().map(entry_from_row).collect()
}

/// Lines written after the line with id `after`, oldest first.
pub async fn after(db: &Db, app_id: Uuid, after: i64, limit: i64) -> Result<Vec<LogEntry>, Error> {
    let rows = sqlx::query(
        "SELECT id, stream, message, created_at FROM logs
         WHERE app_id = $1 AND id > $2 ORDER BY id ASC LIMIT $3",
    )
    .bind(app_id)
    .bind(after)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.iter().map(entry_from_row).collect()
}

pub async fn cleanup(db: &Db) {
    let cutoff = Utc::now() - Duration::days(RETENTION_DAYS);
    match sqlx::query("DELETE FROM logs WHERE created_at < $1")
        .bind(cutoff)
        .execute(db)
        .await
    {
        Ok(r) if r.rows_affected() > 0 => println!(
            "Log cleanup: deleted {} lines older than {RETENTION_DAYS} days",
            r.rows_affected()
        ),
        Ok(_) => {}
        Err(e) => eprintln!("Log cleanup error: {e}"),
    }

    match sqlx::query(
        "DELETE FROM logs WHERE id IN (
             SELECT id FROM (
                 SELECT id, ROW_NUMBER() OVER (PARTITION BY app_id ORDER BY id DESC) AS rn FROM logs
             ) WHERE rn > $1
         )",
    )
    .bind(MAX_LOGS_PER_APP)
    .execute(db)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => println!(
            "Log cleanup: trimmed {} lines (keeping {MAX_LOGS_PER_APP} per app)",
            r.rows_affected()
        ),
        Ok(_) => {}
        Err(e) => eprintln!("Log cleanup error: {e}"),
    }
}
