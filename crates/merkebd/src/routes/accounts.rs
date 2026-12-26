use crate::auth::{AdminUser, AuthUser, create_token, hash_password, verify_password};
use crate::error::{ApiError, ApiResult};
use crate::repo::users;
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use shared::{AuthResponse, Credentials};

const MIN_PASSWORD_LEN: usize = 8;

fn validate_credentials(creds: &Credentials) -> ApiResult<String> {
    let username = creds.username.trim().to_string();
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
    if creds.password.len() < MIN_PASSWORD_LEN {
        return Err(ApiError::bad_request(format!(
            "Password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    Ok(username)
}

async fn create_user(
    state: &AppState,
    creds: &Credentials,
    is_admin: bool,
) -> ApiResult<AuthResponse> {
    let username = validate_credentials(creds)?;

    if users::find_by_username(&state.db, &username)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict("Username already exists"));
    }

    let password = creds.password.clone();
    let password_hash = web::block(move || hash_password(&password))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;

    let user_id = users::create(&state.db, &username, &password_hash, is_admin).await?;
    let token = create_token(user_id, &username, is_admin).map_err(ApiError::internal)?;

    Ok(AuthResponse {
        token,
        user_id,
        username,
        is_admin,
    })
}

/// `POST /auth/register` — the first account becomes the administrator. After
/// that, registration is closed unless `MERKEB_OPEN_REGISTRATION` is set.
pub async fn register(
    state: web::Data<AppState>,
    body: web::Json<Credentials>,
) -> ApiResult<HttpResponse> {
    let existing = users::count(&state.db).await?;
    if existing > 0 && !state.config.open_registration {
        return Err(ApiError::forbidden(
            "Registration is closed. Ask an administrator to add you with `merkeb user add`.",
        ));
    }

    let response = create_user(&state, &body, existing == 0).await?;
    Ok(HttpResponse::Created().json(response))
}

/// `POST /auth/login`
pub async fn login(
    state: web::Data<AppState>,
    body: web::Json<Credentials>,
) -> ApiResult<HttpResponse> {
    let invalid = || ApiError::unauthorized("Invalid username or password");

    let user = users::find_by_username(&state.db, body.username.trim())
        .await?
        .ok_or_else(invalid)?;

    let password = body.password.clone();
    let hash = user.password_hash.clone();
    let matches = web::block(move || verify_password(&password, &hash))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    if !matches {
        return Err(invalid());
    }

    let token = create_token(user.id, &user.username, user.is_admin).map_err(ApiError::internal)?;
    Ok(HttpResponse::Ok().json(AuthResponse {
        token,
        user_id: user.id,
        username: user.username,
        is_admin: user.is_admin,
    }))
}

/// `GET /auth/me`
pub async fn me(user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(serde_json::json!({
        "user_id": user.id,
        "username": user.username,
        "is_admin": user.is_admin,
    })))
}

/// `POST /users` — an administrator adds another (non-admin) account.
pub async fn add_user(
    state: web::Data<AppState>,
    _admin: AdminUser,
    body: web::Json<Credentials>,
) -> ApiResult<HttpResponse> {
    let created = create_user(&state, &body, false).await?;
    Ok(HttpResponse::Created().json(serde_json::json!({
        "user_id": created.user_id,
        "username": created.username,
    })))
}

/// `GET /users`
pub async fn list_users(state: web::Data<AppState>, _admin: AdminUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(users::list(&state.db).await?))
}
