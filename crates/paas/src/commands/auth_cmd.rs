use crate::auth::{clear_credentials, credentials_path, save_credentials, Credentials};
use crate::output;
use reqwest::Client;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize)]
struct AuthRequest {
    username: String,
    password: String,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct AuthResponse {
    token: String,
    user_id: String,
    username: String,
}

#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: String,
}

/// Handle the register command
pub async fn register(username: String, password: String, server: Option<String>, insecure: bool) -> anyhow::Result<()> {
    let server_url = server.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());

    if username.is_empty() {
        output::error("Username cannot be empty.");
        return Ok(());
    }

    if password.len() < 6 {
        output::error("Password must be at least 6 characters.");
        return Ok(());
    }

    output::info("Registering account…");

    let client = Client::builder()
        .danger_accept_invalid_certs(insecure)
        .build()?;
    let url = format!("{}/auth/register", server_url);

    let res = match client
        .post(&url)
        .json(&AuthRequest { username: username.clone(), password })
        .send()
        .await
    {
        Ok(res) => res,
        Err(e) => {
            output::error(&format!("Cannot connect to server: {}", e));
            return Ok(());
        }
    };

    if res.status().is_success() {
        let auth_res: AuthResponse = res.json().await?;

        let creds = Credentials {
            token: Some(auth_res.token),
            server: Some(server_url),
            username: Some(auth_res.username),
            accept_invalid_certs: Some(insecure),
        };

        save_credentials(&creds)?;
        output::success("Account created and logged in successfully.");
        if let Ok(path) = credentials_path() {
            output::hint(&format!("Credentials saved to {}", path.display()));
        }
    } else if res.status() == reqwest::StatusCode::CONFLICT {
        output::error("Username already exists.");
    } else {
        let err: ErrorResponse = res.json().await.unwrap_or(ErrorResponse {
            error: "Unknown error".to_string(),
        });
        output::error(&format!("Registration failed: {}", err.error));
    }

    Ok(())
}

/// Handle the login command
pub async fn login(username: String, password: String, server: Option<String>, insecure: bool) -> anyhow::Result<()> {
    let server_url = server.unwrap_or_else(|| "http://127.0.0.1:8080".to_string());

    if username.is_empty() {
        output::error("Username cannot be empty.");
        return Ok(());
    }

    output::info("Logging in…");

    let client = Client::builder()
        .danger_accept_invalid_certs(insecure)
        .build()?;
    let url = format!("{}/auth/login", server_url);

    let res = match client
        .post(&url)
        .json(&AuthRequest { username: username.clone(), password })
        .send()
        .await
    {
        Ok(res) => res,
        Err(e) => {
            output::error(&format!("Cannot connect to server: {}", e));
            return Ok(());
        }
    };

    if res.status().is_success() {
        let auth_res: AuthResponse = res.json().await?;

        let creds = Credentials {
            token: Some(auth_res.token),
            server: Some(server_url),
            username: Some(auth_res.username),
            accept_invalid_certs: Some(insecure),
        };

        save_credentials(&creds)?;
        output::success("Logged in successfully.");
        if let Ok(path) = credentials_path() {
            output::hint(&format!("Credentials saved to {}", path.display()));
        }
    } else if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        output::error("Invalid username or password.");
    } else {
        let err: ErrorResponse = res.json().await.unwrap_or(ErrorResponse {
            error: "Unknown error".to_string(),
        });
        output::error(&format!("Login failed: {}", err.error));
    }

    Ok(())
}

/// Handle the logout command
pub fn logout() -> anyhow::Result<()> {
    match clear_credentials() {
        Ok(_) => {
            output::success("Logged out successfully.");
        }
        Err(e) => {
            output::error(&format!("Failed to logout: {}", e));
        }
    }

    Ok(())
}
