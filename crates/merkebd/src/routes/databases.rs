//! Databases on the users' servers, and their backups.
//!
//! merkebd keeps what should exist and stores the backups. The agent on the
//! server does the work: it is told about it in its spec and reports back
//! through the `/agent/…` endpoints at the end of this file.

use crate::auth::{AgentAuth, AuthUser};
use crate::error::{ApiError, ApiResult};
use crate::repo::apps;
use crate::repo::databases::{self, Stored};
use crate::routes::apps::{Need, owned_app, permit};
use crate::routes::servers;
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use chrono::Duration;
use futures::StreamExt;
use shared::database::{
    self, CreateDatabase, DatabaseReport, DatabaseSpec, DatabaseUrl, JobResult, RestoreRequest,
};
use std::path::Path;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

/// Port PostgreSQL listens on unless the agent reported another.
/// Automatic backups are made this often, and this many are kept.
const BACKUP_EVERY_HOURS: i64 = 24;
const KEEP_AUTOMATIC: i64 = 7;
/// How many copies made before a restore, and dumps uploaded to restore,
/// are kept.
const KEEP_BEFORE_RESTORE: i64 = 5;
const KEEP_UPLOADED: i64 = 3;
/// A failed automatic backup is tried again after this long.
const RETRY_BACKUP_HOURS: i64 = 1;
/// Backups made by hand are never removed for the user, so there is a
/// number beyond which more are refused.
const MAX_MANUAL: i64 = 50;
/// An upload that was cut short, or the copy of a restore that never ran,
/// is cleared away after this long.
const STALE_HOURS: i64 = 24;
/// How long the record of a finished restore is kept.
const KEEP_RESTORE_DAYS: i64 = 30;
/// How long a server gets to make a database, installing PostgreSQL
/// included, before the database is called failed.
const CREATE_MINUTES: i64 = 30;
/// How long a database waits to be dropped before it says what for.
const DELETE_MINUTES: i64 = 5;

fn new_password() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// The address apps on the same server reach the database at.
pub fn url(state: &AppState, stored: &Stored) -> Result<String, String> {
    let password = state.vault.unseal(&stored.password)?;
    Ok(database::url(
        &stored.engine,
        &stored.name,
        &password,
        "127.0.0.1",
        stored
            .port
            .unwrap_or_else(|| database::default_port(&stored.engine)),
    ))
}

/// What an app connected to the database finds in its environment.
pub fn variables(state: &AppState, stored: &Stored) -> Result<Vec<(&'static str, String)>, String> {
    let password = state.vault.unseal(&stored.password)?;
    Ok(database::provided(
        &stored.engine,
        &stored.name,
        &password,
        "127.0.0.1",
        stored
            .port
            .unwrap_or_else(|| database::default_port(&stored.engine)),
    ))
}

/// Whether the user's part in a database goes as far as `need`.
async fn allowed(state: &AppState, user: &AuthUser, stored: &Stored, need: Need) -> ApiResult<()> {
    let (role, team) = crate::repo::teams::role_for_database(&state.db, stored.id, user.id).await?;
    permit(role.as_deref(), need, &stored.name, team.as_deref())
}

/// A database the user has a part in, as its owner or through its team.
async fn owned(state: &AppState, user: &AuthUser, name: &str, need: Need) -> ApiResult<Stored> {
    let stored = databases::find(&state.db, user.id, name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("No database named '{name}'")))?;
    allowed(state, user, &stored, need).await?;
    Ok(stored)
}

/// Replace the processes of the apps connected to a database, so they see a
/// change of its address.
async fn restart_attached(state: &AppState, id: Uuid) -> ApiResult<()> {
    for app_id in databases::attached_apps(&state.db, id).await? {
        apps::restart_if_running(&state.db, app_id).await?;
    }
    Ok(())
}

/// A database answers on its own server only, so an app on several
/// servers cannot be given one: on the others it would not be reached.
async fn on_one_server(state: &AppState, app_id: Uuid) -> ApiResult<()> {
    let others = crate::repo::instances::servers(&state.db, app_id).await?;
    if let Some((_, other)) = others.first() {
        return Err(ApiError::bad_request(format!(
            "The app also runs on the server '{other}', where a database on its first server would not answer. An app with a database made by merkeb runs on one server."
        )));
    }
    Ok(())
}

/// Connect an app to a database on the same server.
async fn attach_app(
    state: &AppState,
    user: &AuthUser,
    stored: &Stored,
    app_id: Uuid,
) -> ApiResult<()> {
    owned_app(state, app_id, user, Need::Change).await?;
    on_one_server(state, app_id).await?;
    let agent = apps::agent_of(&state.db, app_id, user.id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiError::not_found("App not found"),
            other => other.into(),
        })?;
    if agent != Some(stored.agent_id) {
        return Err(ApiError::bad_request(format!(
            "The database '{}' is on another server than the app. An app can only use a database on its own server.",
            stored.name
        )));
    }
    databases::attach(&state.db, stored.id, app_id).await?;
    Ok(())
}

/// `GET /databases`
pub async fn list(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(databases::list(&state.db, user.id).await?))
}

/// `POST /databases` — create a database, or try again one that failed.
/// With `app`, the app is connected to it.
pub async fn create(
    state: web::Data<AppState>,
    user: AuthUser,
    req: actix_web::HttpRequest,
    body: web::Json<CreateDatabase>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.name.trim());
    let name = body.name.trim().to_string();
    database::validate_name(&name).map_err(ApiError::bad_request)?;
    let engine = match body.engine.as_deref() {
        None => database::POSTGRES,
        Some(word) => database::engine_named(word).ok_or_else(|| {
            ApiError::bad_request(format!(
                "'{}' is not a kind of database merkeb makes. It makes: {}.",
                word.trim(),
                database::ENGINES.join(", ")
            ))
        })?,
    };

    if let Some(existing) = databases::find(&state.db, user.id, &name).await? {
        allowed(&state, &user, &existing, Need::Change).await?;
        if body.engine.is_some() && existing.engine != engine {
            return Err(ApiError::conflict(format!(
                "The database '{name}' is a {} one, not {}. Give the new one another name.",
                database::engine_title(&existing.engine),
                database::engine_title(engine)
            )));
        }
        if existing.status == database::DELETING {
            return Err(ApiError::conflict(format!(
                "The database '{name}' is being deleted"
            )));
        }
        if let Some(app_id) = body.app {
            let already = databases::attached_apps(&state.db, existing.id)
                .await?
                .contains(&app_id);
            attach_app(&state, &user, &existing, app_id).await?;
            // The app only learns the address when it is started again.
            if !already && existing.status == database::READY {
                apps::restart_if_running(&state.db, app_id).await?;
            }
        }
        if existing.status == database::FAILED {
            databases::set_status(&state.db, existing.id, database::CREATING, None, None).await?;
        }
        state.notify_agents();
        return Ok(HttpResponse::Ok().json(databases::get(&state.db, existing.id).await?));
    }
    if databases::name_taken(&state.db, &name).await? {
        return Err(ApiError::conflict(format!(
            "The name '{name}' is taken by another user's database"
        )));
    }

    if let Some(app_id) = body.app {
        owned_app(&state, app_id, &user, Need::Change).await?;
        on_one_server(&state, app_id).await?;
    }
    let agent_id = match (body.app, body.server.as_deref().map(str::trim)) {
        (Some(app_id), _) => apps::agent_of(&state.db, app_id, user.id)
            .await
            .map_err(|e| match e {
                sqlx::Error::RowNotFound => ApiError::not_found("App not found"),
                other => other.into(),
            })?
            .ok_or_else(|| ApiError::bad_request("The app is not on any server"))?,
        (None, Some(server)) if !server.is_empty() => {
            servers::named(&state, &user, server).await?.id
        }
        _ => servers::only(&state, &user).await?.id,
    };

    let sealed = state.vault.seal(&new_password());
    let id = databases::create_with(&state.db, user.id, agent_id, &name, engine, &sealed).await?;
    if let Some(app_id) = body.app {
        databases::attach(&state.db, id, app_id).await?;
        // Made for an app of a team, it is the team's too.
        crate::repo::teams::database_follows_app(&state.db, id, app_id).await?;
    }
    state.notify_agents();
    Ok(HttpResponse::Created().json(databases::get(&state.db, id).await?))
}

/// `GET /databases/{name}`
pub async fn get(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Look).await?;
    Ok(HttpResponse::Ok().json(databases::get(&state.db, stored.id).await?))
}

/// `GET /databases/{name}/url` — the address, password included.
pub async fn get_url(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Change).await?;
    let url = url(&state, &stored).map_err(ApiError::internal)?;
    Ok(HttpResponse::Ok().json(DatabaseUrl { url }))
}

/// `DELETE /databases/{name}` — drop the database and its backups. The row
/// goes once the agent says the database is gone.
pub async fn delete(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Own).await?;
    if databases::restore_pending(&state.db, stored.id).await? {
        return Err(ApiError::conflict(format!(
            "A restore of '{}' is under way. Delete the database when it has finished.",
            stored.name
        )));
    }
    // The apps that used it stop being given its address, and are started
    // again so that none keeps running against a database that is gone.
    for app_id in databases::attached_apps(&state.db, stored.id).await? {
        databases::detach(&state.db, stored.id, app_id).await?;
        apps::restart_if_running(&state.db, app_id).await?;
    }
    databases::set_status(&state.db, stored.id, database::DELETING, None, None).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(databases::get(&state.db, stored.id).await?))
}

/// `PUT /databases/{name}/apps/{app}` — give an app the database's address.
pub async fn attach(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, app_id) = path.into_inner();
    let stored = owned(&state, &user, &name, Need::Change).await?;
    attach_app(&state, &user, &stored, app_id).await?;
    apps::restart_if_running(&state.db, app_id).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(databases::get(&state.db, stored.id).await?))
}

/// `DELETE /databases/{name}/apps/{app}`
pub async fn detach(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, app_id) = path.into_inner();
    let stored = owned(&state, &user, &name, Need::Change).await?;
    if databases::detach(&state.db, stored.id, app_id).await? == 0 {
        return Err(ApiError::not_found(format!(
            "That app is not connected to '{name}'"
        )));
    }
    apps::restart_if_running(&state.db, app_id).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(databases::get(&state.db, stored.id).await?))
}

// ── Backups ────────────────────────────────────────────────────────────────

fn must_be_ready(stored: &Stored) -> ApiResult<()> {
    if stored.status != database::READY {
        return Err(ApiError::conflict(format!(
            "The database '{}' is not ready ({})",
            stored.name,
            stored.status.to_lowercase()
        )));
    }
    Ok(())
}

/// Write a request body to `path`, through a temporary file. Returns its size.
async fn save_body(mut payload: web::Payload, path: &Path, limit: Option<u64>) -> ApiResult<u64> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // A name of its own: two uploads to the same backup never share a file.
    let temp = path.with_extension(format!("{}.part", Uuid::new_v4().simple()));
    let mut file = tokio::fs::File::create(&temp).await?;
    let mut size: u64 = 0;
    let mut failure: Option<ApiError> = None;

    while let Some(chunk) = payload.next().await {
        match chunk {
            Ok(bytes) => {
                size += bytes.len() as u64;
                if limit.is_some_and(|limit| size > limit) {
                    failure = Some(ApiError::bad_request(format!(
                        "The file is larger than the {} MB this server accepts for a backup. An administrator can raise MERKEB_MAX_BACKUP_MB.",
                        limit.unwrap_or(0) / (1024 * 1024)
                    )));
                    break;
                }
                if let Err(e) = file.write_all(&bytes).await {
                    failure = Some(e.into());
                    break;
                }
            }
            Err(e) => {
                failure = Some(ApiError::bad_request(format!("Upload interrupted: {e}")));
                break;
            }
        }
    }
    if failure.is_none() && size == 0 {
        failure = Some(ApiError::bad_request("The backup is empty"));
    }
    // On the disk, not only handed to it: a backup that is called stored
    // must survive the power going out a second later.
    if failure.is_none()
        && let Err(e) = async {
            file.flush().await?;
            file.sync_all().await
        }
        .await
    {
        failure = Some(e.into());
    }
    drop(file);

    if let Some(e) = failure {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e);
    }
    if let Err(e) = tokio::fs::rename(&temp, path).await {
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(e.into());
    }
    Ok(size)
}

async fn send_file(path: &Path) -> ApiResult<HttpResponse> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| ApiError::not_found("The backup's file is no longer stored"))?;
    let size = file.metadata().await?.len();
    Ok(HttpResponse::Ok()
        .content_type("application/octet-stream")
        .insert_header(("X-Archive-Size", size.to_string()))
        .streaming(ReaderStream::new(file)))
}

/// `GET /databases/{name}/backups`
pub async fn list_backups(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Look).await?;
    Ok(HttpResponse::Ok().json(databases::backups(&state.db, stored.id).await?))
}

/// `POST /databases/{name}/backups` — ask the agent for a backup now.
pub async fn request_backup(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Change).await?;
    must_be_ready(&stored)?;
    if databases::count_backups(&state.db, stored.id, database::MANUAL).await? >= MAX_MANUAL {
        return Err(ApiError::conflict(format!(
            "'{}' already has {MAX_MANUAL} backups made by hand. Delete some with `merkeb db backups` and `merkeb db backup-delete` first.",
            stored.name
        )));
    }
    let id =
        databases::add_backup(&state.db, stored.id, database::MANUAL, database::PENDING, 0).await?;
    state.notify_agents();
    let backup = databases::backup_of(&state.db, stored.id, id).await?;
    Ok(HttpResponse::Created().json(backup))
}

/// `PUT /databases/{name}/backups` — store a dump made elsewhere, to restore
/// from.
pub async fn upload_backup(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    payload: web::Payload,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Change).await?;
    must_be_ready(&stored)?;
    let id = databases::add_backup(
        &state.db,
        stored.id,
        database::UPLOADED,
        database::PENDING,
        0,
    )
    .await?;
    let limit = Some(state.config.max_backup_bytes);
    match save_body(payload, &state.backup_path(stored.id, id), limit).await {
        Ok(size) => {
            databases::finish_backup(&state.db, id, database::READY, size as i64, None).await?;
            state.wake_offsite();
        }
        Err(e) => {
            databases::delete_backup(&state.db, id).await?;
            return Err(e);
        }
    }
    // Uploads are for restoring from. Only the latest are worth keeping.
    for old in databases::prune(&state.db, stored.id, database::UPLOADED, KEEP_UPLOADED).await? {
        let _ = tokio::fs::remove_file(state.backup_path(stored.id, old)).await;
    }
    let backup = databases::backup_of(&state.db, stored.id, id).await?;
    Ok(HttpResponse::Created().json(backup))
}

async fn owned_backup(
    state: &AppState,
    user: &AuthUser,
    name: &str,
    id: Uuid,
    need: Need,
) -> ApiResult<(Stored, shared::database::BackupInfo)> {
    let stored = owned(state, user, name, need).await?;
    let backup = databases::backup_of(&state.db, stored.id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Backup not found"))?;
    Ok((stored, backup))
}

/// `GET /databases/{name}/backups/{id}`
pub async fn get_backup(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, id) = path.into_inner();
    let (_, backup) = owned_backup(&state, &user, &name, id, Need::Look).await?;
    Ok(HttpResponse::Ok().json(backup))
}

/// `GET /databases/{name}/backups/{id}/file`
pub async fn download_backup(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, id) = path.into_inner();
    let (stored, backup) = owned_backup(&state, &user, &name, id, Need::Change).await?;
    if backup.status != database::READY {
        return Err(ApiError::conflict("That backup is not finished"));
    }
    let file = crate::offsite::local_backup(&state, stored.id, id)
        .await
        .map_err(ApiError::conflict)?;
    send_file(&file).await
}

/// `DELETE /databases/{name}/backups/{id}`
pub async fn delete_backup(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, id) = path.into_inner();
    let (stored, backup) = owned_backup(&state, &user, &name, id, Need::Own).await?;
    if databases::backup_in_use(&state.db, id).await? {
        return Err(ApiError::conflict(
            "A restore that is under way uses this backup. Delete it when the restore has finished.",
        ));
    }
    if backup.status == database::PENDING {
        return Err(ApiError::conflict(
            "This backup is still being made. Delete it when it has finished.",
        ));
    }
    databases::delete_backup(&state.db, id).await?;
    let _ = tokio::fs::remove_file(state.backup_path(stored.id, id)).await;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "deleted": id })))
}

/// `POST /databases/{name}/restores` — replace the contents of the database
/// with those of a backup. What it held is saved as a backup first.
pub async fn request_restore(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
    body: web::Json<RestoreRequest>,
) -> ApiResult<HttpResponse> {
    let (stored, backup) =
        owned_backup(&state, &user, &path.into_inner(), body.backup, Need::Change).await?;
    must_be_ready(&stored)?;
    if backup.status != database::READY {
        return Err(ApiError::conflict("That backup is not finished"));
    }
    if databases::restore_pending(&state.db, stored.id).await? {
        return Err(ApiError::conflict(format!(
            "A restore of '{}' is already under way. Wait for it to finish.",
            stored.name
        )));
    }
    let safety = databases::add_backup(
        &state.db,
        stored.id,
        database::BEFORE_RESTORE,
        database::PENDING,
        0,
    )
    .await?;
    let id = databases::add_restore(&state.db, stored.id, backup.id, safety).await?;
    // Restores leave copies behind. Only the latest are worth keeping.
    for old in databases::prune(
        &state.db,
        stored.id,
        database::BEFORE_RESTORE,
        KEEP_BEFORE_RESTORE,
    )
    .await?
    {
        let _ = tokio::fs::remove_file(state.backup_path(stored.id, old)).await;
    }
    state.notify_agents();
    let restore = databases::restore_of(&state.db, stored.id, id).await?;
    Ok(HttpResponse::Created().json(restore))
}

/// `GET /databases/{name}/restores/{id}`
pub async fn get_restore(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, Uuid)>,
) -> ApiResult<HttpResponse> {
    let (name, id) = path.into_inner();
    let stored = owned(&state, &user, &name, Need::Look).await?;
    let restore = databases::restore_of(&state.db, stored.id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Restore not found"))?;
    Ok(HttpResponse::Ok().json(restore))
}

/// Ask for the automatic backups that are due and drop the oldest ones.
/// Called regularly by the server.
pub async fn schedule_backups(state: &AppState) -> Result<(), sqlx::Error> {
    let due = databases::due_for_backup(
        &state.db,
        Duration::hours(BACKUP_EVERY_HOURS),
        Duration::hours(RETRY_BACKUP_HOURS),
    )
    .await?;
    for id in &due {
        databases::add_backup(&state.db, *id, database::AUTOMATIC, database::PENDING, 0).await?;
        for old in databases::prune(&state.db, *id, database::AUTOMATIC, KEEP_AUTOMATIC).await? {
            let _ = tokio::fs::remove_file(state.backup_path(*id, old)).await;
        }
    }
    if !due.is_empty() {
        state.notify_agents();
    }
    let gone = databases::sweep(
        &state.db,
        Duration::hours(STALE_HOURS),
        Duration::days(KEEP_RESTORE_DAYS),
    )
    .await?;
    for (database_id, backup_id) in gone {
        let _ = tokio::fs::remove_file(state.backup_path(database_id, backup_id)).await;
    }
    databases::unstick(
        &state.db,
        Duration::minutes(CREATE_MINUTES),
        Duration::minutes(DELETE_MINUTES),
    )
    .await?;
    Ok(())
}

// ── The agent's side ───────────────────────────────────────────────────────

/// The databases of an agent's server and the work waiting on them, for its
/// spec.
pub async fn specs_for_agent(state: &AppState, agent_id: Uuid) -> ApiResult<Vec<DatabaseSpec>> {
    let mut specs = Vec::new();
    for stored in databases::for_agent(&state.db, agent_id).await? {
        let password = match state.vault.unseal(&stored.password) {
            Ok(password) => password,
            Err(e) => {
                eprintln!("Database '{}' was skipped: {e}", stored.name);
                continue;
            }
        };
        let ready = stored.status == database::READY;
        specs.push(DatabaseSpec {
            id: stored.id,
            backups: if ready {
                databases::pending_backups(&state.db, stored.id).await?
            } else {
                Vec::new()
            },
            restores: if ready {
                databases::pending_restores(&state.db, stored.id).await?
            } else {
                Vec::new()
            },
            name: stored.name,
            engine: stored.engine,
            password,
            status: stored.status,
        });
    }
    Ok(specs)
}

/// `POST /agent/databases/{id}/status` — the database was created, could not
/// be, or is gone.
pub async fn agent_status(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
    body: web::Json<DatabaseReport>,
) -> ApiResult<HttpResponse> {
    let stored = databases::find_for_agent(&state.db, agent.id, path.into_inner())
        .await?
        .ok_or_else(|| ApiError::not_found("Database not found"))?;
    match (body.status.as_str(), stored.status.as_str()) {
        (database::DELETED, database::DELETING) => {
            databases::delete(&state.db, stored.id).await?;
            let _ = tokio::fs::remove_dir_all(state.backup_dir(stored.id)).await;
        }
        (database::READY, database::CREATING) => {
            databases::set_status(&state.db, stored.id, database::READY, None, body.port).await?;
            restart_attached(&state, stored.id).await?;
            state.notify_agents();
        }
        (database::FAILED, database::CREATING) => {
            databases::set_status(
                &state.db,
                stored.id,
                database::FAILED,
                body.message.as_deref(),
                None,
            )
            .await?;
        }
        (database::FAILED, database::DELETING) => {
            // It could not be dropped yet. It stays marked for deletion,
            // with the reason, and the agent tries again.
            databases::set_status(
                &state.db,
                stored.id,
                database::DELETING,
                body.message.as_deref(),
                stored.port,
            )
            .await?;
        }
        // An answer about a state the database has since left.
        _ => {}
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
}

/// `PUT /agent/backups/{id}` — the finished backup.
pub async fn agent_upload_backup(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
    payload: web::Payload,
) -> ApiResult<HttpResponse> {
    let id = path.into_inner();
    let (database_id, status) = databases::backup_state_for_agent(&state.db, agent.id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Backup not found"))?;
    // A backup that is stored is never written over.
    if status != database::PENDING {
        return Err(ApiError::conflict("That backup is already finished"));
    }
    let size = save_body(payload, &state.backup_path(database_id, id), None).await?;
    let finished =
        databases::finish_backup(&state.db, id, database::READY, size as i64, None).await?;
    state.wake_offsite();
    if !finished {
        // Deleted while it was being sent: nothing must be left behind.
        if databases::backup_state_for_agent(&state.db, agent.id, id)
            .await?
            .is_none()
        {
            let _ = tokio::fs::remove_file(state.backup_path(database_id, id)).await;
        }
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "size": size })))
}

/// `GET /agent/backups/{id}/state` — how far a backup is.
pub async fn agent_backup_state(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let (status, message) = databases::backup_progress(&state.db, agent.id, path.into_inner())
        .await?
        .ok_or_else(|| ApiError::not_found("Backup not found"))?;
    Ok(HttpResponse::Ok().json(database::BackupState { status, message }))
}

/// `POST /agent/backups/{id}/failed`
pub async fn agent_backup_failed(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
    body: web::Json<JobResult>,
) -> ApiResult<HttpResponse> {
    let id = path.into_inner();
    databases::backup_for_agent(&state.db, agent.id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Backup not found"))?;
    databases::finish_backup(&state.db, id, database::FAILED, 0, body.message.as_deref()).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
}

/// `GET /agent/backups/{id}` — a backup to restore.
pub async fn agent_download_backup(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let id = path.into_inner();
    let database_id = databases::backup_for_agent(&state.db, agent.id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Backup not found"))?;
    let file = crate::offsite::local_backup(&state, database_id, id)
        .await
        .map_err(ApiError::conflict)?;
    send_file(&file).await
}

/// `DELETE /databases/{name}/restores` — cancel the restore that is waiting.
pub async fn cancel_restore(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let stored = owned(&state, &user, &path.into_inner(), Need::Change).await?;
    if !databases::restore_pending(&state.db, stored.id).await? {
        return Err(ApiError::not_found(format!(
            "No restore of '{}' is waiting or under way",
            stored.name
        )));
    }
    let Some(safety) = databases::cancel_restore(&state.db, stored.id).await? else {
        return Err(ApiError::conflict(format!(
            "The restore of '{}' is past the point where it can be stopped: the new contents are being put in place. It will finish in a moment; what the database held before is kept as a backup.",
            stored.name
        )));
    };
    // The copy made for it is a copy of what is still there.
    databases::delete_backup(&state.db, safety).await?;
    let _ = tokio::fs::remove_file(state.backup_path(stored.id, safety)).await;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(serde_json::json!({ "cancelled": stored.name })))
}

/// `POST /agent/restores/{id}/begin` — the agent has everything ready and
/// asks before it switches the database over. Refused once cancelled.
pub async fn agent_restore_begin(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let id = path.into_inner();
    if !databases::restore_for_agent(&state.db, agent.id, id).await? {
        return Err(ApiError::not_found("Restore not found"));
    }
    if !databases::commit_restore(&state.db, id).await? {
        return Err(ApiError::conflict("The restore was cancelled"));
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
}

/// `POST /agent/restores/{id}` — how a restore ended.
pub async fn agent_restore_done(
    state: web::Data<AppState>,
    agent: AgentAuth,
    path: web::Path<Uuid>,
    body: web::Json<JobResult>,
) -> ApiResult<HttpResponse> {
    let id = path.into_inner();
    if !databases::restore_for_agent(&state.db, agent.id, id).await? {
        return Err(ApiError::not_found("Restore not found"));
    }
    let status = if body.ok {
        database::READY
    } else {
        database::FAILED
    };
    let finished =
        databases::finish_restore(&state.db, id, status, body.message.as_deref()).await?;
    // A restore that failed changed nothing, so the copy of what was there
    // before is a copy of what is still there. It would only take up room
    // and look like something to go back to.
    if finished
        && !body.ok
        && let Some((database_id, safety)) = databases::restore_safety(&state.db, id).await?
    {
        databases::delete_backup(&state.db, safety).await?;
        let _ = tokio::fs::remove_file(state.backup_path(database_id, safety)).await;
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
}
