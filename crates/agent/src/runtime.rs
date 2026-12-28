//! Installs the language runtimes apps ask for (`runtime = "node@22"`).
//!
//! The work is done by [mise](https://mise.jdx.dev), a single program that
//! downloads prebuilt Node, Python, Go and other toolchains. Everything lives
//! under `<data dir>/runtimes`, owned by the user the agent runs as, so no
//! root access is needed and nothing on the rest of the server changes.

use crate::logs::LogSink;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256, Sha512};
use shared::runtime::{self, Runtime};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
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

/// The Caddy release that serves static sites on a server that has no
/// Caddy of its own, and the SHA-512 of each build, as published with it.
const CADDY_VERSION: &str = "2.11.9";
const CADDY_BUILDS: &[(&str, &str, &str, &str)] = &[
    (
        "linux",
        "x86_64",
        "linux_amd64",
        "0e85544340290a16ce4bfb76fe7d65e9de1bf3a6e67f5ccfff30b30d27ea4c73e078077b7bf3e58ae60b6b12e44327705287059c775bca5782e8ee85ea7edd75",
    ),
    (
        "linux",
        "aarch64",
        "linux_arm64",
        "9e5e76d7888542924de2c25353ae87c5f77e2a22c5b1198633cae13688922282e05383d142599205c88d8d80eee5e967d291214d7abce4835329a191b20dd6e0",
    ),
    (
        "macos",
        "x86_64",
        "mac_amd64",
        "c36155058098d916a2f3049be3ade6ccb0a1cb0cf3cb50ee8806ea67d5249e567cf053024a5a4d2d50df5ec338c84c52aae1dfb147dfc62cabe1574a36d39282",
    ),
    (
        "macos",
        "aarch64",
        "mac_arm64",
        "166a8fdd183dc597ebe3a12d71e2e8eb313ab673ae8d3e286cb92bb0078d04233c23347543f7d7e8285b44136416e6718b0d106afe973de8ede4d81b6809c6bb",
    ),
];

fn caddy_build(os: &str, arch: &str) -> Option<(&'static str, &'static str)> {
    CADDY_BUILDS
        .iter()
        .find(|(o, a, _, _)| *o == os && *a == arch)
        .map(|(_, _, name, sum)| (*name, *sum))
}

/// A program of this name in one of the folders of `path`.
fn on_path(name: &str, path: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Take the program `name` out of a gzipped tar archive.
fn program_in(archive: &[u8], name: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()?.as_ref() == Path::new(name) {
            let mut program = Vec::new();
            entry.read_to_end(&mut program)?;
            return Ok(program);
        }
    }
    bail!("the archive holds no `{name}`")
}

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

/// A download is given up when nothing arrives for this long, taken up
/// again this many times, and spoken of this often while it runs.
const DOWNLOAD_QUIET: Duration = Duration::from_secs(60);
const DOWNLOAD_ATTEMPTS: u32 = 6;
const DOWNLOAD_SAY_EVERY: Duration = Duration::from_secs(20);

/// How long an answer is used before a version that moves (`node`,
/// `go@latest`) is looked up again.
const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// An environment and when it was put together.
type Prepared = (BTreeMap<String, String>, Instant);

pub struct Runtimes {
    root: PathBuf,
    logs: LogSink,
    /// Environment of each runtime list prepared lately. Held only to
    /// look or to note: an install under way keeps nobody else waiting
    /// who does not need that same runtime.
    ready: Mutex<HashMap<String, Prepared>>,
    /// One at a time per runtime, and for fetching the installer.
    gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Whether a version names one release exactly, as `22.11.0` does and
/// `22`, `lts` or `latest` do not.
fn is_exact(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() >= 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

/// The folders of installed runtimes that an environment leads into.
pub fn installs_in(env: &BTreeMap<String, String>, root: &Path) -> HashSet<PathBuf> {
    let installs = root.join("data").join("installs");
    let mut found = HashSet::new();
    for value in env.values() {
        for part in value.split(':') {
            if let Ok(inside) = Path::new(part).strip_prefix(&installs) {
                let mut names = inside.components();
                if let (Some(tool), Some(version)) = (names.next(), names.next()) {
                    found.insert(installs.join(tool).join(version));
                }
            }
        }
    }
    found
}

impl Runtimes {
    pub fn new(data_dir: &Path, logs: LogSink) -> Self {
        Self {
            root: data_dir.join("runtimes"),
            logs,
            ready: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    async fn gate(&self, name: &str) -> Arc<Mutex<()>> {
        self.gates
            .lock()
            .await
            .entry(name.to_string())
            .or_default()
            .clone()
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

        if let Some((env, at)) = self.ready.lock().await.get(&key)
            && at.elapsed() < REFRESH
        {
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
            self.ready
                .lock()
                .await
                .insert(key, (BTreeMap::new(), Instant::now()));
            return Ok(BTreeMap::new());
        };

        let mise = {
            let gate = self.gate("mise").await;
            let _fetching = gate.lock().await;
            self.ensure_mise(app_id, build, checksum).await?
        };
        for runtime in &runtimes {
            let gate = self.gate(&runtime.to_string()).await;
            let _installing = gate.lock().await;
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

        self.ready
            .lock()
            .await
            .insert(key, (env.clone(), Instant::now()));
        Ok(env)
    }

    /// Remove the installed runtimes that lead nowhere in `in_use`, the
    /// folders that releases on this server were built with or run with.
    pub async fn prune(&self, in_use: &HashSet<PathBuf>) {
        let mise = self.mise_path();
        if !mise.exists() {
            return;
        }
        // Nothing is being installed while this looks and removes.
        let gates: Vec<Arc<Mutex<()>>> = self.gates.lock().await.values().cloned().collect();
        let mut held = Vec::new();
        for gate in &gates {
            held.push(gate.lock().await);
        }
        let Ok(output) = self.mise(&mise, &["ls", "--installed", "--json"]).await else {
            return;
        };
        let Ok(installed) = serde_json::from_slice::<
            BTreeMap<String, Vec<BTreeMap<String, serde_json::Value>>>,
        >(&output.stdout) else {
            return;
        };
        let mut removed = false;
        for (tool, versions) in installed {
            for entry in versions {
                let (Some(version), Some(path)) = (
                    entry.get("version").and_then(|v| v.as_str()),
                    entry.get("install_path").and_then(|v| v.as_str()),
                ) else {
                    continue;
                };
                if in_use.contains(Path::new(path)) {
                    continue;
                }
                let name = format!("{tool}@{version}");
                match self.mise(&mise, &["uninstall", &name]).await {
                    Ok(done) if done.status.success() => {
                        println!("Removed {tool} {version}: no release uses it any more");
                        removed = true;
                    }
                    Ok(done) => eprintln!(
                        "Could not remove the unused {tool} {version}: {}",
                        last_lines(&done.stderr)
                    ),
                    Err(e) => eprintln!("Could not remove the unused {tool} {version}: {e:#}"),
                }
            }
        }
        if removed {
            // What was remembered may lead into what is gone.
            self.ready.lock().await.clear();
        }
    }

    fn mise_path(&self) -> PathBuf {
        self.root.join("bin").join("mise")
    }

    /// The Caddy that serves static sites: the server's own when it has
    /// one, or else one the agent downloads once and checks against the
    /// checksum built into it. A server set up without the proxy, or one
    /// where another web server holds the ports, has none of its own.
    pub async fn file_server(&self, app_id: Uuid) -> Result<PathBuf> {
        let search = std::env::var("PATH").unwrap_or_default()
            + ":/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin";
        if let Some(found) = on_path("caddy", &search) {
            return Ok(found);
        }
        let gate = self.gate("caddy").await;
        let _fetching = gate.lock().await;
        let path = self.root.join("bin").join("caddy");
        let marker = self.root.join("bin").join("caddy.version");
        if path.exists()
            && tokio::fs::read_to_string(&marker)
                .await
                .is_ok_and(|v| v.trim() == CADDY_VERSION)
        {
            return Ok(path);
        }
        let Some((build, checksum)) = caddy_build(std::env::consts::OS, std::env::consts::ARCH)
        else {
            bail!(
                "a static site is served by Caddy, which is not installed on this server and cannot be installed automatically on this system. Install it (https://caddyserver.com/docs/install) and deploy again"
            );
        };
        self.logs.system(
            app_id,
            "Installing the file server for static sites (Caddy), which this server does not have",
        );
        let url = format!(
            "https://github.com/caddyserver/caddy/releases/download/v{CADDY_VERSION}/caddy_{CADDY_VERSION}_{build}.tar.gz"
        );
        let bytes = self.download(app_id, "the file server", &url).await?;
        let found: String = Sha512::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if found != checksum {
            bail!(
                "the file server downloaded from {url} does not match its checksum (expected {checksum}, got {found})"
            );
        }
        let program = tokio::task::spawn_blocking(move || program_in(&bytes, "caddy"))
            .await
            .context("unpack task failed")?
            .with_context(|| format!("could not unpack {url}"))?;

        tokio::fs::create_dir_all(self.root.join("bin")).await?;
        let partial = self.root.join("bin").join("caddy.partial");
        tokio::fs::write(&partial, &program).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&partial, std::fs::Permissions::from_mode(0o755)).await?;
        }
        tokio::fs::rename(&partial, &path).await?;
        tokio::fs::write(&marker, CADDY_VERSION).await?;
        Ok(path)
    }

    /// Fetch a file the agent needs. A connection that goes quiet is given
    /// up and the download taken up where it stopped; on a slow line the
    /// app's log says now and then how far it is.
    async fn download(&self, app_id: Uuid, what: &str, url: &str) -> Result<Vec<u8>> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .context("could not set up the download")?;
        let mut bytes: Vec<u8> = Vec::new();
        let mut said = Instant::now();
        let mut said_at = usize::MAX;
        let mut failure = String::new();
        for attempt in 1..=DOWNLOAD_ATTEMPTS {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
            }
            let mut request = client.get(url);
            if !bytes.is_empty() {
                request = request.header("range", format!("bytes={}-", bytes.len()));
            }
            let sent = tokio::time::timeout(DOWNLOAD_QUIET, request.send()).await;
            let mut response = match sent {
                Ok(Ok(response)) if response.status().is_success() => response,
                Ok(Ok(response)) => {
                    failure = format!("the server answered {}", response.status());
                    // Asked for the rest of a file that is not there (any more).
                    bytes.clear();
                    continue;
                }
                Ok(Err(e)) => {
                    failure = format!("{e}");
                    continue;
                }
                Err(_) => {
                    failure = "no answer".to_string();
                    continue;
                }
            };
            // The whole file again, not the rest of it.
            if response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                bytes.clear();
            }
            let total = response
                .content_length()
                .map(|rest| rest + bytes.len() as u64);
            loop {
                match tokio::time::timeout(DOWNLOAD_QUIET, response.chunk()).await {
                    Ok(Ok(Some(chunk))) => bytes.extend_from_slice(&chunk),
                    Ok(Ok(None)) => {
                        if total.is_none_or(|total| total == bytes.len() as u64) {
                            return Ok(bytes);
                        }
                        failure = "the connection closed early".to_string();
                        break;
                    }
                    Ok(Err(e)) => {
                        failure = format!("{e}");
                        break;
                    }
                    Err(_) => {
                        failure =
                            format!("nothing arrived for {} seconds", DOWNLOAD_QUIET.as_secs());
                        break;
                    }
                }
                let so_far = bytes.len() / 1024 / 1024;
                // Not the same figure twice: a slow line would fill the log.
                if said.elapsed() >= DOWNLOAD_SAY_EVERY && so_far != said_at {
                    said = Instant::now();
                    said_at = so_far;
                    self.logs.system(
                        app_id,
                        match total {
                            Some(total) => format!(
                                "Still downloading {what}: {so_far} of {} MB",
                                total / 1024 / 1024
                            ),
                            None => format!("Still downloading {what}: {so_far} MB"),
                        },
                    );
                }
            }
        }
        bail!("could not download {what} from {url}: {failure}")
    }

    /// Download mise once and check it against the checksum built into the agent.
    async fn ensure_mise(&self, app_id: Uuid, build: &str, checksum: &str) -> Result<PathBuf> {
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
        let bytes = self.download(app_id, "the runtime installer", &url).await?;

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

    async fn has(&self, mise: &Path, name: &str) -> Result<bool> {
        Ok(self.mise(mise, &["where", name]).await?.status.success())
    }

    /// The newest release of a runtime whose version moves, when it can
    /// be found out and is not installed yet.
    async fn newer(&self, mise: &Path, runtime: &Runtime) -> Option<String> {
        let wanted = if runtime.version == "latest" {
            runtime.tool.clone()
        } else {
            runtime.to_string()
        };
        let output = self.mise(mise, &["latest", &wanted]).await.ok()?;
        let newest = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !output.status.success() || !is_exact(&newest) {
            return None;
        }
        let name = format!("{}@{newest}", runtime.tool);
        match self.has(mise, &name).await {
            Ok(false) => Some(newest),
            _ => None,
        }
    }

    async fn install(&self, mise: &Path, app_id: Uuid, runtime: &Runtime) -> Result<()> {
        let name = runtime.to_string();
        if self.has(mise, &name).await? {
            // An exact version that is there: start without touching the
            // network. One that moves (`node@24`) is brought up to date,
            // or else the server would run the release of the day it was
            // first installed for ever, security fixes not included.
            if is_exact(&runtime.version) {
                return Ok(());
            }
            let Some(newest) = self.newer(mise, runtime).await else {
                return Ok(());
            };
            self.logs.system(
                app_id,
                format!("Updating {} {} to {newest}", runtime.tool, runtime.version),
            );
            let exact = format!("{}@{newest}", runtime.tool);
            let output = self.mise(mise, &["install", &exact]).await?;
            if !output.status.success() || !self.has(mise, &exact).await? {
                // The one that is installed still works.
                self.logs.system(
                    app_id,
                    format!(
                        "Could not update {} to {newest}, so the installed one is used: {}",
                        runtime.tool,
                        last_lines(&output.stderr)
                    ),
                );
            }
            return Ok(());
        }

        self.logs.system(
            app_id,
            format!("Installing {} {}", runtime.tool, runtime.version),
        );
        let output = self.mise(mise, &["install", &name]).await?;
        // mise can report a failed download and still exit with success.
        if !output.status.success() || !self.has(mise, &name).await? {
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
    fn exact_versions_are_told_from_ones_that_move() {
        for exact in ["22.11.0", "3.12.16", "1.23.4"] {
            assert!(is_exact(exact), "{exact}");
        }
        for moving in ["22", "3.12", "latest", "stable", "lts", "22.x.1", ""] {
            assert!(!is_exact(moving), "{moving}");
        }
    }

    #[test]
    fn the_runtimes_an_environment_uses_are_found() {
        let root = Path::new("/var/lib/merkeb/agent/runtimes");
        let mut env = BTreeMap::new();
        env.insert(
            "PATH".to_string(),
            "/var/lib/merkeb/agent/runtimes/data/installs/node/24.24.0/bin:/var/lib/merkeb/agent/runtimes/data/installs/python/3.12.16/bin:/usr/bin".to_string(),
        );
        env.insert(
            "GOROOT".to_string(),
            "/var/lib/merkeb/agent/runtimes/data/installs/go/1.23.4".to_string(),
        );
        env.insert(
            "HOME".to_string(),
            "/var/lib/merkeb/agent/apps/x".to_string(),
        );
        let mut found: Vec<String> = installs_in(&env, root)
            .into_iter()
            .map(|path| path.to_string_lossy().replace('\\', "/"))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                "/var/lib/merkeb/agent/runtimes/data/installs/go/1.23.4",
                "/var/lib/merkeb/agent/runtimes/data/installs/node/24.24.0",
                "/var/lib/merkeb/agent/runtimes/data/installs/python/3.12.16",
            ]
        );
    }

    #[test]
    fn the_file_server_is_found_or_fetched_by_its_checksum() {
        assert_eq!(caddy_build("linux", "x86_64").unwrap().0, "linux_amd64");
        assert_eq!(caddy_build("linux", "aarch64").unwrap().0, "linux_arm64");
        assert!(caddy_build("windows", "x86_64").is_none());
        for (_, _, _, sum) in CADDY_BUILDS {
            assert_eq!(sum.len(), 128);
        }

        let dir = std::env::temp_dir().join(format!("merkeb-path-{}", Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin").join("caddy"), "x").unwrap();
        let path = std::env::join_paths([dir.join("empty"), dir.join("bin")]).unwrap();
        assert_eq!(
            on_path("caddy", path.to_str().unwrap()),
            Some(dir.join("bin").join("caddy"))
        );
        assert_eq!(on_path("caddy", dir.join("empty").to_str().unwrap()), None);

        // The program is taken out of the archive it is published in.
        let mut packed = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut packed, flate2::Compression::fast());
            let mut tar = tar::Builder::new(gz);
            for (name, content) in [("LICENSE", &b"words"[..]), ("caddy", &b"program"[..])] {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                tar.append_data(&mut header, name, content).unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }
        assert_eq!(program_in(&packed, "caddy").unwrap(), b"program");
        assert!(program_in(&packed, "mise").is_err());
        std::fs::remove_dir_all(dir).ok();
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

    #[tokio::test]
    async fn a_download_that_is_cut_off_is_taken_up_where_it_stopped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut asked = Vec::new();
            for answer in [
                // Ten bytes are promised, four arrive.
                "HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n0123",
                "HTTP/1.1 206 Partial Content\r\ncontent-length: 6\r\nconnection: close\r\n\r\n456789",
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0u8; 2048];
                let read = socket.read(&mut request).await.unwrap();
                asked.push(String::from_utf8_lossy(&request[..read]).to_lowercase());
                socket.write_all(answer.as_bytes()).await.unwrap();
                socket.shutdown().await.ok();
            }
            asked
        });

        let dir = std::env::temp_dir().join(format!("merkeb-download-{}", Uuid::new_v4()));
        let (logs, _rx) = LogSink::capture();
        let runtimes = Runtimes::new(&dir, logs);
        let bytes = runtimes
            .download(
                Uuid::new_v4(),
                "a test file",
                &format!("http://127.0.0.1:{port}/file"),
            )
            .await
            .unwrap();
        assert_eq!(bytes, b"0123456789");
        let asked = server.await.unwrap();
        assert!(!asked[0].contains("range:"), "{}", asked[0]);
        assert!(asked[1].contains("range: bytes=4-"), "{}", asked[1]);
    }
}
