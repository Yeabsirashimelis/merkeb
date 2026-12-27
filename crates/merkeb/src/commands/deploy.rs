use crate::api::{ApiClient, is_not_found};
use crate::config::{self, MerkebConfig};
use crate::output;
use crate::pack;
use anyhow::{Context, Result, bail};
use shared::{AppInfo, AppStatus, CreateApp, DesiredState, LogEntry};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How long `merkeb deploy` waits for the app to come up. Builds can be slow.
const WAIT_LIMIT: Duration = Duration::from_secs(20 * 60);

/// Create the app on the server the first time this project is deployed.
async fn ensure_app(
    client: &ApiClient,
    config: &mut MerkebConfig,
    server: Option<String>,
    no_domain: bool,
) -> Result<Uuid> {
    if let Some(id) = config.id {
        match client.get::<AppInfo>(&format!("/apps/{id}")).await {
            Ok(app) => {
                if let Some(wanted) = &server
                    && app.server.as_deref() != Some(wanted.as_str())
                {
                    bail!(
                        "This app already runs on '{}'. To move it, run `merkeb delete` and deploy again with --server {wanted}.",
                        app.server.as_deref().unwrap_or("no server")
                    );
                }
                return Ok(id);
            }
            Err(e) if is_not_found(&e) => {
                output::warn(
                    "The app recorded in merkeb.toml no longer exists on the server. Creating it again.",
                );
                config.id = None;
            }
            Err(e) => return Err(e),
        }
    }

    let request = CreateApp {
        name: config.name.clone(),
        server: server.or_else(|| config.server.clone()),
        auto_domain: no_domain.then_some(false),
    };
    let app: AppInfo = client.post("/apps", &request).await?;

    config.id = Some(app.id);
    config.server = app.server.clone();
    config::save_config(config)
        .context("The app was created but merkeb.toml could not be updated")?;

    output::success(&format!(
        "Created app '{}' on server '{}'",
        app.name,
        app.server.as_deref().unwrap_or("?")
    ));
    Ok(app.id)
}

/// Id of the newest log line, so only lines from this deploy are shown.
async fn last_log_id(client: &ApiClient, app_id: Uuid) -> i64 {
    client
        .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?limit=1"))
        .await
        .ok()
        .and_then(|logs| logs.last().map(|l| l.id))
        .unwrap_or(0)
}

/// Print output as it arrives and return once the app is up or has failed.
pub async fn wait_until_running(
    client: &ApiClient,
    app_id: Uuid,
    mut after: i64,
) -> Result<AppInfo> {
    let started = Instant::now();

    loop {
        tokio::time::sleep(Duration::from_millis(800)).await;

        if let Ok(lines) = client
            .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?after={after}&limit=500"))
            .await
        {
            for line in &lines {
                output::print_log(line);
                after = line.id;
            }
        }

        let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;

        if !app.server_online {
            output::warn(&format!(
                "Server '{}' is offline. The app will start when it comes back.",
                app.server.as_deref().unwrap_or("?")
            ));
            return Ok(app);
        }

        match app.status {
            AppStatus::RUNNING => return Ok(app),
            AppStatus::FAILED | AppStatus::CRASHED => {
                bail!(
                    "The app did not start: {}\n  See the output above, or run `merkeb logs`.",
                    app.message.as_deref().unwrap_or("no details")
                );
            }
            AppStatus::STOPPED if app.desired == DesiredState::Running => {
                bail!(
                    "The app exited right after starting ({}).\n  A server process should keep running. Check `command` in merkeb.toml.",
                    app.message.as_deref().unwrap_or("no details")
                );
            }
            _ => {}
        }

        if started.elapsed() > WAIT_LIMIT {
            bail!(
                "Still not running after {} minutes (last status: {}). The deploy continues on the server; check `merkeb status`.",
                WAIT_LIMIT.as_secs() / 60,
                app.status
            );
        }
    }
}

/// A server from before ports could be chosen for the app refuses port 0.
fn explain_old_server(error: anyhow::Error) -> anyhow::Error {
    if error.to_string().contains("`port` must be between") {
        error.context(
            "This server runs an older merkeb that needs a port. Upgrade it with `merkeb server upgrade user@host`, or add `port = 3000` to merkeb.toml",
        )
    } else {
        error
    }
}

pub fn print_running(app: &AppInfo) {
    output::success(&format!(
        "{} is running (release v{})",
        app.name,
        app.release.unwrap_or(0)
    ));
    if let Some(port) = app.port {
        output::hint(&format!(
            "Listening on port {port} on server '{}'",
            app.server.as_deref().unwrap_or("?")
        ));
    }
    for domain in &app.domains {
        output::hint(&format!("https://{domain}"));
    }
}

pub async fn deploy_project(server: Option<String>, no_wait: bool, no_domain: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let mut config = config::load_config()?;
    let app_id = ensure_app(&client, &mut config, server, no_domain).await?;

    output::info(&format!("Packing {}…", config.name));
    let dir = std::env::current_dir()?;
    let archive = tokio::task::spawn_blocking(move || pack::pack_project(&dir))
        .await
        .context("packing failed")??;
    let size_kb = archive.bytes.len() / 1024;

    let release: serde_json::Value = client
        .post(
            &format!("/apps/{app_id}/releases"),
            &config.release_config(),
        )
        .await
        .map_err(explain_old_server)?;
    let release_id = release["id"]
        .as_str()
        .context("The server did not return a release id")?;
    let version = release["version"].as_i64().unwrap_or(0);

    let after = last_log_id(&client, app_id).await;

    output::info(&format!(
        "Uploading release v{version} ({} files, {size_kb} KB)…",
        archive.files
    ));
    let _: AppInfo = client
        .put_bytes(
            &format!("/apps/{app_id}/releases/{release_id}/artifact"),
            archive.bytes,
        )
        .await?;

    if no_wait {
        output::success(&format!("Release v{version} uploaded."));
        output::hint("Check progress with `merkeb status` or `merkeb logs -f`.");
        return Ok(());
    }

    output::info("Waiting for the app to start…");
    let app = wait_until_running(&client, app_id, after).await?;
    if app.status == AppStatus::RUNNING {
        print_running(&app);
    }
    Ok(())
}
