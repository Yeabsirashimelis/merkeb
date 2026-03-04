use crate::config;
use crate::http_client::AuthClient;
use crate::output;

pub async fn check_status() -> anyhow::Result<()> {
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

    let path = format!("/apps/{}/status", app_id);
    let res = client.get(&path).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Check your API token.");
        output::hint("Run `paas login --token <your-token>` to authenticate.");
        return Ok(());
    }

    if !res.status().is_success() {
        output::error(&format!("Failed to fetch status: {}", res.status()));
        return Ok(());
    }

    let info: serde_json::Value = res.json().await?;

    output::print_status_table(
        info["name"].as_str().unwrap_or("unknown"),
        info["id"].as_str().unwrap_or("unknown"),
        info["status"].as_str().unwrap_or("unknown"),
        info["pid"].as_i64(),
        info["port"].as_i64().unwrap_or(0),
        info["command"].as_str().unwrap_or("unknown"),
    );

    Ok(())
}
