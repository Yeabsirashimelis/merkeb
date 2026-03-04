use crate::{
    cli::{Commands, EnvAction, parse_cli},
    commands::{
        auth_cmd, deploy::deploy_project, init::init_project, logs::show_logs,
        redeploy::redeploy_project, status::check_status, stop::stop_application,
    },
};

mod auth;
mod cli;
mod commands;
mod config;
mod http_client;
mod output;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_cli();

    match args.command {
        Commands::Register { username, password, server } => {
            auth_cmd::register(username, password, server).await
        }
        Commands::Login { username, password, server } => {
            auth_cmd::login(username, password, server).await
        }
        Commands::Logout => auth_cmd::logout(),
        Commands::Init => init_project(),
        Commands::Deploy => deploy_project().await,
        Commands::Redeploy => redeploy_project().await,
        Commands::Status => check_status().await,
        Commands::Logs { follow } => show_logs(follow).await,
        Commands::Stop => stop_application().await,
        Commands::Env { action } => match action {
            EnvAction::Set { key_value } => commands::env_cmd::env_set(key_value),
            EnvAction::List => commands::env_cmd::env_list(),
            EnvAction::Remove { key } => commands::env_cmd::env_remove(key),
        },
    }
}
