use crate::config;
use crate::output;
use reqwest::{Client, StatusCode};
use shared::{AppStatus, Application, PatchApplication};

pub async fn stop_application() -> anyhow::Result<()> {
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

    let client = Client::new();
    let url = format!("http://127.0.0.1:8080/apps/{}", app_id);

    let res = match client.get(&url).send().await {
        Ok(res) => res,
        Err(_) => {
            output::error("Cannot connect to server.");
            return Ok(());
        }
    };

    match res.status() {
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
            };

            let res = match client.patch(&url).json(&request_payload).send().await {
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
