use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use ssh2::Session;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};

/// Remote server configuration
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RemoteConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub deploy_path: Option<String>,
}

impl RemoteConfig {
    pub fn is_configured(&self) -> bool {
        self.host.is_some() && self.user.is_some() && self.password.is_some()
    }

    pub fn get_host(&self) -> Result<&str> {
        self.host.as_deref().context("Remote host not configured")
    }

    pub fn get_port(&self) -> u16 {
        self.port.unwrap_or(22)
    }

    pub fn get_user(&self) -> Result<&str> {
        self.user.as_deref().context("Remote user not configured")
    }

    pub fn get_password(&self) -> Result<&str> {
        self.password.as_deref().context("Remote password not configured")
    }

    pub fn get_deploy_path(&self) -> &str {
        self.deploy_path.as_deref().unwrap_or("/home/deploy/apps")
    }
}

/// SSH connection wrapper
pub struct SshConnection {
    session: Session,
    config: RemoteConfig,
}

impl SshConnection {
    /// Connect to remote server with password authentication
    pub fn connect(config: &RemoteConfig) -> Result<Self> {
        let host = config.get_host()?;
        let port = config.get_port();
        let user = config.get_user()?;
        let password = config.get_password()?;

        let addr = format!("{}:{}", host, port);
        let tcp = TcpStream::connect(&addr)
            .with_context(|| format!("Failed to connect to {}", addr))?;

        let mut session = Session::new()
            .context("Failed to create SSH session")?;

        session.set_tcp_stream(tcp);
        session.handshake()
            .context("SSH handshake failed")?;

        session.userauth_password(user, password)
            .context("SSH authentication failed. Check username/password.")?;

        if !session.authenticated() {
            bail!("SSH authentication failed");
        }

        Ok(Self {
            session,
            config: config.clone(),
        })
    }

    /// Execute a command on the remote server
    pub fn exec(&self, command: &str) -> Result<String> {
        let mut channel = self.session.channel_session()
            .context("Failed to open SSH channel")?;

        channel.exec(command)
            .with_context(|| format!("Failed to execute: {}", command))?;

        let mut output = String::new();
        channel.read_to_string(&mut output)
            .context("Failed to read command output")?;

        channel.wait_close().ok();

        Ok(output)
    }

    /// Upload a single file to the remote server
    pub fn upload_file(&self, local_path: &Path, remote_path: &str) -> Result<()> {
        let content = fs::read(local_path)
            .with_context(|| format!("Failed to read local file: {}", local_path.display()))?;

        let mut remote_file = self.session.scp_send(
            Path::new(remote_path),
            0o644,
            content.len() as u64,
            None,
        ).with_context(|| format!("Failed to create remote file: {}", remote_path))?;

        remote_file.write_all(&content)
            .context("Failed to write to remote file")?;

        remote_file.send_eof()?;
        remote_file.wait_eof()?;
        remote_file.close()?;
        remote_file.wait_close()?;

        Ok(())
    }

    /// Upload a directory to the remote server
    pub fn upload_directory(&self, local_dir: &Path, remote_dir: &str) -> Result<u32> {
        // Create remote directory
        self.exec(&format!("mkdir -p {}", remote_dir))?;

        let mut file_count = 0;

        // Use ignore crate to respect .gitignore
        let walker = ignore::WalkBuilder::new(local_dir)
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                // Skip common unnecessary directories
                !matches!(name.as_ref(), "node_modules" | ".git" | "target" | "__pycache__" | ".venv" | "venv" | "dist" | "build" | ".next")
            })
            .build();

        for entry in walker {
            let entry = entry?;
            let path = entry.path();

            if path.is_file() {
                let relative = path.strip_prefix(local_dir)?;
                let remote_path = format!("{}/{}", remote_dir, relative.to_string_lossy().replace("\\", "/"));

                // Create parent directory on remote
                if let Some(parent) = Path::new(&remote_path).parent() {
                    self.exec(&format!("mkdir -p {}", parent.to_string_lossy()))?;
                }

                self.upload_file(path, &remote_path)?;
                file_count += 1;
            }
        }

        Ok(file_count)
    }

    /// Check if paasd is running on the remote server
    pub fn check_paasd(&self) -> Result<bool> {
        let output = self.exec("curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8080/auth/login 2>/dev/null || echo 'failed'")?;
        Ok(output.trim() != "failed" && !output.is_empty())
    }

    /// Get the paasd API URL (always localhost on remote since we SSH in)
    #[allow(dead_code)]
    pub fn paasd_url(&self) -> String {
        "http://127.0.0.1:8080".to_string()
    }

    /// Get the remote deploy path for an app
    pub fn app_path(&self, app_name: &str) -> String {
        format!("{}/{}", self.config.get_deploy_path(), app_name)
    }
}

/// Get remote config file path
pub fn remote_config_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not find home directory")?;
    Ok(home.join(".paas").join("remote.toml"))
}

/// Load remote configuration
pub fn load_remote_config() -> Result<RemoteConfig> {
    let path = remote_config_path()?;

    if !path.exists() {
        return Ok(RemoteConfig::default());
    }

    let content = fs::read_to_string(&path)
        .with_context(|| format!("Failed to read {}", path.display()))?;

    toml::from_str(&content)
        .with_context(|| format!("Failed to parse {}", path.display()))
}

/// Save remote configuration
pub fn save_remote_config(config: &RemoteConfig) -> Result<()> {
    let path = remote_config_path()?;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
    }

    let content = toml::to_string_pretty(config)
        .context("Failed to serialize remote config")?;

    fs::write(&path, content)
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Clear remote configuration
pub fn clear_remote_config() -> Result<()> {
    let path = remote_config_path()?;

    if path.exists() {
        fs::remove_file(&path)
            .with_context(|| format!("Failed to remove {}", path.display()))?;
    }

    Ok(())
}
