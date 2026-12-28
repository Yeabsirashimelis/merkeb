use crate::api::ApiClient;
use crate::commands::deploy::{print_running, wait_until_running};
use crate::config;
use crate::output;
use anyhow::{Result, bail};
use shared::{AppInfo, AppStatus, LogEntry, ReleaseInfo, RollbackRequest};
use std::io::{self, BufRead, Write};
use std::time::{Duration, Instant};
use uuid::Uuid;

pub async fn status() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;
    output::print_app(&app);
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let apps: Vec<AppInfo> = client.get("/apps").await?;
    output::print_apps(&apps);
    Ok(())
}

async fn newest_log(client: &ApiClient, app_id: Uuid) -> i64 {
    client
        .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?limit=1"))
        .await
        .ok()
        .and_then(|logs| logs.last().map(|l| l.id))
        .unwrap_or(0)
}

/// Start or restart: ask the server, then wait for the app to come up.
async fn run_again(action: &str, progress: &str) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;
    let after = newest_log(&client, app_id).await;

    output::info(progress);
    let _: AppInfo = client
        .post_empty(&format!("/apps/{app_id}/{action}"))
        .await?;

    let app = wait_until_running(&client, app_id, after).await?;
    if app.status == AppStatus::RUNNING {
        print_running(&app);
    }
    Ok(())
}

pub async fn start() -> Result<()> {
    run_again("start", "Starting…").await
}

pub async fn restart() -> Result<()> {
    run_again("restart", "Restarting…").await
}

pub async fn stop() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;
    if app.status == AppStatus::STOPPED && app.desired == shared::DesiredState::Stopped {
        output::warn(&format!("{} is already stopped.", app.name));
        return Ok(());
    }

    output::info("Stopping…");
    let _: AppInfo = client.post_empty(&format!("/apps/{app_id}/stop")).await?;

    // The agent confirms once the process is really gone.
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;

        if app.status == AppStatus::STOPPED {
            output::success(&format!("{} stopped.", app.name));
            output::hint("Run `merkeb start` to start it again.");
            return Ok(());
        }
        if !app.server_online {
            output::warn("The server is offline. The app will be stopped when it comes back.");
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!(
                "The app has not stopped yet (status: {}). Check `merkeb status`.",
                app.status
            );
        }
    }
}

fn confirm(question: &str) -> Result<bool> {
    print!("{question} [y/N] ");
    io::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

pub async fn delete(yes: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let mut config = config::load_config()?;
    let app_id = config.require_id()?;

    if !yes
        && !confirm(&format!(
            "Delete '{}' from the server, with its releases and logs?",
            config.name
        ))?
    {
        output::info("Nothing deleted.");
        return Ok(());
    }

    client.delete(&format!("/apps/{app_id}")).await?;

    config.id = None;
    config.server = None;
    config::save_config(&config)?;

    output::success(&format!("{} deleted.", config.name));
    output::hint("merkeb.toml is kept, so `merkeb deploy` creates it again.");
    Ok(())
}

pub async fn releases() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let releases: Vec<ReleaseInfo> = client.get(&format!("/apps/{app_id}/releases")).await?;
    output::print_releases(&releases);
    Ok(())
}

pub async fn rollback(version: Option<i64>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;
    let after = newest_log(&client, app_id).await;

    let app: AppInfo = client
        .post(
            &format!("/apps/{app_id}/rollback"),
            &RollbackRequest { version },
        )
        .await?;
    match app.release {
        Some(release) => output::info(&format!("Rolling back to release v{release}…")),
        None => output::info("Rolling back…"),
    }

    let app = wait_until_running(&client, app_id, after).await?;
    if app.status == AppStatus::RUNNING {
        print_running(&app);
        output::hint(
            "merkeb.toml was not changed. The next `merkeb deploy` uploads this directory again.",
        );
        output::hint(
            "A database is as the newer releases left it: going back does not undo their migrations. A copy is made before each release command runs; `merkeb db backups` lists them and `merkeb db restore` puts one back.",
        );
    }
    Ok(())
}
