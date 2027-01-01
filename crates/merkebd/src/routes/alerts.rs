//! `/alerts` — where a user is told when an app or a server goes down.

use crate::alerts::{self, Event, Kind};
use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::alerts as store;
use crate::routes::servers::validate_name;
use crate::state::AppState;
use actix_web::{HttpRequest, HttpResponse, web};
use chrono::Utc;
use shared::NewAlert;

/// More than anybody needs, and few enough that one account cannot make
/// the server send without end.
const MOST: i64 = 10;

/// `GET /alerts`
pub async fn list(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(store::list(&state.db, user.id).await?))
}

/// `POST /alerts` — add a destination. A test message is sent first, and
/// the destination is kept only when it took it.
pub async fn add(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    body: web::Json<NewAlert>,
) -> ApiResult<HttpResponse> {
    let url = alerts::parse(&body.url, user.is_admin).map_err(ApiError::bad_request)?;
    let kind = match body.format.as_deref().map(str::trim) {
        None | Some("") => Kind::of(&url),
        Some(format) => Kind::named(&format.to_ascii_lowercase()).ok_or_else(|| {
            ApiError::bad_request(
                "The format is one of slack, discord, teams, telegram, ntfy, email and json.",
            )
        })?,
    };
    let name = match body.name.as_deref().map(str::trim) {
        None | Some("") => kind.as_str().to_string(),
        Some(name) => name.to_string(),
    };
    let name = validate_name("Alert", &name)?;
    crate::audit::detail(&req, &name);
    if body.everything && !user.is_admin {
        return Err(ApiError::forbidden(
            "Only an administrator can be told about everybody's apps.",
        ));
    }
    if store::find(&state.db, user.id, &name).await?.is_some() {
        return Err(ApiError::conflict(format!(
            "You already have an alert named '{name}'. Give this one another name, or remove that one first."
        )));
    }
    if store::count(&state.db, user.id).await? >= MOST {
        return Err(ApiError::conflict(format!(
            "You already have {MOST} alerts. Remove one first."
        )));
    }

    let now = Utc::now();
    alerts::send(&url, kind, &Event::test(&user.username, now), user.is_admin)
        .await
        .map_err(|why| {
            ApiError::bad_request(format!(
                "The test message was not taken, so the alert was not added. {why}"
            ))
        })?;

    let host = url.host_str().unwrap_or_default().to_string();
    let sealed = state.vault.seal(url.as_str());
    store::add(
        &state.db,
        user.id,
        &name,
        kind.as_str(),
        &host,
        &sealed,
        body.everything,
        now,
    )
    .await?
    .ok_or_else(|| ApiError::conflict(format!("You already have an alert named '{name}'.")))?;
    let added = store::list(&state.db, user.id)
        .await?
        .into_iter()
        .find(|alert| alert.name == name)
        .ok_or_else(|| ApiError::internal("the alert that was added is not there"))?;
    Ok(HttpResponse::Created().json(added))
}

/// `POST /alerts/{name}/test` — send a test message now.
pub async fn test(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    let destination = store::find(&state.db, user.id, &name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("You have no alert named '{name}'")))?;
    let now = Utc::now();
    let outcome = alerts::send_to(
        &state.vault,
        &destination,
        &Event::test(&user.username, now),
    )
    .await;
    store::delivered(
        &state.db,
        destination.id,
        outcome.as_ref().map(|_| now).map_err(String::as_str),
    )
    .await?;
    outcome
        .map_err(|why| ApiError::bad_request(format!("The test message was not taken. {why}")))?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "sent": true })))
}

/// `DELETE /alerts/{name}`
pub async fn remove(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    if store::remove(&state.db, user.id, &name).await? == 0 {
        return Err(ApiError::not_found(format!(
            "You have no alert named '{name}'"
        )));
    }
    Ok(HttpResponse::Ok().json(serde_json::json!({ "removed": name })))
}
