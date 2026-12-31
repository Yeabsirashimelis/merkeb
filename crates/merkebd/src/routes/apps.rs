use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::{apps, logs, releases};
use crate::routes::servers::{self, validate_name};
use crate::state::AppState;
use actix_web::{HttpRequest, HttpResponse, web};
use futures::StreamExt;
use serde::Deserialize;
use shared::{AppInfo, CreateApp, DesiredState, ReleaseConfig, RollbackRequest};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// How much of an app or a database a request needs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Need {
    /// To see it: anyone who has a part in it.
    Look,
    /// To deploy to it or change it: its owner, and the developers and
    /// owners of its team.
    Change,
    /// To delete it or hand it on: its owner, and the owners of its team.
    Own,
}

/// Whether somebody who is `role` to a thing may do what needs `need`.
pub(crate) fn permit(
    role: Option<&str>,
    need: Need,
    what: &str,
    team: Option<&str>,
) -> ApiResult<()> {
    let needed = match need {
        Need::Look => 1,
        Need::Change => 2,
        Need::Own => 3,
    };
    let role = role.unwrap_or_default();
    if shared::team::rank(role) >= needed {
        return Ok(());
    }
    let team = team.unwrap_or_default();
    Err(ApiError::forbidden(match need {
        Need::Own => format!(
            "'{what}' is not yours to delete or to hand on: in the team '{team}' you are a {role}. Its owner can, and so can an owner of the team."
        ),
        _ => format!(
            "You can look at '{what}' but not change it: in the team '{team}' you are a {role}. A developer or an owner of the team can."
        ),
    }))
}

/// Load an app the user has a part in, as its owner or through its team,
/// or fail with 404. Fails with 403 when their part does not go as far
/// as `need`.
pub(crate) async fn owned_app(
    state: &AppState,
    app_id: Uuid,
    user: &AuthUser,
    need: Need,
) -> ApiResult<AppInfo> {
    let app = apps::get(&state.db, app_id, user.id)
        .await
        .map_err(|e| match e {
            sqlx::Error::RowNotFound => ApiError::not_found("App not found"),
            other => other.into(),
        })?;
    permit(app.role.as_deref(), need, &app.name, app.team.as_deref())?;
    Ok(app)
}

/// Create the preview of an app that `body` asks for, or return the one
/// that is there: asking twice makes one.
async fn create_preview(
    state: &AppState,
    user: &AuthUser,
    body: &CreateApp,
    parent: Uuid,
) -> ApiResult<HttpResponse> {
    let label = body.preview.as_deref().unwrap_or_default().trim();
    if !shared::preview_label_ok(label) {
        return Err(ApiError::bad_request(
            "A preview is called by 1 to 20 lowercase letters, digits and '-', such as pr-12",
        ));
    }
    let of = owned_app(state, parent, user, Need::Change).await?;
    if of.preview_of.is_some() {
        return Err(ApiError::bad_request(format!(
            "'{}' is itself a preview, and a preview has none",
            of.name
        )));
    }
    // One at a time: two runs for one pull request make one preview.
    let _changing = state.changes.lock().await;
    if let Some(existing) = apps::preview(&state.db, parent, label).await? {
        return Ok(HttpResponse::Ok().json(owned_app(state, existing, user, Need::Look).await?));
    }
    let open = apps::previews(&state.db, parent).await?.len() as i64;
    if open >= shared::MAX_PREVIEWS {
        return Err(ApiError::conflict(format!(
            "'{}' has {open} previews, and that is as many as an app can have. `merkeb preview list` shows them, and `merkeb preview delete <name>` removes one.",
            of.name
        )));
    }
    let name = validate_name("App", &shared::preview_name(&of.name, label))?;
    // It is the app's owner's, and in the app's team, whoever makes it.
    let (owner, team) = crate::repo::teams::of_app(&state.db, parent).await?;
    if apps::name_taken(&state.db, owner, &name).await? {
        return Err(ApiError::conflict(format!(
            "The preview would be called '{name}', and there is an app of that name already"
        )));
    }
    let agent_id = apps::agent_of(&state.db, parent, user.id).await?.ok_or_else(|| {
        ApiError::conflict(format!(
            "The server '{}' was running on has been removed, so there is nowhere to put a preview of it.",
            of.name
        ))
    })?;
    let id = apps::create_preview(&state.db, owner, &name, agent_id, parent, label).await?;
    if team.is_some() {
        crate::repo::teams::set_app_team(&state.db, id, team).await?;
    }
    if body.auto_domain != Some(false) {
        crate::routes::settings::attach_automatic_domain(state, id, &name, agent_id).await?;
    }
    Ok(HttpResponse::Created().json(owned_app(state, id, user, Need::Look).await?))
}

/// Delete an app. With a preview go the databases that were made for it:
/// those no other app uses.
async fn remove_app(state: &AppState, user: &AuthUser, app: &AppInfo) -> ApiResult<()> {
    if app.preview_of.is_some() {
        for stored in crate::repo::databases::of_app(&state.db, app.id).await? {
            let others = crate::repo::databases::attached_apps(&state.db, stored.id)
                .await?
                .into_iter()
                .any(|other| other != app.id);
            // One that is being restored is left, and can be deleted by name.
            if others || crate::repo::databases::restore_pending(&state.db, stored.id).await? {
                continue;
            }
            crate::repo::databases::detach(&state.db, stored.id, app.id).await?;
            crate::repo::databases::set_status(
                &state.db,
                stored.id,
                shared::database::DELETING,
                None,
                None,
            )
            .await?;
        }
    }
    apps::delete(&state.db, app.id, user.id).await?;
    let _ = tokio::fs::remove_dir_all(state.app_artifact_dir(app.id)).await;
    Ok(())
}

/// `POST /apps` — create an app on a server. Nothing runs until a release is uploaded.
pub async fn create_app(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    body: web::Json<CreateApp>,
) -> ApiResult<HttpResponse> {
    if let Some(parent) = body.preview_of {
        crate::audit::detail(
            &req,
            &format!(
                "{} of {parent}",
                body.preview.as_deref().unwrap_or_default().trim()
            ),
        );
        let created = create_preview(&state, &user, &body, parent).await?;
        state.notify_agents();
        return Ok(created);
    }
    crate::audit::detail(&req, body.name.trim());
    let name = validate_name("App", &body.name)?;
    if apps::name_taken(&state.db, user.id, &name).await? {
        return Err(ApiError::conflict(format!(
            "You already have an app named '{name}'"
        )));
    }

    let server = match body
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(server_name) => servers::named(&state, &user, server_name).await?,
        None => servers::only(&state, &user).await?,
    };

    let id = apps::create(&state.db, user.id, &name, server.id).await?;
    if body.auto_domain != Some(false) {
        crate::routes::settings::attach_automatic_domain(&state, id, &name, server.id).await?;
    }
    let app = owned_app(&state, id, &user, Need::Look).await?;
    Ok(HttpResponse::Created().json(app))
}

/// `PUT /apps/{id}/servers` — every server the app runs on. The first
/// is the one it was created on: its address, its databases and its jobs
/// are there, and it shares the requests out between itself and the
/// others.
pub async fn set_servers(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<shared::SetServers>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    let mut wanted: Vec<String> = Vec::new();
    for name in &body.servers {
        let name = name.trim().to_string();
        if !name.is_empty() && !wanted.contains(&name) {
            wanted.push(name);
        }
    }
    crate::audit::detail(&req, &wanted.join(", "));
    let app = owned_app(&state, app_id, &user, Need::Change).await?;
    let first = app
        .server
        .clone()
        .ok_or_else(|| ApiError::bad_request("The app is not on any server"))?;
    if wanted.first() != Some(&first) {
        return Err(ApiError::bad_request(format!(
            "'{}' was created on the server '{first}', and that stays its first: its address is there. List '{first}' first, and the others after it.",
            app.name
        )));
    }
    let others = &wanted[1..];

    // One at a time, so two changes cannot each add what the other refuses.
    let _one = state.changes.lock().await;
    let now = crate::repo::instances::servers(&state.db, app_id).await?;
    let added: Vec<&String> = others
        .iter()
        .filter(|name| !now.iter().any(|(_, has)| has == *name))
        .collect();
    if !added.is_empty() {
        if app.preview_of.is_some() {
            return Err(ApiError::bad_request(format!(
                "'{}' is a preview, and a preview runs on the first server of its app only.",
                app.name
            )));
        }
        // A database of merkeb's answers on its own server and nowhere
        // else: the app on another server would not reach it.
        if let Some(database) = crate::repo::databases::names_for_app(&state.db, app_id)
            .await?
            .first()
        {
            return Err(ApiError::bad_request(format!(
                "'{}' uses the database '{database}', which is on the server '{first}' and answers only there. An app with a database made by merkeb runs on one server; one whose database is elsewhere (its address in a secret) can run on several.",
                app.name
            )));
        }
        let agent = apps::agent_of(&state.db, app_id, user.id).await?;
        if let Some(agent) = agent
            && !crate::repo::agents::has_proxy(&state.db, agent).await?
        {
            return Err(ApiError::bad_request(format!(
                "The server '{first}' has no proxy to share requests out with: it was not set up by `merkeb setup` or `merkeb server add`."
            )));
        }
    }
    let mut add = Vec::new();
    for name in added {
        let server = servers::named(&state, &user, name).await?;
        if !crate::repo::agents::has_proxy(&state.db, server.id).await? {
            return Err(ApiError::bad_request(format!(
                "The server '{name}' has no proxy to take requests with: it was not set up by `merkeb server add`."
            )));
        }
        add.push(server.id);
    }
    for id in add {
        crate::repo::instances::add(&state.db, app_id, id).await?;
    }
    for (id, name) in &now {
        if !others.contains(name) {
            crate::repo::instances::remove(&state.db, app_id, *id).await?;
        }
    }
    drop(_one);
    state.notify_agents();
    let app = owned_app(&state, app_id, &user, Need::Look).await?;
    Ok(HttpResponse::Ok().json(app))
}

/// `GET /apps`
pub async fn list_apps(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(apps::list(&state.db, user.id).await?))
}

/// `GET /apps/{id}`
pub async fn get_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(owned_app(&state, path.into_inner(), &user, Need::Look).await?))
}

/// `DELETE /apps/{id}` — the agent stops the process once it sees the app gone.
pub async fn delete_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    let app = owned_app(&state, app_id, &user, Need::Own).await?;

    // Its previews are of no use without it.
    for preview in apps::previews(&state.db, app_id).await? {
        let preview = owned_app(&state, preview, &user, Need::Look).await?;
        remove_app(&state, &user, &preview).await?;
    }
    remove_app(&state, &user, &app).await?;
    state.notify_agents();

    Ok(HttpResponse::Ok().json(serde_json::json!({ "deleted": app.name })))
}

async fn change_desired(
    state: &AppState,
    user: &AuthUser,
    app_id: Uuid,
    desired: DesiredState,
) -> ApiResult<HttpResponse> {
    let app = owned_app(state, app_id, user, Need::Change).await?;
    if desired == DesiredState::Running && app.release.is_none() {
        return Err(ApiError::bad_request(
            "Nothing has been deployed yet. Run `merkeb deploy` first.",
        ));
    }
    // While it was stopped, another app may have been given its port.
    if desired == DesiredState::Running
        && let Some(agent_id) = apps::agent_of(&state.db, app_id, user.id).await?
        && let Some(port) = apps::release_port(&state.db, app_id).await?
        && let Some(other) = apps::port_conflict(&state.db, agent_id, port, app_id).await?
    {
        return Err(ApiError::conflict(format!(
            "'{}' uses port {port}, which '{other}' is using now. Stop that app, or change `port` in merkeb.toml and deploy again.",
            app.name
        )));
    }

    apps::set_desired(&state.db, app_id, user.id, desired).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(owned_app(state, app_id, user, Need::Look).await?))
}

/// `POST /apps/{id}/start`
pub async fn start_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    change_desired(&state, &user, path.into_inner(), DesiredState::Running).await
}

/// `POST /apps/{id}/restart` — same as start: a new generation replaces the process.
pub async fn restart_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    change_desired(&state, &user, path.into_inner(), DesiredState::Running).await
}

/// `POST /apps/{id}/stop`
pub async fn stop_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    change_desired(&state, &user, path.into_inner(), DesiredState::Stopped).await
}

fn validate_release(config: &ReleaseConfig) -> ApiResult<()> {
    if let Some(dockerfile) = config.dockerfile.as_deref() {
        if !shared::inside_project(dockerfile.trim()) {
            return Err(ApiError::bad_request(
                "`dockerfile` must be a file inside the project, such as \"Dockerfile\"",
            ));
        }
        let given = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
        for (name, value) in [
            ("static", &config.static_dir),
            ("runtime", &config.runtime),
            ("install", &config.install),
            ("build", &config.build),
        ] {
            if given(value) {
                return Err(ApiError::bad_request(format!(
                    "Give `dockerfile` or `{name}`, not both: the Dockerfile says how the app is built"
                )));
            }
        }
        if let Some(path) = config
            .persist
            .iter()
            .find(|path| !shared::container_path_ok(path))
        {
            return Err(ApiError::bad_request(format!(
                "`persist` has '{path}'. With a Dockerfile it lists directories inside the container, written in full, such as \"/app/uploads\""
            )));
        }
    }
    match config.static_dir.as_deref().map(str::trim) {
        None if config.command.trim().is_empty() && config.dockerfile.is_none() => {
            return Err(ApiError::bad_request("`command` cannot be empty"));
        }
        None => {}
        Some(dir) => {
            if !config.command.trim().is_empty() {
                return Err(ApiError::bad_request(
                    "Give `command` or `static`, not both",
                ));
            }
            // A path inside the release: nothing absolute, nothing that climbs out.
            let inside = !dir.is_empty()
                && !dir.starts_with(['/', '\\'])
                && !dir.contains(':')
                && !dir.split(['/', '\\']).any(|part| part == "..")
                && !dir.contains(['"', '\n', '{', '}']);
            if !inside {
                return Err(ApiError::bad_request(
                    "`static` must be a directory inside the project, such as \"dist\"",
                ));
            }
        }
    }
    // 0 asks the server to choose the port.
    if !(0..=65535).contains(&config.port) {
        return Err(ApiError::bad_request("`port` must be between 1 and 65535"));
    }
    if let Some(path) = &config.health_path
        && !path.starts_with('/')
    {
        return Err(ApiError::bad_request("`health_path` must start with '/'"));
    }
    if let Some(timeout) = config.stop_timeout
        && !(0..=600).contains(&timeout)
    {
        return Err(ApiError::bad_request(
            "`stop_timeout` must be between 0 and 600 seconds",
        ));
    }
    if let Some(runtime) = &config.runtime
        && let Err(reason) = shared::runtime::parse(runtime)
    {
        return Err(ApiError::bad_request(format!("`runtime`: {reason}")));
    }
    if let Some(path) = &config.health_path
        && !path.chars().all(|c| c.is_ascii_graphic())
    {
        return Err(ApiError::bad_request(
            "`health_path` cannot contain spaces or control characters",
        ));
    }
    if let Some(megabytes) = config.memory
        && !(16..=1_048_576).contains(&megabytes)
    {
        return Err(ApiError::bad_request(
            "`memory` is in megabytes and must be at least 16",
        ));
    }
    if let Some(timeout) = config.start_timeout
        && !(5..=3600).contains(&timeout)
    {
        return Err(ApiError::bad_request(
            "`start_timeout` must be between 5 and 3600 seconds",
        ));
    }
    crate::routes::jobs::validate(config)?;
    if config.persist.len() > 32 {
        return Err(ApiError::bad_request("`persist` can list at most 32 paths"));
    }
    // With a Dockerfile they are directories of the container, checked above.
    let in_project = if config.dockerfile.is_some() {
        &[][..]
    } else {
        &config.persist[..]
    };
    for kept in in_project {
        let trimmed = kept.trim().trim_end_matches('/');
        let inside = !trimmed.is_empty()
            && trimmed.len() <= 255
            && !trimmed.starts_with(['/', '\\', '~'])
            && !trimmed.contains(':')
            && !trimmed.contains(['\n', '\0'])
            && !trimmed
                .split(['/', '\\'])
                .any(|part| part == ".." || part == "." || part.is_empty());
        if !inside {
            return Err(ApiError::bad_request(format!(
                "`persist`: '{kept}' must be a path inside the project, such as \"uploads\""
            )));
        }
    }
    for (key, value) in &config.env {
        if value.contains('\0') {
            return Err(ApiError::bad_request(format!(
                "The value of '{key}' contains a NUL byte, which no program can receive"
            )));
        }
    }
    for key in config.env.keys() {
        let valid = !key.is_empty()
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !key.chars().next().is_some_and(|c| c.is_ascii_digit());
        if !valid {
            return Err(ApiError::bad_request(format!(
                "Invalid environment variable name '{key}'"
            )));
        }
    }
    Ok(())
}

/// `POST /apps/{id}/releases` — step one of a deploy: describe the release.
/// The archive is uploaded next, to the id returned here.
pub async fn create_release(
    state: web::Data<AppState>,
    user: AuthUser,
    request: actix_web::HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<ReleaseConfig>,
) -> ApiResult<HttpResponse> {
    // A CLI from before 1.2 does not say its version. It also does not know
    // that the server chooses ports, and would move a running app to
    // port 3000 without a word.
    if !request.headers().contains_key(shared::VERSION_HEADER) {
        return Err(ApiError::bad_request(format!(
            "This server runs merkeb {}, and the merkeb on your computer is too old to deploy to it. Run `merkeb upgrade`, then deploy again.",
            env!("CARGO_PKG_VERSION")
        )));
    }
    let app_id = path.into_inner();
    let app = owned_app(&state, app_id, &user, Need::Change).await?;
    let mut body = body.into_inner();
    validate_release(&body)?;
    // A preview is looked at, not left to do an app's regular work: the
    // mails a nightly job sends are sent by the app itself.
    // Nor can it listen where the app does: the server picks its port.
    if app.preview_of.is_some() {
        body.jobs.clear();
        body.port = 0;
    }
    // Refused now, not after an hour of uploading.
    let limit = state.config.max_upload_bytes;
    if let Some(size) = request
        .headers()
        .get(shared::ARCHIVE_SIZE_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        && size > limit
    {
        return Err(ApiError::bad_request(format!(
            "The project packs to {} MB, and this server takes releases of up to {} MB. Leave out what the server does not need by naming it in .merkebignore, or raise MERKEB_MAX_UPLOAD_MB in /etc/merkeb/merkebd.env on the server and restart merkebd.",
            size.div_ceil(1024 * 1024),
            limit / 1024 / 1024
        )));
    }

    let agent_id = apps::agent_of(&state.db, app_id, user.id).await?.ok_or_else(|| {
        ApiError::conflict(format!(
            "The server '{}' was running on has been removed. Delete the app and deploy it again.",
            app.name
        ))
    })?;

    if body.dockerfile.is_some() {
        let (able, server) = crate::repo::agents::can_contain(&state.db, agent_id).await?;
        if !able {
            return Err(ApiError::conflict(format!(
                "The server '{server}' cannot build a Dockerfile: it runs an older merkeb, or it is not a Linux server set up by merkeb. Upgrade it with `merkeb server upgrade user@host`."
            )));
        }
    }

    // One at a time from choosing a port to recording it: two first
    // deploys at once would otherwise be given the same one.
    let _changing = state.changes.lock().await;

    // Only a port the server chose may change from one release to the next.
    body.flexible_port = body.port == 0;
    if body.port == 0 {
        body.port = apps::choose_port(&state.db, agent_id, app_id)
            .await?
            .ok_or_else(|| {
                ApiError::conflict(
                    "Every automatic port on this server is taken. Delete apps that are not needed, or set `port` in merkeb.toml.",
                )
            })?;
    }
    if let Some(other) = apps::port_conflict(&state.db, agent_id, body.port, app_id).await? {
        return Err(ApiError::conflict(format!(
            "Port {} is already used by '{other}' on this server. Change `port` in merkeb.toml.",
            body.port
        )));
    }

    let (id, version) = releases::create(&state.db, app_id, &body).await?;
    Ok(HttpResponse::Created().json(serde_json::json!({
        "id": id,
        "version": version,
        "port": body.port,
        // Said back, so that a CLI can tell a server that knows Dockerfiles
        // from one that dropped the setting unread.
        "dockerfile": body.dockerfile.is_some(),
    })))
}

/// `PUT /apps/{id}/releases/{release}/artifact` — step two: upload the gzipped
/// tar archive of the project. When it completes, the release goes live.
pub async fn upload_artifact(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, Uuid)>,
    mut payload: web::Payload,
) -> ApiResult<HttpResponse> {
    let (app_id, release_id) = path.into_inner();
    owned_app(&state, app_id, &user, Need::Change).await?;
    if !releases::is_pending(&state.db, app_id, release_id).await? {
        return Err(ApiError::not_found("Release not found or already uploaded"));
    }

    let final_path = state.artifact_path(app_id, release_id);
    // A name of its own: two uploads of one release never share a file.
    let temp_path = final_path.with_extension(format!("{}.part", Uuid::new_v4().simple()));
    tokio::fs::create_dir_all(state.app_artifact_dir(app_id)).await?;

    let limit = state.config.max_upload_bytes;
    let mut file = tokio::fs::File::create(&temp_path).await?;
    let mut size: u64 = 0;
    let mut failure: Option<ApiError> = None;

    while let Some(chunk) = payload.next().await {
        match chunk {
            Ok(bytes) => {
                size += bytes.len() as u64;
                if size > limit {
                    failure = Some(ApiError::bad_request(format!(
                        "Archive is larger than the {} MB limit",
                        limit / 1024 / 1024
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
        failure = Some(ApiError::bad_request("Archive is empty"));
    }
    // On the disk, not only handed to it: a release that is called
    // uploaded must survive the power going out a second later.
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

    if let Some(err) = failure {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(err);
    }

    if let Err(e) = tokio::fs::rename(&temp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(e.into());
    }
    // Not while a rollback is choosing its release: the pruning below
    // must see which release is the current one.
    let _changing = state.changes.lock().await;
    // Uploaded twice at once: the first to get here made it ready.
    if !releases::is_pending(&state.db, app_id, release_id).await? {
        return Err(ApiError::conflict("This release was already uploaded"));
    }
    releases::mark_ready(&state.db, release_id, size as i64).await?;
    // Two deploys of one app at once: the later release wins whichever
    // upload finishes last, and the earlier one is kept to roll back to.
    if let Some(newer) = releases::newer_is_live(&state.db, app_id, release_id).await? {
        return Err(ApiError::conflict(format!(
            "Release v{newer} of this app was deployed while this one was uploading, and it is the one that runs. This release was stored and not started; `merkeb rollback` can switch to it."
        )));
    }
    let agent_id = apps::agent_of(&state.db, app_id, user.id).await?;
    backup_before_release(&state, app_id, release_id, agent_id).await?;
    apps::activate_release(&state.db, app_id, release_id).await?;

    for removed in releases::prune(&state.db, app_id, state.config.keep_releases).await? {
        let _ = tokio::fs::remove_file(state.artifact_path(app_id, removed)).await;
    }

    state.notify_agents();
    Ok(HttpResponse::Ok().json(owned_app(&state, app_id, &user, Need::Look).await?))
}

/// How many backups made before releases are kept for each database.
const KEEP_BEFORE_RELEASE: i64 = 5;

/// Ask for a copy of the app's database before a release runs a release
/// command for the first time: what migrations do to a database cannot be
/// undone by going back to an earlier release, only by a copy from before.
async fn backup_before_release(
    state: &AppState,
    app_id: Uuid,
    release_id: Uuid,
    agent_id: Option<Uuid>,
) -> ApiResult<()> {
    use crate::repo::databases;
    use shared::database;
    let Some((version, app)) = releases::about_to_run(&state.db, release_id).await? else {
        return Ok(());
    };
    // Every database of the app: a migration may change any of them. The
    // agent waits for the copies, and it makes the copies of the databases
    // on its own server only.
    let mut first = true;
    for stored in databases::ready_for_app(&state.db, app_id).await? {
        if Some(stored.agent_id) != agent_id {
            continue;
        }
        let backup = databases::add_backup(
            &state.db,
            stored.id,
            database::BEFORE_RELEASE,
            database::PENDING,
            0,
        )
        .await?;
        databases::note_backup(&state.db, backup, &format!("before v{version} of {app}")).await?;
        if first {
            releases::set_backup(&state.db, release_id, backup).await?;
            first = false;
        } else {
            releases::add_backup(&state.db, release_id, backup).await?;
        }
        for old in databases::prune(
            &state.db,
            stored.id,
            database::BEFORE_RELEASE,
            KEEP_BEFORE_RELEASE,
        )
        .await?
        {
            let _ = tokio::fs::remove_file(state.backup_path(stored.id, old)).await;
        }
    }
    Ok(())
}

/// `GET /apps/{id}/releases`
pub async fn list_releases(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;
    Ok(HttpResponse::Ok().json(releases::list(&state.db, app_id).await?))
}

/// `POST /apps/{id}/rollback` — run an earlier release again.
pub async fn rollback(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
    body: Option<web::Json<RollbackRequest>>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Change).await?;
    let wanted = body.and_then(|b| b.version);
    let _changing = state.changes.lock().await;

    let (release_id, version) = releases::rollback_target(&state.db, app_id, wanted)
        .await?
        .ok_or_else(|| match wanted {
            Some(v) => ApiError::not_found(format!("Release v{v} not found")),
            None => ApiError::bad_request("There is no earlier release to roll back to"),
        })?;

    let agent_id = apps::agent_of(&state.db, app_id, user.id).await?;
    if let Some(agent_id) = agent_id {
        let port = releases::port_of(&state.db, release_id).await?;
        if let Some(other) = apps::port_conflict(&state.db, agent_id, port, app_id).await? {
            return Err(ApiError::conflict(format!(
                "Release v{version} uses port {port}, which is now used by '{other}'"
            )));
        }
    }

    // A release that was stored and never ran.
    backup_before_release(&state, app_id, release_id, agent_id).await?;
    apps::activate_release(&state.db, app_id, release_id).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(owned_app(&state, app_id, &user, Need::Look).await?))
}

#[derive(Deserialize)]
pub struct LogQuery {
    limit: Option<i64>,
    after: Option<i64>,
}

/// `GET /apps/{id}/logs?limit=N` or `?after=<log id>` for following.
pub async fn get_logs(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
    query: web::Query<LogQuery>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;

    let limit = query.limit.unwrap_or(100).clamp(1, 5000);
    let entries = match query.after {
        Some(after) => logs::after(&state.db, app_id, after, limit).await?,
        None => logs::recent(&state.db, app_id, limit).await?,
    };
    Ok(HttpResponse::Ok().json(entries))
}

#[derive(Deserialize)]
pub struct MetricsQuery {
    hours: Option<i64>,
}

/// `GET /apps/{id}/metrics?hours=N` — what the app used, minute by minute,
/// over the last hour or the hours asked for.
pub async fn get_metrics(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
    query: web::Query<MetricsQuery>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;
    let kept = crate::repo::metrics::kept().num_hours();
    let hours = query.hours.unwrap_or(1).clamp(1, kept);
    let since = chrono::Utc::now() - chrono::Duration::hours(hours);
    let points = crate::repo::metrics::list(&state.db, app_id, since).await?;
    Ok(HttpResponse::Ok().json(points))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ReleaseConfig {
        ReleaseConfig {
            command: "node server.js".to_string(),
            port: 3000,
            ..ReleaseConfig::default()
        }
    }

    #[test]
    fn release_validation() {
        assert!(validate_release(&config()).is_ok());

        let mut bad = config();
        bad.command = "  ".to_string();
        assert!(validate_release(&bad).is_err());

        let mut bad = config();
        bad.port = 70000;
        assert!(validate_release(&bad).is_err());

        // A Dockerfile says how the app is built and started: it needs no
        // command, takes no build of another kind, and keeps directories
        // of the container.
        let mut contained = config();
        contained.command = String::new();
        contained.dockerfile = Some("docker/Dockerfile".to_string());
        contained.persist = vec!["/app/uploads".to_string()];
        assert!(validate_release(&contained).is_ok());
        let mut bad = contained.clone();
        bad.build = Some("make".to_string());
        assert!(validate_release(&bad).is_err());
        let mut bad = contained.clone();
        bad.persist = vec!["uploads".to_string()];
        assert!(validate_release(&bad).is_err());
        let mut bad = contained.clone();
        bad.dockerfile = Some("../Dockerfile".to_string());
        assert!(validate_release(&bad).is_err());
        // Without one, a directory of the server is no place to keep.
        let mut bad = config();
        bad.persist = vec!["/app/uploads".to_string()];
        assert!(validate_release(&bad).is_err());

        let mut bad = config();
        bad.health_path = Some("health".to_string());
        assert!(validate_release(&bad).is_err());

        let mut bad = config();
        bad.env.insert("1BAD".to_string(), "x".to_string());
        assert!(validate_release(&bad).is_err());

        let mut bad = config();
        bad.env.insert("HAS SPACE".to_string(), "x".to_string());
        assert!(validate_release(&bad).is_err());

        let mut good = config();
        good.env.insert("DATABASE_URL".to_string(), "x".to_string());
        good.health_path = Some("/healthz".to_string());
        assert!(validate_release(&good).is_ok());
    }
}
