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
    },
    /// Remove stored credentials
    Logout,
    /// Initialize a new project
    Init,
    /// Deploy the project
    Deploy,
    /// Redeploy a running project
    Redeploy,
    /// Show application status
    Status,
    /// Show application logs
    Logs {
        #[arg(short, long)]
        follow: bool,
    },
    /// Stop the application
    Stop,
    /// Manage environment variables
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    Set { key_value: String },
    List,
    Remove { key: String },
}

pub fn parse_cli() -> Cli {
    Cli::parse()
}
