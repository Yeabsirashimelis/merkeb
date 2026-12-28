mod address;
mod auth;
mod config;
mod db;
mod error;
mod repo;
mod routes;
mod state;
mod throttle;
mod tls;
mod vault;

use crate::config::Config;
use crate::state::AppState;
use crate::tls::TlsMode;
use actix_web::{App, HttpServer, web};
use std::time::Duration;

/// An agent is considered offline after this long without contact. Agents
/// check in at least every 30 seconds.
const AGENT_TIMEOUT_SECS: i64 = 90;

const HELP: &str = "\
merkebd, the merkeb control server

Usage: merkebd [--version] [--help]
       merkebd reset-password <username>

`reset-password` gives an account a new, random password and prints it: the
way back in for an administrator who lost theirs. It has to be run on the
server, as the user merkebd runs as, with the same settings.

merkebd takes its settings from environment variables (or a .env file in the
working directory):

  MERKEB_BIND               address to listen on (default 127.0.0.1:8080)
  MERKEB_DATA_DIR           database, releases and keys (default ~/.merkebd)
  MERKEB_TLS                off, auto (self-signed certificate) or on
  MERKEB_TLS_HOSTS          names and addresses for the auto certificate
  TLS_CERT_PATH             certificate file for MERKEB_TLS=on
  TLS_KEY_PATH              private key file for MERKEB_TLS=on
  JWT_SECRET                signing key for login tokens (generated when unset)
  MERKEB_MASTER_KEY         64 hex characters that encrypt secrets (generated when unset)
  MERKEB_OPEN_REGISTRATION  let anyone register an account
  MERKEB_SETUP_TOKEN        what creating the first account from another
                            machine takes (generated and logged when unset)
  MERKEB_MAX_BACKUP_MB      largest database dump a user may upload (default 10240)
  MERKEB_MAX_UPLOAD_MB      largest release archive (default 512)
  MERKEB_KEEP_RELEASES      releases kept per app (default 10)
  MERKEB_PUBLIC_HOST        address of this server as the internet sees it
";

/// What merkebd was started to do.
enum Task {
    Serve,
    ResetPassword(String),
}

/// merkebd has no options beyond these; anything else is a mistake worth
/// reporting instead of silently starting a server.
fn handle_arguments() -> Task {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => Task::Serve,
        Some("reset-password") => match (args.next(), args.next()) {
            (Some(username), None) => Task::ResetPassword(username),
            _ => {
                eprintln!("error: usage: merkebd reset-password <username>");
                std::process::exit(2);
            }
        },
        Some("--version" | "-V") => {
            println!("merkebd {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Some("--help" | "-h") => {
            print!("{HELP}");
            std::process::exit(0);
        }
        Some(other) => {
            eprintln!("error: unexpected argument '{other}'. Run merkebd --help.");
            std::process::exit(2);
        }
    }
}

/// Give an account a new random password, and end its logins.
async fn reset_password(db: &db::Db, username: &str) -> Result<String, String> {
    let user = repo::users::find_by_username(db, username)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("there is no account named '{username}'"))?;
    let password = uuid::Uuid::new_v4().simple().to_string();
    let hash = auth::hash_password(&password).map_err(|e| e.to_string())?;
    repo::users::set_password(db, user.id, &hash)
        .await
        .map_err(|e| e.to_string())?;
    Ok(password)
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let task = handle_arguments();
    dotenvy::dotenv().ok();
    // One TLS backend for the whole process, chosen explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env().expect("Failed to load configuration");
    auth::init_jwt_secret(config.jwt_secret.clone());

    let db = db::connect(&config.database_path())
        .await
        .expect("Failed to open the database");
    if let Task::ResetPassword(username) = &task {
        match reset_password(&db, username).await {
            Ok(password) => {
                println!("New password for '{username}': {password}");
                println!("Log in with it and choose your own with `merkeb password`.");
                return Ok(());
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    println!("Data directory: {}", config.data_dir.display());

    // Nothing has been heard from any agent yet in this process.
    if let Err(e) = repo::agents::mark_stale_offline(&db, AGENT_TIMEOUT_SECS).await {
        eprintln!("Startup: could not refresh server status: {e}");
    }
    repo::logs::cleanup(&db).await;

    let cleanup_db = db.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            repo::logs::cleanup(&cleanup_db).await;
        }
    });

    let health_db = db.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            match repo::agents::mark_stale_offline(&health_db, AGENT_TIMEOUT_SECS).await {
                Ok(count) if count > 0 => println!("Marked {count} server(s) offline"),
                Ok(_) => {}
                Err(e) => eprintln!("Server health check failed: {e}"),
            }
        }
    });

    let tls = TlsMode::from_env()
        .and_then(|mode| {
            let server_config = mode.server_config(&config.data_dir)?;
            if matches!(mode, TlsMode::Auto { .. }) {
                println!(
                    "Certificate for clients: {}",
                    tls::self_signed_cert_path(&config.data_dir).display()
                );
            }
            Ok(server_config)
        })
        .unwrap_or_else(|e| {
            eprintln!("error: TLS configuration: {e}");
            std::process::exit(2);
        });
    // What only the key in the data directory can open.
    let sealed = repo::secrets::count_sealed(&db).await.unwrap_or(0);
    let vault = vault::Vault::open(&config.data_dir, sealed).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    // Made ready now, so that the first login with an unknown name takes
    // no longer than any other.
    tokio::task::spawn_blocking(|| auth::waste_a_verification(""));
    let bind = config.bind.clone();
    let state = web::Data::new(AppState::new(db, config, vault));
    if repo::users::count(&state.db).await.unwrap_or(1) == 0 {
        println!("This server has no administrator yet.");
        if state.config.setup_token.is_none() {
            println!(
                "Create the first account from this machine with `merkeb register`, or from another with `merkeb register --setup-token {}`.",
                state.setup_token
            );
        }
    }

    // Automatic database backups.
    let backup_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Err(e) = routes::databases::schedule_backups(&backup_state).await {
                eprintln!("Scheduling database backups failed: {e}");
            }
        }
    });

    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .app_data(web::JsonConfig::default().limit(8 * 1024 * 1024))
            .wrap(
                actix_web::middleware::DefaultHeaders::new()
                    .add((shared::VERSION_HEADER, env!("CARGO_PKG_VERSION"))),
            )
            .configure(routes::configure)
    })
    // Agents hold spec requests open; do not cut them off on shutdown for long.
    .shutdown_timeout(5);

    match tls {
        Some(tls_server_config) => {
            println!("merkebd is listening on https://{bind}");
            server
                .bind_rustls_0_23(bind.as_str(), tls_server_config)?
                .run()
                .await
        }
        None => {
            println!("merkebd is listening on http://{bind}");
            server.bind(bind.as_str())?.run().await
        }
    }
}
