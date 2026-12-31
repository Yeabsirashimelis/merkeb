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
        server: row.try_get("server")?,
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
    let mut apps = std::collections::BTreeSet::new();
    for line in lines {
        apps.insert(line.app_id);
        let result = sqlx::query(
            // An app on several servers has each line say which it is from.
            "INSERT INTO logs (app_id, stream, message, created_at, server)
             SELECT $1, $2, $3, $4,
                    CASE WHEN EXISTS (SELECT 1 FROM app_instances WHERE app_id = $1)
                         THEN (SELECT name FROM agents WHERE id = $5) END
              WHERE EXISTS (SELECT 1 FROM apps WHERE id = $1 AND agent_id = $5)
                 OR EXISTS (SELECT 1 FROM app_instances WHERE app_id = $1 AND agent_id = $5)",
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
    // Kept to the limit as lines arrive, so an app that prints without
    // end takes a fixed amount of room and not the whole disk.
    for app_id in apps {
        sqlx::query(
            "DELETE FROM logs WHERE app_id = $1 AND id <= (
                 SELECT id FROM logs WHERE app_id = $1 ORDER BY id DESC LIMIT 1 OFFSET $2
             )",
        )
        .bind(app_id)
        .bind(MAX_LOGS_PER_APP)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(stored)
}

/// The most recent `limit` lines, oldest first.
pub async fn recent(db: &Db, app_id: Uuid, limit: i64) -> Result<Vec<LogEntry>, Error> {
    let rows = sqlx::query(
        "SELECT id, stream, message, created_at, server FROM (
             SELECT id, stream, message, created_at, server FROM logs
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
        "SELECT id, stream, message, created_at, server FROM logs
         WHERE app_id = $1 AND id > $2 ORDER BY id ASC LIMIT $3",
    )
    .bind(app_id)
    .bind(after)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.iter().map(entry_from_row).collect()
}

/// Delete lines older than the retention time. In small pieces: one
/// statement over everything would hold up every other write, deploys
/// included, for as long as it ran.
pub async fn cleanup(db: &Db) {
    const PIECE: i64 = 2000;
    let cutoff = Utc::now() - Duration::days(RETENTION_DAYS);
    let mut deleted = 0;
    loop {
        match sqlx::query(
            "DELETE FROM logs WHERE id IN (SELECT id FROM logs WHERE created_at < $1 LIMIT $2)",
        )
        .bind(cutoff)
        .bind(PIECE)
        .execute(db)
        .await
        {
            Ok(result) => {
                deleted += result.rows_affected();
                if (result.rows_affected() as i64) < PIECE {
                    break;
                }
            }
            Err(e) => {
                eprintln!("Log cleanup error: {e}");
                break;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    if deleted > 0 {
        println!("Log cleanup: deleted {deleted} lines older than {RETENTION_DAYS} days");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory as test_db;
    use crate::repo::{agents, apps, users};

    #[tokio::test]
    async fn an_app_keeps_only_its_newest_lines() {
        let db = test_db().await;
        let user = users::create(&db, "ada", "hash", true).await.unwrap();
        let agent = agents::create(&db, "main", "key").await.unwrap();
        let noisy = apps::create(&db, user, "noisy", agent).await.unwrap();
        let quiet = apps::create(&db, user, "quiet", agent).await.unwrap();
        let line = |app_id, n: i64| LogLine {
            app_id,
            stream: "stdout".to_string(),
            message: format!("line {n}"),
            at: None,
        };

        insert_batch(&db, agent, &[line(quiet, 0)]).await.unwrap();
        for batch in 0..6 {
            let lines: Vec<LogLine> = (0..1000).map(|n| line(noisy, batch * 1000 + n)).collect();
            insert_batch(&db, agent, &lines).await.unwrap();
        }

        let kept = recent(&db, noisy, 10_000).await.unwrap();
        assert_eq!(kept.len() as i64, MAX_LOGS_PER_APP);
        assert_eq!(kept.first().unwrap().message, "line 1000");
        assert_eq!(kept.last().unwrap().message, "line 5999");
        // Another app's lines are its own.
        assert_eq!(recent(&db, quiet, 10).await.unwrap().len(), 1);
    }
}
