//! Per-app secrets and domains.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::{agents, apps, domains, secrets};
use crate::routes::apps::owned_app;
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use serde::Deserialize;
use shared::{DomainChange, DomainRequest, SecretChange, SecretValue};
use uuid::Uuid;

const MAX_SECRET_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
pub struct RestartQuery {
    /// Restart the app so the change takes effect. Defaults to true.
    restart: Option<bool>,
}

fn validate_secret_name(name: &str) -> ApiResult<()> {
    let valid = !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit());
    if !valid {
        return Err(ApiError::bad_request(
            "Secret names use letters, digits and '_', and do not start with a digit",
        ));
    }
    if name == shared::PORT_ENV {
        return Err(ApiError::bad_request(
            "PORT is set from `port` in merkeb.toml and cannot be a secret",
        ));
    }
    Ok(())
}

/// Lower-case the name and check that it looks like a host name.
pub fn normalize_domain(input: &str) -> ApiResult<String> {
    let domain = input.trim().trim_end_matches('.').to_ascii_lowercase();
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    let valid = domain.len() <= 253 && domain.contains('.') && domain.split('.').all(label_ok);
    if valid {
        Ok(domain)
    } else {
        Err(ApiError::bad_request(format!(
            "'{}' is not a domain name. Use a name like app.example.com, without http:// or a path.",
            input.trim()
        )))
    }
}

/// Restart the app if asked to and if it is meant to be running.
async fn apply_secret_change(
    state: &AppState,
    app_id: Uuid,
    query: &RestartQuery,
) -> ApiResult<bool> {
    if !query.restart.unwrap_or(true) {
        return Ok(false);
    }
    let restarted = apps::restart_if_running(&state.db, app_id).await? > 0;
    if restarted {
        state.notify_agents();
    }
    Ok(restarted)
}

/// `GET /apps/{id}/secrets` — names and dates, never values.
pub async fn list_secrets(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user).await?;
    Ok(HttpResponse::Ok().json(secrets::list(&state.db, app_id).await?))
}

/// `PUT /apps/{id}/secrets/{name}`
pub async fn set_secret(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
    query: web::Query<RestartQuery>,
    body: web::Json<SecretValue>,
) -> ApiResult<HttpResponse> {
    let (app_id, name) = path.into_inner();
    owned_app(&state, app_id, &user).await?;
    validate_secret_name(&name)?;
    if body.value.len() > MAX_SECRET_BYTES {
        return Err(ApiError::bad_request("A secret can be at most 64 KB"));
    }

    secrets::set(&state.db, app_id, &name, &state.vault.seal(&body.value)).await?;
    let restarted = apply_secret_change(&state, app_id, &query).await?;
    Ok(HttpResponse::Ok().json(SecretChange { restarted }))
}

/// `DELETE /apps/{id}/secrets/{name}`
pub async fn remove_secret(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
    query: web::Query<RestartQuery>,
) -> ApiResult<HttpResponse> {
    let (app_id, name) = path.into_inner();
    owned_app(&state, app_id, &user).await?;
    if secrets::remove(&state.db, app_id, &name).await? == 0 {
        return Err(ApiError::not_found(format!("No secret named '{name}'")));
    }
    let restarted = apply_secret_change(&state, app_id, &query).await?;
    Ok(HttpResponse::Ok().json(SecretChange { restarted }))
}

async fn domain_state(state: &AppState, app_id: Uuid, user: &AuthUser) -> ApiResult<DomainChange> {
    let proxy = match apps::agent_of(&state.db, app_id, user.id).await? {
        Some(agent_id) => agents::has_proxy(&state.db, agent_id).await?,
        None => false,
    };
    Ok(DomainChange {
        domains: domains::list(&state.db, app_id).await?,
        proxy,
    })
}

/// What `merkeb domain add` sends to ask for the automatic address.
pub const AUTOMATIC: &str = "auto";

/// Give the app `<name>.<server ip>.sslip.io`, an address that works without
/// any DNS setup. Returns `None` when the server has no reverse proxy or no
/// public IPv4 address to build one from.
pub(crate) async fn attach_automatic_domain(
    state: &AppState,
    app_id: Uuid,
    app_name: &str,
    agent_id: Uuid,
) -> ApiResult<Option<String>> {
    let (true, Some(ip)) = agents::reach(&state.db, agent_id).await? else {
        return Ok(None);
    };
    // Another user's app can hold the plain name: try numbered ones.
    for attempt in 0..20 {
        let domain = crate::address::automatic_domain(app_name, &ip, attempt);
        if domains::add(&state.db, app_id, &domain).await?
            || domains::belongs_to(&state.db, app_id, &domain).await?
        {
            return Ok(Some(domain));
        }
    }
    Ok(None)
}

/// `GET /apps/{id}/domains`
pub async fn list_domains(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user).await?;
    Ok(HttpResponse::Ok().json(domain_state(&state, app_id, &user).await?))
}

/// `POST /apps/{id}/domains`
pub async fn add_domain(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
    body: web::Json<DomainRequest>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    let app = owned_app(&state, app_id, &user).await?;

    let wanted = body.domain.trim();
    if wanted.is_empty() || wanted.eq_ignore_ascii_case(AUTOMATIC) {
        let added = match apps::agent_of(&state.db, app_id, user.id).await? {
            Some(agent_id) => attach_automatic_domain(&state, app_id, &app.name, agent_id).await?,
            None => None,
        };
        if added.is_none() {
            return Err(ApiError::bad_request(
                "This app's server has no automatic address to offer: it needs the reverse proxy and a public IPv4 address. Add a domain of your own with `merkeb domain add app.example.com`.",
            ));
        }
        state.notify_agents();
        return Ok(HttpResponse::Created().json(domain_state(&state, app_id, &user).await?));
    }
    let domain = normalize_domain(wanted)?;

    if !domains::add(&state.db, app_id, &domain).await? {
        return Err(if domains::belongs_to(&state.db, app_id, &domain).await? {
            ApiError::conflict(format!("{domain} is already attached to this app"))
        } else {
            ApiError::conflict(format!("{domain} is already used by another app"))
        });
    }
    state.notify_agents();
    Ok(HttpResponse::Created().json(domain_state(&state, app_id, &user).await?))
}

/// `DELETE /apps/{id}/domains/{domain}`
pub async fn remove_domain(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
) -> ApiResult<HttpResponse> {
    let (app_id, domain) = path.into_inner();
    owned_app(&state, app_id, &user).await?;
    let domain = normalize_domain(&domain)?;

    if domains::remove(&state.db, app_id, &domain).await? == 0 {
        return Err(ApiError::not_found(format!(
            "{domain} is not attached to this app"
        )));
    }
    state.notify_agents();
    Ok(HttpResponse::Ok().json(domain_state(&state, app_id, &user).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_are_normalised_and_checked() {
        assert_eq!(
            normalize_domain(" App.Example.COM. ").unwrap(),
            "app.example.com"
        );
        assert_eq!(
            normalize_domain("my-app.localhost").unwrap(),
            "my-app.localhost"
        );
        for bad in [
            "",
            "localhost",
            "https://app.example.com",
            "app.example.com/path",
            "app..example.com",
            "-app.example.com",
            "app_one.example.com",
            "app.example.com:8080",
            "*.example.com",
        ] {
            assert!(normalize_domain(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn secret_names_follow_environment_variable_rules() {
        assert!(validate_secret_name("DATABASE_URL").is_ok());
        assert!(validate_secret_name("_private2").is_ok());
        for bad in ["", "2FAST", "WITH-DASH", "WITH SPACE", "A=B", "PORT"] {
            assert!(
                validate_secret_name(bad).is_err(),
                "{bad} should be rejected"
            );
        }
    }
}
