use crate::config;
use crate::http_client::AuthClient;
use crate::output;
use reqwest::StatusCode;
use shared::{AppStatus, Application, PatchApplication};

pub async fn stop_application() -> anyhow::Result<()> {
    let client = match AuthClient::new() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let app_id = match app_data.id {
        Some(id) => id,
        None => {
            output::warn("Project not deployed.");
            output::hint("Run `paas deploy`");
            return Ok(());
        }
    };

    let path = format!("/apps/{}", app_id);

    let res = match client.get(&path).await {
        Ok(res) => res,
        Err(_) => {
            output::error("Cannot connect to server.");
            return Ok(());
        }
    };

    match res.status() {
        StatusCode::UNAUTHORIZED => {
            output::error("Authentication failed. Check your API token.");
            output::hint("Run `paas login --token <your-token>` to authenticate.");
            return Ok(());
        }
        StatusCode::NOT_FOUND => {
            output::error("Application not found on server.");
            return Ok(());
        }
        StatusCode::INTERNAL_SERVER_ERROR => {
            output::error("Server error.");
            return Ok(());
        }
        s if !s.is_success() => {
            output::error(&format!("Failed to fetch application: {}", s));
            return Ok(());
        }
        _ => {}
    }

    let application_infos: Application = res.json().await?;

    match application_infos.status {
        AppStatus::STOPPED => {
            output::warn("Application is already stopped.");
            return Ok(());
        }
        AppStatus::RUNNING | AppStatus::PENDING => {
            output::info("Stopping application…");

            let request_payload = PatchApplication {
                status: Some(AppStatus::STOPPED),
                name: None,
                command: None,
                port: None,
                working_dir: None,
                pid: None,
                env_vars: None,
                agent_id: None,
            };

            let res = match client.patch(&path, &request_payload).await {
                Ok(res) => res,
                Err(_) => {
                    output::error("Cannot connect to server.");
                    return Ok(());
                }
            };

            match res.status() {
                StatusCode::OK => {
                    output::success("Application stopped successfully.");
                    output::hint("Run `paas redeploy` to start it again.");
                }
                StatusCode::UNAUTHORIZED => {
                    output::error("Authentication failed. Check your API token.");
                    output::hint("Run `paas login --token <your-token>` to authenticate.");
                }
                StatusCode::NOT_FOUND => output::error("Application not found on server."),
                StatusCode::INTERNAL_SERVER_ERROR => output::error("Server error."),
                s => output::error(&format!("Failed to stop application: {}", s)),
            }
        }
        _ => {
            output::warn("Application is not currently running.");
        }
    }

    Ok(())
}
