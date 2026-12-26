use clap::{Args, Parser, Subcommand};

/// Deploy apps to your own servers with one command.
#[derive(Debug, Parser)]
#[command(name = "paas", version, about)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Username
    #[arg(short, long)]
    pub username: String,
    /// Password. Prompted for when omitted.
    #[arg(short, long, env = "PAAS_PASSWORD", hide_env_values = true)]
    pub password: Option<String>,
    /// Server URL, e.g. https://203.0.113.10:8080
    #[arg(short, long, env = "PAAS_SERVER")]
    pub server: Option<String>,
    /// Certificate file to trust, for a server with a self-signed certificate
    #[arg(long, value_name = "FILE")]
    pub ca_cert: Option<std::path::PathBuf>,
    /// Accept any TLS certificate (testing only)
    #[arg(long)]
    pub insecure: bool,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Create the first (administrator) account on a server
    Register(LoginArgs),
    /// Log in to a server
    Login(LoginArgs),
    /// Forget the stored login
    Logout,
    /// Show who you are logged in as
    Whoami,

    /// Create paas.toml for the project in this directory
    Init,
    /// Upload this project and run it
    Deploy {
        /// Server to deploy to (only needed for the first deploy)
        #[arg(short, long)]
        server: Option<String>,
        /// Return as soon as the upload finishes instead of waiting for the app to start
        #[arg(long)]
        no_wait: bool,
    },
    /// Show the app's status
    Status,
    /// List all your apps
    Apps,
    /// Show the app's output
    Logs {
        /// Keep printing new lines as they arrive
        #[arg(short, long)]
        follow: bool,
        /// Number of lines to show
        #[arg(short = 'n', long, default_value_t = 100)]
        lines: i64,
    },
    /// Start a stopped app
    Start,
    /// Stop the app
    Stop,
    /// Restart the app without uploading new code
    Restart,
    /// List the releases kept on the server
    Releases,
    /// Go back to an earlier release without uploading anything
    Rollback {
        /// Release number to go back to, e.g. 3. Defaults to the previous one.
        version: Option<i64>,
    },
    /// Stop the app and delete it from the server
    Delete {
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },

    /// Manage environment variables in paas.toml
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// Manage secrets: encrypted variables kept on the server, not in paas.toml
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Manage the domains that reach this app over HTTPS
    Domain {
        #[command(subcommand)]
        action: DomainAction,
    },
    /// Manage the servers apps run on
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Manage user accounts (administrators only)
    User {
        #[command(subcommand)]
        action: UserAction,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    /// Set a variable: paas env set KEY=VALUE
    Set { key_value: String },
    /// List variables
    List,
    /// Remove a variable
    Remove { key: String },
}

#[derive(Debug, Subcommand)]
pub enum SecretAction {
    /// Set a secret: paas secret set NAME=VALUE, or NAME alone to be prompted
    Set {
        assignment: String,
        /// Do not restart the app now
        #[arg(long)]
        no_restart: bool,
    },
    /// List secret names (values are never shown)
    List,
    /// Remove a secret
    Remove {
        name: String,
        /// Do not restart the app now
        #[arg(long)]
        no_restart: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum DomainAction {
    /// Attach a domain: paas domain add app.example.com
    Add { domain: String },
    /// List the app's domains
    List,
    /// Detach a domain
    Remove { domain: String },
}

#[derive(Debug, Subcommand)]
pub enum ServerAction {
    /// Register a server and print the key for its agent
    Create {
        /// Name for the server
        name: String,
    },
    /// List servers
    List,
    /// Remove a server
    Remove {
        /// Server name
        name: String,
        /// Remove even if apps are still assigned to it
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum UserAction {
    /// Add an account
    Add {
        /// Username
        #[arg(short, long)]
        username: String,
        /// Password. Prompted for when omitted.
        #[arg(short, long)]
        password: Option<String>,
    },
    /// List accounts
    List,
}

pub fn parse_cli() -> Cli {
    Cli::parse()
}
