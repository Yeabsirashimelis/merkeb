use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Register a new account
    Register {
        /// Username
        #[arg(short, long)]
        username: String,
        /// Password
        #[arg(short, long)]
        password: String,
        /// Server URL (default: http://127.0.0.1:8080)
        #[arg(short, long)]
        server: Option<String>,
        /// Accept invalid TLS certificates (for self-signed certs)
        #[arg(short, long)]
        insecure: bool,
    },
    /// Login to your account
    Login {
        /// Username
        #[arg(short, long)]
        username: String,
        /// Password
        #[arg(short, long)]
        password: String,
        /// Server URL (default: http://127.0.0.1:8080)
        #[arg(short, long)]
        server: Option<String>,
        /// Accept invalid TLS certificates (for self-signed certs)
        #[arg(short, long)]
        insecure: bool,
    },
    /// Remove stored credentials
    Logout,
    /// Initialize a new project
    Init,
    /// Deploy the project
    Deploy {
        /// Deploy to remote server
        #[arg(short, long)]
        remote: bool,
    },
    /// Redeploy a running project
    Redeploy {
        /// Redeploy on remote server
        #[arg(short, long)]
        remote: bool,
    },
    /// Show application status
    Status {
        /// Check status on remote server
        #[arg(short, long)]
        remote: bool,
    },
    /// Show application logs
    Logs {
        #[arg(short, long)]
        follow: bool,
        /// Get logs from remote server
        #[arg(long)]
        remote: bool,
    },
    /// Stop the application
    Stop {
        /// Stop on remote server
        #[arg(short, long)]
        remote: bool,
    },
    /// Manage environment variables
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// Manage remote server configuration
    Remote {
        #[command(subcommand)]
        action: RemoteAction,
    },
    /// Setup paasd on remote server
    SetupServer,
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    Set { key_value: String },
    List,
    Remove { key: String },
}

#[derive(Debug, Subcommand)]
pub enum RemoteAction {
    /// Add/configure a remote server
    Add {
        /// Server IP or hostname
        #[arg(short = 'H', long)]
        host: String,
        /// SSH username
        #[arg(short, long)]
        user: String,
        /// SSH password
        #[arg(short, long)]
        password: String,
        /// SSH port (default: 22)
        #[arg(short = 'P', long)]
        port: Option<u16>,
        /// Remote deploy path (default: /home/deploy/apps)
        #[arg(short, long)]
        deploy_path: Option<String>,
    },
    /// Remove remote server configuration
    Remove,
    /// Show current remote server configuration
    Show,
}

pub fn parse_cli() -> Cli {
    Cli::parse()
}
