use crate::error::ApiError;
use crate::repo::users;
use crate::state::AppState;
use actix_web::dev::Payload;
use actix_web::http::header;
use actix_web::{FromRequest, HttpRequest, web};
use futures::future::LocalBoxFuture;
use jsonwebtoken::{DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shared::{ACCESS_TOKEN_PREFIX, AGENT_KEY_HEADER};
use sqlx::Row;
use std::sync::OnceLock;
use uuid::Uuid;

static JWT_SECRET: OnceLock<String> = OnceLock::new();

/// How long a login lasts. The CLI renews it while it is in use.
pub const LOGIN_DAYS: i64 = 30;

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
    /// The user's `token_epoch` when the token was issued. A token from
    /// before the password was changed carries an older one and is refused.
    #[serde(default)]
    pub ver: i64,
    pub exp: usize,
}

/// Create a login token.
pub fn create_token(
    user_id: Uuid,
    username: &str,
    is_admin: bool,
    epoch: i64,
) -> Result<String, jsonwebtoken::errors::Error> {
    let exp = (chrono::Utc::now() + chrono::Duration::days(LOGIN_DAYS)).timestamp() as usize;
    let claims = Claims {
        sub: user_id,
        username: username.to_string(),
        admin: is_admin,
        ver: epoch,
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

/// Do the work of checking a password when there is no account to check it
/// against, so that an unknown username takes as long to refuse as a wrong
/// password and cannot be told apart by the clock.
pub fn waste_a_verification(password: &str) {
    static DUMMY: OnceLock<String> = OnceLock::new();
    let hash =
        DUMMY.get_or_init(|| hash_password("no account has this password").unwrap_or_default());
    let _ = verify_password(password, hash);
}

/// Compare two secrets without stopping at the first difference.
pub fn same_secret(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a.as_bytes()), Sha256::digest(b.as_bytes()));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn random_key(prefix: &str) -> String {
    format!(
        "{prefix}{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    )
}

/// Generate a new agent API key. Keys carry 256 bits of randomness, so a plain
/// SHA-256 digest is enough to store them safely and is fast to check on every
/// agent request.
pub fn generate_agent_key() -> String {
    random_key("merkeb_agent_")
}

/// Generate an access token for scripts. Stored like agent keys.
pub fn generate_access_token() -> String {
    random_key(ACCESS_TOKEN_PREFIX)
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
    /// Logged in with the password, as opposed to presenting an access
    /// token. Changing the account itself takes a login.
    pub session: bool,
    /// What new login tokens for this user are issued under.
    pub epoch: i64,
}

impl AuthUser {
    /// Refuse a script's access token where the person is needed.
    pub fn require_login(&self) -> Result<(), ApiError> {
        if self.session {
            Ok(())
        } else {
            Err(ApiError::forbidden(
                "An access token cannot do this. Log in with `merkeb login`.",
            ))
        }
    }
}

fn bearer(req: &HttpRequest) -> Result<String, ApiError> {
    let value = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::unauthorized("Not logged in"))?;
    Ok(value
        .strip_prefix("Bearer ")
        .ok_or_else(|| ApiError::unauthorized("Use 'Authorization: Bearer <token>'"))?
        .trim()
        .to_string())
}

/// Who a request comes from. The account is read on every request, so one
/// that was removed, or whose password changed, is locked out at once and
/// not when its token runs out.
async fn user_from(
    token: Result<String, ApiError>,
    state: Option<web::Data<AppState>>,
) -> Result<AuthUser, ApiError> {
    let token = token?;
    let state = state.ok_or_else(|| ApiError::internal("server state missing"))?;

    if token.starts_with(ACCESS_TOKEN_PREFIX) {
        let user = users::find_by_token(&state.db, &hash_agent_key(&token))
            .await?
            .ok_or_else(|| {
                ApiError::unauthorized("That access token is not valid. It may have been revoked.")
            })?;
        return Ok(AuthUser {
            id: user.id,
            username: user.username,
            is_admin: user.is_admin,
            session: false,
            epoch: user.token_epoch,
        });
    }

    let expired = || ApiError::unauthorized("Login expired or invalid. Log in again.");
    let claims = validate_token(&token).map_err(|_| expired())?;
    let user = users::find_by_id(&state.db, claims.sub)
        .await?
        .filter(|user| user.token_epoch == claims.ver)
        .ok_or_else(expired)?;
    Ok(AuthUser {
        id: user.id,
        username: user.username,
        is_admin: user.is_admin,
        session: true,
        epoch: user.token_epoch,
    })
}

impl FromRequest for AuthUser {
    type Error = ApiError;
    type Future = LocalBoxFuture<'static, Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let token = bearer(req);
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let req = req.clone();
        Box::pin(async move {
            let user = user_from(token, state).await?;
            crate::audit::actor(&req, &user.username);
            Ok(user)
        })
    }
}

/// A logged-in user with administrator rights.
#[derive(Debug, Clone)]
pub struct AdminUser(pub AuthUser);

impl FromRequest for AdminUser {
    type Error = ApiError;
    type Future = LocalBoxFuture<'static, Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        let token = bearer(req);
        let state = req.app_data::<web::Data<AppState>>().cloned();
        let req = req.clone();
        Box::pin(async move {
            let user = user_from(token, state).await?;
            crate::audit::actor(&req, &user.username);
            if user.is_admin {
                Ok(AdminUser(user))
            } else {
                Err(ApiError::forbidden("Only an administrator can do this"))
            }
        })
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

            let hash = hash_agent_key(&key);
            let row = sqlx::query(
                "SELECT id, pending_key_hash = $1 AS replacing FROM agents
                 WHERE api_key_hash = $1 OR pending_key_hash = $1",
            )
            .bind(&hash)
            .fetch_optional(&state.db)
            .await?
            .ok_or_else(|| ApiError::unauthorized("Unknown agent key"))?;
            let id: Uuid = row.try_get("id")?;
            // The key that was issued to replace the old one is in use: the
            // old one has done its work.
            if row.try_get::<Option<bool>, _>("replacing")? == Some(true) {
                sqlx::query(
                    "UPDATE agents SET api_key_hash = $2, pending_key_hash = NULL
                     WHERE id = $1 AND pending_key_hash = $2",
                )
                .bind(id)
                .bind(&hash)
                .execute(&state.db)
                .await?;
            }

            Ok(AgentAuth { id })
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
        assert!(generate_access_token().starts_with(ACCESS_TOKEN_PREFIX));
    }

    #[test]
    fn tokens_round_trip_and_reject_tampering() {
        init_jwt_secret("test-secret".to_string());
        let id = Uuid::new_v4();
        let token = create_token(id, "alice", true, 3).unwrap();

        let claims = validate_token(&token).unwrap();
        assert_eq!(claims.sub, id);
        assert_eq!(claims.username, "alice");
        assert!(claims.admin);
        assert_eq!(claims.ver, 3);

        let mut tampered = token.clone();
        tampered.push('x');
        assert!(validate_token(&tampered).is_err());
    }

    #[test]
    fn secrets_are_compared_whole() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "abcd"));
        assert!(!same_secret("", "abc"));
    }
}
