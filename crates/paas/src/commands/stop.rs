use crate::config;
use reqwest::{Client, StatusCode};
use shared::{AppStatus, Application, PatchApplication};

pub async fn stop_application() -> anyhow::Result<()> {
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

    println!("Fetching application from server...");

    let client = Client::new();
    let url = format!("http://127.0.0.1:8080/apps/{}", app_id);

    let res = match client.get(&url).send().await {
        Result::Ok(res) => res,
        Result::Err(_) => {
            eprintln!("Cannot connect to server");
            return Ok(());
        }
    };

    match res.status() {
        StatusCode::NOT_FOUND => {
            eprintln!("Application not found on server");
            return Ok(());
        }
        StatusCode::INTERNAL_SERVER_ERROR => {
            eprintln!("Server error");
            return Ok(());
        }
        s if !s.is_success() => {
            eprintln!("Failed to fetch application: {}", s);
            return Ok(());
        }
        _ => {}
    }

    let application_infos: Application = res.json().await?;

    match application_infos.status {
        AppStatus::STOPPED => {
            println!("Application already stopped.");
            return Ok(());
        }
        AppStatus::RUNNING | AppStatus::PENDING => {
            println!("Stopping application...");

            let request_payload = PatchApplication {
                status: Option::Some(AppStatus::STOPPED),
                name: None,
                command: None,
                port: None,
                working_dir: None,
                pid: None,
                env_vars: None,
            };

            let res = match client.patch(&url).json(&request_payload).send().await {
                Result::Ok(res) => res,
                Result::Err(_) => {
                    eprintln!("Cannot connect to server");
                    return Ok(());
                }
            };

            match res.status() {
                StatusCode::OK => {
                    println!("Application stopped successfully.");
                    println!("Run `paas redeploy` to start it again.");
                }
                StatusCode::NOT_FOUND => eprintln!("Application not found on server."),
                StatusCode::INTERNAL_SERVER_ERROR => eprintln!("Server error."),
                s => eprintln!("Failed to stop application: {}", s),
            }
        }
        _ => {
            println!("Application is not running.");
        }
    }

    Ok(())
}
