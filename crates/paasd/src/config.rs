use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Runtime configuration for `paasd`, read from the environment.
///
/// | Variable        | Default            | Meaning                                  |
/// |-----------------|--------------------|------------------------------------------|
/// | `PAAS_BIND`     | `127.0.0.1:8080`   | Address the API listens on               |
/// | `PAAS_DATA_DIR` | `~/.oxide-paas`    | Database, secrets and release artifacts  |
/// | `JWT_SECRET`    | generated on disk  | Signing key for login tokens             |
#[derive(Debug, Clone)]
pub struct Config {
    pub bind: String,
    pub data_dir: PathBuf,
    pub jwt_secret: String,
}

impl Config {
    pub fn from_env() -> io::Result<Self> {
        let bind = env::var("PAAS_BIND").unwrap_or_else(|_| "127.0.0.1:8080".to_string());

        let data_dir = match env::var("PAAS_DATA_DIR") {
            Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir),
            _ => dirs::home_dir()
                .map(|home| home.join(".oxide-paas"))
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
        })
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("paas.db")
    }
}

/// Read a secret from `path`, creating a random one on first use. There is no
/// built-in default: every installation signs tokens with its own key.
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
