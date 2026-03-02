use crate::config;
use reqwest::Client;

pub async fn redeploy_project() -> anyhow::Result<()> {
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
            println!("Project not deployed yet. Use `paas deploy` first.");
            return Ok(());
        }
    };

    let port = app_data.port_or_default();

    println!("Redeploying app with id: {}", app_id);

    let client = Client::new();
    let url = format!("http://127.0.0.1:8080/apps/{}/redeploy", app_id);

    let res = client
        .post(&url)
        .json(&serde_json::json!({ "port": port }))
        .send()
        .await?;

    if res.status().is_success() {
        println!("Application successfully redeployed.");
        println!("Starting application...");

        tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

        let client2 = Client::new();
        let status_url = format!("http://127.0.0.1:8080/apps/{}/status", app_id);
        if let Ok(status_res) = client2.get(&status_url).send().await {
            if let Ok(status_body) = status_res.json::<serde_json::Value>().await {
                let status = status_body["status"].as_str().unwrap_or("UNKNOWN");
                if status == "STOPPED" || status == "CRASHED" {
                    eprintln!("Application failed to start! Check logs with `paas logs`");
                } else {
                    let port = status_body["port"].as_i64().unwrap_or(0);
                    if port > 0 {
                        println!("Application is running on port {}", port);
                        println!("Local: http://localhost:{}", port);
                    } else {
                        println!("Application is running. Port not yet detected.");
                        println!("Check `paas logs` for the actual port.");
                    }
                }
            }
        }
    } else {
        eprintln!("Redeploy failed with status: {}", res.status());
    }

    Ok(())
}
