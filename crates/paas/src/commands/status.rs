use crate::config;
use crate::output;
use reqwest::Client;

pub async fn check_status() -> anyhow::Result<()> {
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
    let url = format!("http://127.0.0.1:8080/apps/{}/status", app_id);
    let res = client.get(&url).send().await?;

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
