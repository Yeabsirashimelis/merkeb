//! `/apps/{id}/jobs` — the commands an app's server runs on a schedule.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::jobs as store;
use crate::routes::apps::{Need, owned_app};
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use chrono::Utc;
use serde::Deserialize;
use shared::schedule::Schedule;
use shared::{JobInfo, JobSpec, JobStarted, ReleaseConfig};
use uuid::Uuid;

/// The most jobs one app may have.
const MOST: usize = 20;

/// Whether the jobs of a release can be run. Said when it is deployed, so
/// that a schedule that means nothing is not found out at three at night.
pub fn validate(config: &ReleaseConfig) -> ApiResult<()> {
    if config.jobs.len() > MOST {
        return Err(ApiError::bad_request(format!(
            "An app can have at most {MOST} jobs; this one has {}",
            config.jobs.len()
        )));
    }
    for (index, job) in config.jobs.iter().enumerate() {
        if !shared::job_name_ok(&job.name) {
            return Err(ApiError::bad_request(format!(
                "`{}` cannot be the name of a job: use lowercase letters, digits, - and _, at most 40, starting with a letter or a digit",
                job.name
            )));
        }
        if config.jobs[..index]
            .iter()
            .any(|other| other.name == job.name)
        {
            return Err(ApiError::bad_request(format!(
                "There are two jobs named `{}`",
                job.name
            )));
        }
        if job.command.trim().is_empty() {
            return Err(ApiError::bad_request(format!(
                "The job `{}` has no `command`",
                job.name
            )));
        }
        if let Err(reason) = Schedule::parse(&job.schedule) {
            return Err(ApiError::bad_request(format!(
                "The `schedule` of the job `{}` is not one: {reason}",
                job.name
            )));
        }
        if let Err(reason) = shared::schedule::zone(job.timezone.as_deref()) {
            return Err(ApiError::bad_request(format!(
                "The `timezone` of the job `{}`: {reason}",
                job.name
            )));
        }
        if let Some(timeout) = job.timeout
            && !(1..=86_400).contains(&timeout)
        {
            return Err(ApiError::bad_request(format!(
                "The `timeout` of the job `{}` must be between 1 second and 86400, a day",
                job.name
            )));
        }
    }
    Ok(())
}

async fn defined(state: &AppState, app_id: Uuid) -> ApiResult<store::Defined> {
    store::defined(&state.db, app_id)
        .await?
        .ok_or_else(|| ApiError::not_found("App not found"))
}

fn find<'a>(app: &'a store::Defined, name: &str) -> ApiResult<&'a JobSpec> {
    app.jobs.iter().find(|job| job.name == name).ok_or_else(|| {
        ApiError::not_found(if app.jobs.is_empty() {
            format!(
                "{} has no jobs. They are described under [jobs.<name>] in merkeb.toml and take effect with the next deploy.",
                app.name
            )
        } else {
            format!(
                "{} has no job named '{name}'. It has: {}.",
                app.name,
                app.jobs
                    .iter()
                    .map(|job| job.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
    })
}

/// `GET /apps/{id}/jobs`
pub async fn list(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;
    let app = defined(&state, app_id).await?;
    let last = store::last(&state.db, app_id).await?;
    let waiting = store::waiting(&state.db, app_id).await?;
    let now = Utc::now();
    let jobs: Vec<JobInfo> = app
        .jobs
        .iter()
        .map(|job| JobInfo {
            name: job.name.clone(),
            schedule: job.schedule.clone(),
            timezone: job.timezone.clone(),
            command: job.command.clone(),
            timeout: job.timeout_secs(),
            next_run: job
                .when()
                .ok()
                .filter(|_| app.running)
                .and_then(|schedule| schedule.next_after(now)),
            last: last.iter().find(|run| run.job == job.name).cloned(),
            waiting: waiting.contains(&job.name),
        })
        .collect();
    Ok(HttpResponse::Ok().json(jobs))
}

/// `POST /apps/{id}/jobs/{name}/run` — run a job now, beside its schedule.
pub async fn run(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
) -> ApiResult<HttpResponse> {
    let (app_id, name) = path.into_inner();
    owned_app(&state, app_id, &user, Need::Change).await?;
    let app = defined(&state, app_id).await?;
    let job = find(&app, &name)?;
    if !app.running {
        return Err(ApiError::conflict(format!(
            "{} is stopped, and its jobs run only while it runs. Start it with `merkeb start`.",
            app.name
        )));
    }
    let request = store::request(&state.db, app_id, &job.name, Utc::now()).await?;
    state.notify_agents();
    Ok(HttpResponse::Accepted().json(JobStarted { request }))
}

#[derive(Deserialize)]
pub struct RunsQuery {
    pub limit: Option<i64>,
}

/// `GET /apps/{id}/jobs/{name}/runs?limit=N` — how its last runs ended.
/// A job that was taken out of merkeb.toml keeps its runs.
pub async fn runs(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
    query: web::Query<RunsQuery>,
) -> ApiResult<HttpResponse> {
    let (app_id, name) = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;
    let limit = query.limit.unwrap_or(20).clamp(1, store::KEPT);
    let runs = store::runs(&state.db, app_id, &name, limit).await?;
    if runs.is_empty() {
        // Says so when there is no such job at all.
        let app = defined(&state, app_id).await?;
        find(&app, &name)?;
    }
    Ok(HttpResponse::Ok().json(runs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(name: &str, schedule: &str, command: &str) -> JobSpec {
        JobSpec {
            name: name.to_string(),
            schedule: schedule.to_string(),
            command: command.to_string(),
            timeout: None,
            timezone: None,
        }
    }

    fn with(jobs: Vec<JobSpec>) -> ReleaseConfig {
        ReleaseConfig {
            command: "node server.js".to_string(),
            jobs,
            ..ReleaseConfig::default()
        }
    }

    fn refused(jobs: Vec<JobSpec>) -> String {
        validate(&with(jobs)).unwrap_err().to_string()
    }

    #[test]
    fn jobs_that_can_run_are_taken() {
        assert!(validate(&with(vec![])).is_ok());
        assert!(
            validate(&with(vec![
                job("cleanup", "0 3 * * *", "node cleanup.js"),
                job("send_mail-2", "@hourly", "python mail.py"),
            ]))
            .is_ok()
        );
        let mut timed = job("a", "* * * * *", "true");
        timed.timeout = Some(86_400);
        assert!(validate(&with(vec![timed])).is_ok());
    }

    #[test]
    fn jobs_that_cannot_run_are_refused_with_the_reason() {
        assert!(refused(vec![job("Clean Up", "0 3 * * *", "x")]).contains("cannot be the name"));
        assert!(refused(vec![job("", "0 3 * * *", "x")]).contains("cannot be the name"));
        assert!(
            refused(vec![job("a", "0 3 * * *", "x"), job("a", "0 4 * * *", "y")])
                .contains("two jobs named `a`")
        );
        assert!(refused(vec![job("a", "0 3 * * *", "  ")]).contains("has no `command`"));
        let said = refused(vec![job("a", "every day", "x")]);
        assert!(said.contains("The `schedule` of the job `a`"), "{said}");
        assert!(said.contains("five parts"), "{said}");
        assert!(refused(vec![job("a", "61 * * * *", "x")]).contains("0 to 59"));
        for timeout in [0, -5, 86_401] {
            let mut timed = job("a", "* * * * *", "x");
            timed.timeout = Some(timeout);
            assert!(refused(vec![timed]).contains("`timeout`"));
        }
        let many = (0..21)
            .map(|n| job(&format!("job{n}"), "* * * * *", "x"))
            .collect();
        assert!(refused(many).contains("at most 20 jobs"));
    }
}
