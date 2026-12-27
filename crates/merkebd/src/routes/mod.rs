pub mod accounts;
pub mod agent_api;
pub mod apps;
pub mod servers;
pub mod settings;

use actix_web::{HttpResponse, web};

/// `GET /health` — unauthenticated liveness check.
async fn health() -> HttpResponse {
    HttpResponse::Ok().json(serde_json::json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

/// Register every route. Authentication is declared by each handler through
/// its extractor arguments, not here.
pub fn configure(cfg: &mut web::ServiceConfig) {
    cfg.route("/health", web::get().to(health))
        // Accounts
        .route("/auth/register", web::post().to(accounts::register))
        .route("/auth/login", web::post().to(accounts::login))
        .route("/auth/me", web::get().to(accounts::me))
        .route("/users", web::get().to(accounts::list_users))
        .route("/users", web::post().to(accounts::add_user))
        // Servers
        .route("/servers", web::get().to(servers::list_servers))
        .route("/servers", web::post().to(servers::create_server))
        .route("/servers/{name}", web::delete().to(servers::remove_server))
        .route("/servers/{name}/key", web::post().to(servers::rotate_key))
        // Apps
        .route("/apps", web::get().to(apps::list_apps))
        .route("/apps", web::post().to(apps::create_app))
        .route("/apps/{id}", web::get().to(apps::get_app))
        .route("/apps/{id}", web::delete().to(apps::delete_app))
        .route("/apps/{id}/start", web::post().to(apps::start_app))
        .route("/apps/{id}/stop", web::post().to(apps::stop_app))
        .route("/apps/{id}/restart", web::post().to(apps::restart_app))
        .route("/apps/{id}/rollback", web::post().to(apps::rollback))
        .route("/apps/{id}/logs", web::get().to(apps::get_logs))
        .route("/apps/{id}/releases", web::get().to(apps::list_releases))
        .route("/apps/{id}/releases", web::post().to(apps::create_release))
        .route(
            "/apps/{id}/releases/{release}/artifact",
            web::put().to(apps::upload_artifact),
        )
        // Secrets and domains
        .route("/apps/{id}/secrets", web::get().to(settings::list_secrets))
        .route(
            "/apps/{id}/secrets/{name}",
            web::put().to(settings::set_secret),
        )
        .route(
            "/apps/{id}/secrets/{name}",
            web::delete().to(settings::remove_secret),
        )
        .route("/apps/{id}/domains", web::get().to(settings::list_domains))
        .route("/apps/{id}/domains", web::post().to(settings::add_domain))
        .route(
            "/apps/{id}/domains/{domain}",
            web::delete().to(settings::remove_domain),
        )
        .route("/apps/{id}/mounts", web::put().to(settings::set_mounts))
        // Agents
        .route("/agent/spec", web::get().to(agent_api::spec))
        .route("/agent/report", web::post().to(agent_api::report))
        .route("/agent/logs", web::post().to(agent_api::push_logs))
        .route(
            "/agent/releases/{id}/artifact",
            web::get().to(agent_api::download_artifact),
        );
}
