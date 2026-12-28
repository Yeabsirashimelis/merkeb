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
    /// When the login token was issued, in seconds since 1970. It is
    /// renewed while merkeb is in use, so only a long pause logs out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at: Option<i64>,
}

/// A login is renewed once it is this old.
const RENEW_AFTER_SECS: i64 = 24 * 60 * 60;

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// The login a script was given in its environment: `MERKEB_TOKEN` (from
/// `merkeb token create`) with `MERKEB_SERVER`, and for a server with a
/// self-signed certificate `MERKEB_CA_CERT`, the path of that certificate.
fn login_from_environment() -> Result<Option<Credentials>> {
    let Ok(token) = std::env::var("MERKEB_TOKEN") else {
        return Ok(None);
    };
    let token = token.trim().to_string();
    if token.is_empty() {
        return Ok(None);
    }
    let stored = load_credentials().unwrap_or_default();
    let server = match std::env::var("MERKEB_SERVER") {
        Ok(server) if !server.trim().is_empty() => server.trim().trim_end_matches('/').to_string(),
        _ => stored.server.clone().context(
            "MERKEB_TOKEN is set but MERKEB_SERVER is not. Set it to the server's address, e.g. https://203.0.113.10:8443",
        )?,
    };
    let ca_cert = match std::env::var("MERKEB_CA_CERT") {
        Ok(path) if !path.trim().is_empty() => {
            Some(fs::read_to_string(path.trim()).with_context(|| {
                format!("Failed to read the certificate {path} (MERKEB_CA_CERT)")
            })?)
        }
        // The certificate pinned at login, when it is the same server.
        _ if stored.server.as_deref() == Some(server.as_str()) => stored.ca_cert,
        _ => None,
    };
    Ok(Some(Credentials {
        server: Some(server),
        token: Some(token),
        username: None,
        accept_invalid_certs: None,
        ca_cert,
        issued_at: None,
    }))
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
    // Written beside the file and moved over it: never half a file, and on
    // Unix never readable by others, not even for the moment of writing.
    let partial = path.with_extension("toml.part");
    {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&partial)
            .with_context(|| format!("Failed to write {}", partial.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("Failed to write {}", partial.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&partial, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&partial, &path).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(())
}

/// Forget the login token but remember which server was used.
pub fn clear_token() -> Result<()> {
    let mut creds = load_credentials()?;
    creds.token = None;
    creds.username = None;
    creds.issued_at = None;
    save_credentials(&creds)
}

/// The stored login, or an error telling the user to log in.
pub fn require_login() -> Result<Credentials> {
    if let Some(creds) = login_from_environment()? {
        return Ok(creds);
    }
    let creds = load_credentials()?;
    match &creds.token {
        Some(token) if !token.is_empty() => Ok(creds),
        _ => bail!("Not logged in. Run `merkeb login` first."),
    }
}

/// Whether the stored login is old enough to be renewed. A token from the
/// environment is a script's access token, which is not renewed.
pub fn renewal_due() -> Option<Credentials> {
    if login_from_environment().ok()?.is_some() {
        return None;
    }
    let creds = load_credentials().ok()?;
    let token = creds.token.as_deref()?;
    if token.is_empty() || token.starts_with(shared::ACCESS_TOKEN_PREFIX) {
        return None;
    }
    // A login from before logins were renewed has no date: renew it now.
    let age = now_secs() - creds.issued_at.unwrap_or(0);
    (age > RENEW_AFTER_SECS).then_some(creds)
}

/// Check a password the way the server will, before work is done that
/// would be wasted on one it refuses.
pub fn check_new_password(password: &str) -> Result<()> {
    if password.chars().count() < 8 {
        bail!("The password must be at least 8 characters.");
    }
    if password.len() > 72 {
        bail!("The password must be at most 72 bytes.");
    }
    Ok(())
}

/// Ask for a new password twice, so that a slip of the finger is caught
/// here and not at the next login.
pub fn read_new_password(given: Option<String>, prompt: &str) -> Result<String> {
    if let Some(password) = given {
        check_new_password(&password)?;
        return Ok(password);
    }
    let password = read_password(None, prompt)?;
    check_new_password(&password)?;
    let again = read_password(None, "Type it again: ")?;
    if password != again {
        bail!("The two passwords are not the same.");
    }
    Ok(password)
}

/// Read a password from the flag, or prompt for it without echoing.
pub fn read_password(given: Option<String>, prompt: &str) -> Result<String> {
    match given {
        Some(password) => Ok(password),
        None => rpassword::prompt_password(prompt)
            .context("Could not read the password. Pass it with --password or MERKEB_PASSWORD."),
    }
}
