use crate::config;
use reqwest::Client;

pub async fn check_status() -> anyhow::Result<()> {
    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}", e);
            return Ok(());
        }
    };

    let app_id = match app_data.id {
        Some(id) => id,
        None => {
            println!("Project not deployed.");
            println!("Run `paas deploy`");
            return Ok(());
        }
    };

    println!("Getting the status of your application (id: {})...", app_id);
    println!();

    let client = Client::new();
    let url = format!("http://127.0.0.1:8080/apps/{}/status", app_id);

    let res = client.get(&url).send().await?;

    if !res.status().is_success() {
        eprintln!("Failed to fetch status: {}", res.status());
        return Ok(());
    }

    let info: serde_json::Value = res.json().await?;

    println!(
        "Application: {}\nId: {}\nStatus: {}\nPID: {}\nPort: {}\nCommand: {}",
        info["name"].as_str().unwrap_or("unknown"),
        info["id"].as_str().unwrap_or("unknown"),
        info["status"].as_str().unwrap_or("unknown"),
        info["pid"]
            .as_i64()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "none".into()),
        info["port"].as_i64().unwrap_or(0),
        info["command"].as_str().unwrap_or("unknown"),
    );

    Ok(())
}
