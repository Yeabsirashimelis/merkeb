//! `merkeb jobs …` — the commands the app's server runs on a schedule.

use crate::api::ApiClient;
use crate::{config, output};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use shared::{JobInfo, JobRun, JobStarted};
use std::time::{Duration, Instant};

fn when(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M").to_string()
}

/// How a run ended, in a few words.
fn result(run: &JobRun) -> String {
    // What already says that it went wrong is left as it is.
    if run.ok || run.outcome.starts_with("not started") || run.outcome.starts_with("stopped") {
        run.outcome.clone()
    } else {
        format!("failed: {}", run.outcome)
    }
}

/// The lines of the list of jobs.
fn table(jobs: &[JobInfo]) -> Vec<String> {
    let width = |of: &dyn Fn(&JobInfo) -> usize, least: usize| {
        jobs.iter().map(of).max().unwrap_or(0).max(least)
    };
    let name = width(&|job| job.name.len(), 4);
    // A schedule says its time zone when it has one; the rest are UTC.
    let zoned = jobs.iter().any(|job| job.timezone.is_some());
    let written = |job: &JobInfo| match &job.timezone {
        Some(zone) => format!("{} ({zone})", job.schedule),
        None if zoned => format!("{} (UTC)", job.schedule),
        None => job.schedule.clone(),
    };
    let schedule = width(&|job| written(job).len(), 14);
    let mut lines = vec![format!(
        "  {:<name$}  {:<schedule$}  {:<16}  {:<16}  RESULT",
        "NAME",
        if zoned { "SCHEDULE" } else { "SCHEDULE (UTC)" },
        "NEXT RUN (UTC)",
        "LAST RUN (UTC)"
    )];
    for job in jobs {
        let next = match job.next_run {
            Some(at) => when(at),
            None => "app is stopped".to_string(),
        };
        let (last, mut ended) = match &job.last {
            Some(run) => (when(run.started_at), result(run)),
            None => ("never".to_string(), String::new()),
        };
        if job.waiting {
            ended = if ended.is_empty() {
                "a run was asked for".to_string()
            } else {
                format!("{ended}; a run was asked for")
            };
        }
        lines.push(
            format!(
                "  {:<name$}  {:<schedule$}  {:<16}  {:<16}  {}",
                job.name,
                written(job),
                next,
                last,
                ended
            )
            .trim_end()
            .to_string(),
        );
    }
    lines
}

/// The lines of the history of one job.
fn history(runs: &[JobRun]) -> Vec<String> {
    let mut lines = vec![format!(
        "  {:<19}  {:<7}  {:<9}  RESULT",
        "STARTED (UTC)", "RELEASE", "HOW"
    )];
    for run in runs {
        lines.push(format!(
            "  {:<19}  {:<7}  {:<9}  {}",
            run.started_at.format("%Y-%m-%d %H:%M:%S"),
            if run.release_version > 0 {
                format!("v{}", run.release_version)
            } else {
                "-".to_string()
            },
            if run.request.is_some() {
                "asked for"
            } else {
                "on time"
            },
            result(run)
        ));
    }
    lines
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let config = config::load_config()?;
    let app_id = config.require_id()?;
    let jobs: Vec<JobInfo> = client.get(&format!("/apps/{app_id}/jobs")).await?;
    if jobs.is_empty() {
        output::info(&format!("{} has no scheduled jobs.", config.name));
        if config.jobs.as_ref().is_some_and(|jobs| !jobs.is_empty()) {
            output::hint(
                "merkeb.toml describes some: they take effect with the next `merkeb deploy`.",
            );
        } else {
            output::hint(
                "Describe one in merkeb.toml and deploy. This runs every day at 03:00 UTC:",
            );
            println!();
            println!("    [jobs.cleanup]");
            println!("    schedule = \"0 3 * * *\"");
            println!("    command = \"node cleanup.js\"");
        }
        return Ok(());
    }
    for line in table(&jobs) {
        println!("{line}");
    }
    println!();
    output::hint(
        "`merkeb jobs run <name>` runs one now, `merkeb jobs runs <name>` shows how its last runs ended, and `merkeb logs` what they wrote.",
    );
    Ok(())
}

pub async fn run(name: String, no_wait: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let config = config::load_config()?;
    let app_id = config.require_id()?;
    let started: JobStarted = client
        .post_empty(&format!("/apps/{app_id}/jobs/{name}/run"))
        .await?;
    if no_wait {
        output::success(&format!(
            "The job '{name}' of {} was asked to run.",
            config.name
        ));
        output::hint(&format!(
            "`merkeb jobs runs {name}` shows how it ended, and `merkeb logs` what it wrote."
        ));
        return Ok(());
    }
    output::info(&format!(
        "Running the job '{name}' of {} on its server…",
        config.name
    ));
    let begun = Instant::now();
    let mut said_waiting = false;
    loop {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let runs: Vec<JobRun> = client
            .get(&format!("/apps/{app_id}/jobs/{name}/runs?limit=20"))
            .await?;
        if let Some(run) = runs.iter().find(|run| run.request == Some(started.request)) {
            if run.ok {
                output::success(&format!("The job '{name}' {}.", run.outcome));
                output::hint("`merkeb logs` shows what it wrote.");
                return Ok(());
            }
            bail!(
                "The job '{name}' did not end well: {}. `merkeb logs` shows what it wrote.",
                run.outcome
            );
        }
        if !said_waiting && begun.elapsed() > Duration::from_secs(20) {
            said_waiting = true;
            output::hint(
                "Still running, or its server has not answered yet. Ctrl+C stops waiting, not the job: `merkeb jobs runs` shows how it ended.",
            );
        }
    }
}

pub async fn runs(name: String, limit: i64) -> Result<()> {
    if !(1..=100).contains(&limit) {
        bail!("The last 100 runs of a job are kept: -n takes 1 to 100.");
    }
    let client = ApiClient::from_login()?;
    let config = config::load_config()?;
    let app_id = config.require_id()?;
    let runs: Vec<JobRun> = client
        .get(&format!("/apps/{app_id}/jobs/{name}/runs?limit={limit}"))
        .await?;
    if runs.is_empty() {
        output::info(&format!(
            "The job '{name}' of {} has not run yet.",
            config.name
        ));
        output::hint(&format!("`merkeb jobs run {name}` runs it now."));
        return Ok(());
    }
    for line in history(&runs) {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn at(text: &str) -> DateTime<Utc> {
        format!("{text}:00Z").parse().unwrap()
    }

    fn ended(ok: bool, outcome: &str, request: Option<Uuid>) -> JobRun {
        JobRun {
            id: 1,
            job: "cleanup".to_string(),
            started_at: at("2030-01-02T03:00"),
            finished_at: at("2030-01-02T03:01"),
            ok,
            outcome: outcome.to_string(),
            release_version: 4,
            request,
        }
    }

    #[test]
    fn the_list_says_when_each_job_runs_and_how_it_last_ended() {
        let job = |name: &str, schedule: &str| JobInfo {
            name: name.to_string(),
            schedule: schedule.to_string(),
            timezone: None,
            command: "x".to_string(),
            timeout: 3600,
            next_run: Some(at("2030-01-03T03:00")),
            last: None,
            waiting: false,
        };
        let mut failed = job("send-reminders", "*/15 9-17 * * 1-5");
        failed.last = Some(ended(false, "exit code 1", None));
        failed.waiting = true;
        let mut fine = job("cleanup", "0 3 * * *");
        fine.last = Some(ended(true, "finished in 7 s", None));
        let mut stopped = job("mail", "@hourly");
        stopped.next_run = None;
        let mut asked = job("new", "@daily");
        asked.waiting = true;
        // With a time zone among them, each schedule says its own.
        let mut zoned = job("report", "0 9 * * *");
        zoned.timezone = Some("Africa/Addis_Ababa".to_string());
        assert_eq!(
            table(&[zoned, job("cleanup", "0 3 * * *")]),
            [
                "  NAME     SCHEDULE                        NEXT RUN (UTC)    LAST RUN (UTC)    RESULT",
                "  report   0 9 * * * (Africa/Addis_Ababa)  2030-01-03 03:00  never",
                "  cleanup  0 3 * * * (UTC)                 2030-01-03 03:00  never",
            ]
        );
        assert_eq!(
            table(&[fine, failed, stopped, asked]),
            [
                "  NAME            SCHEDULE (UTC)     NEXT RUN (UTC)    LAST RUN (UTC)    RESULT",
                "  cleanup         0 3 * * *          2030-01-03 03:00  2030-01-02 03:00  finished in 7 s",
                "  send-reminders  */15 9-17 * * 1-5  2030-01-03 03:00  2030-01-02 03:00  failed: exit code 1; a run was asked for",
                "  mail            @hourly            app is stopped    never",
                "  new             @daily             2030-01-03 03:00  never             a run was asked for",
            ]
        );
    }

    #[test]
    fn the_history_says_how_each_run_came_about_and_ended() {
        let mut never = ended(
            false,
            "not started: the app is not running",
            Some(Uuid::nil()),
        );
        never.release_version = 0;
        assert_eq!(
            history(&[
                ended(true, "finished in 7 s", None),
                ended(false, "exit code 1", Some(Uuid::nil())),
                ended(false, "stopped after 1 h 0 min without finishing", None),
                never,
            ]),
            [
                "  STARTED (UTC)        RELEASE  HOW        RESULT",
                "  2030-01-02 03:00:00  v4       on time    finished in 7 s",
                "  2030-01-02 03:00:00  v4       asked for  failed: exit code 1",
                "  2030-01-02 03:00:00  v4       on time    stopped after 1 h 0 min without finishing",
                "  2030-01-02 03:00:00  -        asked for  not started: the app is not running",
            ]
        );
    }
}
