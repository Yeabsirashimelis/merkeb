use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shared::ReleaseConfig;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use uuid::Uuid;

pub const CONFIG_FILE: &str = "merkeb.toml";

/// The contents of `merkeb.toml`. Scalar fields come first so the file
/// serializes with `[env]` at the end, as TOML requires.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct MerkebConfig {
    pub name: String,
    /// Language to install on the server before building: `node@22`,
    /// `python@3.12, node@22`, or `system` to use what the server has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Command that starts the app. It must listen on `$PORT`.
    pub command: String,
    /// Command run once on the server after each upload, e.g. `npm install`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Port the app listens on. Leave it out and the server picks a free
    /// one and passes it to the app as `$PORT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    /// Server the app was first deployed to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// HTTP path that answers 2xx when the app is healthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    /// Seconds to wait for a graceful stop before killing the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_timeout: Option<i64>,
    /// Set by the first deploy. Ties this directory to an app on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

impl MerkebConfig {
    /// What the server needs to build and run this project.
    pub fn release_config(&self) -> ReleaseConfig {
        ReleaseConfig {
            command: self.command.clone(),
            build: self.build.clone().filter(|b| !b.trim().is_empty()),
            // 0 asks the server to choose.
            port: self.port.unwrap_or(0),
            env: self.env.clone().unwrap_or_default(),
            health_path: self.health_path.clone(),
            stop_timeout: self.stop_timeout,
            runtime: self.runtime.clone().filter(|r| !r.trim().is_empty()),
        }
    }

    /// The app id, or an error telling the user to deploy first.
    pub fn require_id(&self) -> Result<Uuid> {
        self.id
            .context("This project has not been deployed yet. Run `merkeb deploy` first.")
    }
}

pub fn config_exists() -> bool {
    Path::new(CONFIG_FILE).exists()
}

/// Load `merkeb.toml` from the current directory.
pub fn load_config() -> Result<MerkebConfig> {
    if !config_exists() {
        bail!("No {CONFIG_FILE} in this directory. Run `merkeb init` to create one.");
    }
    let content =
        fs::read_to_string(CONFIG_FILE).with_context(|| format!("Failed to read {CONFIG_FILE}"))?;
    parse_config(&content)
}

pub fn parse_config(content: &str) -> Result<MerkebConfig> {
    let config: MerkebConfig =
        toml::from_str(content).with_context(|| format!("{CONFIG_FILE} is not valid"))?;
    if config.name.trim().is_empty() {
        bail!("`name` in {CONFIG_FILE} cannot be empty");
    }
    if config.command.trim().is_empty() {
        bail!("`command` in {CONFIG_FILE} cannot be empty");
    }
    if let Some(runtime) = &config.runtime
        && let Err(reason) = shared::runtime::parse(runtime)
    {
        bail!("`runtime` in {CONFIG_FILE}: {reason}");
    }
    Ok(config)
}

pub fn save_config(config: &MerkebConfig) -> Result<()> {
    let content = toml::to_string_pretty(config).context("Failed to serialize merkeb.toml")?;
    fs::write(CONFIG_FILE, content).with_context(|| format!("Failed to write {CONFIG_FILE}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_file_gets_defaults() {
        let config = parse_config("name = \"web\"\ncommand = \"node server.js\"\n").unwrap();
        assert_eq!(config.release_config().port, 0);
        assert!(config.id.is_none());

        let release = config.release_config();
        assert_eq!(release.command, "node server.js");
        assert_eq!(release.build, None);
        assert!(release.env.is_empty());
    }

    #[test]
    fn full_file_round_trips_with_env_last() {
        let source = r#"
name = "web"
runtime = "node"
command = "npm start"
build = "npm install"
port = 4000
health_path = "/healthz"
id = "7f2c1e9a-4b4e-4b0e-9a55-6f0b1d2c3e4f"

[env]
B_KEY = "two"
A_KEY = "one"
"#;
        let config = parse_config(source).unwrap();
        assert_eq!(config.release_config().port, 4000);
        assert_eq!(config.release_config().env["A_KEY"], "one");

        let written = toml::to_string_pretty(&config).unwrap();
        assert_eq!(parse_config(&written).unwrap(), config);
        assert!(written.find("id =").unwrap() < written.find("[env]").unwrap());
    }

    #[test]
    fn empty_command_is_rejected() {
        assert!(parse_config("name = \"web\"\ncommand = \"\"\n").is_err());
        assert!(parse_config("name = \"\"\ncommand = \"x\"\n").is_err());
        assert!(parse_config("command = \"x\"\n").is_err());
    }

    #[test]
    fn blank_build_is_treated_as_none() {
        let config = parse_config("name = \"web\"\ncommand = \"x\"\nbuild = \"  \"\n").unwrap();
        assert_eq!(config.release_config().build, None);
    }
}
