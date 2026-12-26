mod auth;
mod config;
mod db;
mod error;
mod repo;
mod routes;
mod state;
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

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    dotenvy::dotenv().ok();
    // One TLS backend for the whole process, chosen explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env().expect("Failed to load configuration");
    auth::init_jwt_secret(config.jwt_secret.clone());

    let db = db::connect(&config.database_path())
        .await
        .expect("Failed to open the database");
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
    let vault = vault::Vault::open(&config.data_dir).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    let bind = config.bind.clone();
    let state = web::Data::new(AppState::new(db, config, vault));

    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .app_data(web::JsonConfig::default().limit(8 * 1024 * 1024))
            .configure(routes::configure)
    })
    // Agents hold spec requests open; do not cut them off on shutdown for long.
    .shutdown_timeout(5);

    match tls {
        Some(tls_server_config) => {
            println!("paasd is listening on https://{bind}");
            server
                .bind_rustls_0_23(bind.as_str(), tls_server_config)?
                .run()
                .await
        }
        None => {
            println!("paasd is listening on http://{bind}");
            server.bind(bind.as_str())?.run().await
        }
    }
}
