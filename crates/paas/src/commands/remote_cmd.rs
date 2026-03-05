use crate::output;
use crate::remote::{
    clear_remote_config, load_remote_config, remote_config_path, save_remote_config,
    RemoteConfig, SshConnection,
};

/// Add/update remote server configuration
pub fn remote_add(host: String, user: String, password: String, port: Option<u16>, deploy_path: Option<String>) -> anyhow::Result<()> {
    let config = RemoteConfig {
        host: Some(host.clone()),
        port,
        user: Some(user.clone()),
        password: Some(password),
        deploy_path,
    };

    // Test connection
    output::info(&format!("Testing connection to {}@{}...", user, host));

    match SshConnection::connect(&config) {
        Ok(conn) => {
            output::success("Connection successful!");

            // Check if paasd is running
            match conn.check_paasd() {
                Ok(true) => output::success("paasd is running on remote server."),
                Ok(false) => {
                    output::warn("paasd is not running on remote server.");
                    output::hint("Run `paas setup-server` to install paasd on the remote.");
                }
                Err(_) => {
                    output::warn("Could not check paasd status.");
                }
            }
        }
        Err(e) => {
            output::error(&format!("Connection failed: {}", e));
            output::hint("Check your host, username, and password.");
            return Ok(());
        }
    }

    save_remote_config(&config)?;
    output::success("Remote server configured.");

    if let Ok(path) = remote_config_path() {
        output::hint(&format!("Config saved to {}", path.display()));
    }

    Ok(())
}

/// Remove remote server configuration
pub fn remote_remove() -> anyhow::Result<()> {
    match clear_remote_config() {
        Ok(_) => output::success("Remote server configuration removed."),
        Err(e) => output::error(&format!("Failed to remove config: {}", e)),
    }
    Ok(())
}

/// Show current remote server configuration
pub fn remote_show() -> anyhow::Result<()> {
    let config = load_remote_config()?;

    if !config.is_configured() {
        output::warn("No remote server configured.");
        output::hint("Run `paas remote add` to configure a server.");
        return Ok(());
    }

    println!();
    println!("  \x1b[1mRemote Server Configuration\x1b[0m");
    println!("  ─────────────────────────────");
    println!("  \x1b[1mHost:\x1b[0m        {}", config.host.as_deref().unwrap_or("-"));
    println!("  \x1b[1mPort:\x1b[0m        {}", config.get_port());
    println!("  \x1b[1mUser:\x1b[0m        {}", config.user.as_deref().unwrap_or("-"));
    println!("  \x1b[1mPassword:\x1b[0m    ********");
    println!("  \x1b[1mDeploy Path:\x1b[0m {}", config.get_deploy_path());
    println!();

    // Test connection
    output::info("Testing connection...");
    match SshConnection::connect(&config) {
        Ok(conn) => {
            output::success("Connected!");
            match conn.check_paasd() {
                Ok(true) => output::success("paasd is running."),
                Ok(false) => output::warn("paasd is not running."),
                Err(_) => output::warn("Could not check paasd status."),
            }
        }
        Err(e) => output::error(&format!("Connection failed: {}", e)),
    }

    Ok(())
}

/// Setup paasd and agent on remote server
pub async fn setup_server() -> anyhow::Result<()> {
    let config = load_remote_config()?;

    if !config.is_configured() {
        output::error("No remote server configured.");
        output::hint("Run `paas remote add` first.");
        return Ok(());
    }

    output::info("Connecting to remote server...");
    let conn = SshConnection::connect(&config)?;
    output::success("Connected!");

    output::info("Installing dependencies...");

    // Install Rust and dependencies
    let commands = vec![
        "apt-get update",
        "apt-get install -y curl build-essential pkg-config libssl-dev postgresql postgresql-contrib",
        "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y",
        "source $HOME/.cargo/env",
    ];

    for cmd in commands {
        output::info(&format!("Running: {}", cmd));
        match conn.exec(cmd) {
            Ok(out) => {
                if !out.is_empty() {
                    println!("{}", out);
                }
            }
            Err(e) => {
                output::warn(&format!("Command failed: {}", e));
            }
        }
    }

    output::success("Server setup complete!");
    output::hint("You still need to:");
    output::hint("  1. Clone oxide-paas repo on the server");
    output::hint("  2. Build paasd and agent");
    output::hint("  3. Setup PostgreSQL database");
    output::hint("  4. Start paasd and agent");

    Ok(())
}
