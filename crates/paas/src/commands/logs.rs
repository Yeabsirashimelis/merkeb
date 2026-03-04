use crate::config;
use crate::http_client::AuthClient;
use crate::output;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct AppLog {
    pub stream: String,
    pub message: String,
    pub created_at: String,
}

pub async fn show_logs(follow: bool) -> anyhow::Result<()> {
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
            output::warn("App not deployed yet.");
            output::hint("Use `paas deploy` first.");
            return Ok(());
        }
    };

    output::info(&format!("Fetching logs for {}…", app_data.name));

    if follow {
        let initial_logs = fetch_logs(&client, &app_id, 100).await.unwrap_or_default();
        let mut last_timestamp = if initial_logs.is_empty() {
            chrono::Utc::now().to_rfc3339()
        } else {
            for log in &initial_logs {
                output::print_log_line(&log.stream, &log.created_at, &log.message);
            }
            initial_logs.last().unwrap().created_at.clone()
        };

        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
            match fetch_logs_since(&client, &app_id, &last_timestamp).await {
                Ok(logs) => {
                    if !logs.is_empty() {
                        for log in &logs {
                            output::print_log_line(&log.stream, &log.created_at, &log.message);
                        }
                        last_timestamp = logs.last().unwrap().created_at.clone();
                    }
                }
                Err(e) => output::error(&format!("Error fetching logs: {}", e)),
            }
        }
    } else {
        match fetch_logs(&client, &app_id, 100).await {
            Ok(logs) => {
                if logs.is_empty() {
                    output::info("No logs yet.");
                } else {
                    for log in &logs {
                        output::print_log_line(&log.stream, &log.created_at, &log.message);
                    }
                }
            }
            Err(e) => output::error(&format!("Error fetching logs: {}", e)),
        }
    }

    Ok(())
}

async fn fetch_logs(client: &AuthClient, app_id: &Uuid, limit: i64) -> anyhow::Result<Vec<AppLog>> {
    let path = format!("/apps/{}/logs?limit={}", app_id, limit);
    let res = client.get(&path).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        anyhow::bail!("Authentication failed. Run `paas login --token <your-token>`");
    }

    let logs: Vec<AppLog> = res.json().await?;
    Ok(logs)
}

async fn fetch_logs_since(client: &AuthClient, app_id: &Uuid, since: &str) -> anyhow::Result<Vec<AppLog>> {
    let since_encoded = urlencoding::encode(since);
    let path = format!("/apps/{}/logs?since={}", app_id, since_encoded);
    let res = client.get(&path).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        anyhow::bail!("Authentication failed. Run `paas login --token <your-token>`");
    }

    let logs: Vec<AppLog> = res.json().await?;
    Ok(logs)
}
