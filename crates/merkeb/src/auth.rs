use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const DEFAULT_SERVER: &str = "http://127.0.0.1:8080";

/// The stored login, kept in `~/.merkeb/credentials.toml`.
#[derive(Debug, Deserialize, Serialize, Default, Clone)]
pub struct Credentials {
    pub server: Option<String>,
    pub token: Option<String>,
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_invalid_certs: Option<bool>,
    /// PEM certificate of a server that uses a private certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
}

/// Directory holding the CLI's own files. `MERKEB_HOME` overrides the default
/// of `~/.merkeb`, which keeps tests and multiple logins apart.
pub fn merkeb_home() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("MERKEB_HOME")
        && !dir.trim().is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    let home = dirs::home_dir().context("Could not find your home directory")?;
    Ok(home.join(".merkeb"))
}

pub fn credentials_path() -> Result<PathBuf> {
    Ok(merkeb_home()?.join("credentials.toml"))
}

pub fn load_credentials() -> Result<Credentials> {
    let path = credentials_path()?;
    if !path.exists() {
        return Ok(Credentials::default());
    }
    let content =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    toml::from_str(&content).with_context(|| format!("Failed to parse {}", path.display()))
}

pub fn save_credentials(creds: &Credentials) -> Result<()> {
    let path = credentials_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let content = toml::to_string_pretty(creds).context("Failed to serialize credentials")?;
    fs::write(&path, content).with_context(|| format!("Failed to write {}", path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Forget the login token but remember which server was used.
pub fn clear_token() -> Result<()> {
    let mut creds = load_credentials()?;
    creds.token = None;
    creds.username = None;
    save_credentials(&creds)
}

/// The stored login, or an error telling the user to log in.
pub fn require_login() -> Result<Credentials> {
    let creds = load_credentials()?;
    match &creds.token {
        Some(token) if !token.is_empty() => Ok(creds),
        _ => bail!("Not logged in. Run `merkeb login` first."),
    }
}

/// Read a password from the flag, or prompt for it without echoing.
pub fn read_password(given: Option<String>, prompt: &str) -> Result<String> {
    match given {
        Some(password) => Ok(password),
        None => rpassword::prompt_password(prompt)
            .context("Could not read the password. Pass it with --password or MERKEB_PASSWORD."),
    }
}
