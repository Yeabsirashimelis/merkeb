use std::{collections::HashMap, fs, path::Path};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CONFIG_FILE: &str = "paas.toml";

/// The full structure of `paas.toml`.
#[derive(Debug, Deserialize, Serialize)]
pub struct PaasConfig {
    pub name: String,
    pub runtime: String,
    pub command: String,
    pub port: Option<i32>,
    pub id: Option<Uuid>,
    pub env: Option<HashMap<String, String>>,
}

impl PaasConfig {
    /// Return the configured port, falling back to 3000.
    pub fn port_or_default(&self) -> i32 {
        self.port.unwrap_or(3000)
    }
}

/// Load and parse `paas.toml` from the current directory.
/// Returns an error if the file does not exist or cannot be parsed.
pub fn load_config() -> Result<PaasConfig> {
    ensure_config_exists()?;
    let content = fs::read_to_string(CONFIG_FILE)
        .with_context(|| format!("Failed to read {}", CONFIG_FILE))?;
    toml::from_str(&content).with_context(|| {
        format!(
            "Failed to parse {}. Check for duplicate keys in your [env] section.",
            CONFIG_FILE
        )
    })
}

/// Write a `PaasConfig` back to `paas.toml`.
pub fn save_config(config: &PaasConfig) -> Result<()> {
    let content =
        toml::to_string_pretty(config).context("Failed to serialize paas.toml")?;
    fs::write(CONFIG_FILE, content)
        .with_context(|| format!("Failed to write {}", CONFIG_FILE))
}

/// Check whether `paas.toml` exists in the current directory.
pub fn config_exists() -> bool {
    Path::new(CONFIG_FILE).exists()
}

/// Return an error with a helpful message when `paas.toml` is missing.
pub fn ensure_config_exists() -> Result<()> {
    if !config_exists() {
        bail!(
            "No {} found. Run `paas init` to initialise a project.",
            CONFIG_FILE
        );
    }
    Ok(())
}

/// Persist the app `id` into `paas.toml` after a successful deploy.
///
/// The id is inserted *before* the `[env]` section so that it is never
/// mistaken for an env-var key by the TOML parser.
pub fn write_app_id(id: Uuid) -> Result<()> {
    ensure_config_exists()?;
    let content = fs::read_to_string(CONFIG_FILE)
        .with_context(|| format!("Failed to read {}", CONFIG_FILE))?;

    let new_content = if content.contains("[env]") {
        content.replace("[env]", &format!("id = \"{}\"\n\n[env]", id))
    } else {
        format!("{}\nid = \"{}\"\n", content, id)
    };

    fs::write(CONFIG_FILE, new_content)
        .with_context(|| format!("Failed to write {} with app id", CONFIG_FILE))
}

/// Return the deployed app id, or `None` if the project has not been deployed yet.
#[allow(dead_code)]
pub fn get_app_id() -> Result<Option<Uuid>> {
    let config = load_config()?;
    Ok(config.id)
}

/// Require a deployed app id, returning a descriptive error when missing.
#[allow(dead_code)]
pub fn require_app_id() -> Result<Uuid> {
    match get_app_id()? {
        Some(id) => Ok(id),
        None => bail!("Project not deployed yet. Run `paas deploy` first."),
    }
}
