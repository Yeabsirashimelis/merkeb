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

pub async fn remove(name: String, force: bool, yes: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    if force && !yes {
        use std::io::{IsTerminal, Write};
        if !std::io::stdin().is_terminal() {
            anyhow::bail!(
                "Removing a server with --force deletes the records of its apps and databases, and their backups. Pass --yes to go ahead."
            );
        }
        output::warn(&format!(
            "This forgets every app and database on '{name}' and deletes the backups of those databases. What runs on the machine itself is not touched."
        ));
        print!("  Type the server's name to go ahead: ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != name {
            output::info("Nothing was removed.");
            return Ok(());
        }
    }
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

/// `merkeb server grant <server> <user>`
pub async fn grant(server: String, user: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let _: serde_json::Value = client
        .put(
            &format!("/servers/{server}/access/{user}"),
            &serde_json::json!({}),
        )
        .await?;
    output::success(&format!("'{user}' may now deploy to '{server}'."));
    Ok(())
}

/// `merkeb server revoke <server> <user>`
pub async fn revoke(server: String, user: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    client
        .delete(&format!("/servers/{server}/access/{user}"))
        .await?;
    output::success(&format!("'{user}' may no longer deploy to '{server}'."));
    output::hint("The apps they already have there keep running and stay theirs.");
    Ok(())
}
