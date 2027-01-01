//! The scheduled jobs of an app: what its release defines, the runs that
//! were asked for, and how the last runs ended.

use crate::db::Db;
use chrono::{DateTime, Utc};
use shared::{DesiredState, JobRequest, JobRun, JobRunReport, JobSpec, ReleaseSettings};
use sqlx::{Error, Row};
use uuid::Uuid;

/// How many runs of each job are kept.
pub const KEPT: i64 = 100;

/// An app, as far as its jobs go.
pub struct Defined {
    pub name: String,
    pub server: String,
    pub owner: Uuid,
    /// Whether the app is meant to run; its jobs only run while it does.
    pub running: bool,
    pub jobs: Vec<JobSpec>,
}

/// The jobs of the release an app is on. `None` when there is no such app.
pub async fn defined(db: &Db, app_id: Uuid) -> Result<Option<Defined>, Error> {
    let row = sqlx::query(
        "SELECT a.name, a.user_id, a.desired, g.name AS server, r.settings
           FROM apps a
           JOIN agents g ON g.id = a.agent_id
           LEFT JOIN releases r ON r.id = a.current_release_id AND r.ready = 1
          WHERE a.id = $1",
    )
    .bind(app_id)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let settings: Option<String> = row.try_get("settings")?;
    let desired: DesiredState = super::parse_column(row.try_get("desired")?)?;
    Ok(Some(Defined {
        name: row.try_get("name")?,
        server: row.try_get("server")?,
        owner: row.try_get("user_id")?,
        running: desired == DesiredState::Running && settings.is_some(),
        jobs: settings
            .and_then(|settings| serde_json::from_str::<ReleaseSettings>(&settings).ok())
            .map(|settings| settings.jobs)
            .unwrap_or_default(),
    }))
}

/// Ask for a run. A request for the same job that still waits is the one
/// returned: asking twice does not run it twice.
pub async fn request(db: &Db, app_id: Uuid, job: &str, now: DateTime<Utc>) -> Result<Uuid, Error> {
    let waiting: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM job_requests WHERE app_id = $1 AND job = $2")
            .bind(app_id)
            .bind(job)
            .fetch_optional(db)
            .await?;
    if let Some(id) = waiting {
        return Ok(id);
    }
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO job_requests (id, app_id, job, created_at) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(app_id)
        .bind(job)
        .bind(now)
        .execute(db)
        .await?;
    Ok(id)
}

/// The runs an agent is asked for.
pub async fn requests_for_agent(db: &Db, agent_id: Uuid) -> Result<Vec<JobRequest>, Error> {
    let rows = sqlx::query(
        "SELECT q.id, q.app_id, q.job FROM job_requests q
           JOIN apps a ON a.id = q.app_id
          WHERE a.agent_id = $1 ORDER BY q.created_at",
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(JobRequest {
                id: row.try_get("id")?,
                app_id: row.try_get("app_id")?,
                job: row.try_get("job")?,
            })
        })
        .collect()
}

/// The jobs of an app for which a run that was asked for has not ended.
pub async fn waiting(db: &Db, app_id: Uuid) -> Result<Vec<String>, Error> {
    sqlx::query_scalar("SELECT job FROM job_requests WHERE app_id = $1")
        .bind(app_id)
        .fetch_all(db)
        .await
}

/// Note how a run ended. `false` when the app is not one of the agent's,
/// or the run was already noted.
pub async fn record(db: &Db, agent_id: Uuid, report: &JobRunReport) -> Result<bool, Error> {
    let mut tx = db.begin().await?;
    let own: Option<i64> = sqlx::query_scalar("SELECT 1 FROM apps WHERE id = $1 AND agent_id = $2")
        .bind(report.app_id)
        .bind(agent_id)
        .fetch_optional(&mut *tx)
        .await?;
    if own.is_none() {
        return Ok(false);
    }
    if let Some(request) = report.request {
        sqlx::query("DELETE FROM job_requests WHERE id = $1 AND app_id = $2")
            .bind(request)
            .bind(report.app_id)
            .execute(&mut *tx)
            .await?;
    }
    let added = sqlx::query(
        "INSERT OR IGNORE INTO job_runs
            (app_id, job, request, started_at, finished_at, ok, outcome, release_version)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(report.app_id)
    .bind(&report.job)
    .bind(report.request)
    .bind(report.started_at)
    .bind(report.finished_at)
    .bind(report.ok)
    .bind(&report.outcome)
    .bind(report.release_version)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        > 0;
    sqlx::query(
        "DELETE FROM job_runs WHERE app_id = $1 AND job = $2 AND id NOT IN
            (SELECT id FROM job_runs WHERE app_id = $1 AND job = $2 ORDER BY id DESC LIMIT $3)",
    )
    .bind(report.app_id)
    .bind(&report.job)
    .bind(KEPT)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(added)
}

fn run(row: &sqlx::sqlite::SqliteRow) -> Result<JobRun, Error> {
    Ok(JobRun {
        id: row.try_get("id")?,
        job: row.try_get("job")?,
        started_at: row.try_get("started_at")?,
        finished_at: row.try_get("finished_at")?,
        ok: row.try_get("ok")?,
        outcome: row.try_get("outcome")?,
        release_version: row.try_get("release_version")?,
        request: row.try_get("request")?,
    })
}

/// The last runs of one job, newest first.
pub async fn runs(db: &Db, app_id: Uuid, job: &str, limit: i64) -> Result<Vec<JobRun>, Error> {
    let rows = sqlx::query(
        "SELECT id, job, request, started_at, finished_at, ok, outcome, release_version
           FROM job_runs WHERE app_id = $1 AND job = $2 ORDER BY id DESC LIMIT $3",
    )
    .bind(app_id)
    .bind(job)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.iter().map(run).collect()
}

/// The last run of each job of an app.
pub async fn last(db: &Db, app_id: Uuid) -> Result<Vec<JobRun>, Error> {
    let rows = sqlx::query(
        "SELECT id, job, request, started_at, finished_at, ok, outcome, release_version
           FROM job_runs WHERE id IN
            (SELECT MAX(id) FROM job_runs WHERE app_id = $1 GROUP BY job)",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(run).collect()
}

/// Forget requests no agent came for: its server has been away that long.
pub async fn prune_requests(db: &Db, before: DateTime<Utc>) -> Result<u64, Error> {
    Ok(
        sqlx::query("DELETE FROM job_requests WHERE created_at < $1")
            .bind(before)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, releases, users};
    use chrono::TimeZone;
    use shared::ReleaseConfig;

    fn at(minute: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + minute * 60, 0).unwrap()
    }

    fn job(name: &str) -> JobSpec {
        JobSpec {
            name: name.to_string(),
            schedule: "0 3 * * *".to_string(),
            command: format!("node {name}.js"),
            timeout: Some(90),
            timezone: None,
        }
    }

    /// An app on a server, on a release with the given jobs.
    async fn app(db: &Db, jobs: Vec<JobSpec>) -> (Uuid, Uuid) {
        let user_id = users::create(db, "abebe", "hash", true).await.unwrap();
        let agent_id = agents::create(db, "main", "key-hash").await.unwrap();
        let app_id = apps::create(db, user_id, "shop", agent_id).await.unwrap();
        let config = ReleaseConfig {
            command: "node server.js".to_string(),
            port: 3000,
            jobs,
            ..ReleaseConfig::default()
        };
        let (release_id, _) = releases::create(db, app_id, &config).await.unwrap();
        releases::mark_ready(db, release_id, 10).await.unwrap();
        apps::activate_release(db, app_id, release_id)
            .await
            .unwrap();
        (agent_id, app_id)
    }

    fn report(app_id: Uuid, job: &str, minute: i64, ok: bool) -> JobRunReport {
        JobRunReport {
            app_id,
            job: job.to_string(),
            request: None,
            started_at: at(minute),
            finished_at: at(minute) + chrono::Duration::seconds(7),
            ok,
            outcome: if ok { "finished" } else { "exit code 1" }.to_string(),
            release_version: 1,
        }
    }

    #[tokio::test]
    async fn the_jobs_of_an_app_are_those_of_its_release() {
        let db = connect_in_memory().await;
        let (_, app_id) = app(&db, vec![job("cleanup"), job("mail")]).await;
        let found = defined(&db, app_id).await.unwrap().unwrap();
        assert_eq!(found.name, "shop");
        assert_eq!(found.server, "main");
        assert!(found.running);
        assert_eq!(found.jobs, vec![job("cleanup"), job("mail")]);
        assert_eq!(found.jobs[0].timeout_secs(), 90);
        assert!(defined(&db, Uuid::new_v4()).await.unwrap().is_none());

        // A stopped app keeps its jobs, and they do not run.
        let owner = found.owner;
        apps::set_desired(&db, app_id, owner, DesiredState::Stopped)
            .await
            .unwrap();
        let stopped = defined(&db, app_id).await.unwrap().unwrap();
        assert!(!stopped.running);
        assert_eq!(stopped.jobs.len(), 2);
    }

    #[tokio::test]
    async fn a_run_that_is_asked_for_waits_until_it_is_reported() {
        let db = connect_in_memory().await;
        let (agent_id, app_id) = app(&db, vec![job("cleanup"), job("mail")]).await;
        let first = request(&db, app_id, "cleanup", at(0)).await.unwrap();
        // Asked again while it waits: the same run.
        assert_eq!(request(&db, app_id, "cleanup", at(1)).await.unwrap(), first);
        let other = request(&db, app_id, "mail", at(1)).await.unwrap();
        assert_ne!(first, other);

        let asked = requests_for_agent(&db, agent_id).await.unwrap();
        assert_eq!(
            asked,
            vec![
                JobRequest {
                    id: first,
                    app_id,
                    job: "cleanup".to_string()
                },
                JobRequest {
                    id: other,
                    app_id,
                    job: "mail".to_string()
                },
            ]
        );
        // Another server is not asked.
        let elsewhere = agents::create(&db, "second", "key-hash-2").await.unwrap();
        assert!(requests_for_agent(&db, elsewhere).await.unwrap().is_empty());
        let mut waits = waiting(&db, app_id).await.unwrap();
        waits.sort();
        assert_eq!(waits, ["cleanup", "mail"]);

        let mut done = report(app_id, "cleanup", 2, true);
        done.request = Some(first);
        assert!(record(&db, agent_id, &done).await.unwrap());
        assert_eq!(waiting(&db, app_id).await.unwrap(), ["mail"]);
        let noted = runs(&db, app_id, "cleanup", 10).await.unwrap();
        assert_eq!(noted.len(), 1);
        assert_eq!(noted[0].request, Some(first));
        assert!(noted[0].ok);
        assert_eq!(noted[0].outcome, "finished");
        assert_eq!(noted[0].started_at, at(2));
        assert_eq!(noted[0].release_version, 1);
        // Asked once more, it is a new run.
        assert_ne!(request(&db, app_id, "cleanup", at(3)).await.unwrap(), first);

        // A request nobody came for is forgotten in the end.
        assert_eq!(prune_requests(&db, at(2)).await.unwrap(), 1);
        assert_eq!(waiting(&db, app_id).await.unwrap(), ["cleanup"]);
    }

    #[tokio::test]
    async fn runs_are_noted_once_and_only_for_the_agent_s_own_apps() {
        let db = connect_in_memory().await;
        let (agent_id, app_id) = app(&db, vec![job("cleanup")]).await;
        let stranger = agents::create(&db, "second", "key-hash-2").await.unwrap();

        assert!(
            !record(&db, stranger, &report(app_id, "cleanup", 0, true))
                .await
                .unwrap()
        );
        assert!(runs(&db, app_id, "cleanup", 10).await.unwrap().is_empty());

        assert!(
            record(&db, agent_id, &report(app_id, "cleanup", 0, true))
                .await
                .unwrap()
        );
        // Sent again by an agent that was not sure it arrived.
        assert!(
            !record(&db, agent_id, &report(app_id, "cleanup", 0, true))
                .await
                .unwrap()
        );
        assert!(
            record(&db, agent_id, &report(app_id, "cleanup", 1, false))
                .await
                .unwrap()
        );
        assert!(
            record(&db, agent_id, &report(app_id, "mail", 1, true))
                .await
                .unwrap()
        );

        let noted = runs(&db, app_id, "cleanup", 10).await.unwrap();
        assert_eq!(noted.len(), 2);
        // Newest first.
        assert!(!noted[0].ok);
        assert_eq!(noted[0].outcome, "exit code 1");
        assert!(noted[1].ok);
        assert_eq!(runs(&db, app_id, "cleanup", 1).await.unwrap().len(), 1);

        let mut latest = last(&db, app_id).await.unwrap();
        latest.sort_by(|a, b| a.job.cmp(&b.job));
        assert_eq!(latest.len(), 2);
        assert_eq!((latest[0].job.as_str(), latest[0].ok), ("cleanup", false));
        assert_eq!((latest[1].job.as_str(), latest[1].ok), ("mail", true));
    }

    #[tokio::test]
    async fn only_the_last_runs_of_a_job_are_kept_and_all_go_with_the_app() {
        let db = connect_in_memory().await;
        let (agent_id, app_id) = app(&db, vec![job("cleanup")]).await;
        for minute in 0..KEPT + 5 {
            record(&db, agent_id, &report(app_id, "cleanup", minute, true))
                .await
                .unwrap();
        }
        record(&db, agent_id, &report(app_id, "mail", 0, true))
            .await
            .unwrap();
        let kept = runs(&db, app_id, "cleanup", 1000).await.unwrap();
        assert_eq!(kept.len() as i64, KEPT);
        assert_eq!(kept[0].started_at, at(KEPT + 4));
        assert_eq!(kept.last().unwrap().started_at, at(5));
        // The other job's run is its own.
        assert_eq!(runs(&db, app_id, "mail", 10).await.unwrap().len(), 1);

        request(&db, app_id, "cleanup", at(0)).await.unwrap();
        let owner = defined(&db, app_id).await.unwrap().unwrap().owner;
        apps::delete(&db, app_id, owner).await.unwrap();
        let left: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM job_runs) + (SELECT COUNT(*) FROM job_requests)",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(left, 0);
    }
}
