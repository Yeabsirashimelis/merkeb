use shared::{Agent, AgentStatus};
use sqlx::{Error, PgPool, Row};
use uuid::Uuid;

pub async fn insert_agent(
    pool: &PgPool,
    name: &str,
    host: &str,
    port: i32,
    api_key_hash: &str,
    capabilities: Option<serde_json::Value>,
) -> Result<Uuid, Error> {
    let row = sqlx::query(
        r#"INSERT INTO agents (name, host, port, api_key_hash, capabilities, status)
           VALUES ($1, $2, $3, $4, $5, 'ONLINE'::agent_status)
           RETURNING id"#,
    )
    .bind(name)
    .bind(host)
    .bind(port)
    .bind(api_key_hash)
    .bind(capabilities.unwrap_or(serde_json::json!({})))
    .fetch_one(pool)
    .await?;

    Ok(row.get("id"))
}

pub async fn get_agent_by_id(pool: &PgPool, agent_id: Uuid) -> Result<Agent, Error> {
    let agent = sqlx::query_as(
        r#"SELECT id, name, host, port, status, api_key_hash, last_heartbeat, capabilities, created_at
           FROM agents WHERE id = $1"#,
    )
    .bind(agent_id)
    .fetch_one(pool)
    .await?;

    Ok(agent)
}

pub async fn get_agent_by_name(pool: &PgPool, name: &str) -> Result<Agent, Error> {
    let agent = sqlx::query_as(
        r#"SELECT id, name, host, port, status, api_key_hash, last_heartbeat, capabilities, created_at
           FROM agents WHERE name = $1"#,
    )
    .bind(name)
    .fetch_one(pool)
    .await?;

    Ok(agent)
}

pub async fn get_all_agents(pool: &PgPool) -> Result<Vec<Agent>, Error> {
    let agents = sqlx::query_as(
        r#"SELECT id, name, host, port, status, api_key_hash, last_heartbeat, capabilities, created_at
           FROM agents ORDER BY created_at ASC"#,
    )
    .fetch_all(pool)
    .await?;

    Ok(agents)
}

pub async fn update_agent_heartbeat(
    pool: &PgPool,
    agent_id: Uuid,
    capabilities: Option<serde_json::Value>,
) -> Result<(), Error> {
    let mut query = String::from("UPDATE agents SET last_heartbeat = now(), status = 'ONLINE'::agent_status");

    if capabilities.is_some() {
        query.push_str(", capabilities = $2");
        query.push_str(" WHERE id = $1");
        sqlx::query(&query)
            .bind(agent_id)
            .bind(capabilities)
            .execute(pool)
            .await?;
    } else {
        query.push_str(" WHERE id = $1");
        sqlx::query(&query)
            .bind(agent_id)
            .execute(pool)
            .await?;
    }

    Ok(())
}

pub async fn update_agent_status(
    pool: &PgPool,
    agent_id: Uuid,
    status: AgentStatus,
) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET status = $2 WHERE id = $1")
        .bind(agent_id)
        .bind(status)
        .execute(pool)
        .await?;

    Ok(())
}

pub async fn delete_agent(pool: &PgPool, agent_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM agents WHERE id = $1")
        .bind(agent_id)
        .execute(pool)
        .await?;

    Ok(result.rows_affected())
}

pub async fn agent_exists_by_name(pool: &PgPool, name: &str) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM agents WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await?;

    Ok(row.0 > 0)
}

pub async fn upsert_agent(
    pool: &PgPool,
    name: &str,
    host: &str,
    port: i32,
    api_key_hash: &str,
    capabilities: Option<serde_json::Value>,
) -> Result<Uuid, Error> {
    let row = sqlx::query(
        r#"INSERT INTO agents (name, host, port, api_key_hash, capabilities, status, last_heartbeat)
           VALUES ($1, $2, $3, $4, $5, 'ONLINE'::agent_status, now())
           ON CONFLICT (name) DO UPDATE SET
               host = EXCLUDED.host,
               port = EXCLUDED.port,
               api_key_hash = EXCLUDED.api_key_hash,
               capabilities = EXCLUDED.capabilities,
               status = 'ONLINE'::agent_status,
               last_heartbeat = now()
           RETURNING id"#,
    )
    .bind(name)
    .bind(host)
    .bind(port)
    .bind(api_key_hash)
    .bind(capabilities.unwrap_or(serde_json::json!({})))
    .fetch_one(pool)
    .await?;

    Ok(row.get("id"))
}

pub async fn mark_stale_agents_offline(pool: &PgPool, timeout_seconds: i64) -> Result<u64, Error> {
    let result = sqlx::query(
        r#"UPDATE agents
           SET status = 'OFFLINE'::agent_status
           WHERE status = 'ONLINE'::agent_status
           AND last_heartbeat < now() - make_interval(secs => $1)"#,
    )
    .bind(timeout_seconds as f64)
    .execute(pool)
    .await?;

    Ok(result.rows_affected())
}

pub async fn get_online_agents(pool: &PgPool) -> Result<Vec<Agent>, Error> {
    let agents = sqlx::query_as(
        r#"SELECT id, name, host, port, status, api_key_hash, last_heartbeat, capabilities, created_at
           FROM agents WHERE status = 'ONLINE'::agent_status ORDER BY created_at ASC"#,
    )
    .fetch_all(pool)
    .await?;

    Ok(agents)
}
