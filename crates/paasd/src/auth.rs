use actix_web::{dev::ServiceRequest, error::ErrorUnauthorized, http::header, Error};
use jsonwebtoken::{decode, encode, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;
use uuid::Uuid;

static JWT_SECRET: OnceLock<String> = OnceLock::new();

/// Install the signing key. Called once at startup with the configured secret.
pub fn init_jwt_secret(secret: String) {
    let _ = JWT_SECRET.set(secret);
}

/// JWT claims structure
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: Uuid,        // user_id
    pub username: String,
    pub exp: usize,       // expiration timestamp
}

/// The signing key. There is no built-in default: startup installs either the
/// configured `JWT_SECRET` or a random key persisted in the data directory.
fn get_jwt_secret() -> &'static str {
    JWT_SECRET
        .get()
        .expect("JWT secret must be initialised at startup")
}

/// Create a JWT token for a user
pub fn create_token(user_id: Uuid, username: &str) -> Result<String, jsonwebtoken::errors::Error> {
    let expiration = chrono::Utc::now()
        .checked_add_signed(chrono::Duration::days(7))
        .expect("valid timestamp")
        .timestamp() as usize;

    let claims = Claims {
        sub: user_id,
        username: username.to_string(),
        exp: expiration,
    };

    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(get_jwt_secret().as_bytes()),
    )
}

/// Validate a JWT token and return the claims
pub fn validate_token(token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
    let token_data = decode::<Claims>(
        token,
        &DecodingKey::from_secret(get_jwt_secret().as_bytes()),
        &Validation::default(),
    )?;

    Ok(token_data.claims)
}

/// Extract and validate the Bearer token from the Authorization header
pub fn extract_claims(req: &ServiceRequest) -> Result<Claims, Error> {
    let auth_header = req
        .headers()
        .get(header::AUTHORIZATION)
        .ok_or_else(|| ErrorUnauthorized("Missing Authorization header"))?;

    let auth_str = auth_header
        .to_str()
        .map_err(|_| ErrorUnauthorized("Invalid Authorization header"))?;

    if !auth_str.starts_with("Bearer ") {
        return Err(ErrorUnauthorized("Invalid Authorization scheme. Use 'Bearer <token>'"));
    }

    let token = auth_str.trim_start_matches("Bearer ").trim();

    validate_token(token).map_err(|e| ErrorUnauthorized(format!("Invalid token: {}", e)))
}

/// Hash a password using bcrypt
pub fn hash_password(password: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(password, bcrypt::DEFAULT_COST)
}

/// Verify a password against a hash
pub fn verify_password(password: &str, hash: &str) -> Result<bool, bcrypt::BcryptError> {
    bcrypt::verify(password, hash)
}
