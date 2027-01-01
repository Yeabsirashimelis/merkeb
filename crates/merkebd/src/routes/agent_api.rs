//! Endpoints called by agents. Every handler takes an [`AgentAuth`], so each
//! request must carry a valid agent key and can only touch that agent's apps.

use crate::auth::AgentAuth;
use crate::error::{ApiError, ApiResult};
use crate::repo::{agents, apps, databases, logs, releases, secrets};
use crate::state::AppState;
use actix_web::{HttpRequest, HttpResponse, web};
use serde::Deserialize;
use shared::{AgentReport, LogLine, SpecResponse};
use std::time::Duration;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

/// Longest a spec request is held open waiting for a change.
const MAX_WAIT_SECS: u64 = 30;
/// Longest log line stored; longer lines are cut.
const MAX_LOG_LINE: usize = 8 * 1024;

#[derive(Deserialize)]
pub struct SpecQuery {
    revision: Option<u64>,
    wait: Option<u64>,
}

/// `GET /agent/spec?revision=N&wait=S` — what this agent should be running.
///
/// When the caller already holds the current revision, the request is held
/// open until something changes or `wait` seconds pass, so agents react to a
/// deploy at once without polling in a tight loop.
pub async fn spec(
    state: web::Data<AppState>,
    agent: AgentAuth,
    query: web::Query<SpecQuery>,
) -> ApiResult<HttpResponse> {
    agents::touch(&state.db, agent.id).await?;

    let mut changes = state.subscribe();
    let current = *changes.borrow_and_update();
    if query.revision == Some(current) {
        let wait = query.wait.unwrap_or(25).min(MAX_WAIT_SECS);
        let _ = tokio::time::timeout(Duration::from_secs(wait), changes.changed()).await;
    }
    let revision = *changes.borrow();

    let mut apps = apps::specs_for_agent(&state.db, agent.id).await?;
    // Databases on other servers that apps here use, each behind a port
    // of this server.
    let reached = crate::repo::tunnels::reached_from(&state.db, agent.id).await?;
    // Secrets join the environment here, and win over merkeb.toml on a clash.
    for app in &mut apps {
        // Where the app's database is, under every name apps look for it,
        // unless merkeb.toml or a secret says otherwise.
        // With databases of several engines, the first is the one the
        // names that belong to no engine speak of.
        let mut addressed = false;
        for stored in databases::ready_for_app(&state.db, app.app_id).await? {
            let through = match stored.agent_id == agent.id {
                true => None,
                false => match reached.iter().find(|r| r.database.id == stored.id) {
                    Some(reached) => Some(reached.port),
                    // No way there: better no address than a wrong one.
                    None => continue,
                },
            };
            match crate::routes::databases::variables(&state, &stored, through) {
                Ok(variables) => {
                    for (name, value) in variables {
                        if name == shared::database::URL_ENV {
                            if !addressed {
                                app.config.env.insert(name.to_string(), value);
                                addressed = true;
                            }
                        } else {
                            app.config.env.entry(name.to_string()).or_insert(value);
                        }
                    }
                }
                Err(e) => eprintln!("Database of app '{}' was skipped: {e}", app.name),
            }
        }
        for (name, sealed) in secrets::sealed_for_app(&state.db, app.app_id).await? {
            match state.vault.unseal(&sealed) {
                Ok(value) => {
                    app.config.env.insert(name, value);
                }
                Err(e) => eprintln!("Secret {name} of app '{}' was skipped: {e}", app.name),
            }
        }
        for (host, username, sealed) in
            crate::repo::registries::sealed_for_app(&state.db, app.app_id).await?
        {
            match state.vault.unseal(&sealed) {
                Ok(password) => app.registries.push(shared::Registry {
                    host,
                    username,
                    password,
                }),
                Err(e) => eprintln!("The login at {host} of app '{}' was skipped: {e}", app.name),
            }
        }
    }
    let databases = crate::routes::databases::specs_for_agent(&state, agent.id).await?;
    let job_requests = crate::repo::jobs::requests_for_agent(&state.db, agent.id).await?;
    // An app on several servers: each of them proves itself to the others.
    let mesh = if crate::repo::instances::takes_part(&state.db, agent.id).await? {
        Some(
            crate::mesh::identity(&state, agent.id)
                .await
                .map_err(ApiError::internal)?,
        )
    } else {
        None
    };
    let mut doors = Vec::new();
    let mut tunnels = Vec::new();
    if mesh.is_some() {
        for stored in crate::repo::tunnels::opened_on(&state.db, agent.id).await? {
            doors.push(shared::Door {
                database: stored.id,
                port: crate::routes::databases::listens_on(&stored),
                token: crate::mesh::pass(&state, stored.id)
                    .await
                    .map_err(ApiError::internal)?,
            });
        }
        for reached in reached {
            tunnels.push(shared::Tunnel {
                database: reached.database.id,
                listen: reached.port,
                to: reached.to,
                token: crate::mesh::pass(&state, reached.database.id)
                    .await
                    .map_err(ApiError::internal)?,
            });
        }
    }
    Ok(HttpResponse::Ok().json(SpecResponse {
        revision,
        apps,
        databases,
        job_requests,
        mesh,
        doors,
        tunnels,
    }))
}

/// `POST /agent/report` — the agent's view of itself and its apps.
pub async fn report(
    state: web::Data<AppState>,
    agent: AgentAuth,
    request: HttpRequest,
    body: web::Json<AgentReport>,
) -> ApiResult<HttpResponse> {
    agents::update_info(&state.db, agent.id, &body).await?;

    let peer = crate::address::client(&request, &state.config);
    let address = crate::address::agent_address(peer, state.config.public_host.as_deref()).await;
    // A machine that came back at another address (a new machine from a
    // snapshot, or a cloud server that was given a new one): the addresses
    // of its apps that were made from the old one go with it.
    let (_, known) = agents::reach(&state.db, agent.id).await?;
    agents::set_address(&state.db, agent.id, address.as_deref()).await?;
    agents::set_seen_from(&state.db, agent.id, crate::address::between_servers(peer)).await?;
    if let (Some(old), Some(new)) = (known.as_deref(), address.as_deref())
        && old != new
    {
        let moved = crate::repo::domains::follow_address(&state.db, agent.id, old, new).await?;
        if moved > 0 {
            println!("Server address changed from {old} to {new}: {moved} app address(es) follow");
            state.notify_agents();
        }
    }

    let mut applied = 0;
    // What the first server of an app sends on to the others depends on
    // how they are: it is told when one of them changes.
    let mut moved = false;
    for app in &body.apps {
        let before = crate::repo::instances::peers(&state.db, app.app_id).await?;
        let own = apps::apply_report(&state.db, agent.id, app).await?;
        applied += own;
        if own > 0 {
            // A release that has just proved itself here goes on to the
            // app's other servers.
            moved |= crate::repo::instances::behind(&state.db, app.app_id).await?;
        } else {
            applied += crate::repo::instances::apply_report(&state.db, agent.id, app).await?;
        }
        // Which release the first server serves decides who else is asked.
        moved |= before != crate::repo::instances::peers(&state.db, app.app_id).await?;
    }
    if moved {
        state.notify_agents();
    }
    let now = chrono::Utc::now();
    for usage in &body.usage {
        crate::repo::metrics::record(&state.db, agent.id, usage, now).await?;
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "applied": applied })))
}

/// `POST /agent/jobs/runs` — how a run of a scheduled job ended. Whoever
/// is told about the app hears of one that failed.
pub async fn job_run(
    state: web::Data<AppState>,
    agent: AgentAuth,
    body: web::Json<shared::JobRunReport>,
) -> ApiResult<HttpResponse> {
    let mut report = body.into_inner();
    if report.outcome.len() > 500 {
        let mut cut = 500;
        while !report.outcome.is_char_boundary(cut) {
            cut -= 1;
        }
        report.outcome.truncate(cut);
    }
    let added = crate::repo::jobs::record(&state.db, agent.id, &report).await?;
    if added
        && !report.ok
        && let Some(app) = crate::repo::jobs::defined(&state.db, report.app_id).await?
    {
        let event = crate::alerts::Event::job_failed(
            &app.name,
            &app.server,
            &report.job,
            &report.outcome,
            chrono::Utc::now(),
        );
        crate::alerts::tell_owner(&state.db, app.owner, report.app_id, &event).await?;
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "recorded": added })))
}

/// `POST /agent/logs` — a batch of output lines from the agent's apps.
pub async fn push_logs(
    state: web::Data<AppState>,
    agent: AgentAuth,
    body: web::Json<Vec<LogLine>>,
) -> ApiResult<HttpResponse> {
    let mut lines = body.into_inner();
    for line in &mut lines {
        if line.message.len() > MAX_LOG_LINE {
            let mut cut = MAX_LOG_LINE;
            while !line.message.is_char_boundary(cut) {
                cut -= 1;
            }
            line.message.truncate(cut);
            line.message.push_str(" …[truncated]");
        }
        if line.stream != "stderr" && line.stream != "system" {
            line.stream = "stdout".to_string();
        }
    }

    let stored = logs::insert_batch(&state.db, agent.id, &lines).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "stored": stored })))
}

/// `GET /agent/releases/{id}/artifact` — download a release archive. Only the
/// agent the app is assigned to may fetch it.
pub async fn download_artifact(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let release_id = path.into_inner();
    let app_id = releases::app_for_agent(&state.db, release_id, agent.id)
        .await?
        .ok_or_else(|| ApiError::not_found("Release not found"))?;

    let archive = crate::offsite::local_release(&state, app_id, release_id)
        .await
        .map_err(ApiError::conflict)?;
    let file = tokio::fs::File::open(archive)
        .await
        .map_err(|_| ApiError::not_found("Release archive is no longer stored"))?;
    let size = file.metadata().await?.len();

    Ok(HttpResponse::Ok()
        .content_type("application/gzip")
        .insert_header(("X-Archive-Size", size.to_string()))
        .streaming(ReaderStream::new(file)))
}
