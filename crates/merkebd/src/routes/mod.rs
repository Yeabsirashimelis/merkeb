pub mod accounts;
pub mod agent_api;
pub mod alerts;
pub mod apps;
pub mod databases;
pub mod jobs;
pub mod offsite;
pub mod servers;
pub mod settings;
pub mod teams;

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
        .route("/auth/refresh", web::post().to(accounts::refresh))
        .route("/auth/password", web::post().to(accounts::change_password))
        .route(
            "/auth/logout-everywhere",
            web::post().to(accounts::logout_everywhere),
        )
        .route("/alerts", web::get().to(alerts::list))
        .route("/alerts", web::post().to(alerts::add))
        .route("/alerts/{name}/test", web::post().to(alerts::test))
        .route("/alerts/{name}", web::delete().to(alerts::remove))
        .route("/auth/tokens", web::get().to(accounts::list_tokens))
        .route("/auth/tokens", web::post().to(accounts::create_token_route))
        .route(
            "/auth/tokens/{name}",
            web::delete().to(accounts::remove_token),
        )
        .route("/users", web::get().to(accounts::list_users))
        .route("/users", web::post().to(accounts::add_user))
        .route("/users/{username}", web::delete().to(accounts::remove_user))
        .route(
            "/users/{username}/password",
            web::put().to(accounts::reset_password),
        )
        .route(
            "/servers/{name}/access/{username}",
            web::put().to(accounts::grant_access),
        )
        .route(
            "/servers/{name}/access/{username}",
            web::delete().to(accounts::revoke_access),
        )
        .route("/teams", web::get().to(teams::list))
        .route("/teams", web::post().to(teams::create))
        .route("/teams/{name}", web::get().to(teams::get))
        .route("/teams/{name}", web::delete().to(teams::delete))
        .route(
            "/teams/{name}/members/{username}",
            web::put().to(teams::set_member),
        )
        .route(
            "/teams/{name}/members/{username}",
            web::delete().to(teams::remove_member),
        )
        .route("/apps/{id}/servers", web::put().to(apps::set_servers))
        .route("/apps/{id}/team", web::put().to(teams::share_app))
        .route("/apps/{id}/team", web::delete().to(teams::unshare_app))
        // Servers
        .route("/audit", web::get().to(accounts::audit))
        .route("/offsite", web::get().to(offsite::status))
        .route("/offsite", web::put().to(offsite::set))
        .route("/offsite", web::delete().to(offsite::remove))
        .route("/offsite/key", web::get().to(offsite::key))
        .route("/snapshot", web::get().to(offsite::download))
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
        .route("/apps/{id}/metrics", web::get().to(apps::get_metrics))
        .route("/apps/{id}/jobs", web::get().to(jobs::list))
        .route("/apps/{id}/jobs/{name}/run", web::post().to(jobs::run))
        .route("/apps/{id}/jobs/{name}/runs", web::get().to(jobs::runs))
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
        .route(
            "/apps/{id}/registries",
            web::get().to(settings::list_registries),
        )
        .route(
            "/apps/{id}/registries/{host}",
            web::put().to(settings::set_registry),
        )
        .route(
            "/apps/{id}/registries/{host}",
            web::delete().to(settings::remove_registry),
        )
        .route("/apps/{id}/domains", web::get().to(settings::list_domains))
        .route("/apps/{id}/domains", web::post().to(settings::add_domain))
        .route(
            "/apps/{id}/domains/{domain}",
            web::delete().to(settings::remove_domain),
        )
        .route("/apps/{id}/mounts", web::put().to(settings::set_mounts))
        // Databases
        .route("/databases", web::get().to(databases::list))
        .route("/databases", web::post().to(databases::create))
        .route("/databases/{name}", web::get().to(databases::get))
        .route("/databases/{name}", web::delete().to(databases::delete))
        .route("/databases/{name}/url", web::get().to(databases::get_url))
        .route(
            "/databases/{name}/apps/{app}",
            web::put().to(databases::attach),
        )
        .route(
            "/databases/{name}/apps/{app}",
            web::delete().to(databases::detach),
        )
        .route(
            "/databases/{name}/backups",
            web::get().to(databases::list_backups),
        )
        .route(
            "/databases/{name}/backups",
            web::post().to(databases::request_backup),
        )
        .route(
            "/databases/{name}/backups",
            web::put().to(databases::upload_backup),
        )
        .route(
            "/databases/{name}/backups/{id}",
            web::get().to(databases::get_backup),
        )
        .route(
            "/databases/{name}/backups/{id}",
            web::delete().to(databases::delete_backup),
        )
        .route(
            "/databases/{name}/backups/{id}/file",
            web::get().to(databases::download_backup),
        )
        .route(
            "/databases/{name}/restores",
            web::post().to(databases::request_restore),
        )
        .route(
            "/databases/{name}/restores/{id}",
            web::get().to(databases::get_restore),
        )
        // Agents
        .route(
            "/agent/databases/{id}/status",
            web::post().to(databases::agent_status),
        )
        .route(
            "/agent/backups/{id}",
            web::put().to(databases::agent_upload_backup),
        )
        .route(
            "/agent/backups/{id}",
            web::get().to(databases::agent_download_backup),
        )
        .route(
            "/agent/backups/{id}/state",
            web::get().to(databases::agent_backup_state),
        )
        .route(
            "/agent/backups/{id}/failed",
            web::post().to(databases::agent_backup_failed),
        )
        .route(
            "/agent/restores/{id}",
            web::post().to(databases::agent_restore_done),
        )
        .route(
            "/agent/restores/{id}/begin",
            web::post().to(databases::agent_restore_begin),
        )
        .route(
            "/databases/{name}/restores",
            web::delete().to(databases::cancel_restore),
        )
        .route("/agent/spec", web::get().to(agent_api::spec))
        .route("/agent/report", web::post().to(agent_api::report))
        .route("/agent/logs", web::post().to(agent_api::push_logs))
        .route("/agent/jobs/runs", web::post().to(agent_api::job_run))
        .route(
            "/agent/releases/{id}/artifact",
            web::get().to(agent_api::download_artifact),
        );
}
