use crate::config;
use crate::output;
use crate::remote::{load_remote_config, SshConnection};

/// Deploy project to remote server
pub async fn deploy_remote() -> anyhow::Result<()> {
    // Load remote config
    let remote_config = load_remote_config()?;
    if !remote_config.is_configured() {
        output::error("No remote server configured.");
        output::hint("Run `paas remote add` to configure a server.");
        return Ok(());
    }

    // Load project config
    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    output::info(&format!("Connecting to remote server..."));

    // Connect to remote server
    let conn = match SshConnection::connect(&remote_config) {
        Ok(c) => c,
        Err(e) => {
            output::error(&format!("Failed to connect: {}", e));
            return Ok(());
        }
    };
    output::success("Connected!");

    // Check if paasd is running
    match conn.check_paasd() {
        Ok(true) => {}
        Ok(false) => {
            output::error("paasd is not running on remote server.");
            output::hint("SSH into your server and start paasd first.");
            return Ok(());
        }
        Err(e) => {
            output::warn(&format!("Could not verify paasd: {}", e));
        }
    }

    // Upload files
    let current_dir = std::env::current_dir()?;
    let app_name = &app_data.name;
    let remote_app_path = conn.app_path(app_name);

    output::info(&format!("Uploading files to {}...", remote_app_path));

    match conn.upload_directory(&current_dir, &remote_app_path) {
        Ok(count) => {
            output::success(&format!("Uploaded {} files.", count));
        }
        Err(e) => {
            output::error(&format!("Failed to upload files: {}", e));
            return Ok(());
        }
    }

    // Call remote paasd to deploy
    output::info("Starting application on remote server...");

    // First, we need to get auth token from remote - user needs to register/login on remote
    output::warn("Note: You need to register/login on the remote server.");
    output::hint("SSH into the server and run: paas register/login");
    output::hint("Then the deploy will work via the remote paasd API.");

    // For now, create a simple deploy script on remote
    let deploy_script = format!(
        r#"cd {} && echo "App deployed to {}" "#,
        remote_app_path, remote_app_path
    );

    match conn.exec(&deploy_script) {
        Ok(out) => {
            if !out.is_empty() {
                println!("{}", out);
            }
        }
        Err(e) => {
            output::error(&format!("Deploy failed: {}", e));
            return Ok(());
        }
    }

    output::success("Files deployed to remote server!");
    output::info(&format!("Location: {}", remote_app_path));
    output::hint("To start the app, SSH into the server and run the app manually,");
    output::hint("or ensure paasd and agent are running and use the remote API.");

    Ok(())
}

/// Check status on remote server
pub async fn status_remote() -> anyhow::Result<()> {
    let remote_config = load_remote_config()?;
    if !remote_config.is_configured() {
        output::error("No remote server configured.");
        return Ok(());
    }

    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    output::info("Connecting to remote server...");
    let conn = match SshConnection::connect(&remote_config) {
        Ok(c) => c,
        Err(e) => {
            output::error(&format!("Failed to connect: {}", e));
            return Ok(());
        }
    };

    // Check if app directory exists
    let remote_app_path = conn.app_path(&app_data.name);
    let check_cmd = format!("test -d {} && echo 'exists' || echo 'not found'", remote_app_path);

    match conn.exec(&check_cmd) {
        Ok(out) => {
            if out.trim() == "exists" {
                output::success(&format!("App '{}' is deployed at {}", app_data.name, remote_app_path));

                // Check for running process
                let ps_cmd = format!("ps aux | grep -v grep | grep '{}' || echo 'not running'", app_data.name);
                if let Ok(ps_out) = conn.exec(&ps_cmd) {
                    if ps_out.trim() != "not running" {
                        output::success("Process appears to be running.");
                    } else {
                        output::warn("Process is not running.");
                    }
                }
            } else {
                output::warn(&format!("App '{}' not found on remote server.", app_data.name));
            }
        }
        Err(e) => {
            output::error(&format!("Failed to check status: {}", e));
        }
    }

    Ok(())
}

/// Stop app on remote server
pub async fn stop_remote() -> anyhow::Result<()> {
    let remote_config = load_remote_config()?;
    if !remote_config.is_configured() {
        output::error("No remote server configured.");
        return Ok(());
    }

    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    output::info("Connecting to remote server...");
    let conn = match SshConnection::connect(&remote_config) {
        Ok(c) => c,
        Err(e) => {
            output::error(&format!("Failed to connect: {}", e));
            return Ok(());
        }
    };

    // Try to kill the process
    let kill_cmd = format!("pkill -f '{}' && echo 'stopped' || echo 'not running'", app_data.name);

    match conn.exec(&kill_cmd) {
        Ok(out) => {
            if out.trim() == "stopped" {
                output::success("Application stopped.");
            } else {
                output::warn("Application was not running.");
            }
        }
        Err(e) => {
            output::error(&format!("Failed to stop: {}", e));
        }
    }

    Ok(())
}

/// Get logs from remote server
pub async fn logs_remote(_follow: bool) -> anyhow::Result<()> {
    let remote_config = load_remote_config()?;
    if !remote_config.is_configured() {
        output::error("No remote server configured.");
        return Ok(());
    }

    let app_data = match config::load_config() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    output::info("Connecting to remote server...");
    let conn = match SshConnection::connect(&remote_config) {
        Ok(c) => c,
        Err(e) => {
            output::error(&format!("Failed to connect: {}", e));
            return Ok(());
        }
    };

    // For now, just show what we can
    output::info("Fetching logs from remote...");
    output::hint("Note: Full log support requires paasd running on remote.");

    // Try to get logs from common locations
    let remote_app_path = conn.app_path(&app_data.name);
    let log_cmd = format!("cat {}/logs/*.log 2>/dev/null || echo 'No log files found'", remote_app_path);

    match conn.exec(&log_cmd) {
        Ok(out) => {
            println!("{}", out);
        }
        Err(e) => {
            output::error(&format!("Failed to get logs: {}", e));
        }
    }

    Ok(())
}

/// Redeploy on remote server
pub async fn redeploy_remote() -> anyhow::Result<()> {
    output::info("Redeploying to remote server...");

    // Stop first
    stop_remote().await?;

    // Then deploy
    deploy_remote().await?;

    Ok(())
}
