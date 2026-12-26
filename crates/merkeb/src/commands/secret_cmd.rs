use crate::api::ApiClient;
use crate::commands::deploy::{print_running, wait_until_running};
use crate::config;
use crate::output;
use anyhow::{Context, Result, bail};
use shared::{AppStatus, LogEntry, SecretChange, SecretInfo, SecretValue};
use uuid::Uuid;

async fn newest_log(client: &ApiClient, app_id: Uuid) -> i64 {
    client
        .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?limit=1"))
        .await
        .ok()
        .and_then(|logs| logs.last().map(|l| l.id))
        .unwrap_or(0)
}

/// After a change: follow the restart, or say why there was none.
async fn finish(
    client: &ApiClient,
    app_id: Uuid,
    change: SecretChange,
    no_restart: bool,
    after: i64,
) -> Result<()> {
    if change.restarted {
        output::info("Restarting the app to apply the change…");
        let app = wait_until_running(client, app_id, after).await?;
        if app.status == AppStatus::RUNNING {
            print_running(&app);
        }
    } else if no_restart {
        output::hint("Not restarted. Run `merkeb restart` to apply the change.");
    } else {
        output::hint("The app is not running; the secret applies the next time it starts.");
    }
    Ok(())
}

/// `merkeb secret set NAME=VALUE`, or `merkeb secret set NAME` to be asked for
/// the value without it appearing on screen or in shell history.
pub async fn set(assignment: String, no_restart: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let (name, value) = match assignment.split_once('=') {
        Some((name, value)) => (name.trim().to_string(), value.to_string()),
        None => {
            let name = assignment.trim().to_string();
            let value = match std::env::var("MERKEB_SECRET_VALUE") {
                Ok(value) => value,
                Err(_) => rpassword::prompt_password(format!("Value for {name}: "))
                    .context("Could not read the value. Use NAME=VALUE instead.")?,
            };
            (name, value)
        }
    };
    if name.is_empty() {
        bail!("Use NAME=VALUE, or just NAME to be asked for the value.");
    }

    let after = newest_log(&client, app_id).await;
    let change: SecretChange = client
        .put(
            &format!("/apps/{app_id}/secrets/{name}?restart={}", !no_restart),
            &SecretValue { value },
        )
        .await?;
    output::success(&format!("Secret {name} saved (encrypted on the server)."));
    finish(&client, app_id, change, no_restart, after).await
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let secrets: Vec<SecretInfo> = client.get(&format!("/apps/{app_id}/secrets")).await?;
    if secrets.is_empty() {
        output::info("No secrets set.");
        output::hint("Add one with `merkeb secret set NAME=VALUE`.");
        return Ok(());
    }
    for secret in secrets {
        println!(
            "  {:<32} set {}",
            secret.name,
            secret
                .updated_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
        );
    }
    output::hint("Values are never shown. Set a secret again to change it.");
    Ok(())
}

pub async fn remove(name: String, no_restart: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let after = newest_log(&client, app_id).await;
    let change: SecretChange = client
        .delete_json(&format!(
            "/apps/{app_id}/secrets/{name}?restart={}",
            !no_restart
        ))
        .await?;
    output::success(&format!("Secret {name} removed."));
    finish(&client, app_id, change, no_restart, after).await
}
