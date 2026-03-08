mod auth;
mod handlers;
mod middleware;
mod models;
mod repository;
mod tls;

use std::env;

use crate::handlers::agent_handlers::{
    agent_heartbeat, create_agent_key, get_agent, list_agents, register_agent, remove_agent,
};
use crate::handlers::app_handlers::{delete_program, get_live_status, get_program, get_programs, patch_program, post_program, redeploy_program};
use crate::handlers::auth_handlers::{login, register};
use crate::handlers::internal_handlers::{internal_get_app, internal_patch_app};
use crate::handlers::log_handlers::{get_app_logs, post_log};
use crate::middleware::AuthMiddleware;
use crate::repository::agent_repo::{mark_stale_agents_offline, upsert_agent};
use crate::repository::app_repo::mark_stale_apps_stopped;
use crate::repository::log_repo::cleanup_logs;
use crate::tls::TlsConfig;
use actix_web::{App, HttpServer, web};
use sqlx::PgPool;

//db connection
async fn connect_db() -> Result<sqlx::PgPool, sqlx::Error> {
    let database_url = env::var("DATABASE_URL").expect("DATABASE_URL must be set");
    let pool = PgPool::connect(&database_url).await?;

    Ok(pool)
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    //load the environmnet variables at the start of the server
    dotenvy::dotenv().ok();

    let addr = ("127.0.0.1", 8080);
    let pool = connect_db().await.expect("DB connection failed");

    // On startup, mark any apps that were left in RUNNING/PENDING state as STOPPED
    match mark_stale_apps_stopped(&pool).await {
        Ok(_) => println!("Startup: cleaned up stale app records"),
        Err(e) => eprintln!("Startup: failed to clean stale apps: {}", e),
    }

    // Auto-register the "local" agent on startup
    // This ensures backward compatibility - apps without agent_id deploy to local
    let local_api_key_hash = bcrypt::hash("local-agent-key", bcrypt::DEFAULT_COST)
        .unwrap_or_else(|_| "invalid".to_string());
    match upsert_agent(&pool, "local", "127.0.0.1", 8001, &local_api_key_hash, None).await {
        Ok(_) => println!("Startup: local agent registered"),
        Err(e) => eprintln!("Startup: failed to register local agent: {}", e),
    }

    // Run log cleanup on startup
    cleanup_logs(&pool).await;

    // Schedule log cleanup every 24 hours
    let pool_cleanup = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(24 * 60 * 60)).await;
            cleanup_logs(&pool_cleanup).await;
        }
    });

    // Agent health monitor - mark stale agents as OFFLINE every 60 seconds
    let pool_health = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
            // Mark agents as OFFLINE if no heartbeat in last 90 seconds
            match mark_stale_agents_offline(&pool_health, 90).await {
                Ok(count) if count > 0 => {
                    println!("Health monitor: marked {} agents as OFFLINE", count);
                }
                Err(e) => eprintln!("Health monitor error: {}", e),
                _ => {}
            }
        }
    });

    // Load TLS configuration
    let tls_config = TlsConfig::from_env()
        .expect("Failed to load TLS configuration");

    let server = HttpServer::new(move || {
        App::new()
            .wrap(AuthMiddleware)
            .app_data(web::Data::new(pool.clone()))
            // Auth routes (no authentication required)
            .route("/auth/register", web::post().to(register))
            .route("/auth/login", web::post().to(login))
            // Internal routes for agent (no authentication required)
            .route("/internal/apps/{app_id}", web::get().to(internal_get_app))
            .route("/internal/apps/{app_id}", web::patch().to(internal_patch_app))
            .route("/internal/apps/{app_id}/logs", web::post().to(post_log))
            // Agent routes (API key auth for register/heartbeat, JWT for others)
            .route("/agents/register", web::post().to(register_agent))
            .route("/agents/create-key", web::post().to(create_agent_key))
            .route("/agents/{id}/heartbeat", web::post().to(agent_heartbeat))
            .route("/agents", web::get().to(list_agents))
            .route("/agents/{id}", web::get().to(get_agent))
            .route("/agents/{id}", web::delete().to(remove_agent))
            // App routes (authentication required)
            .route("/apps", web::post().to(post_program))
            .route("/apps", web::get().to(get_programs))
            .route("/apps/{app_id}", web::get().to(get_program))
            .route("/apps/{app_id}", web::delete().to(delete_program))
            .route("/apps/{app_id}/status", web::get().to(get_live_status))
            .route("/apps/{app_id}", web::patch().to(patch_program))
            .route("/apps/{app_id}/redeploy", web::post().to(redeploy_program))
            .route("/apps/{app_id}/logs", web::post().to(post_log))
            .route("/apps/{app_id}/logs", web::get().to(get_app_logs))
    });

    if tls_config.enabled {
        let tls_server_config = tls_config.server_config
            .expect("TLS config missing when TLS is enabled");
        println!("paasd is bound to https://{}:{}", addr.0, addr.1);
        server.bind_rustls_0_23(addr, tls_server_config)?.run().await
    } else {
        println!("paasd is bound to http://{}:{}", addr.0, addr.1);
        server.bind(addr)?.run().await
    }
}
