use crate::config::{self, write_app_id};
use crate::output;
use reqwest::Client;
use shared::Application;
use uuid::Uuid;

pub async fn deploy_project() -> anyhow::Result<()> {
    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    if let Some(existing_id) = app_data.id {
        output::print_already_deployed(&existing_id.to_string());
        return Ok(());
    }

    output::info(&format!(
        "Deploying {} using `{}`",
        app_data.name, app_data.command
    ));

    let current_dir = std::env::current_dir()?.to_string_lossy().to_string();
    let port = app_data.port_or_default();
    let name = app_data.name.clone();

    let request_payload = Application {
        name: app_data.name,
        command: app_data.command,
        port,
        status: shared::AppStatus::PENDING,
        id: None,
        working_dir: current_dir,
        pid: None,
        env_vars: app_data
            .env
            .map(|e| serde_json::to_value(e).unwrap_or(serde_json::json!({}))),
    };

    let client = Client::new();
    let url = "http://127.0.0.1:8080/apps";

    let res = client.post(url).json(&request_payload).send().await?;

    if res.status().is_success() {
        let body: serde_json::Value = res.json().await?;
        let application_id: Uuid = body["id"].as_str().unwrap_or_default().parse()?;

        output::success("Project deployed successfully.");
        output::info("Waiting for application to start…");
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        let status_url = format!("http://127.0.0.1:8080/apps/{}/status", application_id);
        if let Ok(status_res) = Client::new().get(&status_url).send().await {
            if let Ok(status_body) = status_res.json::<serde_json::Value>().await {
                let status = status_body["status"].as_str().unwrap_or("UNKNOWN");
                if status == "STOPPED" || status == "CRASHED" {
                    output::error("Application failed to start!");
                    output::hint("Check logs with `paas logs`");
                    output::hint("App ID not saved to paas.toml since it failed to start.");
                } else {
                    write_app_id(application_id)?;
                    let running_port = status_body["port"].as_i64().unwrap_or(0);
                    output::print_running(running_port, &name);
                }
            }
        }
    } else if res.status() == reqwest::StatusCode::CONFLICT {
        let body = res.text().await.unwrap_or_default();
        output::error(&format!("Deployment failed: {}", body));
        output::hint("Change the port in paas.toml and try again.");
    } else {
        output::error(&format!("Deployment failed with status: {}", res.status()));
    }

    Ok(())
}
