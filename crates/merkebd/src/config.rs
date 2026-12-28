use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Runtime configuration for `merkebd`, read from the environment.
///
/// | Variable                   | Default           | Meaning                                      |
/// |----------------------------|-------------------|----------------------------------------------|
/// | `MERKEB_BIND`              | `127.0.0.1:8080`  | Address the API listens on                   |
/// | `MERKEB_DATA_DIR`          | `~/.merkebd`      | Database, secrets and release archives       |
/// | `JWT_SECRET`               | generated on disk | Signing key for login tokens                 |
/// | `MERKEB_OPEN_REGISTRATION` | `false`           | Let anyone register, not just the first user |
/// | `MERKEB_SETUP_TOKEN`       | generated, logged | Needed to create the first account remotely  |
/// | `MERKEB_MAX_BACKUP_MB`     | `10240`           | Largest database dump a user may upload      |
/// | `MERKEB_MAX_UPLOAD_MB`     | `512`             | Largest release archive accepted             |
/// | `MERKEB_KEEP_RELEASES`     | `10`              | Release archives kept per app                |
/// | `MERKEB_PUBLIC_HOST`       | first TLS host    | Address of this server as the internet sees it |
/// | `MERKEB_BEHIND_PROXY`      | `false`           | A reverse proxy is in front: take addresses from `X-Forwarded-For` |
#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub data_dir: PathBuf,
    pub jwt_secret: String,
    pub open_registration: bool,
    /// Set by the installer: what creating the first account takes.
    pub setup_token: Option<String>,
    pub max_upload_bytes: u64,
    /// Largest database dump a user may upload to restore from.
    pub max_backup_bytes: u64,
    pub keep_releases: i64,
    /// Name or address clients reach this server at. Apps on the same
    /// machine get their automatic addresses from it.
    pub public_host: Option<String>,
    /// A reverse proxy passes requests on to this server, so the address a
    /// request comes from is the proxy's and the real one is in a header.
    pub behind_proxy: bool,
}

impl Config {
    pub fn from_env() -> io::Result<Self> {
        let bind = env::var("MERKEB_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());

        let data_dir = match env::var("MERKEB_DATA_DIR") {
            Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
            _ => dirs::home_dir()
                .map(|home| home.join(".merkebd"))
                .unwrap_or_else(|| PathBuf::from("data")),
        };
        fs::create_dir_all(&data_dir)?;

        let jwt_secret = match env::var("JWT_SECRET") {
            Ok(secret) if !secret.trim().is_empty() => secret,
            _ => load_or_create_secret(&data_dir.join("jwt_secret"))?,
        };

        Ok(Self {
            bind,
            data_dir,
            jwt_secret,
            open_registration: env_flag("MERKEB_OPEN_REGISTRATION"),
            setup_token: env::var("MERKEB_SETUP_TOKEN")
                .ok()
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty()),
            max_upload_bytes: env_number("MERKEB_MAX_UPLOAD_MB", 512) * 1024 * 1024,
            max_backup_bytes: env_number("MERKEB_MAX_BACKUP_MB", 10 * 1024) * 1024 * 1024,
            keep_releases: env_number("MERKEB_KEEP_RELEASES", 10).max(2) as i64,
            public_host: public_host(
                env::var("MERKEB_PUBLIC_HOST").ok(),
                env::var("MERKEB_TLS_HOSTS").ok(),
            ),
            behind_proxy: env_flag("MERKEB_BEHIND_PROXY"),
        })
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("merkeb.db")
    }
}

/// The explicit public host, or else the first name the installer asked a
/// certificate for that is not this machine talking to itself.
fn public_host(explicit: Option<String>, tls_hosts: Option<String>) -> Option<String> {
    let clean = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value != "localhost" && value != "127.0.0.1")
            .then(|| value.to_string())
    };
    explicit
        .as_deref()
        .and_then(clean)
        .or_else(|| tls_hosts?.split(',').find_map(clean))
}

fn env_flag(name: &str) -> bool {
    matches!(
        env::var(name).unwrap_or_default().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn env_number(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

/// Read a secret from `path`, creating a random one on first use. There is no
/// built-in default: every installation gets its own key.
pub fn load_or_create_secret(path: &Path) -> io::Result<String> {
    if let Ok(existing) = fs::read_to_string(path) {
        let existing = existing.trim().to_string();
        if !existing.is_empty() {
            return Ok(existing);
        }
    }

    let secret = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    fs::write(path, &secret)?;
    restrict_permissions(path);
    Ok(secret)
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}
