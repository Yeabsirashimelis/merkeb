use crate::{
    cli::{AgentAction, Commands, EnvAction, RemoteAction, parse_cli},
    commands::{
        agent_cmd, auth_cmd, deploy::deploy_project, init::init_project, logs::show_logs,
        redeploy::redeploy_project, remote_cmd, remote_deploy, status::check_status,
        stop::stop_application,
    },
};

mod auth;
mod cli;
mod commands;
mod config;
mod http_client;
mod output;
mod remote;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = parse_cli();

    match args.command {
        Commands::Register { username, password, server, insecure } => {
            auth_cmd::register(username, password, server, insecure).await
        }
        Commands::Login { username, password, server, insecure } => {
            auth_cmd::login(username, password, server, insecure).await
        }
        Commands::Logout => auth_cmd::logout(),
        Commands::Init => init_project(),
        Commands::Deploy { remote, agent } => {
            if remote {
                remote_deploy::deploy_remote().await
            } else {
                deploy_project(agent).await
            }
        }
        Commands::Redeploy { remote } => {
            if remote {
                remote_deploy::redeploy_remote().await
            } else {
                redeploy_project().await
            }
        }
        Commands::Status { remote } => {
            if remote {
                remote_deploy::status_remote().await
            } else {
                check_status().await
            }
        }
        Commands::Logs { follow, remote } => {
            if remote {
                remote_deploy::logs_remote(follow).await
            } else {
                show_logs(follow).await
            }
        }
        Commands::Stop { remote } => {
            if remote {
                remote_deploy::stop_remote().await
            } else {
                stop_application().await
            }
        }
        Commands::Env { action } => match action {
            EnvAction::Set { key_value } => commands::env_cmd::env_set(key_value),
            EnvAction::List => commands::env_cmd::env_list(),
            EnvAction::Remove { key } => commands::env_cmd::env_remove(key),
        },
        Commands::Remote { action } => match action {
            RemoteAction::Add { host, user, password, port, deploy_path } => {
                remote_cmd::remote_add(host, user, password, port, deploy_path)
            }
            RemoteAction::Remove => remote_cmd::remote_remove(),
            RemoteAction::Show => remote_cmd::remote_show(),
        },
        Commands::SetupServer => remote_cmd::setup_server().await,
        Commands::Agent { action } => match action {
            AgentAction::CreateKey { name } => agent_cmd::create_agent_key(&name).await,
            AgentAction::Show { name_or_id } => agent_cmd::show_agent(&name_or_id).await,
            AgentAction::Remove { name_or_id } => agent_cmd::remove_agent(&name_or_id).await,
        },
        Commands::Agents => agent_cmd::list_agents().await,
    }
}
