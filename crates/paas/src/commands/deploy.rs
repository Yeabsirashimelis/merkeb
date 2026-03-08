use crate::config::{self, write_app_id};
use crate::http_client::AuthClient;
use crate::output;
use shared::Application;
use uuid::Uuid;

/// Resolve agent name to agent_id by looking up the agent
async fn resolve_agent_id(client: &AuthClient, agent_name: &str) -> Option<Uuid> {
    // Try parsing as UUID first
    if let Ok(uuid) = Uuid::parse_str(agent_name) {
        return Some(uuid);
    }

    // Otherwise look up by name
    let path = format!("/agents/{}", agent_name);
    if let Ok(res) = client.get(&path).await {
        if res.status().is_success() {
            if let Ok(body) = res.json::<serde_json::Value>().await {
                if let Some(id_str) = body["id"].as_str() {
                    return Uuid::parse_str(id_str).ok();
                }
            }
        }
    }

    None
}

pub async fn deploy_project(agent: Option<String>) -> anyhow::Result<()> {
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

    if let Some(existing_id) = app_data.id {
        output::print_already_deployed(&existing_id.to_string());
        return Ok(());
    }

    // Resolve agent name to ID if specified
    let agent_id = if let Some(ref agent_name) = agent {
        if agent_name == "local" {
            None // Use local agent (agent_id = None)
        } else {
            match resolve_agent_id(&client, agent_name).await {
                Some(id) => {
                    output::info(&format!("Deploying to agent '{}'", agent_name));
                    Some(id)
                }
                None => {
                    output::error(&format!("Agent '{}' not found", agent_name));
                    output::hint("List available agents with `paas agents`");
                    return Ok(());
                }
            }
        }
    } else {
        None // Use local agent by default
    };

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
        agent_id,
    };

    let res = client.post("/apps", &request_payload).await?;

    if res.status().is_success() {
        let body: serde_json::Value = res.json().await?;
        let application_id: Uuid = body["id"].as_str().unwrap_or_default().parse()?;

        output::success("Project deployed successfully.");
        output::info("Waiting for application to start…");
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        let status_path = format!("/apps/{}/status", application_id);
        if let Ok(status_res) = client.get(&status_path).await {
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
    } else if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Check your API token.");
        output::hint("Run `paas login --token <your-token>` to authenticate.");
    } else {
        output::error(&format!("Deployment failed with status: {}", res.status()));
    }

    Ok(())
}
