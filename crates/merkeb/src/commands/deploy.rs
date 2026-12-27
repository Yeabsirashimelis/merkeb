use crate::api::{ApiClient, is_not_found};
use crate::commands::init;
use crate::config::{self, MerkebConfig};
use crate::output;
use crate::pack;
use anyhow::{Context, Result, bail};
use shared::{AppInfo, AppStatus, CreateApp, DesiredState, LogEntry, SecretChange, SecretValue};
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How long `merkeb deploy` waits for the app to come up. Builds can be slow.
const WAIT_LIMIT: Duration = Duration::from_secs(20 * 60);

pub struct DeployOptions {
    /// Server to deploy to, for the first deploy.
    pub server: Option<String>,
    pub no_wait: bool,
    pub no_domain: bool,
    /// Whether to store `.env` as secrets on the first deploy. `None` asks.
    pub import_env: Option<bool>,
}

/// Create the app on the server the first time this project is deployed.
/// Returns its id and whether it was created just now.
async fn ensure_app(
    client: &ApiClient,
    config: &mut MerkebConfig,
    server: Option<String>,
    no_domain: bool,
) -> Result<(Uuid, bool)> {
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
                return Ok((id, false));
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
    Ok((app.id, true))
}

/// Variables a local `.env` holds that the deployed app should get: all of
/// them except the port, which the server decides.
fn dotenv_variables(content: &str) -> Vec<(String, String)> {
    init::parse_dotenv(content)
        .into_iter()
        .filter(|(name, value)| name != shared::PORT_ENV && !value.is_empty())
        .collect()
}

/// On the first deploy, offer to store what is in `.env` on the server as
/// secrets. The file itself is never uploaded.
async fn import_dotenv(client: &ApiClient, app_id: Uuid, choice: Option<bool>) -> Result<()> {
    let Ok(content) = std::fs::read_to_string(".env") else {
        return Ok(());
    };
    let variables = dotenv_variables(&content);
    if variables.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();

    let import = match choice {
        Some(choice) => choice,
        None if std::io::stdin().is_terminal() => {
            output::info(&format!(
                "Found .env with {} variable(s): {}",
                names.len(),
                names.join(", ")
            ));
            print!("  Store them on the server as encrypted secrets? [Y/n] ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            !answer.trim().to_lowercase().starts_with('n')
        }
        None => false,
    };
    if !import {
        output::hint(
            ".env was left alone. Give the app what it needs with `merkeb secret set NAME=VALUE`.",
        );
        return Ok(());
    }

    let mut stored = 0;
    for (name, value) in &variables {
        let saved: Result<SecretChange> = client
            .put(
                &format!("/apps/{app_id}/secrets/{name}?restart=false"),
                &SecretValue {
                    value: value.clone(),
                },
            )
            .await;
        match saved {
            Ok(_) => stored += 1,
            Err(e) => output::warn(&format!("{name} was not stored: {e:#}")),
        }
    }
    output::success(&format!(
        "Stored {stored} variable(s) from .env as secrets. Change them with `merkeb secret set`."
    ));
    Ok(())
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

pub async fn deploy_project(options: DeployOptions) -> Result<()> {
    let client = ApiClient::from_login()?;
    // No merkeb.toml yet: work the project out and write one.
    let mut config = if config::config_exists() {
        config::load_config()?
    } else {
        let config = init::create_config()?;
        println!();
        config
    };
    let (app_id, created) =
        ensure_app(&client, &mut config, options.server, options.no_domain).await?;
    if created {
        import_dotenv(&client, app_id, options.import_env).await?;
    }
    let no_wait = options.no_wait;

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_and_blank_values_are_not_taken_from_dotenv() {
        let variables =
            dotenv_variables("PORT=3001\nDATABASE_URL=postgres://x\nEMPTY=\nKEY='abc'\n");
        assert_eq!(
            variables,
            vec![
                ("DATABASE_URL".to_string(), "postgres://x".to_string()),
                ("KEY".to_string(), "abc".to_string()),
            ]
        );
    }
}
