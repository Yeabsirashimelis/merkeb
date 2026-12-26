use crate::api::ApiClient;
use crate::auth;
use crate::output;
use anyhow::Result;
use shared::{Credentials, UserInfo};

pub async fn add(username: String, password: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let password = auth::read_password(password, &format!("Password for {username}: "))?;

    let _: serde_json::Value = client
        .post(
            "/users",
            &Credentials {
                username: username.clone(),
                password,
            },
        )
        .await?;

    output::success(&format!("Account '{username}' created."));
    output::hint(&format!(
        "They can log in with `merkeb login -u {username} --server {}`.",
        client.server()
    ));
    Ok(())
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let users: Vec<UserInfo> = client.get("/users").await?;

    for user in users {
        let role = if user.is_admin {
            "administrator"
        } else {
            "user"
        };
        println!("  {:<24} {role}", user.username);
    }
    Ok(())
}
