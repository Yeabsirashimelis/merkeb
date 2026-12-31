//! Teams: accounts that work on the same apps, each as far as their role
//! in the team goes.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::{apps, teams, users};
use crate::routes::apps::{Need, owned_app};
use crate::routes::servers::validate_name;
use crate::state::AppState;
use actix_web::{HttpRequest, HttpResponse, web};
use shared::team::{self, OWNER};
use shared::{CreateTeam, SetMember, SetTeam};
use uuid::Uuid;

/// A team the user is in, and what they are in it. To anyone else there
/// is no such team.
async fn joined(state: &AppState, user: &AuthUser, name: &str) -> ApiResult<(Uuid, String)> {
    let missing = || ApiError::not_found(format!("No team named '{name}'"));
    let id = teams::find(&state.db, name).await?.ok_or_else(missing)?;
    let role = teams::role_of(&state.db, id, user.id)
        .await?
        .ok_or_else(missing)?;
    Ok((id, role))
}

fn owners_only(name: &str, role: &str) -> ApiResult<()> {
    if role == OWNER {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "In the team '{name}' you are a {role}. Only an owner of the team can do this."
    )))
}

/// `POST /teams` — whoever makes a team is its first owner.
pub async fn create(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    body: web::Json<CreateTeam>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.name.trim());
    let name = validate_name("Team", &body.name)?;
    if teams::find(&state.db, &name).await?.is_some() {
        return Err(ApiError::conflict(format!(
            "There is a team named '{name}' already"
        )));
    }
    let id = teams::create(&state.db, &name, user.id).await?;
    Ok(HttpResponse::Created().json(teams::detail(&state.db, id, &name, OWNER).await?))
}

/// `GET /teams` — the teams the user is in.
pub async fn list(state: web::Data<AppState>, user: AuthUser) -> ApiResult<HttpResponse> {
    Ok(HttpResponse::Ok().json(teams::list_for(&state.db, user.id).await?))
}

/// `GET /teams/{name}`
pub async fn get(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    let name = path.into_inner();
    let (id, role) = joined(&state, &user, &name).await?;
    Ok(HttpResponse::Ok().json(teams::detail(&state.db, id, &name, &role).await?))
}

/// `DELETE /teams/{name}` — what was in it stays with its owners alone.
pub async fn delete(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<String>,
) -> ApiResult<HttpResponse> {
    user.require_login()?;
    let name = path.into_inner();
    let (id, role) = joined(&state, &user, &name).await?;
    owners_only(&name, &role)?;
    teams::delete(&state.db, id).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "deleted": name })))
}

/// `PUT /teams/{name}/members/{username}` — add an account to a team, or
/// change what it is in it.
pub async fn set_member(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
    body: web::Json<SetMember>,
) -> ApiResult<HttpResponse> {
    user.require_login()?;
    let (name, username) = path.into_inner();
    let (id, role) = joined(&state, &user, &name).await?;
    owners_only(&name, &role)?;
    let wanted = body.role.trim().to_ascii_lowercase();
    if team::rank(&wanted) == 0 {
        return Err(ApiError::bad_request(format!(
            "'{}' is not something a member of a team can be. It is one of: {}.",
            body.role.trim(),
            team::ROLES.join(", ")
        )));
    }
    let member = users::find_by_username(&state.db, &username)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("No account named '{username}'")))?;
    let before = teams::role_of(&state.db, id, member.id).await?;
    if before.as_deref() == Some(OWNER)
        && wanted != OWNER
        && teams::count_owners(&state.db, id).await? <= 1
    {
        return Err(ApiError::bad_request(format!(
            "'{}' is the only owner of the team '{name}'. Make somebody else an owner first.",
            member.username
        )));
    }
    teams::set_member(&state.db, id, member.id, &wanted).await?;
    Ok(HttpResponse::Ok().json(teams::detail(&state.db, id, &name, &role).await?))
}

/// `DELETE /teams/{name}/members/{username}` — by an owner, or by the
/// member, who leaves. What is theirs leaves the team with them.
pub async fn remove_member(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(String, String)>,
) -> ApiResult<HttpResponse> {
    user.require_login()?;
    let (name, username) = path.into_inner();
    let (id, role) = joined(&state, &user, &name).await?;
    let member = users::find_by_username(&state.db, &username)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("No account named '{username}'")))?;
    if member.id != user.id {
        owners_only(&name, &role)?;
    }
    let Some(theirs) = teams::role_of(&state.db, id, member.id).await? else {
        return Err(ApiError::not_found(format!(
            "'{}' is not in the team '{name}'",
            member.username
        )));
    };
    if theirs == OWNER && teams::count_owners(&state.db, id).await? <= 1 {
        return Err(ApiError::bad_request(format!(
            "'{}' is the only owner of the team '{name}'. Make somebody else an owner first, or delete the team.",
            member.username
        )));
    }
    teams::remove_member(&state.db, id, member.id).await?;
    Ok(HttpResponse::Ok().json(serde_json::json!({ "team": name, "removed": member.username })))
}

/// An app that can be moved between teams: not a preview, which is where
/// its app is.
async fn movable(state: &AppState, user: &AuthUser, app_id: Uuid) -> ApiResult<shared::AppInfo> {
    let app = owned_app(state, app_id, user, Need::Look).await?;
    if app.preview_of.is_some() {
        return Err(ApiError::bad_request(format!(
            "'{}' is a preview, and is in the team its app is in",
            app.name
        )));
    }
    Ok(app)
}

async fn move_app(
    state: &AppState,
    user: &AuthUser,
    app_id: Uuid,
    team: Option<Uuid>,
) -> ApiResult<HttpResponse> {
    teams::set_app_team(&state.db, app_id, team).await?;
    for preview in apps::previews(&state.db, app_id).await? {
        teams::set_app_team(&state.db, preview, team).await?;
    }
    Ok(HttpResponse::Ok().json(owned_app(state, app_id, user, Need::Look).await?))
}

/// `PUT /apps/{id}/team` — put an app, with its previews and the
/// databases it uses, into a team.
pub async fn share_app(
    state: web::Data<AppState>,
    user: AuthUser,
    req: HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<SetTeam>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    let name = body.team.as_deref().unwrap_or_default().trim().to_string();
    crate::audit::detail(&req, &name);
    let app = movable(&state, &user, app_id).await?;
    // Only what is one's own is given to a team, and only to one in which
    // one can change things oneself.
    let (owner, _) = teams::of_app(&state.db, app_id).await?;
    if owner != user.id {
        return Err(ApiError::forbidden(format!(
            "'{}' belongs to '{}', and only they can put it into a team",
            app.name,
            app.owner.as_deref().unwrap_or("somebody else")
        )));
    }
    let (id, role) = joined(&state, &user, &name).await?;
    if team::rank(&role) < team::rank(team::DEVELOPER) {
        return Err(ApiError::forbidden(format!(
            "In the team '{name}' you are a {role}. A developer or an owner of the team can put apps into it."
        )));
    }
    move_app(&state, &user, app_id, Some(id)).await
}

/// `DELETE /apps/{id}/team` — take an app out of the team it is in. It
/// stays its owner's.
pub async fn unshare_app(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    let app = movable(&state, &user, app_id).await?;
    if app.team.is_none() {
        return Err(ApiError::bad_request(format!(
            "'{}' is in no team",
            app.name
        )));
    }
    owned_app(&state, app_id, &user, Need::Own).await?;
    move_app(&state, &user, app_id, None).await
}
