use crate::auth::{
    AdminUser, AuthUser, create_token, generate_access_token, hash_agent_key, hash_password,
    same_secret, verify_password, waste_a_verification,
};
use crate::error::{ApiError, ApiResult};
use crate::repo::{agents, users};
use crate::routes::servers::validate_name;
use crate::state::AppState;
use actix_web::{HttpRequest, HttpResponse, web};
use shared::{
    AuthResponse, CreateToken, Credentials, NewPassword, NewToken, NewUser, PasswordChange,
    SETUP_TOKEN_HEADER,
};
use uuid::Uuid;

const MIN_PASSWORD_LEN: usize = 8;
/// bcrypt looks at no more than this many bytes. A longer password would
/// be cut short without a word.
const MAX_PASSWORD_LEN: usize = 72;
const MAX_TOKENS: usize = 50;

fn validate_username(username: &str) -> ApiResult<String> {
    let username = username.trim().to_string();
    if username.is_empty() || username.len() > 64 {
        return Err(ApiError::bad_request("Username must be 1 to 64 characters"));
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(ApiError::bad_request(
            "Username may only contain letters, digits, '-', '_' and '.'",
        ));
    }
    Ok(username)
}

fn validate_password(password: &str) -> ApiResult<()> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(ApiError::bad_request(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(ApiError::bad_request(format!(
            "Password must be at most {MAX_PASSWORD_LEN} bytes"
        )));
    }
    Ok(())
}

async fn hashed(password: &str) -> ApiResult<String> {
    let password = password.to_string();
    web::block(move || hash_password(&password))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
}

async fn password_matches(password: &str, hash: &str) -> ApiResult<bool> {
    let (password, hash) = (password.to_string(), hash.to_string());
    web::block(move || verify_password(&password, &hash))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)
}

fn login_response(
    id: Uuid,
    username: String,
    is_admin: bool,
    epoch: i64,
) -> ApiResult<AuthResponse> {
    let token = create_token(id, &username, is_admin, epoch).map_err(ApiError::internal)?;
    Ok(AuthResponse {
        token,
        user_id: id,
        username,
        is_admin,
    })
}

/// Whether a request may create the first account of this server. Between
/// installing the server and creating that account, anybody who can reach
/// its port could otherwise make themselves the administrator.
fn may_set_up(state: &AppState, req: &HttpRequest) -> bool {
    let presented = req
        .headers()
        .get(SETUP_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|token| same_secret(token.trim(), &state.setup_token));
    // A server somebody started by hand has no token to give out: there,
    // being on the machine itself is the proof.
    presented
        || (state.config.setup_token.is_none()
            && crate::address::client(req, &state.config).is_some_and(|ip| ip.is_loopback()))
}

/// `POST /auth/register` — the first account becomes the administrator. After
/// that, registration is closed unless `MERKEB_OPEN_REGISTRATION` is set.
pub async fn register(
    state: web::Data<AppState>,
    req: HttpRequest,
    body: web::Json<Credentials>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.username.trim());
    let first = users::count(&state.db).await? == 0;
    if first && !may_set_up(&state, &req) {
        return Err(ApiError::forbidden(
            "This server has no administrator yet, and the first account needs its setup token. Set the server up with `merkeb setup user@host`, or pass the token from the server's log with `merkeb register --setup-token`.",
        ));
    }
    if !first && !state.config.open_registration {
        return Err(ApiError::forbidden(
            "Registration is closed. Ask an administrator to add you with `merkeb user add`.",
        ));
    }

    let username = validate_username(&body.username)?;
    validate_password(&body.password)?;
    if users::find_by_username(&state.db, &username)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict("Username already exists"));
    }
    let hash = hashed(&body.password).await?;
    let (id, is_admin) = users::register(
        &state.db,
        &username,
        &hash,
        state.config.open_registration,
    )
    .await?
    .ok_or_else(|| {
        ApiError::forbidden(
            "Registration is closed. Ask an administrator to add you with `merkeb user add`.",
        )
    })?;
    Ok(HttpResponse::Created().json(login_response(id, username, is_admin, 0)?))
}

/// `POST /auth/login`
pub async fn login(
    state: web::Data<AppState>,
    req: HttpRequest,
    body: web::Json<Credentials>,
) -> ApiResult<HttpResponse> {
    let username = body.username.trim();
    crate::audit::actor(&req, username);
    let address = crate::address::client(&req, &state.config)
        .map(|ip| ip.to_string())
        .unwrap_or_default();
    if let Some(wait) = state.throttle.blocked(username, &address) {
        return Err(ApiError::too_many(format!(
            "Too many failed logins. Try again in {} minute(s).",
            wait.as_secs().div_ceil(60).max(1)
        )));
    }
    let invalid = || ApiError::unauthorized("Invalid username or password");

    let user = users::find_by_username(&state.db, username).await?;
    let matches = match &user {
        Some(user) => password_matches(&body.password, &user.password_hash).await?,
        None => {
            let password = body.password.clone();
            web::block(move || waste_a_verification(&password))
                .await
                .map_err(ApiError::internal)?;
            false
        }
    };
    let Some(user) = user.filter(|_| matches) else {
        state.throttle.failed(username, &address);
        return Err(invalid());
    };
    state.throttle.succeeded(username, &address);
    Ok(HttpResponse::Ok().json(login_response(
        user.id,
        user.username,
        user.is_admin,
        user.token_epoch,
    )?))
}

/// `GET /auth/me`
pub async fn me(user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "user_id": user.id,
        "username": user.username,
        "is_admin": user.is_admin,
    })))
}

/// `POST /auth/refresh` — a new login token in exchange for one that still
/// works, so that somebody who keeps using merkeb is not logged out.
pub async fn refresh(user: AuthUser) -> ApiResult<HttpResponse> {
    user.require_login()?;
    Ok(HttpResponse::Ok().json(login_response(
        user.id,
        user.username,
        user.is_admin,
        user.epoch,
    )?))
}

/// `POST /auth/password` — change one's own password. Every other login of
/// the account stops working; the answer carries a new one for the caller.
pub async fn change_password(
    state: web::Data<AppState>,
    user: AuthUser,
    body: web::Json<PasswordChange>,
) -> ApiResult<HttpResponse> {
    user.require_login()?;
    validate_password(&body.new)?;
    let record = users::find_by_id(&state.db, user.id)
        .await?
        .ok_or_else(|| ApiError::unauthorized("Login expired or invalid. Log in again."))?;
    if !password_matches(&body.current, &record.password_hash).await? {
        return Err(ApiError::forbidden("The current password is not right"));
    }
    let epoch = users::set_password(&state.db, user.id, &hashed(&body.new).await?).await?;
    Ok(HttpResponse::Ok().json(login_response(
        user.id,
        user.username,
        user.is_admin,
        epoch,
    )?))
}

/// `POST /auth/logout-everywhere` — end every login of the account, on
/// every computer. Access tokens are separate and stay.
pub async fn logout_everywhere(
    state: web::Data<AppState>,
    user: AuthUser,
) -> ApiResult<HttpResponse> {
    user.require_login()?;
    users::end_logins(&state.db, user.id).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "ok": true })))
}

// ── Access tokens ──────────────────────────────────────────────────────────

/// `GET /auth/tokens`
pub async fn list_tokens(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(users::tokens(&state.db, user.id).await?))
}

/// `POST /auth/tokens` — a token for a script or CI to act as this user.
/// It is shown once and does not expire; it is taken back by removing it.
pub async fn create_token_route(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    body: web::Json<CreateToken>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.name.trim());
    user.require_login()?;
    let name = validate_name("Token", &body.name)?;
    if users::tokens(&state.db, user.id).await?.len() >= MAX_TOKENS {
        return Err(ApiError::conflict(format!(
            "You already have {MAX_TOKENS} access tokens. Remove some with `merkeb token remove`."
        )));
    }
    let token = generate_access_token();
    users::add_token(&state.db, user.id, &name, &hash_agent_key(&token))
        .await?
        .ok_or_else(|| {
            ApiError::conflict(format!("You already have an access token named '{name}'"))
        })?;
    Ok(HttpResponse::Created().json(NewToken { name, token }))
}

/// `DELETE /auth/tokens/{name}`
pub async fn remove_token(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    if users::remove_token(&state.db, user.id, &name).await? == 0 {
        return Err(ApiError::not_found(format!(
            "You have no access token named '{name}'"
        )));
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "removed": name })))
}

// ── Other people's accounts, for administrators ────────────────────────────

/// `POST /users` — an administrator adds another (non-admin) account.
pub async fn add_user(
    state: web::Data<AppState>,
    admin: AdminUser,
    req: HttpRequest,
    body: web::Json<NewUser>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.username.trim());
    admin.0.require_login()?;
    let username = validate_username(&body.username)?;
    validate_password(&body.password)?;
    if users::find_by_username(&state.db, &username)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict("Username already exists"));
    }
    let mut servers = Vec::new();
    for name in &body.servers {
        let server = agents::find_by_name(&state.db, name.trim())
            .await?
            .ok_or_else(|| ApiError::not_found(format!("Server '{name}' not found")))?;
        servers.push(server.id);
    }
    let id = users::create(&state.db, &username, &hashed(&body.password).await?, false).await?;
    for server in servers {
        users::grant(&state.db, server, id).await?;
    }
    Ok(HttpResponse::Created().json(serde_json::json!({
        "user_id": id,
        "username": username,
    })))
}

/// `GET /users`
pub async fn list_users(state: web::Data<AppState>, _admin: AdminUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(users::list(&state.db).await?))
}

async fn named_user(state: &AppState, username: &str) -> ApiResult<users::UserRecord> {
    users::find_by_username(&state.db, username)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("No account named '{username}'")))
}

/// `PUT /users/{username}/password` — an administrator sets a new password
/// for somebody who lost theirs. Their logins stop working.
pub async fn reset_password(
    state: web::Data<AppState>,
    admin: AdminUser,
    path: web::Path<String>,
    body: web::Json<NewPassword>,
) -> ApiResult<HttpResponse> {
    admin.0.require_login()?;
    validate_password(&body.password)?;
    let user = named_user(&state, &path.into_inner()).await?;
    users::set_password(&state.db, user.id, &hashed(&body.password).await?).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "username": user.username })))
}

/// `DELETE /users/{username}` — remove an account. What it owned becomes
/// the administrator's, so that nothing keeps running with no owner.
pub async fn remove_user(
    state: web::Data<AppState>,
    admin: AdminUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    admin.0.require_login()?;
    let user = named_user(&state, &path.into_inner()).await?;
    if user.id == admin.0.id {
        return Err(ApiError::bad_request(
            "You cannot remove your own account. Another administrator can.",
        ));
    }
    if user.is_admin && users::count_admins(&state.db).await? <= 1 {
        return Err(ApiError::bad_request(
            "That is the only administrator of this server",
        ));
    }
    let clashing = users::shared_app_names(&state.db, user.id, admin.0.id).await?;
    if !clashing.is_empty() {
        return Err(ApiError::conflict(format!(
            "'{}' has app(s) named like yours ({}), so theirs cannot become yours. Delete or rename one of each first.",
            user.username,
            clashing.join(", ")
        )));
    }
    let alone = crate::repo::teams::only_owner_of(&state.db, user.id).await?;
    if !alone.is_empty() {
        return Err(ApiError::conflict(format!(
            "'{}' is the only owner of the team(s) {}, which have other members. Make one of them an owner first (`merkeb team add <team> <user> --role owner`).",
            user.username,
            alone.join(", ")
        )));
    }
    crate::repo::teams::forget_user(&state.db, user.id).await?;
    let (apps, databases) = users::owned(&state.db, user.id).await?;
    users::remove(&state.db, user.id, admin.0.id).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "removed": user.username,
        "apps": apps,
        "databases": databases,
    })))
}

/// `PUT /servers/{name}/access/{username}` — let a user deploy to a server.
pub async fn grant_access(
    state: web::Data<AppState>,
    _admin: AdminUser,
    path: web::Path<(String, String)>,
) -> ApiResult<HttpResponse> {
    let (server, username) = path.into_inner();
    let agent = agents::find_by_name(&state.db, &server)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Server '{server}' not found")))?;
    let user = named_user(&state, &username).await?;
    users::grant(&state.db, agent.id, user.id).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "server": server, "user": user.username })))
}

/// `DELETE /servers/{name}/access/{username}` — the apps the user has there
/// keep running and stay theirs; they cannot add more.
pub async fn revoke_access(
    state: web::Data<AppState>,
    _admin: AdminUser,
    path: web::Path<(String, String)>,
) -> ApiResult<HttpResponse> {
    let (server, username) = path.into_inner();
    let agent = agents::find_by_name(&state.db, &server)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Server '{server}' not found")))?;
    let user = named_user(&state, &username).await?;
    if users::revoke(&state.db, agent.id, user.id).await? == 0 {
        return Err(ApiError::not_found(format!(
            "'{}' had no access to '{server}'",
            user.username
        )));
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "server": server, "user": user.username })))
}

#[derive(serde::Deserialize)]
pub struct AuditQuery {
    user: Option<String>,
    limit: Option<i64>,
}

/// `GET /audit?user=&limit=` — who did what, newest first.
pub async fn audit(
    state: web::Data<AppState>,
    _admin: AdminUser,
    query: web::Query<AuditQuery>,
) -> ApiResult<HttpResponse> {
    let limit = query.limit.unwrap_or(50).clamp(1, 1000);
    let entries = crate::repo::audit::list(&state.db, query.user.as_deref(), limit).await?;
    Ok(HttpResponse::Ok().json(entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_have_a_length_bcrypt_can_take() {
        assert!(validate_password("12345678").is_ok());
        assert!(validate_password("1234567").is_err());
        assert!(validate_password(&"a".repeat(72)).is_ok());
        assert!(validate_password(&"a".repeat(73)).is_err());
        // Counted as people count: eight letters, whatever bytes they take.
        assert!(validate_password("ሰላምሰላምሰላ").is_ok());
    }

    #[test]
    fn usernames_are_plain() {
        assert_eq!(validate_username(" ada ").unwrap(), "ada");
        assert!(validate_username("a.b-c_d").is_ok());
        assert!(validate_username("").is_err());
        assert!(validate_username("has space").is_err());
        assert!(validate_username(&"a".repeat(65)).is_err());
    }
}
