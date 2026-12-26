use crate::api::ApiClient;
use crate::config;
use crate::output;
use anyhow::Result;
use shared::LogEntry;
use std::time::Duration;

pub async fn show_logs(follow: bool, lines: i64) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;

    let recent: Vec<LogEntry> = client
        .get(&format!(
            "/apps/{app_id}/logs?limit={}",
            lines.clamp(1, 5000)
        ))
        .await?;

    if recent.is_empty() && !follow {
        output::info("No output yet.");
        return Ok(());
    }

    let mut last = 0;
    for entry in &recent {
        output::print_log(entry);
        last = entry.id;
    }
    if !follow {
        return Ok(());
    }

    // Follow by asking for everything after the last line seen.
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        match client
            .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?after={last}&limit=1000"))
            .await
        {
            Ok(entries) => {
                for entry in &entries {
                    output::print_log(entry);
                    last = entry.id;
                }
            }
            Err(e) => {
                output::warn(&format!("{e:#} — retrying"));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}
