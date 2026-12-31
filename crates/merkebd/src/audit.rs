//! A record of who did what: every request that changes something or
//! reads a secret, with who made it, from where, and how it ended.

use crate::repo;
use crate::state::AppState;
use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::middleware::Next;
use actix_web::{HttpMessage, HttpRequest, web};
use uuid::Uuid;

/// Who a request was made by, as far as it could be told.
#[derive(Clone)]
pub struct Actor(pub String);

/// What a request was about, when its address does not say: the name of
/// what was created.
#[derive(Clone)]
struct Detail(String);

/// Note who makes this request.
pub fn actor(req: &HttpRequest, name: &str) {
    req.extensions_mut().insert(Actor(name.to_string()));
}

/// Note the name of what this request creates.
pub fn detail(req: &HttpRequest, name: &str) {
    req.extensions_mut().insert(Detail(name.to_string()));
}

/// What a request does, in words, or `None` for one that is not kept:
/// plain reading, and what agents send. `{app}` and `{name}` are filled
/// in by the caller.
pub fn describe(method: &str, path: &str) -> Option<String> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let text = match (method, parts.as_slice()) {
        (_, ["agent", ..]) | (_, ["health"]) | ("POST", ["auth", "refresh"]) => return None,
        ("POST", ["auth", "login"]) => "logged in".to_string(),
        ("POST", ["auth", "register"]) => "created the account {name}".to_string(),
        ("POST", ["auth", "password"]) => "changed their password".to_string(),
        ("POST", ["auth", "logout-everywhere"]) => "logged out everywhere".to_string(),
        ("POST", ["alerts"]) => "added the alert {name}".to_string(),
        ("POST", ["alerts", _, "test"]) => return None,
        ("DELETE", ["alerts", alert]) => format!("removed the alert '{alert}'"),
        ("POST", ["auth", "tokens"]) => "created the access token {name}".to_string(),
        ("DELETE", ["auth", "tokens", token]) => format!("removed the access token '{token}'"),
        ("POST", ["users"]) => "added the user {name}".to_string(),
        ("DELETE", ["users", user]) => format!("removed the user '{user}'"),
        ("PUT", ["users", user, "password"]) => format!("reset the password of '{user}'"),
        ("PUT", ["servers", server, "access", user]) => {
            format!("gave '{user}' access to the server '{server}'")
        }
        ("DELETE", ["servers", server, "access", user]) => {
            format!("took the access of '{user}' to the server '{server}' away")
        }
        ("PUT", ["offsite"]) => "set the storage for copies outside the server".to_string(),
        ("DELETE", ["offsite"]) => "stopped keeping copies outside the server".to_string(),
        ("GET", ["offsite", "key"]) => "read the recovery key".to_string(),
        ("GET", ["snapshot"]) => "downloaded a copy of the server's data".to_string(),
        ("POST", ["teams"]) => "made the team {name}".to_string(),
        ("DELETE", ["teams", team]) => format!("deleted the team '{team}'"),
        ("PUT", ["teams", team, "members", user]) => {
            format!("set what '{user}' is in the team '{team}'")
        }
        ("DELETE", ["teams", team, "members", user]) => {
            format!("took '{user}' out of the team '{team}'")
        }
        ("PUT", ["apps", _, "servers"]) => "set the servers of {app} to {name}".to_string(),
        ("PUT", ["apps", _, "team"]) => "put {app} into the team {name}".to_string(),
        ("DELETE", ["apps", _, "team"]) => "took {app} out of its team".to_string(),
        ("POST", ["servers"]) => "added the server {name}".to_string(),
        ("DELETE", ["servers", server]) => format!("removed the server '{server}'"),
        ("POST", ["servers", server, "key"]) => {
            format!("replaced the key of the server '{server}'")
        }
        ("POST", ["apps"]) => "created the app {name}".to_string(),
        ("DELETE", ["apps", _]) => "deleted {app}".to_string(),
        ("POST", ["apps", _, "start"]) => "started {app}".to_string(),
        ("POST", ["apps", _, "stop"]) => "stopped {app}".to_string(),
        ("POST", ["apps", _, "restart"]) => "restarted {app}".to_string(),
        ("POST", ["apps", _, "rollback"]) => "rolled {app} back".to_string(),
        ("POST", ["apps", _, "jobs", job, "run"]) => format!("ran the job '{job}' of {{app}}"),
        // The upload that follows is the deploy.
        ("POST", ["apps", _, "releases"]) => return None,
        ("PUT", ["apps", _, "releases", _, "artifact"]) => "deployed {app}".to_string(),
        ("PUT", ["apps", _, "secrets", secret]) => format!("set the secret {secret} of {{app}}"),
        ("DELETE", ["apps", _, "secrets", secret]) => {
            format!("removed the secret {secret} of {{app}}")
        }
        ("POST", ["apps", _, "domains"]) => "added the domain {name} to {app}".to_string(),
        ("DELETE", ["apps", _, "domains", domain]) => {
            format!("removed the domain {domain} from {{app}}")
        }
        ("PUT", ["apps", _, "mounts"]) => "set what is served under the paths of {app}".to_string(),
        ("POST", ["databases"]) => "created the database {name}".to_string(),
        ("DELETE", ["databases", name]) => format!("deleted the database '{name}'"),
        ("GET", ["databases", name, "url"]) => {
            format!("read the address and password of the database '{name}'")
        }
        ("PUT", ["databases", name, "apps", _]) => {
            format!("connected the database '{name}' to an app")
        }
        ("DELETE", ["databases", name, "apps", _]) => {
            format!("disconnected the database '{name}' from an app")
        }
        ("POST", ["databases", name, "backups"]) => format!("made a backup of '{name}'"),
        ("PUT", ["databases", name, "backups"]) => format!("uploaded a dump for '{name}'"),
        ("DELETE", ["databases", name, "backups", _]) => format!("deleted a backup of '{name}'"),
        ("GET", ["databases", name, "backups", _, "file"]) => {
            format!("downloaded a backup of '{name}'")
        }
        ("POST", ["databases", name, "restores"]) => {
            format!("restored the database '{name}' from a backup")
        }
        ("DELETE", ["databases", name, "restores"]) => format!("cancelled a restore of '{name}'"),
        ("GET" | "HEAD" | "OPTIONS", _) => return None,
        // Whatever else changes something is kept as it was asked.
        _ => format!("{method} {path}"),
    };
    Some(text)
}

/// Put the names in: `{app}` and `{name}`.
fn filled(text: &str, app: Option<&str>, name: Option<&str>) -> String {
    let app = app
        .map(|app| format!("the app '{app}'"))
        .unwrap_or_else(|| "an app".to_string());
    let name = name.map(|name| format!("'{name}'")).unwrap_or_default();
    text.replace("{app}", &app)
        .replace("{name}", &name)
        .replace("  ", " ")
        .trim()
        .to_string()
}

/// Wrapped around every request: keeps the ones `describe` has words for.
pub async fn record<B: MessageBody>(
    req: ServiceRequest,
    next: Next<B>,
) -> Result<ServiceResponse<B>, actix_web::Error> {
    let method = req.method().as_str().to_string();
    let path = req.path().to_string();
    let Some(text) = describe(&method, &path) else {
        return next.call(req).await;
    };
    let Some(state) = req.app_data::<web::Data<AppState>>().cloned() else {
        return next.call(req).await;
    };
    let address = crate::address::client(req.request(), &state.config).map(|ip| ip.to_string());
    // Looked up before the request runs: afterwards the app may be gone.
    let app_id = path
        .trim_matches('/')
        .strip_prefix("apps/")
        .and_then(|rest| rest.split('/').next())
        .and_then(|id| Uuid::parse_str(id).ok());
    let app = match app_id {
        Some(id) => repo::apps::name_of(&state.db, id).await.ok().flatten(),
        None => None,
    };

    let outcome = next.call(req).await;
    let (status, who, name) = match &outcome {
        Ok(response) => {
            let extensions = response.request().extensions();
            (
                response.status().as_u16(),
                extensions.get::<Actor>().map(|actor| actor.0.clone()),
                extensions.get::<Detail>().map(|detail| detail.0.clone()),
            )
        }
        Err(error) => (error.as_response_error().status_code().as_u16(), None, None),
    };
    let action = filled(&text, app.as_deref(), name.as_deref());
    if let Err(e) = repo::audit::add(
        &state.db,
        who.as_deref(),
        &action,
        &format!("{method} {path}"),
        status,
        address.as_deref(),
    )
    .await
    {
        eprintln!("Could not write to the audit trail: {e}");
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_put_in_words() {
        let id = "08d6d035-42a5-443e-88c7-522a739cd572";
        let said = |method: &str, path: &str| describe(method, path);
        assert_eq!(said("POST", "/auth/login").as_deref(), Some("logged in"));
        assert_eq!(
            said("DELETE", &format!("/apps/{id}")).as_deref(),
            Some("deleted {app}")
        );
        assert_eq!(
            said("PUT", &format!("/apps/{id}/secrets/STRIPE_KEY")).as_deref(),
            Some("set the secret STRIPE_KEY of {app}")
        );
        assert_eq!(
            said("GET", "/databases/shop/url").as_deref(),
            Some("read the address and password of the database 'shop'")
        );
        assert_eq!(
            said("GET", "/offsite/key").as_deref(),
            Some("read the recovery key")
        );
        // Something new that changes things is never dropped.
        assert_eq!(
            said("POST", "/something/new").as_deref(),
            Some("POST /something/new")
        );
        // Reading, and what agents send, is not kept.
        for (method, path) in [
            ("GET", "/apps"),
            ("GET", "/databases/shop"),
            ("POST", "/agent/report"),
            ("PUT", "/agent/backups/x"),
            ("POST", "/auth/refresh"),
            ("GET", "/health"),
        ] {
            assert_eq!(said(method, path), None, "{method} {path}");
        }
    }

    #[test]
    fn names_are_filled_in() {
        assert_eq!(
            filled("deleted {app}", Some("shop"), None),
            "deleted the app 'shop'"
        );
        assert_eq!(filled("deleted {app}", None, None), "deleted an app");
        assert_eq!(
            filled("created the app {name}", None, Some("shop")),
            "created the app 'shop'"
        );
        // Refused before the name was read.
        assert_eq!(
            filled("created the app {name}", None, None),
            "created the app"
        );
        assert_eq!(
            filled(
                "added the domain {name} to {app}",
                Some("shop"),
                Some("shop.example.com")
            ),
            "added the domain 'shop.example.com' to the app 'shop'"
        );
    }
}
