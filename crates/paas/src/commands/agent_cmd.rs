use crate::http_client::AuthClient;
use crate::output;

/// Create an API key for a new agent
pub async fn create_agent_key(name: &str) -> anyhow::Result<()> {
    let client = match AuthClient::new() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let body = serde_json::json!({ "name": name });
    let res = client.post("/agents/create-key", &body).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Please login first.");
        output::hint("Run `paas login -u <username> -p <password>`");
        return Ok(());
    }

    if res.status() == reqwest::StatusCode::CONFLICT {
        output::error(&format!("Agent '{}' already exists.", name));
        return Ok(());
    }

    if !res.status().is_success() {
        let body = res.text().await?;
        output::error(&format!("Failed to create agent key: {}", body));
        return Ok(());
    }

    let info: serde_json::Value = res.json().await?;
    let api_key = info["api_key"].as_str().unwrap_or("");

    output::success(&format!("API key created for agent '{}'", name));
    println!();
    println!("API Key: {}", api_key);
    println!();
    output::warn("Save this key! It cannot be retrieved later.");
    output::hint("Add this key to your agent's agent.toml config file.");

    Ok(())
}

/// List all agents
pub async fn list_agents() -> anyhow::Result<()> {
    let client = match AuthClient::new() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let res = client.get("/agents").await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Please login first.");
        output::hint("Run `paas login -u <username> -p <password>`");
        return Ok(());
    }

    if !res.status().is_success() {
        output::error(&format!("Failed to fetch agents: {}", res.status()));
        return Ok(());
    }

    let agents: Vec<serde_json::Value> = res.json().await?;

    if agents.is_empty() {
        output::info("No agents registered.");
        output::hint("Create an agent with `paas agent create-key --name <name>`");
        return Ok(());
    }

    println!("\x1b[1mAgents\x1b[0m");
    println!("\x1b[2m{}\x1b[0m", "─".repeat(70));
    println!(
        "  {:<15} {:<12} {:<25} {:<10}",
        "NAME", "STATUS", "HOST", "PORT"
    );
    println!("\x1b[2m{}\x1b[0m", "─".repeat(70));

    for agent in agents {
        let name = agent["name"].as_str().unwrap_or("unknown");
        let status = agent["status"].as_str().unwrap_or("unknown");
        let host = agent["host"].as_str().unwrap_or("unknown");
        let port = agent["port"].as_i64().unwrap_or(0);

        let status_colored = match status {
            "ONLINE" => format!("\x1b[32m{}\x1b[0m", status),
            "OFFLINE" => format!("\x1b[33m{}\x1b[0m", status),
            "UNHEALTHY" => format!("\x1b[31m{}\x1b[0m", status),
            _ => status.to_string(),
        };

        println!(
            "  {:<15} {:<21} {:<25} {:<10}",
            name, status_colored, host, port
        );
    }

    println!("\x1b[2m{}\x1b[0m", "─".repeat(70));

    Ok(())
}

/// Show agent details
pub async fn show_agent(name_or_id: &str) -> anyhow::Result<()> {
    let client = match AuthClient::new() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let path = format!("/agents/{}", name_or_id);
    let res = client.get(&path).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Please login first.");
        output::hint("Run `paas login -u <username> -p <password>`");
        return Ok(());
    }

    if res.status() == reqwest::StatusCode::NOT_FOUND {
        output::error(&format!("Agent '{}' not found.", name_or_id));
        return Ok(());
    }

    if !res.status().is_success() {
        output::error(&format!("Failed to fetch agent: {}", res.status()));
        return Ok(());
    }

    let agent: serde_json::Value = res.json().await?;

    println!("\x1b[1mAgent details\x1b[0m");
    println!("\x1b[2m{}\x1b[0m", "─".repeat(40));
    print_kv("Name", agent["name"].as_str().unwrap_or("unknown"));
    print_kv("ID", agent["id"].as_str().unwrap_or("unknown"));
    print_kv("Host", agent["host"].as_str().unwrap_or("unknown"));
    print_kv(
        "Port",
        &agent["port"].as_i64().unwrap_or(0).to_string(),
    );

    let status = agent["status"].as_str().unwrap_or("unknown");
    let status_colored = match status {
        "ONLINE" => format!("\x1b[32m\x1b[1m{}\x1b[0m", status),
        "OFFLINE" => format!("\x1b[33m\x1b[1m{}\x1b[0m", status),
        "UNHEALTHY" => format!("\x1b[31m\x1b[1m{}\x1b[0m", status),
        _ => status.to_string(),
    };
    print_kv("Status", &status_colored);

    if let Some(heartbeat) = agent["last_heartbeat"].as_str() {
        print_kv("Last heartbeat", heartbeat);
    }

    if let Some(created) = agent["created_at"].as_str() {
        print_kv("Created", created);
    }

    if let Some(caps) = agent["capabilities"].as_object() {
        println!("  \x1b[1m{:<12}\x1b[0m", "Capabilities");
        for (k, v) in caps {
            println!("    {}: {}", k, v);
        }
    }

    println!("\x1b[2m{}\x1b[0m", "─".repeat(40));

    Ok(())
}

/// Remove an agent
pub async fn remove_agent(name_or_id: &str) -> anyhow::Result<()> {
    let client = match AuthClient::new() {
        Ok(c) => c,
        Err(e) => {
            output::error(&e.to_string());
            return Ok(());
        }
    };

    let path = format!("/agents/{}", name_or_id);
    let res = client.delete(&path).await?;

    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Authentication failed. Please login first.");
        output::hint("Run `paas login -u <username> -p <password>`");
        return Ok(());
    }

    if res.status() == reqwest::StatusCode::NOT_FOUND {
        output::error(&format!("Agent '{}' not found.", name_or_id));
        return Ok(());
    }

    if !res.status().is_success() {
        output::error(&format!("Failed to remove agent: {}", res.status()));
        return Ok(());
    }

    output::success(&format!("Agent '{}' removed.", name_or_id));

    Ok(())
}

fn print_kv(key: &str, value: &str) {
    println!("  \x1b[1m{:<12}\x1b[0m {}", key, value);
}
