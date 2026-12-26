use crate::api::ApiClient;
use crate::output;
use anyhow::Result;
use shared::{CreateServer, ServerInfo, ServerKey};

/// Register a server and print the key for an agent that is set up by hand.
pub async fn create(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let key: ServerKey = client.post("/servers", &CreateServer { name }).await?;

    output::success(&format!("Server '{}' registered.", key.name));
    println!();
    println!("  API key: {}", key.api_key);
    println!();
    output::warn("This key is shown once. Store it now.");
    output::hint("Start the agent on that machine with:");
    output::hint(&format!(
        "  merkeb-agent --server {} --api-key {}",
        client.server(),
        key.api_key
    ));
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let servers: Vec<ServerInfo> = client.get("/servers").await?;
    output::print_servers(&servers);
    Ok(())
}

pub async fn remove(name: String, force: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let path = if force {
        format!("/servers/{name}?force=true")
    } else {
        format!("/servers/{name}")
    };
    client.delete(&path).await?;

    output::success(&format!("Server '{name}' removed."));
    output::hint("The agent on that machine can now be stopped and uninstalled.");
    Ok(())
}
