use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// Credentials file structure
#[derive(Debug, Deserialize, Serialize, Default)]
pub struct Credentials {
    pub token: Option<String>,
    pub server: Option<String>,
    pub username: Option<String>,
    pub accept_invalid_certs: Option<bool>,
}

/// Get the path to the credentials file (~/.paas/credentials.toml)
pub fn credentials_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not find home directory")?;
    Ok(home.join(".paas").join("credentials.toml"))
}

/// Load credentials from the credentials file
pub fn load_credentials() -> Result<Credentials> {
    let path = credentials_path()?;

    if !path.exists() {
        return Ok(Credentials::default());
    }

    let content = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    toml::from_str(&content)
        .with_context(|| format!("Failed to parse {}", path.display()))
}

/// Save credentials to the credentials file
pub fn save_credentials(creds: &Credentials) -> Result<()> {
    let path = credentials_path()?;

    // Create ~/.paas directory if it doesn't exist
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }

    let content = toml::to_string_pretty(creds)
        .context("Failed to serialize credentials")?;

    fs::write(&path, content)
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Get the API token, returning an error if not logged in
pub fn get_token() -> Result<String> {
    let creds = load_credentials()?;

    match creds.token {
        Some(token) if !token.is_empty() => Ok(token),
        _ => bail!("Not logged in. Run `paas login` first."),
    }
}

/// Get the server URL, defaulting to localhost
pub fn get_server() -> String {
    load_credentials()
        .ok()
        .and_then(|c| c.server)
        .unwrap_or_else(|| "http://127.0.0.1:8080".to_string())
}

/// Get the accept_invalid_certs setting, defaulting to false
pub fn get_accept_invalid_certs() -> bool {
    load_credentials()
        .ok()
        .and_then(|c| c.accept_invalid_certs)
        .unwrap_or(false)
}

/// Delete the credentials file (logout)
pub fn clear_credentials() -> Result<()> {
    let path = credentials_path()?;

    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }

    Ok(())
}
