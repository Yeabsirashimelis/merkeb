use crate::auth::{AdminUser, AuthUser, generate_agent_key, hash_agent_key};
use crate::error::{ApiError, ApiResult};
use crate::repo::{agents, users};
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use serde::Deserialize;
use shared::{CreateServer, ServerInfo, ServerKey};

/// Names are used in commands and file paths, so keep them simple.
pub fn validate_name(kind: &str, name: &str) -> ApiResult<String> {
    let name = name.trim().to_string();
    let valid = !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());

    if valid {
        Ok(name)
    } else {
        Err(ApiError::bad_request(format!(
            "{kind} name must be 1 to 48 characters: lowercase letters, digits, '-' or '_', starting with a letter or digit"
        )))
    }
}

/// `POST /servers` — register a server and return the key its agent will use.
pub async fn create_server(
    state: web::Data<AppState>,
    _admin: AdminUser,
    req: actix_web::HttpRequest,
    body: web::Json<CreateServer>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.name.trim());
    let name = validate_name("Server", &body.name)?;
    if agents::find_by_name(&state.db, &name).await?.is_some() {
        return Err(ApiError::conflict(format!(
            "Server '{name}' already exists"
        )));
    }

    let api_key = generate_agent_key();
    let id = agents::create(&state.db, &name, &hash_agent_key(&api_key)).await?;

    Ok(HttpResponse::Created().json(ServerKey { id, name, api_key }))
}

/// `POST /servers/{name}/key` — issue a new key. The old one stops working
/// when the new one is first used.
pub async fn rotate_key(
    state: web::Data<AppState>,
    _admin: AdminUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    let server = agents::find_by_name(&state.db, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Server '{name}' not found")))?;

    let api_key = generate_agent_key();
    agents::set_key(&state.db, server.id, &hash_agent_key(&api_key)).await?;

    Ok(HttpResponse::Ok().json(ServerKey {
        id: server.id,
        name: server.name,
        api_key,
    }))
}

/// The servers a user may deploy to: all of them for an administrator,
/// those they were given for anybody else.
pub async fn usable(state: &AppState, user: &AuthUser) -> ApiResult<Vec<ServerInfo>> {
    let mut servers = agents::list(&state.db).await?;
    if !user.is_admin {
        let given = users::servers_of(&state.db, user.id).await?;
        servers.retain(|server| given.contains(&server.name));
    }
    Ok(servers)
}

/// The server of that name, if the user may deploy to it.
pub async fn named(state: &AppState, user: &AuthUser, name: &str) -> ApiResult<ServerInfo> {
    let server = agents::find_by_name(&state.db, name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Server '{name}' not found")))?;
    if !user.is_admin && !users::may_use(&state.db, server.id, user.id).await? {
        return Err(ApiError::forbidden(format!(
            "You have no access to server '{name}'. An administrator can give it with `merkeb server grant {name} {}`.",
            user.username
        )));
    }
    Ok(server)
}

/// The server to use when none was named: the only one there is.
pub async fn only(state: &AppState, user: &AuthUser) -> ApiResult<ServerInfo> {
    let mut servers = usable(state, user).await?;
    match servers.len() {
        0 if user.is_admin => Err(ApiError::bad_request(
            "No servers yet. Add one with `merkeb server add`.",
        )),
        0 => Err(ApiError::forbidden(format!(
            "You have access to no server yet. An administrator can give it with `merkeb server grant <server> {}`.",
            user.username
        ))),
        1 => Ok(servers.remove(0)),
        _ => {
            let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
            Err(ApiError::bad_request(format!(
                "Several servers exist ({}). Choose one with --server.",
                names.join(", ")
            )))
        }
    }
}

/// `GET /servers`
pub async fn list_servers(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(usable(&state, &user).await?))
}

#[derive(Deserialize)]
pub struct RemoveQuery {
    #[serde(default)]
    force: bool,
}

/// `DELETE /servers/{name}` — refuses while apps are assigned unless forced.
pub async fn remove_server(
    state: web::Data<AppState>,
    _admin: AdminUser,
    path: web::Path<String>,
    query: web::Query<RemoveQuery>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    let server = agents::find_by_name(&state.db, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Server '{name}' not found")))?;

    if server.apps > 0 && !query.force {
        return Err(ApiError::conflict(format!(
            "Server '{name}' still has {} app(s). Delete them first, or remove the server with --force.",
            server.apps
        )));
    }

    let databases = crate::repo::databases::count_for_agent(&state.db, server.id).await?;
    if databases > 0 && !query.force {
        return Err(ApiError::conflict(format!(
            "Server '{name}' still has {databases} database(s). Delete them first with `merkeb db delete`, or remove the server with --force: merkeb then forgets them and deletes their backups, and the data stays on the server."
        )));
    }

    // The records of the server's databases go with it, and so do the
    // backups stored here: nothing could reach them afterwards.
    let stored = crate::repo::databases::ids_for_agent(&state.db, server.id).await?;
    agents::delete(&state.db, server.id).await?;
    for database_id in stored {
        let _ = tokio::fs::remove_dir_all(state.backup_dir(database_id)).await;
    }
    state.notify_agents();
    Ok(HttpResponse::Ok().json(serde_json::json!({ "removed": name })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_restricted() {
        assert!(validate_name("Server", "vps-1").is_ok());
        assert!(validate_name("Server", "my_app2").is_ok());
        assert!(validate_name("Server", "").is_err());
        assert!(validate_name("Server", "-leading").is_err());
        assert!(validate_name("Server", "Has Space").is_err());
        assert!(validate_name("Server", "../etc").is_err());
        assert!(validate_name("Server", &"a".repeat(49)).is_err());
    }
}
