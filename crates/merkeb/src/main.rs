mod api;
mod auth;
mod cli;
mod commands;
mod config;
mod detect;
mod dotenv;
mod keystore;
mod output;
mod pack;
mod project;
mod reach;
mod releases;
mod ssh;

use crate::api::ApiFailure;
use crate::cli::{
    AlertAction, Commands, DbAction, DomainAction, EnvAction, JobAction, OffsiteAction,
    PreviewAction, RegistryAction, SecretAction, ServerAction, TeamAction, TokenAction, UserAction,
    parse_cli,
};
use crate::commands::{
    alerts_cmd, app_cmd, auth_cmd, dashboard_cmd, db_cmd, deploy, domain_cmd, env_cmd, forge_cmd,
    github_cmd, init, install_cmd, jobs_cmd, logs, metrics_cmd, offsite_cmd, preview_cmd,
    registry_cmd, secret_cmd, server_cmd, team_cmd, token_cmd, upgrade_cmd, user_cmd,
};
use reqwest::StatusCode;

/// A password typed as an option stays in the shell's history and shows
/// in the list of running programs.
fn warn_about_typed_password() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let takes_one = matches!(
        args.first().map(String::as_str),
        Some("login" | "register" | "setup" | "user")
    );
    let typed = args.iter().any(|arg| {
        arg == "--password" || arg.starts_with("--password=") || (takes_one && arg == "-p")
    });
    if typed {
        output::warn(
            "A password given as an option stays in your shell's history. Leave it out to be asked for it, or put it in the environment (MERKEB_PASSWORD; MERKEB_NEW_PASSWORD for `merkeb user`).",
        );
    }
}

async fn run(command: Commands) -> anyhow::Result<()> {
    warn_about_typed_password();
    match command {
        Commands::Setup(args) => install_cmd::setup(args).await,
        Commands::Version => upgrade_cmd::version().await,
        Commands::Upgrade { force } => upgrade_cmd::upgrade(force).await,
        Commands::Register(args) => auth_cmd::register(args).await,
        Commands::Login(args) => auth_cmd::login(args).await,
        Commands::Logout { everywhere } => auth_cmd::logout(everywhere).await,
        Commands::Password => auth_cmd::password().await,
        Commands::Token { action } => match action {
            TokenAction::Create { name } => token_cmd::create(name).await,
            TokenAction::List => token_cmd::list().await,
            TokenAction::Remove { name } => token_cmd::remove(name).await,
        },
        Commands::Alerts { action } => match action {
            None | Some(AlertAction::List) => alerts_cmd::list().await,
            Some(AlertAction::Add {
                url,
                name,
                format,
                email,
                smtp,
                smtp_user,
                from,
                all,
            }) => {
                let mail = alerts_cmd::Mail {
                    to: email,
                    server: smtp,
                    user: smtp_user,
                    from,
                };
                alerts_cmd::add(url, name, format, mail, all).await
            }
            Some(AlertAction::Test { name }) => alerts_cmd::test(name).await,
            Some(AlertAction::Remove { name }) => alerts_cmd::remove(name).await,
        },
        Commands::Whoami => auth_cmd::whoami().await,

        Commands::Init => init::init_project(),
        Commands::Deploy {
            server,
            no_wait,
            no_domain,
            no_database,
            import_env,
            no_import_env,
            new,
            force,
            preview,
        } => {
            let import_env = match (import_env, no_import_env) {
                (true, _) => Some(true),
                (_, true) => Some(false),
                _ => None,
            };
            deploy::deploy_project(deploy::DeployOptions {
                server,
                no_wait,
                no_domain,
                no_database,
                import_env,
                new_app: new,
                force,
                preview,
            })
            .await
        }
        Commands::Github { remove: true, .. } => github_cmd::remove().await,
        Commands::Github {
            branch, previews, ..
        } => github_cmd::connect(branch, previews).await,
        Commands::Gitlab { remove: true, .. } => forge_cmd::gitlab_remove().await,
        Commands::Gitlab {
            branch, previews, ..
        } => forge_cmd::gitlab(branch, previews).await,
        Commands::Bitbucket { remove: true, .. } => forge_cmd::bitbucket_remove().await,
        Commands::Bitbucket { branch, .. } => forge_cmd::bitbucket(branch).await,
        Commands::Team { action } => match action {
            None | Some(TeamAction::List) => team_cmd::list().await,
            Some(TeamAction::Create { name }) => team_cmd::create(name).await,
            Some(TeamAction::Show { name }) => team_cmd::show(name).await,
            Some(TeamAction::Add { team, user, role }) => team_cmd::add(team, user, role).await,
            Some(TeamAction::Remove { team, user }) => team_cmd::remove(team, user).await,
            Some(TeamAction::Delete { name }) => team_cmd::delete(name).await,
            Some(TeamAction::Share { team }) => team_cmd::share(team).await,
            Some(TeamAction::Unshare) => team_cmd::unshare().await,
        },
        Commands::Preview { action } => match action {
            None | Some(PreviewAction::List) => preview_cmd::list().await,
            Some(PreviewAction::Delete { name, yes }) => preview_cmd::delete(name, yes).await,
        },
        Commands::Dashboard { port, no_open } => dashboard_cmd::run(port, no_open).await,
        Commands::Status => app_cmd::status().await,
        Commands::Apps => app_cmd::list().await,
        Commands::Logs { follow, lines } => logs::show_logs(follow, lines).await,
        Commands::Start => app_cmd::start().await,
        Commands::Stop => app_cmd::stop().await,
        Commands::Restart => app_cmd::restart().await,
        Commands::Metrics { hours } => metrics_cmd::show(hours).await,
        Commands::Jobs { action } => match action {
            None | Some(JobAction::List) => jobs_cmd::list().await,
            Some(JobAction::Run { name, no_wait }) => jobs_cmd::run(name, no_wait).await,
            Some(JobAction::Runs { name, limit }) => jobs_cmd::runs(name, limit).await,
        },
        Commands::Releases => app_cmd::releases().await,
        Commands::Rollback { version } => app_cmd::rollback(version).await,
        Commands::Delete { yes } => app_cmd::delete(yes).await,

        Commands::Env { action } => match action {
            EnvAction::Set { key_value } => env_cmd::env_set(key_value),
            EnvAction::List => env_cmd::env_list(),
            EnvAction::Remove { key } => env_cmd::env_remove(key),
        },
        Commands::Secret { action } => match action {
            SecretAction::Set {
                assignment,
                no_restart,
            } => secret_cmd::set(assignment, no_restart).await,
            SecretAction::List => secret_cmd::list().await,
            SecretAction::Remove { name, no_restart } => secret_cmd::remove(name, no_restart).await,
        },
        Commands::Registry { action } => match action {
            RegistryAction::Login {
                host,
                username,
                password_stdin,
            } => registry_cmd::login(host, username, password_stdin).await,
            RegistryAction::List => registry_cmd::list().await,
            RegistryAction::Logout { host } => registry_cmd::logout(host).await,
        },
        Commands::Db { action } => match action {
            DbAction::Create {
                name,
                server,
                engine,
            } => db_cmd::create(name, server, engine).await,
            DbAction::List => db_cmd::list().await,
            DbAction::Url { name } => db_cmd::url(name).await,
            DbAction::Connect { name } => db_cmd::connect(name, true).await,
            DbAction::Disconnect { name } => db_cmd::connect(name, false).await,
            DbAction::Backup { name, download } => db_cmd::backup(name, download).await,
            DbAction::Backups { name } => db_cmd::backups(name).await,
            DbAction::Download { backup, db, to } => db_cmd::download(db, backup, to).await,
            DbAction::Restore {
                name,
                backup,
                file,
                cancel,
                yes,
            } => {
                if cancel {
                    db_cmd::cancel_restore(name).await
                } else {
                    db_cmd::restore(name, backup, file, yes).await
                }
            }
            DbAction::Delete { name, yes } => db_cmd::delete(name, yes).await,
        },
        Commands::Domain { action } => match action {
            DomainAction::Add { domain } => domain_cmd::add(domain).await,
            DomainAction::List => domain_cmd::list().await,
            DomainAction::Remove { domain } => domain_cmd::remove(domain).await,
        },
        Commands::Server { action } => match action {
            ServerAction::Add {
                name,
                install,
                server_url,
                reinstall,
            } => install_cmd::add_server(name, install, server_url, reinstall).await,
            ServerAction::Upgrade(install) => install_cmd::upgrade_server(install).await,
            ServerAction::Create { name } => server_cmd::create(name).await,
            ServerAction::List => server_cmd::list().await,
            ServerAction::Grant { server, user } => server_cmd::grant(server, user).await,
            ServerAction::Revoke { server, user } => server_cmd::revoke(server, user).await,
            ServerAction::ResetPassword { ssh, username } => {
                install_cmd::reset_password(ssh, username).await
            }
            ServerAction::Uninstall {
                ssh,
                keep_data,
                yes,
            } => install_cmd::uninstall(ssh, keep_data, yes).await,
            ServerAction::Backup { file, no_databases } => {
                offsite_cmd::download(file, no_databases).await
            }
            ServerAction::Remove { name, force, yes } => server_cmd::remove(name, force, yes).await,
        },
        Commands::Offsite { action } => match action {
            OffsiteAction::Set(args) => offsite_cmd::set(args).await,
            OffsiteAction::Status => offsite_cmd::status().await,
            OffsiteAction::Key => offsite_cmd::key().await,
            OffsiteAction::Remove => offsite_cmd::remove().await,
        },
        Commands::Audit { lines, user } => user_cmd::audit(lines, user).await,
        Commands::User { action } => match action {
            UserAction::Add {
                username,
                password,
                server,
            } => user_cmd::add(username, password, server).await,
            UserAction::List => user_cmd::list().await,
            UserAction::Password { username, password } => {
                user_cmd::password(username, password).await
            }
            UserAction::Remove { username, yes } => user_cmd::remove(username, yes).await,
        },
    }
}

#[tokio::main]
async fn main() {
    let args = parse_cli();

    // Using merkeb keeps one logged in. Not for the commands that log in.
    if !matches!(
        args.command,
        Commands::Setup(_)
            | Commands::Register(_)
            | Commands::Login(_)
            | Commands::Logout { .. }
            | Commands::Init
            | Commands::Env { .. }
    ) {
        auth_cmd::renew_login().await;
    }

    if let Err(e) = run(args.command).await {
        output::error(&format!("{e:#}"));
        // An expired or missing login is the one error with a standard fix.
        if e.downcast_ref::<ApiFailure>()
            .is_some_and(|f| f.status == StatusCode::UNAUTHORIZED)
        {
            output::hint("Run `merkeb login` to log in again.");
        }
        if let Some(advice) = e
            .downcast_ref::<ApiFailure>()
            .and_then(ApiFailure::version_advice)
        {
            output::hint(&advice);
        }
        std::process::exit(1);
    }
}
