use crate::auth::{hash_password, verify_password};
use crate::middleware::RequestExt;
use crate::repository::agent_repo::{
    agent_exists_by_name, delete_agent, get_agent_by_id, get_agent_by_name, get_all_agents,
    update_agent_heartbeat, upsert_agent,
};
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::{Deserialize, Serialize};
use shared::{AgentHeartbeat, AgentRegistration};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct ErrorResponse {
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct AgentKeyResponse {
    pub name: String,
    pub api_key: String,
    pub message: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateAgentKeyRequest {
    pub name: String,
}

#[derive(Debug, Serialize)]
pub struct AgentResponse {
    pub id: Uuid,
    pub name: String,
    pub host: String,
    pub port: i32,
    pub status: String,
    pub last_heartbeat: Option<chrono::DateTime<chrono::Utc>>,
    pub capabilities: Option<serde_json::Value>,
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Generate a new API key for an agent (requires JWT auth)
/// POST /agents/create-key
pub async fn create_agent_key(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    body: web::Json<CreateAgentKeyRequest>,
) -> impl Responder {
    // Require JWT authentication
    if req.get_user_id().is_none() {
        return HttpResponse::Unauthorized().json(ErrorResponse {
            error: "User not authenticated".to_string(),
        });
    }

    let name = body.name.trim();
    if name.is_empty() {
        return HttpResponse::BadRequest().json(ErrorResponse {
            error: "Agent name cannot be empty".to_string(),
        });
    }

    // Check if agent name already exists
    match agent_exists_by_name(pool.get_ref(), name).await {
        Ok(true) => {
            return HttpResponse::Conflict().json(ErrorResponse {
                error: format!("Agent '{}' already exists", name),
            });
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Database error".to_string(),
            });
        }
        Ok(false) => {}
    }

    // Generate a random API key
    let api_key = format!("paas_{}", Uuid::new_v4().to_string().replace("-", ""));

    // Hash the API key for storage
    let api_key_hash = match hash_password(&api_key) {
        Ok(hash) => hash,
        Err(e) => {
            eprintln!("Hash error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to generate API key".to_string(),
            });
        }
    };

    // Create a placeholder agent entry (will be updated on registration)
    match upsert_agent(pool.get_ref(), name, "pending", 8001, &api_key_hash, None).await {
        Ok(_) => HttpResponse::Created().json(AgentKeyResponse {
            name: name.to_string(),
            api_key,
            message: "Save this API key - it cannot be retrieved later".to_string(),
        }),
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to create agent".to_string(),
            })
        }
    }
}

/// Agent self-registration (requires API key)
/// POST /agents/register
pub async fn register_agent(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    body: web::Json<AgentRegistration>,
) -> impl Responder {
    // Extract API key from header
    let api_key = match req.headers().get("X-API-Key") {
        Some(key) => match key.to_str() {
            Ok(k) => k.to_string(),
            Err(_) => {
                return HttpResponse::BadRequest().json(ErrorResponse {
                    error: "Invalid API key format".to_string(),
                });
            }
        },
        None => {
            return HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Missing X-API-Key header".to_string(),
            });
        }
    };

    let name = body.name.trim();

    // Find the agent by name and verify API key
    let agent = match get_agent_by_name(pool.get_ref(), name).await {
        Ok(agent) => agent,
        Err(sqlx::Error::RowNotFound) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: format!("Agent '{}' not found. Create an API key first.", name),
            });
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Database error".to_string(),
            });
        }
    };

    // Verify API key
    match verify_password(&api_key, &agent.api_key_hash) {
        Ok(true) => {}
        Ok(false) => {
            return HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Invalid API key".to_string(),
            });
        }
        Err(e) => {
            eprintln!("Verification error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Authentication error".to_string(),
            });
        }
    }

    // Update agent with registration info
    match upsert_agent(
        pool.get_ref(),
        name,
        &body.host,
        body.port,
        &agent.api_key_hash,
        body.capabilities.clone(),
    )
    .await
    {
        Ok(agent_id) => {
            println!("Agent '{}' registered from {}:{}", name, body.host, body.port);
            HttpResponse::Ok().json(serde_json::json!({
                "id": agent_id,
                "name": name,
                "status": "ONLINE",
                "message": "Agent registered successfully"
            }))
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to register agent".to_string(),
            })
        }
    }
}

/// Agent heartbeat (requires API key)
/// POST /agents/{id}/heartbeat
pub async fn agent_heartbeat(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    path: web::Path<Uuid>,
    body: web::Json<AgentHeartbeat>,
) -> impl Responder {
    let agent_id = path.into_inner();

    // Extract API key from header
    let api_key = match req.headers().get("X-API-Key") {
        Some(key) => match key.to_str() {
            Ok(k) => k.to_string(),
            Err(_) => {
                return HttpResponse::BadRequest().json(ErrorResponse {
                    error: "Invalid API key format".to_string(),
                });
            }
        },
        None => {
            return HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Missing X-API-Key header".to_string(),
            });
        }
    };

    // Get agent and verify API key
    let agent = match get_agent_by_id(pool.get_ref(), agent_id).await {
        Ok(agent) => agent,
        Err(sqlx::Error::RowNotFound) => {
            return HttpResponse::NotFound().json(ErrorResponse {
                error: "Agent not found".to_string(),
            });
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Database error".to_string(),
            });
        }
    };

    // Verify API key
    match verify_password(&api_key, &agent.api_key_hash) {
        Ok(true) => {}
        Ok(false) => {
            return HttpResponse::Unauthorized().json(ErrorResponse {
                error: "Invalid API key".to_string(),
            });
        }
        Err(e) => {
            eprintln!("Verification error: {}", e);
            return HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Authentication error".to_string(),
            });
        }
    }

    // Update heartbeat
    match update_agent_heartbeat(pool.get_ref(), agent_id, body.capabilities.clone()).await {
        Ok(_) => HttpResponse::Ok().json(serde_json::json!({
            "status": "ok",
            "timestamp": chrono::Utc::now()
        })),
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to update heartbeat".to_string(),
            })
        }
    }
}

/// List all agents (requires JWT auth)
/// GET /agents
pub async fn list_agents(req: HttpRequest, pool: web::Data<PgPool>) -> impl Responder {
    if req.get_user_id().is_none() {
        return HttpResponse::Unauthorized().json(ErrorResponse {
            error: "User not authenticated".to_string(),
        });
    }

    match get_all_agents(pool.get_ref()).await {
        Ok(agents) => {
            let responses: Vec<AgentResponse> = agents
                .into_iter()
                .map(|a| AgentResponse {
                    id: a.id.unwrap_or_default(),
                    name: a.name,
                    host: a.host,
                    port: a.port,
                    status: format!("{:?}", a.status),
                    last_heartbeat: a.last_heartbeat,
                    capabilities: a.capabilities,
                    created_at: a.created_at,
                })
                .collect();
            HttpResponse::Ok().json(responses)
        }
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to fetch agents".to_string(),
            })
        }
    }
}

/// Get agent details (requires JWT auth)
/// GET /agents/{id}
pub async fn get_agent(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    path: web::Path<String>,
) -> impl Responder {
    if req.get_user_id().is_none() {
        return HttpResponse::Unauthorized().json(ErrorResponse {
            error: "User not authenticated".to_string(),
        });
    }

    let id_or_name = path.into_inner();

    // Try parsing as UUID first, then as name
    let agent = if let Ok(uuid) = Uuid::parse_str(&id_or_name) {
        get_agent_by_id(pool.get_ref(), uuid).await
    } else {
        get_agent_by_name(pool.get_ref(), &id_or_name).await
    };

    match agent {
        Ok(a) => HttpResponse::Ok().json(AgentResponse {
            id: a.id.unwrap_or_default(),
            name: a.name,
            host: a.host,
            port: a.port,
            status: format!("{:?}", a.status),
            last_heartbeat: a.last_heartbeat,
            capabilities: a.capabilities,
            created_at: a.created_at,
        }),
        Err(sqlx::Error::RowNotFound) => HttpResponse::NotFound().json(ErrorResponse {
            error: "Agent not found".to_string(),
        }),
        Err(e) => {
            eprintln!("DB Error: {}", e);
            HttpResponse::InternalServerError().json(ErrorResponse {
                error: "Failed to fetch agent".to_string(),
            })
        }
    }
}

/// Delete an agent (requires JWT auth)
/// DELETE /agents/{id}
pub async fn remove_agent(
    req: HttpRequest,
    pool: web::Data<PgPool>,
    path: web::Path<String>,
) -> impl Responder {
    if req.get_user_id().is_none() {
        return HttpResponse::Unauthorized().json(ErrorResponse {
            error: "User not authenticated".to_string(),
        });
    }

    let id_or_name = path.into_inner();

    // Try parsing as UUID first, then as name
    let agent_id = if let Ok(uuid) = Uuid::parse_str(&id_or_name) {
        Some(uuid)
    } else {
        match get_agent_by_name(pool.get_ref(), &id_or_name).await {
            Ok(a) => a.id,
            Err(sqlx::Error::RowNotFound) => {
                return HttpResponse::NotFound().json(ErrorResponse {
                    error: "Agent not found".to_string(),
                });
            }
            Err(e) => {
                eprintln!("DB Error: {}", e);
                return HttpResponse::InternalServerError().json(ErrorResponse {
                    error: "Database error".to_string(),
                });
            }
        }
    };

    match agent_id {
        Some(id) => match delete_agent(pool.get_ref(), id).await {
            Ok(rows) if rows > 0 => HttpResponse::Ok().json(serde_json::json!({
                "message": "Agent deleted successfully"
            })),
            Ok(_) => HttpResponse::NotFound().json(ErrorResponse {
                error: "Agent not found".to_string(),
            }),
            Err(e) => {
                eprintln!("DB Error: {}", e);
                HttpResponse::InternalServerError().json(ErrorResponse {
                    error: "Failed to delete agent".to_string(),
                })
            }
        },
        None => HttpResponse::NotFound().json(ErrorResponse {
            error: "Agent not found".to_string(),
        }),
    }
}
