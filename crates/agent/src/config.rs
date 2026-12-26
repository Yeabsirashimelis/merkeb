use anyhow::{Context, Result, bail};
use clap::Parser;
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;

/// Runs on each server: fetches what should run there from merkebd, builds and
/// supervises the apps, and reports their state and output back.
#[derive(Parser, Debug)]
#[command(name = "merkeb-agent", version, about)]
pub struct Args {
    /// Path to the config file
    #[arg(short, long, env = "MERKEB_AGENT_CONFIG")]
    pub config: Option<PathBuf>,

    /// URL of the merkebd server, e.g. https://merkeb.example.com:8080
    #[arg(long, env = "MERKEB_SERVER")]
    pub server: Option<String>,

    /// API key issued by `merkeb server add` or `merkeb server create`
    #[arg(long, env = "MERKEB_AGENT_KEY", hide_env_values = true)]
    pub api_key: Option<String>,

    /// Directory for downloaded releases
    #[arg(long, env = "MERKEB_AGENT_DATA")]
    pub data_dir: Option<PathBuf>,

    /// PEM certificate to trust when the server uses a private certificate
    #[arg(long)]
    pub ca_cert: Option<PathBuf>,

    /// Skip TLS certificate verification (testing only)
    #[arg(long)]
    pub insecure: bool,

    /// Directory Caddy imports site files from. Setting it makes the agent
    /// route app domains through Caddy.
    #[arg(long, env = "MERKEB_CADDY_DIR")]
    pub caddy_dir: Option<PathBuf>,

    /// Command that makes Caddy reload its configuration
    #[arg(long, env = "MERKEB_CADDY_RELOAD")]
    pub caddy_reload: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct FileConfig {
    server: Option<String>,
    api_key: Option<String>,
    data_dir: Option<PathBuf>,
    ca_cert: Option<PathBuf>,
    #[serde(default)]
    insecure: bool,
    caddy_dir: Option<PathBuf>,
    caddy_reload: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub server: String,
    pub api_key: String,
    pub data_dir: PathBuf,
    pub ca_cert: Option<PathBuf>,
    pub insecure: bool,
    pub caddy_dir: Option<PathBuf>,
    pub caddy_reload: Option<String>,
}

/// Where the config file is looked for when `--config` is not given.
fn default_config_paths() -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::from("agent.toml")];
    if cfg!(unix) {
        paths.push(PathBuf::from("/etc/merkeb/agent.toml"));
    }
    paths
}

fn read_file_config(args: &Args) -> Result<FileConfig> {
    let path = match &args.config {
        Some(path) => {
            if !path.exists() {
                bail!("Config file {} does not exist", path.display());
            }
            Some(path.clone())
        }
        None => default_config_paths().into_iter().find(|p| p.exists()),
    };

    match path {
        Some(path) => {
            let content = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            let config = toml::from_str(&content)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            println!("Loaded config from {}", path.display());
            Ok(config)
        }
        None => Ok(FileConfig::default()),
    }
}

/// Merge the config file with flags and environment. Flags and environment win.
pub fn load(args: Args) -> Result<AgentConfig> {
    let file = read_file_config(&args)?;

    let server = args
        .server
        .or(file.server)
        .context("No server URL. Pass --server or set `server` in agent.toml.")?;
    let api_key = args
        .api_key
        .or(file.api_key)
        .context("No API key. Pass --api-key or set `api_key` in agent.toml.")?;

    let data_dir = args.data_dir.or(file.data_dir).unwrap_or_else(|| {
        dirs::home_dir()
            .map(|home| home.join(".merkeb-agent"))
            .unwrap_or_else(|| PathBuf::from("agent-data"))
    });

    Ok(AgentConfig {
        server: server.trim_end_matches('/').to_string(),
        api_key: api_key.trim().to_string(),
        data_dir,
        ca_cert: args.ca_cert.or(file.ca_cert),
        insecure: args.insecure || file.insecure,
        caddy_dir: args.caddy_dir.or(file.caddy_dir),
        caddy_reload: args.caddy_reload.or(file.caddy_reload),
    })
}
