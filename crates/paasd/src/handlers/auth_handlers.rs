use actix_web::{web, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use crate::db::Db;
use uuid::Uuid;

use crate::auth::{create_token, hash_password, verify_password};

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct AuthResponse {
    pub token: String,
    pub user_id: Uuid,
    pub username: String,
}

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

/// Register a new user
pub async fn register(
    pool: web::Data<Db>,
    body: web::Json<RegisterRequest>,
) -> impl Responder {
    let username = body.username.trim();
    let password = &body.password;

    // Validate input
    if username.is_empty() {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "Username cannot be empty".to_string(),
        });
    }

    if password.len() < 6 {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "Password must be at least 6 characters".to_string(),
        });
    }

    // Check if username already exists
    let existing: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM users WHERE username = $1"
    )
    .bind(username)
    .fetch_optional(pool.get_ref())
    .await
    .unwrap_or(None);

    if existing.is_some() {
        return HttpResponse::Conflict().json(ErrorResponse {
            error: "Username already exists".to_string(),
        });
    }

    // Hash password
    let password_hash = match hash_password(password) {
        Ok(hash) => hash,
        Err(e) => {
            eprintln!("Password hashing error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to process password".to_string(),
            });
        }
    };

    // Insert user
    let user_id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT INTO users (id, username, password_hash, created_at) VALUES ($1, $2, $3, $4)"
    )
    .bind(user_id)
    .bind(username)
    .bind(&password_hash)
    .bind(chrono::Utc::now())
    .execute(pool.get_ref())
    .await;

    match result {
        Ok(_) => {
            // Create JWT token
            match create_token(user_id, username) {
                Ok(token) => HttpResponse::Created().json(AuthResponse {
                    token,
                    user_id,
                    username: username.to_string(),
                }),
                Err(e) => {
                    eprintln!("Token creation error: {}", e);
                    HttpResponse::InternalServerError().json(ErrorResponse {
                        error: "Failed to create token".to_string(),
                    })
                }
            }
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to create user".to_string(),
            })
        }
    }
}

/// Login an existing user
pub async fn login(
    pool: web::Data<Db>,
    body: web::Json<LoginRequest>,
) -> impl Responder {
    let username = body.username.trim();
    let password = &body.password;

    // Find user
    let result: Option<(Uuid, String)> = sqlx::query_as(
        "SELECT id, password_hash FROM users WHERE username = $1"
    )
    .bind(username)
    .fetch_optional(pool.get_ref())
    .await
    .unwrap_or(None);

    let (user_id, password_hash) = match result {
        Some(user) => user,
        None => {
            return HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Invalid username or password".to_string(),
            });
        }
    };

    // Verify password
    match verify_password(password, &password_hash) {
        Ok(true) => {
            // Create JWT token
            match create_token(user_id, username) {
                Ok(token) => HttpResponse::Ok().json(AuthResponse {
                    token,
                    user_id,
                    username: username.to_string(),
                }),
                Err(e) => {
                    eprintln!("Token creation error: {}", e);
                    HttpResponse::InternalServerError().json(ErrorResponse {
                        error: "Failed to create token".to_string(),
                    })
                }
            }
        }
        Ok(false) => {
            HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Invalid username or password".to_string(),
            })
        }
        Err(e) => {
            eprintln!("Password verification error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Authentication error".to_string(),
            })
        }
    }
}
