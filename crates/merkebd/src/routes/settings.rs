//! Per-app secrets and domains.

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::repo::{agents, apps, domains, instances, mounts, registries, secrets};
use crate::routes::apps::{Need, owned_app};
use crate::state::AppState;
use actix_web::{HttpResponse, web};
use serde::Deserialize;
use shared::{
    DomainChange, DomainRequest, MountsRequest, RegistryLogin, SecretChange, SecretValue,
};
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
    owned_app(&state, app_id, &user, Need::Look).await?;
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
    owned_app(&state, app_id, &user, Need::Change).await?;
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
    owned_app(&state, app_id, &user, Need::Change).await?;
    if secrets::remove(&state.db, app_id, &name).await? == 0 {
        return Err(ApiError::not_found(format!("No secret named '{name}'")));
    }
    let restarted = apply_secret_change(&state, app_id, &query).await?;
    Ok(HttpResponse::Ok().json(SecretChange { restarted }))
}

/// `GET /apps/{id}/registries` — where the app is logged in and as whom,
/// never a password.
pub async fn list_registries(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
) -> ApiResult<HttpResponse> {
    let app_id = path.into_inner();
    owned_app(&state, app_id, &user, Need::Look).await?;
    Ok(HttpResponse::Ok().json(registries::list(&state.db, app_id).await?))
}

/// `PUT /apps/{id}/registries/{host}` — log the app in at a registry, for
/// the images its Dockerfile starts from.
pub async fn set_registry(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
    body: web::Json<RegistryLogin>,
) -> ApiResult<HttpResponse> {
    let (app_id, host) = path.into_inner();
    owned_app(&state, app_id, &user, Need::Change).await?;
    let host = shared::registry_host(&host).ok_or_else(|| {
        ApiError::bad_request(format!(
            "`{host}` is not the name of a registry. Give its host, as in `ghcr.io` or `registry.example.com:5000`."
        ))
    })?;
    let username = body.username.trim();
    if username.is_empty()
        || username.len() > 255
        || username.contains(':')
        || username.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(
            "A username is needed: up to 255 characters, without `:`.",
        ));
    }
    if body.password.is_empty()
        || body.password.len() > MAX_SECRET_BYTES
        || body.password.chars().any(char::is_control)
    {
        return Err(ApiError::bad_request(
            "A password or access token is needed, in one line.",
        ));
    }
    // Every server that builds the app has to know what to do with it.
    let mut servers: Vec<Uuid> = apps::agent_of(&state.db, app_id, user.id)
        .await?
        .into_iter()
        .collect();
    servers.extend(
        instances::servers(&state.db, app_id)
            .await?
            .into_iter()
            .map(|(id, _)| id),
    );
    for server in servers {
        if let Some(name) = agents::lacks(&state.db, server, shared::knows::REGISTRIES).await? {
            return Err(ApiError::conflict(format!(
                "The server '{name}' runs an older merkeb that cannot log in at a registry. Upgrade it with `merkeb server upgrade user@host`."
            )));
        }
    }
    registries::set(
        &state.db,
        app_id,
        &host,
        username,
        &state.vault.seal(&body.password),
    )
    .await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(registries::list(&state.db, app_id).await?))
}

/// `DELETE /apps/{id}/registries/{host}`
pub async fn remove_registry(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<(Uuid, String)>,
) -> ApiResult<HttpResponse> {
    let (app_id, host) = path.into_inner();
    owned_app(&state, app_id, &user, Need::Change).await?;
    let host = shared::registry_host(&host).unwrap_or(host);
    if registries::remove(&state.db, app_id, &host).await? == 0 {
        return Err(ApiError::not_found(format!(
            "This app is not logged in at '{host}'"
        )));
    }
    state.notify_agents();
    Ok(HttpResponse::NoContent().finish())
}

async fn domain_state(state: &AppState, app_id: Uuid, user: &AuthUser) -> ApiResult<DomainChange> {
    let proxy = match apps::agent_of(&state.db, app_id, user.id).await? {
        Some(agent_id) => agents::has_proxy(&state.db, agent_id).await?,
        None => false,
    };
    // An app on several servers is answered for by each of them.
    let places = instances::places(&state.db, app_id).await?;
    let mut servers = Vec::new();
    if places.len() > 1 {
        for (number, place) in places.iter().enumerate() {
            let answers = agents::has_proxy(&state.db, place.agent_id).await?
                && (number == 0
                    || agents::lacks(&state.db, place.agent_id, shared::knows::FAILOVER)
                        .await?
                        .is_none());
            servers.push(shared::DomainServer {
                name: place.name.clone(),
                // Its public address, or on a private network the one
                // the servers know it by.
                address: place.public.clone().or_else(|| place.between.clone()),
                answers,
            });
        }
    }
    Ok(DomainChange {
        domains: domains::list(&state.db, app_id).await?,
        proxy,
        servers,
    })
}

/// The most domains one app may have.
const MAX_DOMAINS: i64 = 100;

/// What `merkeb domain add` sends to ask for the automatic address.
pub const AUTOMATIC: &str = "auto";

/// Give the app `<name>.<server ip>.sslip.io`, an address that works without
/// any DNS setup. Returns `None` when the server has no reverse proxy or no
/// public address to build one from.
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
    owned_app(&state, app_id, &user, Need::Look).await?;
    Ok(HttpResponse::Ok().json(domain_state(&state, app_id, &user).await?))
}

/// `POST /apps/{id}/domains`
pub async fn add_domain(
    state: web::Data<AppState>,
    user: AuthUser,
    req: actix_web::HttpRequest,
    path: web::Path<Uuid>,
    body: web::Json<DomainRequest>,
) -> ApiResult<HttpResponse> {
    crate::audit::detail(&req, body.domain.trim());
    let app_id = path.into_inner();
    let app = owned_app(&state, app_id, &user, Need::Change).await?;

    let wanted = body.domain.trim();
    if wanted.is_empty() || wanted.eq_ignore_ascii_case(AUTOMATIC) {
        let added = match apps::agent_of(&state.db, app_id, user.id).await? {
            Some(agent_id) => attach_automatic_domain(&state, app_id, &app.name, agent_id).await?,
            None => None,
        };
        if added.is_none() {
            return Err(ApiError::bad_request(
                "This app's server has no automatic address to offer: it needs the reverse proxy and an address the internet can reach. Add a domain of your own with `merkeb domain add app.example.com`.",
            ));
        }
        state.notify_agents();
        return Ok(HttpResponse::Created().json(domain_state(&state, app_id, &user).await?));
    }
    let domain = normalize_domain(wanted)?;
    if domains::count(&state.db, app_id).await? >= MAX_DOMAINS {
        return Err(ApiError::bad_request(format!(
            "An app can have {MAX_DOMAINS} domains, and this one has that many. Remove one first."
        )));
    }
    // Whoever runs the server may attach any name. Anybody else has to
    // show the name is theirs, which only its owner can do: by pointing
    // it at the server first.
    if !user.is_admin {
        // Any of the app's servers will do: each answers for its domains.
        let addresses: Vec<String> = match instances::places(&state.db, app_id).await? {
            places if !places.is_empty() => places
                .into_iter()
                .filter_map(|place| place.public)
                .collect(),
            _ => match apps::agent_of(&state.db, app_id, user.id).await? {
                Some(agent_id) => agents::reach(&state.db, agent_id)
                    .await?
                    .1
                    .into_iter()
                    .collect(),
                None => Vec::new(),
            },
        };
        if addresses.is_empty() {
            return Err(ApiError::bad_request(
                "The address of this app's server is not known, so it cannot be checked that the domain leads to it. Ask an administrator to add the domain.",
            ));
        }
        let mut leads = false;
        for address in &addresses {
            leads = leads || crate::address::points_at(&domain, address).await;
        }
        if !leads {
            return Err(ApiError::bad_request(match addresses.as_slice() {
                [address] => format!(
                    "{domain} does not lead to this app's server yet. Create its DNS record first (an A or AAAA record with {address}), wait until it is known, and add the domain again. That is how the server can tell the domain is yours."
                ),
                several => format!(
                    "{domain} does not lead to any of this app's servers yet. Create its DNS records first (an A or AAAA record for each of {}), wait until they are known, and add the domain again. That is how the server can tell the domain is yours.",
                    several.join(", ")
                ),
            }));
        }
    }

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
    owned_app(&state, app_id, &user, Need::Change).await?;
    let domain = normalize_domain(&domain)?;

    if domains::remove(&state.db, app_id, &domain).await? == 0 {
        return Err(ApiError::not_found(format!(
            "{domain} is not attached to this app"
        )));
    }
    state.notify_agents();
    Ok(HttpResponse::Ok().json(domain_state(&state, app_id, &user).await?))
}

/// A mount path: `/api`, `/api/v1`. Lowercase letters, digits, `-` and `_`.
pub fn normalize_mount_path(input: &str) -> ApiResult<String> {
    let path = input.trim().trim_end_matches('/');
    let valid = path.starts_with('/')
        && path.len() <= 100
        && path[1..].split('/').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
                && part != "."
                && part != ".."
        });
    if valid {
        Ok(path.to_string())
    } else {
        Err(ApiError::bad_request(format!(
            "'{}' is not a path to mount an app under. Use one like /api.",
            input.trim()
        )))
    }
}

/// `PUT /apps/{id}/mounts` — set which other apps are served under paths of
/// this app's domains. The list replaces what was there.
pub async fn set_mounts(
    state: web::Data<AppState>,
    user: AuthUser,
    path: web::Path<Uuid>,
    body: web::Json<MountsRequest>,
) -> ApiResult<HttpResponse> {
    let host = path.into_inner();
    owned_app(&state, host, &user, Need::Change).await?;
    let host_agent = apps::agent_of(&state.db, host, user.id).await?;

    let mut wanted: Vec<(String, Uuid, bool)> = Vec::new();
    for target in &body.mounts {
        let mount_path = normalize_mount_path(&target.path)?;
        if target.app == host {
            return Err(ApiError::bad_request("An app cannot be mounted on itself"));
        }
        let app = owned_app(&state, target.app, &user, Need::Change).await?;
        if apps::agent_of(&state.db, target.app, user.id).await? != host_agent {
            return Err(ApiError::bad_request(format!(
                "'{}' runs on another server, so it cannot be served under {mount_path} here",
                app.name
            )));
        }
        if wanted.iter().any(|(path, _, _)| *path == mount_path) {
            return Err(ApiError::bad_request(format!(
                "{mount_path} is listed twice"
            )));
        }
        wanted.push((mount_path, target.app, target.strip));
    }

    mounts::replace(&state.db, host, &wanted).await?;
    state.notify_agents();
    Ok(HttpResponse::Ok().json(mounts::for_host(&state.db, host).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_paths_are_checked() {
        assert_eq!(normalize_mount_path(" /api/ ").unwrap(), "/api");
        assert_eq!(normalize_mount_path("/api/v1").unwrap(), "/api/v1");
        for bad in ["", "/", "api", "/a b", "/../x", "/a//b", "/a{b}"] {
            assert!(normalize_mount_path(bad).is_err(), "{bad}");
        }
    }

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
