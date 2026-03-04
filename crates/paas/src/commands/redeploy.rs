use crate::config;
use crate::http_client::AuthClient;
use crate::output;

pub async fn redeploy_project() -> anyhow::Result<()> {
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
            output::warn("Project not deployed yet.");
            output::hint("Run `paas deploy` first.");
            return Ok(());
        }
    };

    let port = app_data.port_or_default();
    let name = app_data.name.clone();

    output::info(&format!("Redeploying {} (id: {})…", app_data.name, app_id));

    let path = format!("/apps/{}/redeploy", app_id);
    let res = client.post(&path, &serde_json::json!({ "port": port })).await?;

    if res.status().is_success() {
        output::success("Application redeployed successfully.");
        output::info("Waiting for application to start…");
        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        let status_path = format!("/apps/{}/status", app_id);
        if let Ok(status_res) = client.get(&status_path).await {
            if let Ok(status_body) = status_res.json::<serde_json::Value>().await {
                let status = status_body["status"].as_str().unwrap_or("UNKNOWN");
                if status == "STOPPED" || status == "CRASHED" {
                    output::error("Application failed to start!");
                    output::hint("Check logs with `paas logs`");
                } else {
                    let running_port = status_body["port"].as_i64().unwrap_or(0);
                    output::print_running(running_port, &name);
                }
            }
        }
    } else if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Check your API token.");
        output::hint("Run `paas login --token <your-token>` to authenticate.");
    } else {
        output::error(&format!("Redeploy failed with status: {}", res.status()));
    }

    Ok(())
}
