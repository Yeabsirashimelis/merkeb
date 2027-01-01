use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Deploy apps to your own servers with one command.
#[derive(Debug, Parser)]
#[command(name = "merkeb", version, about)]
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
    #[arg(short, long, env = "MERKEB_PASSWORD", hide_env_values = true)]
    pub password: Option<String>,
    /// Server URL, e.g. https://203.0.113.10:8080
    #[arg(short, long, env = "MERKEB_SERVER")]
    pub server: Option<String>,
    /// Certificate file to trust, for a server with a self-signed certificate
    #[arg(long, value_name = "FILE")]
    pub ca_cert: Option<std::path::PathBuf>,
    /// Accept any TLS certificate (testing only)
    #[arg(long)]
    pub insecure: bool,
    /// For `register` from another machine than the server: the setup
    /// token from the server's log
    #[arg(long, env = "MERKEB_SETUP_TOKEN", hide_env_values = true)]
    pub setup_token: Option<String>,
}

/// How to reach a server over SSH.
#[derive(Debug, Args)]
pub struct SshArgs {
    /// SSH destination, e.g. root@203.0.113.10
    #[arg(value_name = "USER@HOST")]
    pub target: String,
    /// SSH port, when it is not 22
    #[arg(long)]
    pub ssh_port: Option<u16>,
    /// SSH private key file
    #[arg(short, long, value_name = "FILE")]
    pub identity: Option<std::path::PathBuf>,
}

/// How to reach a server over SSH, and where its programs come from.
#[derive(Debug, Args)]
pub struct InstallArgs {
    /// SSH destination, e.g. root@203.0.113.10
    #[arg(value_name = "USER@HOST")]
    pub target: String,
    /// SSH port, when it is not 22
    #[arg(long)]
    pub ssh_port: Option<u16>,
    /// SSH private key file
    #[arg(short, long, value_name = "FILE")]
    pub identity: Option<std::path::PathBuf>,
    /// Upload Linux builds from this directory instead of downloading the release
    #[arg(long, value_name = "DIR")]
    pub from: Option<std::path::PathBuf>,
    /// Do not install Caddy (apps will have no domains or HTTPS)
    #[arg(long)]
    pub no_proxy: bool,
    /// Do not add swap space on servers with little memory
    #[arg(long)]
    pub no_swap: bool,
    /// Your email address, given to the certificate authorities. With one,
    /// a second authority steps in when Let's Encrypt refuses a certificate
    #[arg(long, value_name = "ADDRESS")]
    pub email: Option<String>,
}

#[derive(Debug, Args)]
pub struct SetupArgs {
    #[command(flatten)]
    pub install: InstallArgs,
    /// Name for this first server
    #[arg(long, default_value = "main")]
    pub name: String,
    /// Address the CLI and other servers use to reach it. Defaults to the SSH host.
    #[arg(long)]
    pub address: Option<String>,
    /// Port for the control server
    #[arg(long, default_value_t = 8443)]
    pub api_port: u16,
    /// Administrator username. Prompted for when omitted.
    #[arg(short, long)]
    pub username: Option<String>,
    /// Administrator password. Prompted for when omitted.
    #[arg(short, long, env = "MERKEB_PASSWORD", hide_env_values = true)]
    pub password: Option<String>,
    /// Bring back a server that was lost: put the snapshot in this file
    /// (from `merkeb server backup`) on the new machine
    #[arg(long, value_name = "FILE", conflicts_with = "restore_offsite")]
    pub restore: Option<PathBuf>,
    /// Bring back a server that was lost from the newest copy in the
    /// storage its backups were copied to. Takes --endpoint, --bucket and
    /// --access-key, as `merkeb offsite set` did
    #[arg(long, requires_all = ["endpoint", "bucket", "access_key"])]
    pub restore_offsite: bool,
    /// With --restore-offsite: address of the storage service
    #[arg(long, requires = "restore_offsite")]
    pub endpoint: Option<String>,
    /// With --restore-offsite: the bucket
    #[arg(long, requires = "restore_offsite")]
    pub bucket: Option<String>,
    /// With --restore-offsite: the storage's region
    #[arg(long, requires = "restore_offsite")]
    pub region: Option<String>,
    /// With --restore-offsite: what the copies' names begin with
    #[arg(long, requires = "restore_offsite")]
    pub prefix: Option<String>,
    /// With --restore-offsite: the access key's id. Its secret is read
    /// from MERKEB_OFFSITE_SECRET_KEY or asked for
    #[arg(long, requires = "restore_offsite")]
    pub access_key: Option<String>,
}

/// A bucket at a storage service that speaks the S3 protocol.
#[derive(Debug, Args)]
pub struct OffsiteArgs {
    /// Address of the storage service, such as
    /// https://s3.eu-central-1.amazonaws.com or
    /// https://<account>.r2.cloudflarestorage.com
    #[arg(long)]
    pub endpoint: String,
    /// The bucket copies go into. It has to exist already
    #[arg(long)]
    pub bucket: String,
    /// The storage's region, when it has regions
    #[arg(long)]
    pub region: Option<String>,
    /// Put in front of every copy's name, to share a bucket
    #[arg(long)]
    pub prefix: Option<String>,
    /// The access key's id. Its secret is read from
    /// MERKEB_OFFSITE_SECRET_KEY or asked for, so that it stays out of
    /// the shell's history
    #[arg(long)]
    pub access_key: String,
}

#[derive(Debug, Subcommand)]
pub enum OffsiteAction {
    /// Copy every backup to a bucket outside the server from now on
    Set(OffsiteArgs),
    /// Show where copies go and how far along they are
    Status,
    /// Show the key that opens copies of the server's own data
    Key,
    /// Stop copying. What is in the bucket stays there
    Remove,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Install merkeb on your first server over SSH and log in to it
    Setup(SetupArgs),
    /// Create the first (administrator) account on a server
    Register(LoginArgs),
    /// Log in to a server
    Login(LoginArgs),
    /// Forget the stored login
    Logout {
        /// End every login of your account, on every computer
        #[arg(long)]
        everywhere: bool,
    },
    /// Change your password. Your other logins stop working
    Password,
    /// Manage access tokens, which let scripts and CI act as you
    Token {
        #[command(subcommand)]
        action: TokenAction,
    },
    /// Teams: work on the same apps with other accounts, each as a
    /// viewer, a developer or an owner
    Team {
        #[command(subcommand)]
        action: Option<TeamAction>,
    },
    /// Be told when an app or a server goes down: in Slack, Discord,
    /// Telegram, ntfy, or at any address that takes a POST
    Alerts {
        #[command(subcommand)]
        action: Option<AlertAction>,
    },
    /// Show who you are logged in as
    Whoami,

    /// Create merkeb.toml for the project in this directory
    Init,
    /// Upload this project and run it
    Deploy {
        /// Server to deploy to (only needed for the first deploy)
        #[arg(short, long)]
        server: Option<String>,
        /// Return as soon as the upload finishes instead of waiting for the app to start
        #[arg(long)]
        no_wait: bool,
        /// Do not give a new app an automatic address
        #[arg(long)]
        no_domain: bool,
        /// Do not create the database the project was found to need
        #[arg(long)]
        no_database: bool,
        /// Store the variables in .env that the server lacks as secrets, without asking
        #[arg(long, conflicts_with = "no_import_env")]
        import_env: bool,
        /// Leave .env alone, without asking
        #[arg(long)]
        no_import_env: bool,
        /// Create the app here although merkeb.toml names one on another server or account
        #[arg(long)]
        new: bool,
        /// Deploy again even when nothing changed since the last release
        #[arg(long)]
        force: bool,
        /// Deploy a preview beside the app, under this name (such as pr-12):
        /// apps of its own with their own address and empty databases.
        /// merkeb.toml is left as it is
        #[arg(long, value_name = "NAME", conflicts_with_all = ["server", "new"])]
        preview: Option<String>,
    },
    /// Deploy on every push to GitLab: writes a job for its pipelines and
    /// gives it an access token
    Gitlab {
        /// Deploy pushes to this branch, not the repository's main one
        #[arg(long)]
        branch: Option<String>,
        /// Stop deploying on push: remove the job, its token and its variable
        #[arg(long, conflicts_with = "branch")]
        remove: bool,
        /// Also deploy a preview of every merge request, and delete it when
        /// the merge request is merged or closed
        #[arg(long, conflicts_with = "remove")]
        previews: bool,
    },
    /// Deploy on every push to Bitbucket: writes a step for its pipelines
    /// and gives it an access token
    Bitbucket {
        /// Deploy pushes to this branch, not the repository's main one
        #[arg(long)]
        branch: Option<String>,
        /// Stop deploying on push: remove the step and its token
        #[arg(long, conflicts_with = "branch")]
        remove: bool,
    },
    /// Previews of this project: list them, or delete one
    Preview {
        #[command(subcommand)]
        action: Option<PreviewAction>,
    },
    /// Deploy on every push to GitHub: writes a workflow for GitHub Actions
    /// and gives it an access token
    Github {
        /// Deploy pushes to this branch, not the repository's main one
        #[arg(long)]
        branch: Option<String>,
        /// Stop deploying on push: remove the workflow, its token and its secret
        #[arg(long, conflicts_with = "branch")]
        remove: bool,
        /// Also deploy a preview of every pull request, and delete it when
        /// the pull request is closed
        #[arg(long, conflicts_with = "remove")]
        previews: bool,
    },
    /// Open the dashboard: your apps, databases and servers in a browser,
    /// served from this computer for as long as the command runs
    Dashboard {
        /// Port on this computer to serve it on
        #[arg(long)]
        port: Option<u16>,
        /// Print the address without opening a browser
        #[arg(long)]
        no_open: bool,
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
    /// Show how much memory and processor the app uses
    Metrics {
        /// How many hours back to show, up to the week that is kept
        #[arg(long, default_value_t = 1)]
        hours: i64,
    },
    /// The commands the app's server runs on a schedule, from [jobs.<name>]
    /// in merkeb.toml: list them, run one now, see how its runs ended
    Jobs {
        #[command(subcommand)]
        action: Option<JobAction>,
    },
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

    /// Manage environment variables in merkeb.toml
    Env {
        #[command(subcommand)]
        action: EnvAction,
    },
    /// Manage secrets: encrypted variables kept on the server, not in merkeb.toml
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Log this app in at the registries its private images come from
    Registry {
        #[command(subcommand)]
        action: RegistryAction,
    },
    /// Manage the domains that reach this app over HTTPS
    Domain {
        #[command(subcommand)]
        action: DomainAction,
    },
    /// Manage databases on the server, their backups and restores
    Db {
        #[command(subcommand)]
        action: DbAction,
    },
    /// Manage the servers apps run on
    Server {
        #[command(subcommand)]
        action: ServerAction,
    },
    /// Keep copies of backups outside the server (administrators only)
    Offsite {
        #[command(subcommand)]
        action: OffsiteAction,
    },
    /// Manage user accounts (administrators only)
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    /// Show who did what on the server (administrators only)
    Audit {
        /// How many entries to show, the newest last
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: i64,
        /// Only what this user did
        #[arg(long)]
        user: Option<String>,
    },

    /// Show the version of this program and of the server
    Version,
    /// Replace this program with the newest release
    Upgrade {
        /// Download and install even if this is already the newest version
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum EnvAction {
    /// Set a variable: merkeb env set KEY=VALUE
    Set { key_value: String },
    /// List variables
    List,
    /// Remove a variable
    Remove { key: String },
}

#[derive(Debug, Subcommand)]
pub enum DbAction {
    /// Create a PostgreSQL or MySQL database on the server. In an app's directory it is
    /// named after the app and the app is given its address in DATABASE_URL
    Create {
        name: Option<String>,
        /// Server to create it on
        #[arg(short, long)]
        server: Option<String>,
        /// The kind of database: postgres (the default), mysql, mongodb or redis
        #[arg(short, long, value_name = "KIND")]
        engine: Option<String>,
    },
    /// List your databases
    List,
    /// Print the address of a database, password included
    Url { name: Option<String> },
    /// Give the app in this directory the address of a database
    Connect { name: Option<String> },
    /// Stop giving the app in this directory the address of a database
    Disconnect { name: Option<String> },
    /// Back a database up now. One is made every day without asking
    Backup {
        name: Option<String>,
        /// Also save the backup on this computer, optionally at this path
        #[arg(long, value_name = "FILE", num_args = 0..=1)]
        download: Option<Option<PathBuf>>,
    },
    /// List the backups of a database
    Backups { name: Option<String> },
    /// Save a backup on this computer: the newest, or the one given
    Download {
        /// Start of the backup's id, from `merkeb db backups`
        backup: Option<String>,
        /// Database, when you have several
        #[arg(long)]
        db: Option<String>,
        /// Where to save it
        #[arg(long, value_name = "FILE")]
        to: Option<PathBuf>,
    },
    /// Replace the contents of a database with a backup or a dump file
    Restore {
        name: Option<String>,
        /// Start of the backup's id, from `merkeb db backups`
        #[arg(long, conflicts_with = "file")]
        backup: Option<String>,
        /// A dump on this computer: from `merkeb db download`, `pg_dump`, `mysqldump`, `mongodump --archive`, SQL, or a Redis `dump.rdb`
        #[arg(long, value_name = "FILE")]
        file: Option<PathBuf>,
        /// Stop a restore that was asked for and has not replaced anything yet
        #[arg(long, conflicts_with_all = ["backup", "file"])]
        cancel: bool,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Delete a database, its contents and its backups
    Delete {
        name: String,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecretAction {
    /// Set a secret: merkeb secret set NAME=VALUE, or NAME alone to be prompted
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
pub enum RegistryAction {
    /// Log in: merkeb registry login ghcr.io --username you (the password is asked for)
    Login {
        /// The registry's host, as in ghcr.io or registry.example.com:5000
        host: String,
        /// Who to log in as. Asked for when left out.
        #[arg(long, short)]
        username: Option<String>,
        /// Read the password or access token from standard input
        #[arg(long)]
        password_stdin: bool,
    },
    /// List where this app is logged in (passwords are never shown)
    List,
    /// Forget the login at a registry
    Logout {
        /// The registry's host
        host: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DomainAction {
    /// Attach a domain: merkeb domain add app.example.com
    Add {
        /// Your domain. Leave it out for an automatic address on the server's IP.
        domain: Option<String>,
    },
    /// List the app's domains
    List,
    /// Detach a domain
    Remove { domain: String },
}

#[derive(Debug, Subcommand)]
pub enum ServerAction {
    /// Install the agent on another Linux server over SSH and connect it
    Add {
        /// Name for the server
        name: String,
        #[command(flatten)]
        install: InstallArgs,
        /// Address the new server uses to reach the control server
        #[arg(long)]
        server_url: Option<String>,
        /// The server exists already: install again with a new key
        #[arg(long)]
        reinstall: bool,
    },
    /// Upgrade the merkeb programs on a server to this CLI's version
    Upgrade(InstallArgs),
    /// Register a server by hand and print the key for its agent
    Create {
        /// Name for the server
        name: String,
    },
    /// List servers
    List,
    /// Let a user deploy to a server
    Grant {
        /// Server name
        server: String,
        /// Username
        user: String,
    },
    /// Stop letting a user deploy to a server. Their apps there stay
    Revoke {
        /// Server name
        server: String,
        /// Username
        user: String,
    },
    /// Give an account a new password on the control server itself, over
    /// SSH: the way back in when the administrator's password is lost
    ResetPassword {
        #[command(flatten)]
        ssh: SshArgs,
        /// The account
        username: String,
    },
    /// Take merkeb off a machine over SSH: its programs, the apps it runs,
    /// their data and databases, and what it installed for them
    Uninstall {
        #[command(flatten)]
        ssh: SshArgs,
        /// Leave the data in place: releases, backups, settings and the
        /// apps' databases
        #[arg(long)]
        keep_data: bool,
        /// Do not ask
        #[arg(long)]
        yes: bool,
    },
    /// Download the control server's own data, with the newest backup of
    /// every database, as one sealed file (administrators only)
    Backup {
        /// Where to save it. Defaults to merkeb-<date>.mkb here
        file: Option<PathBuf>,
        /// Leave the databases' backups out
        #[arg(long)]
        no_databases: bool,
    },
    /// Remove a server
    Remove {
        /// Server name
        name: String,
        /// Remove even if apps are still assigned to it. Their records,
        /// the records of its databases and their backups are deleted
        #[arg(long)]
        force: bool,
        /// With --force: do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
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
        #[arg(short, long, env = "MERKEB_NEW_PASSWORD", hide_env_values = true)]
        password: Option<String>,
        /// A server the account may deploy to. Repeat for several
        #[arg(short, long)]
        server: Vec<String>,
    },
    /// List accounts and the servers they may deploy to
    List,
    /// Set a new password for somebody who lost theirs
    Password {
        username: String,
        /// The new password. Prompted for when omitted.
        #[arg(short, long, env = "MERKEB_NEW_PASSWORD", hide_env_values = true)]
        password: Option<String>,
    },
    /// Remove an account. Its apps and databases become yours
    Remove {
        username: String,
        /// Do not ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TeamAction {
    /// Make a team. You are its first owner
    Create { name: String },
    /// List the teams you are in
    List,
    /// Show a team: its members, apps and databases
    Show { name: String },
    /// Add an account to a team, or change what it is in it
    Add {
        team: String,
        user: String,
        /// viewer: sees. developer: also deploys and changes. owner: also
        /// deletes, and says who is in the team
        #[arg(long, default_value = "developer")]
        role: String,
    },
    /// Take an account out of a team. Your own name leaves it
    Remove { team: String, user: String },
    /// Delete a team. Its apps stay with their owners
    Delete { name: String },
    /// Put the apps of the project in this directory into a team, with
    /// their databases and previews
    Share { team: String },
    /// Take the apps of the project in this directory out of their team
    Unshare,
}

#[derive(Debug, Subcommand)]
pub enum TokenAction {
    /// Create a token and print it, once. Give it to a script as MERKEB_TOKEN
    Create {
        /// What the token is for, e.g. github-actions
        name: String,
    },
    /// List your tokens and when each was last used
    List,
    /// Remove a token. Whatever used it stops working
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
pub enum JobAction {
    /// List the app's jobs, when each runs next and how it last ended
    List,
    /// Run a job now, beside its schedule, and wait for how it ends
    Run {
        name: String,
        /// Do not wait for it to end
        #[arg(long)]
        no_wait: bool,
    },
    /// Show how the last runs of a job ended
    Runs {
        name: String,
        /// How many runs to show, up to the 100 that are kept
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: i64,
    },
}

#[derive(Debug, Subcommand)]
pub enum AlertAction {
    /// List your alerts and when a message last arrived at each
    List,
    /// Add an alert. A test message is sent first, and it is added only
    /// when that arrived
    Add {
        /// The webhook's address. Whoever has it can post there: leave it
        /// out to be asked for it, or put it in MERKEB_ALERT_URL
        url: Option<String>,
        /// What to call it. Without a name it is called after its kind
        #[arg(long)]
        name: Option<String>,
        /// What the address takes, when it cannot be told from it: slack,
        /// discord, teams, telegram, ntfy or json
        #[arg(long)]
        format: Option<String>,
        /// Be told by email, at this address (may be given more than
        /// once). Needs --smtp
        #[arg(long, value_name = "ADDRESS")]
        email: Vec<String>,
        /// The mail server that sends the email, as your mail provider
        /// names it: smtp.example.com, or smtp.example.com:587 for a
        /// port other than 465
        #[arg(long, value_name = "HOST[:PORT]")]
        smtp: Option<String>,
        /// Who to log in to the mail server as. The password is asked
        /// for, or read from MERKEB_SMTP_PASSWORD
        #[arg(long, value_name = "USER")]
        smtp_user: Option<String>,
        /// The address the email is sent from, when it is not the one
        /// that logs in
        #[arg(long, value_name = "ADDRESS")]
        from: Option<String>,
        /// For an administrator: be told about everybody's apps
        #[arg(long)]
        all: bool,
    },
    /// Send a test message to one alert, or to all of yours
    Test { name: Option<String> },
    /// Remove an alert
    Remove { name: String },
}

pub fn parse_cli() -> Cli {
    Cli::parse()
}

#[derive(Debug, Subcommand)]
pub enum PreviewAction {
    /// List the previews of this project
    List,
    /// Delete a preview: its apps, and the databases made for it
    Delete {
        /// The name it was deployed under, such as pr-12
        name: String,
        /// Do not ask first
        #[arg(short, long)]
        yes: bool,
    },
}
