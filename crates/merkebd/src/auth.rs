use crate::error::ApiError;
use crate::state::AppState;
use actix_web::dev::Payload;
use actix_web::http::header;
use actix_web::{FromRequest, HttpRequest, web};
use futures::future::{LocalBoxFuture, Ready, ready};
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shared::AGENT_KEY_HEADER;
use sqlx::Row;
use std::sync::OnceLock;
use uuid::Uuid;

static JWT_SECRET: OnceLock<String> = OnceLock::new();

/// Install the signing key. Called once at startup with the configured secret.
pub fn init_jwt_secret(secret: String) {
    let _ = JWT_SECRET.set(secret);
}

/// The signing key. There is no built-in default: startup installs either the
/// configured `JWT_SECRET` or a random key persisted in the data directory.
fn jwt_secret() -> &'static str {
    JWT_SECRET
        .get()
        .expect("JWT secret must be initialised at startup")
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: Uuid,
    pub username: String,
    #[serde(default)]
    pub admin: bool,
    pub exp: usize,
}

/// Create a login token valid for seven days.
pub fn create_token(
    user_id: Uuid,
    username: &str,
    is_admin: bool,
) -> Result<String, jsonwebtoken::errors::Error> {
    let exp = (chrono::Utc::now() + chrono::Duration::days(7)).timestamp() as usize;
    let claims = Claims {
        sub: user_id,
        username: username.to_string(),
        admin: is_admin,
        exp,
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(jwt_secret().as_bytes()),
    )
}

pub fn validate_token(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(jwt_secret().as_bytes()),
        &Validation::default(),
    )
    .map(|data| data.claims)
}

pub fn hash_password(password: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
}

pub fn verify_password(password: &str, hash: &str) -> Result<bool, bcrypt::BcryptError> {
    bcrypt::verify(password, hash)
}

/// Generate a new agent API key. Keys carry 256 bits of randomness, so a plain
/// SHA-256 digest is enough to store them safely and is fast to check on every
/// agent request.
pub fn generate_agent_key() -> String {
    format!(
        "merkeb_agent_{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

pub fn hash_agent_key(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// ── Request extractors ──────────────────────────────────────────────────────
//
// A handler opts into authentication by taking one of these as an argument.
// Handlers that take none are public.

/// A logged-in user, taken from the `Authorization: Bearer <token>` header.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub id: Uuid,
    pub username: String,
    pub is_admin: bool,
}

fn user_from_request(req: &HttpRequest) -> Result<AuthUser, ApiError> {
    let value = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("Not logged in"))?;

    let token = value
        .strip_prefix("Bearer ")
        .ok_or_else(|| ApiError::unauthorized("Use 'Authorization: Bearer <token>'"))?
        .trim();

    let claims = validate_token(token)
        .map_err(|_| ApiError::unauthorized("Login expired or invalid. Log in again."))?;

    Ok(AuthUser {
        id: claims.sub,
        username: claims.username,
        is_admin: claims.admin,
    })
}

impl FromRequest for AuthUser {
    type Error = ApiError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        ready(user_from_request(req))
    }
}

/// A logged-in user with administrator rights.
#[derive(Debug, Clone)]
pub struct AdminUser;

impl FromRequest for AdminUser {
    type Error = ApiError;
    type Future = Ready<Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        ready(user_from_request(req).and_then(|user| {
            if user.is_admin {
                Ok(AdminUser)
            } else {
                Err(ApiError::forbidden("Only an administrator can do this"))
            }
        }))
    }
}

/// An agent, identified by the API key in the `X-Agent-Key` header.
#[derive(Debug, Clone)]
pub struct AgentAuth {
    pub id: Uuid,
}

impl FromRequest for AgentAuth {
    type Error = ApiError;
    type Future = LocalBoxFuture<'static, Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let key = req
            .headers()
            .get(AGENT_KEY_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_string());
        let state = req.app_data::<web::Data<AppState>>().cloned();

        Box::pin(async move {
            let key = key.ok_or_else(|| ApiError::unauthorized("Missing agent key"))?;
            let state = state.ok_or_else(|| ApiError::internal("server state missing"))?;

            let row = sqlx::query("SELECT id FROM agents WHERE api_key_hash = $1")
                .bind(hash_agent_key(&key))
                .fetch_optional(&state.db)
                .await?
                .ok_or_else(|| ApiError::unauthorized("Unknown agent key"))?;

            Ok(AgentAuth {
                id: row.try_get("id")?,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_keys_are_unique_and_hash_stably() {
        let a = generate_agent_key();
        let b = generate_agent_key();
        assert_ne!(a, b);
        assert!(a.starts_with("merkeb_agent_"));
        assert_eq!(hash_agent_key(&a), hash_agent_key(&a));
        assert_ne!(hash_agent_key(&a), hash_agent_key(&b));
        assert_eq!(hash_agent_key(&a).len(), 64);
    }

    #[test]
    fn tokens_round_trip_and_reject_tampering() {
        init_jwt_secret("test-secret".to_string());
        let id = Uuid::new_v4();
        let token = create_token(id, "alice", true).unwrap();

        let claims = validate_token(&token).unwrap();
        assert_eq!(claims.sub, id);
        assert_eq!(claims.username, "alice");
        assert!(claims.admin);

        let mut tampered = token.clone();
        tampered.push('x');
        assert!(validate_token(&tampered).is_err());
    }
}
