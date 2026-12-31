//! What each app used of the processor and of memory, minute by minute.

use crate::db::Db;
use chrono::{DateTime, Duration, TimeZone, Utc};
use shared::{AppUsage, MetricPoint};
use sqlx::{Error, Row};
use uuid::Uuid;

/// How long readings are kept.
pub fn kept() -> Duration {
    Duration::days(7)
}

fn minute(at: DateTime<Utc>) -> i64 {
    at.timestamp().div_euclid(60)
}

/// Keep a reading an agent sent of one of its own apps. Of the readings of
/// one minute the highest is kept, so a short peak stays visible.
pub async fn record(
    db: &Db,
    agent_id: Uuid,
    usage: &AppUsage,
    at: DateTime<Utc>,
) -> Result<u64, Error> {
    let cpu = usage.cpu.filter(|cpu| cpu.is_finite() && *cpu >= 0.0);
    if usage.memory < 0 {
        return Ok(0);
    }
    let result = sqlx::query(
        "INSERT INTO metrics (app_id, minute, cpu, memory, agent_id)
         SELECT $1, $2, $3, $4, $5
          WHERE EXISTS (SELECT 1 FROM apps WHERE id = $1 AND agent_id = $5)
             OR EXISTS (SELECT 1 FROM app_instances WHERE app_id = $1 AND agent_id = $5)
         ON CONFLICT (app_id, minute, agent_id) DO UPDATE SET
            memory = MAX(metrics.memory, excluded.memory),
            cpu = CASE
                    WHEN excluded.cpu IS NULL THEN metrics.cpu
                    WHEN metrics.cpu IS NULL THEN excluded.cpu
                    ELSE MAX(metrics.cpu, excluded.cpu)
                  END",
    )
    .bind(usage.app_id)
    .bind(minute(at))
    .bind(cpu)
    .bind(usage.memory)
    .bind(agent_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// The readings of an app since `since`, oldest first. An app on several
/// servers uses what its servers use together.
pub async fn list(db: &Db, app_id: Uuid, since: DateTime<Utc>) -> Result<Vec<MetricPoint>, Error> {
    let rows = sqlx::query(
        "SELECT minute, SUM(cpu) AS cpu, SUM(memory) AS memory FROM metrics
          WHERE app_id = $1 AND minute >= $2 GROUP BY minute ORDER BY minute ASC",
    )
    .bind(app_id)
    .bind(minute(since))
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            let minute: i64 = row.try_get("minute")?;
            Ok(MetricPoint {
                at: Utc
                    .timestamp_opt(minute * 60, 0)
                    .single()
                    .unwrap_or_default(),
                cpu: row.try_get("cpu")?,
                memory: row.try_get("memory")?,
            })
        })
        .collect()
}

/// Forget readings from before `before`.
pub async fn prune(db: &Db, before: DateTime<Utc>) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM metrics WHERE minute < $1")
        .bind(minute(before))
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, users};

    async fn app(db: &Db, user: &str, server: &str) -> (Uuid, Uuid, Uuid) {
        let user_id = users::create(db, user, "hash", true).await.unwrap();
        let agent_id = agents::create(db, server, "key-hash").await.unwrap();
        let app_id = apps::create(db, user_id, "web", agent_id).await.unwrap();
        (user_id, agent_id, app_id)
    }

    fn usage(app_id: Uuid, cpu: Option<f64>, memory: i64) -> AppUsage {
        AppUsage {
            app_id,
            cpu,
            memory,
        }
    }

    fn at(minute: i64, second: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + minute * 60 + second, 0)
            .unwrap()
    }

    #[tokio::test]
    async fn the_highest_reading_of_a_minute_is_kept() {
        let db = connect_in_memory().await;
        let (_, agent_id, app_id) = app(&db, "abebe", "main").await;

        for (second, cpu, memory) in [(0, None, 100), (20, Some(40.0), 300), (40, Some(5.0), 200)] {
            let stored = record(&db, agent_id, &usage(app_id, cpu, memory), at(0, second))
                .await
                .unwrap();
            assert_eq!(stored, 1);
        }
        record(&db, agent_id, &usage(app_id, Some(1.5), 150), at(1, 0))
            .await
            .unwrap();

        let points = list(&db, app_id, at(0, 0)).await.unwrap();
        assert_eq!(
            points,
            [
                MetricPoint {
                    at: at(0, 0),
                    cpu: Some(40.0),
                    memory: 300
                },
                MetricPoint {
                    at: at(1, 0),
                    cpu: Some(1.5),
                    memory: 150
                },
            ]
        );
        // Only from the minute asked for.
        assert_eq!(list(&db, app_id, at(1, 0)).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_agent_can_only_report_its_own_apps_and_sensible_numbers() {
        let db = connect_in_memory().await;
        let (_, agent_id, app_id) = app(&db, "abebe", "main").await;
        let other = agents::create(&db, "other", "key-hash-2").await.unwrap();

        assert_eq!(
            record(&db, other, &usage(app_id, Some(1.0), 10), at(0, 0))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            record(
                &db,
                agent_id,
                &usage(Uuid::new_v4(), Some(1.0), 10),
                at(0, 0)
            )
            .await
            .unwrap(),
            0
        );
        assert_eq!(
            record(&db, agent_id, &usage(app_id, Some(1.0), -5), at(0, 0))
                .await
                .unwrap(),
            0
        );
        assert!(list(&db, app_id, at(0, 0)).await.unwrap().is_empty());

        // A number that is none is left out, and the memory still kept.
        for cpu in [f64::NAN, f64::INFINITY, -3.0] {
            record(&db, agent_id, &usage(app_id, Some(cpu), 10), at(0, 0))
                .await
                .unwrap();
        }
        let points = list(&db, app_id, at(0, 0)).await.unwrap();
        assert_eq!(
            (points.len(), points[0].cpu, points[0].memory),
            (1, None, 10)
        );
    }

    #[tokio::test]
    async fn old_readings_are_forgotten_and_go_with_the_app() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = app(&db, "abebe", "main").await;
        for minute in 0..5 {
            record(&db, agent_id, &usage(app_id, None, 10), at(minute, 0))
                .await
                .unwrap();
        }
        assert_eq!(prune(&db, at(3, 30)).await.unwrap(), 3);
        assert_eq!(list(&db, app_id, at(0, 0)).await.unwrap().len(), 2);

        apps::delete(&db, app_id, user_id).await.unwrap();
        let left: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM metrics")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left.0, 0);
    }
}
