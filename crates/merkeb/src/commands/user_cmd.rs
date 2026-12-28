use crate::api::ApiClient;
use crate::auth;
use crate::output;
use anyhow::Result;
use shared::{NewPassword, NewUser, UserInfo};
use std::io::{IsTerminal, Write};

pub async fn add(username: String, password: Option<String>, servers: Vec<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let password = auth::read_new_password(password, &format!("Password for {username}: "))?;

    let _: serde_json::Value = client
        .post(
            "/users",
            &NewUser {
                username: username.clone(),
                password,
                servers: servers.clone(),
            },
        )
        .await?;

    output::success(&format!("Account '{username}' created."));
    if servers.is_empty() {
        output::hint(&format!(
            "It may deploy to no server yet. Give it one with `merkeb server grant <server> {username}`."
        ));
    } else {
        output::hint(&format!("It may deploy to: {}.", servers.join(", ")));
    }
    output::hint(&format!(
        "They can log in with `merkeb login -u {username} --server {}`.",
        client.server()
    ));
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let users: Vec<UserInfo> = client.get("/users").await?;

    let width = users
        .iter()
        .map(|user| user.username.len())
        .max()
        .unwrap_or(8)
        .max(8);
    println!("  {:<width$}  {:<14} SERVERS", "USERNAME", "ROLE");
    for user in users {
        let (role, servers) = if user.is_admin {
            ("administrator", "all".to_string())
        } else if user.servers.is_empty() {
            ("user", "none".to_string())
        } else {
            ("user", user.servers.join(", "))
        };
        println!("  {:<width$}  {role:<14} {servers}", user.username);
    }
    Ok(())
}

/// `merkeb user password <name>` — an administrator sets a new password.
pub async fn password(username: String, password: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let password = auth::read_new_password(password, &format!("New password for {username}: "))?;
    let _: serde_json::Value = client
        .put(
            &format!("/users/{username}/password"),
            &NewPassword { password },
        )
        .await?;
    output::success(&format!(
        "'{username}' has a new password. Their logins everywhere have ended."
    ));
    Ok(())
}

pub async fn remove(username: String, yes: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    if !yes {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!("Removing an account needs confirmation. Pass --yes to go ahead.");
        }
        print!(
            "  Remove the account '{username}'? Its apps and databases keep running and become yours. [y/N] "
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !answer.trim().to_lowercase().starts_with('y') {
            output::info("Nothing was removed.");
            return Ok(());
        }
    }
    let removed: serde_json::Value = client.delete_json(&format!("/users/{username}")).await?;
    output::success(&format!("Account '{username}' removed."));
    let (apps, databases) = (
        removed["apps"].as_i64().unwrap_or(0),
        removed["databases"].as_i64().unwrap_or(0),
    );
    if apps + databases > 0 {
        output::hint(&format!(
            "{apps} app(s) and {databases} database(s) are yours now: see `merkeb apps` and `merkeb db list`."
        ));
    }
    Ok(())
}
