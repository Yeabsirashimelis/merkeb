//! Installs the language runtimes apps ask for (`runtime = "node@22"`).
//!
//! The work is done by [mise](https://mise.jdx.dev), a single program that
//! downloads prebuilt Node, Python, Go and other toolchains. Everything lives
//! under `<data dir>/runtimes`, owned by the user the agent runs as, so no
//! root access is needed and nothing on the rest of the server changes.

use crate::logs::LogSink;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use shared::runtime::{self, Runtime};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::Mutex;
use uuid::Uuid;

/// The mise release the agent downloads, and the SHA-256 of each build of it.
const MISE_VERSION: &str = "v2026.12.19";
const MISE_BUILDS: &[(&str, &str, &str, &str)] = &[
    (
        "linux",
        "x86_64",
        "linux-x64-musl",
        "4ff1aba15019dae345e9122bb24242bcee633282e6387575b16249392e6883d8",
    ),
    (
        "linux",
        "aarch64",
        "linux-arm64-musl",
        "d792df71d8966fa77f8b22b8194ed619ada55903ff0ccd9aea417515db21f5d2",
    ),
    (
        "macos",
        "x86_64",
        "macos-x64",
        "782d4a3bef7d1719a9d941c82ceda6478035cb306f033fe610fe2446d74b4439",
    ),
    (
        "macos",
        "aarch64",
        "macos-arm64",
        "e544066519ccc25a8dfd69e6a1904311c646620231e75815f23fca32009604b4",
    ),
];

/// The mise build for this machine: its name in the release and its checksum.
fn mise_build(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    MISE_BUILDS
        .iter()
        .find(|(o, a, _, _)| *o == os && *a == arch)
        .map(|(_, _, name, sum)| (*name, *sum))
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub struct Runtimes {
    root: PathBuf,
    logs: LogSink,
    /// Environment of each runtime list already prepared since the agent
    /// started. Holding the lock also keeps two installs from overlapping.
    ready: Mutex<HashMap<String, BTreeMap<String, String>>>,
}

impl Runtimes {
    pub fn new(data_dir: &Path, logs: LogSink) -> Self {
        Self {
            root: data_dir.join("runtimes"),
            logs,
            ready: Mutex::new(HashMap::new()),
        }
    }

    /// Make sure the runtimes in `spec` are installed and return the
    /// environment variables (`PATH` and friends) that put them in reach of a
    /// command. Nothing is installed and nothing returned for `None`.
    pub async fn env_for(
        &self,
        app_id: Uuid,
        spec: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        let runtimes = runtime::parse(spec.unwrap_or_default())
            .map_err(|reason| anyhow::anyhow!("runtime: {reason}"))?;
        if runtimes.is_empty() {
            return Ok(BTreeMap::new());
        }
        let key = runtimes
            .iter()
            .map(Runtime::to_string)
            .collect::<Vec<_>>()
            .join(" ");

        let mut ready = self.ready.lock().await;
        if let Some(env) = ready.get(&key) {
            return Ok(env.clone());
        }

        let Some((build, checksum)) = mise_build(std::env::consts::OS, std::env::consts::ARCH)
        else {
            self.logs.system(
                app_id,
                format!(
                    "Runtimes cannot be installed automatically on this system; using the {key} found on the server."
                ),
            );
            ready.insert(key, BTreeMap::new());
            return Ok(BTreeMap::new());
        };

        let mise = self.ensure_mise(build, checksum).await?;
        for runtime in &runtimes {
            self.install(&mise, app_id, runtime).await?;
        }

        let names: Vec<String> = runtimes.iter().map(Runtime::to_string).collect();
        let mut args = vec!["env", "--json"];
        args.extend(names.iter().map(String::as_str));
        let output = self.mise(&mise, &args).await?;
        if !output.status.success() {
            bail!(
                "could not read the environment of {key}: {}",
                last_lines(&output.stderr)
            );
        }
        let env: BTreeMap<String, String> = serde_json::from_slice(&output.stdout)
            .context("mise returned an environment that could not be read")?;

        ready.insert(key, env.clone());
        Ok(env)
    }

    fn mise_path(&self) -> PathBuf {
        self.root.join("bin").join("mise")
    }

    /// Download mise once and check it against the checksum built into the agent.
    async fn ensure_mise(&self, build: &str, checksum: &str) -> Result<PathBuf> {
        let path = self.mise_path();
        let marker = self.root.join("bin").join("mise.version");
        if path.exists()
            && tokio::fs::read_to_string(&marker)
                .await
                .is_ok_and(|v| v.trim() == MISE_VERSION)
        {
            return Ok(path);
        }

        let url = format!(
            "https://github.com/jdx/mise/releases/download/{MISE_VERSION}/mise-{MISE_VERSION}-{build}"
        );
        let bytes = reqwest::get(&url)
            .await
            .and_then(|response| response.error_for_status())
            .with_context(|| format!("could not download the runtime installer from {url}"))?
            .bytes()
            .await
            .with_context(|| format!("the download of {url} was cut short"))?;

        let found = sha256_hex(&bytes);
        if found != checksum {
            bail!(
                "the runtime installer downloaded from {url} does not match its checksum (expected {checksum}, got {found})"
            );
        }

        tokio::fs::create_dir_all(self.root.join("bin")).await?;
        let partial = self.root.join("bin").join("mise.partial");
        tokio::fs::write(&partial, &bytes).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).await?;
        }
        tokio::fs::rename(&partial, &path).await?;
        tokio::fs::write(&marker, MISE_VERSION).await?;
        Ok(path)
    }

    /// Run mise with everything it reads and writes kept under `self.root`.
    async fn mise(&self, mise: &Path, args: &[&str]) -> Result<std::process::Output> {
        tokio::fs::create_dir_all(&self.root).await?;
        Command::new(mise)
            .args(args)
            // Not inside an app: project files there must not change the answer.
            .current_dir(&self.root)
            .env("MISE_DATA_DIR", self.root.join("data"))
            .env("MISE_CACHE_DIR", self.root.join("cache"))
            .env("MISE_CONFIG_DIR", self.root.join("config"))
            .env("MISE_STATE_DIR", self.root.join("state"))
            .env("MISE_CARGO_HOME", self.root.join("cargo"))
            .env("MISE_RUSTUP_HOME", self.root.join("rustup"))
            .env("MISE_YES", "1")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("could not run {}", mise.display()))
    }

    async fn install(&self, mise: &Path, app_id: Uuid, runtime: &Runtime) -> Result<()> {
        let name = runtime.to_string();
        // Already there: start without touching the network.
        if self.mise(mise, &["where", &name]).await?.status.success() {
            return Ok(());
        }

        self.logs.system(
            app_id,
            format!("Installing {} {}", runtime.tool, runtime.version),
        );
        let output = self.mise(mise, &["install", &name]).await?;
        // mise can report a failed download and still exit with success.
        if !output.status.success() || !self.mise(mise, &["where", &name]).await?.status.success() {
            bail!(
                "could not install {} {}: {}",
                runtime.tool,
                runtime.version,
                last_lines(&output.stderr)
            );
        }
        self.logs.system(
            app_id,
            format!("{} {} is installed", runtime.tool, runtime.version),
        );
        Ok(())
    }
}

/// The part of a tool's error output worth showing: its first error line.
fn last_lines(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .find(|line| line.contains("ERROR"))
        .or(lines.last())
        .map(|line| line.trim_start_matches("mise ERROR ").to_string())
        .unwrap_or_else(|| "no details".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_machine_has_a_pinned_build() {
        assert_eq!(mise_build("linux", "x86_64").unwrap().0, "linux-x64-musl");
        assert_eq!(mise_build("macos", "aarch64").unwrap().0, "macos-arm64");
        assert!(mise_build("windows", "x86_64").is_none());
        for (_, _, _, sum) in MISE_BUILDS {
            assert_eq!(sum.len(), 64);
        }
    }

    #[test]
    fn checksums_are_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn the_first_error_line_is_reported() {
        let stderr = b"mise ERROR Failed to install core:node@99: 404 Not Found\nmise ERROR Version: 2026.12.19\n";
        assert_eq!(
            last_lines(stderr),
            "Failed to install core:node@99: 404 Not Found"
        );
        assert_eq!(last_lines(b""), "no details");
    }

    #[tokio::test]
    async fn no_runtime_means_no_changes() {
        let dir = std::env::temp_dir().join(format!("merkeb-runtime-{}", Uuid::new_v4()));
        let (logs, _rx) = LogSink::capture();
        let runtimes = Runtimes::new(&dir, logs);
        assert!(
            runtimes
                .env_for(Uuid::new_v4(), None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            runtimes
                .env_for(Uuid::new_v4(), Some("system"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            runtimes
                .env_for(Uuid::new_v4(), Some("cobol"))
                .await
                .is_err()
        );
        assert!(!dir.exists());
    }
}
