use crate::db::Db;
use chrono::{Duration, Utc};
use shared::{Agent, AgentStatus};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

const AGENT_COLUMNS: &str =
    "id, name, host, port, status, api_key_hash, last_heartbeat, capabilities, created_at";

fn agent_from_row(row: &SqliteRow) -> Result<Agent, Error> {
    let status: String = row.try_get("status")?;
    let capabilities: String = row.try_get("capabilities")?;

    Ok(Agent {
        id: Some(row.try_get("id")?),
        name: row.try_get("name")?,
        host: row.try_get("host")?,
        port: row.try_get("port")?,
        status: status
            .parse::<AgentStatus>()
            .map_err(|e| Error::Decode(e.into()))?,
        api_key_hash: row.try_get("api_key_hash")?,
        last_heartbeat: row.try_get("last_heartbeat")?,
        capabilities: serde_json::from_str(&capabilities).ok(),
        created_at: row.try_get("created_at")?,
    })
}

pub async fn get_agent_by_id(pool: &Db, agent_id: Uuid) -> Result<Agent, Error> {
    let row = sqlx::query(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = $1"))
        .bind(agent_id)
        .fetch_one(pool)
        .await?;
    agent_from_row(&row)
}

pub async fn get_agent_by_name(pool: &Db, name: &str) -> Result<Agent, Error> {
    let row = sqlx::query(&format!("SELECT {AGENT_COLUMNS} FROM agents WHERE name = $1"))
        .bind(name)
        .fetch_one(pool)
        .await?;
    agent_from_row(&row)
}

pub async fn get_all_agents(pool: &Db) -> Result<Vec<Agent>, Error> {
    let rows = sqlx::query(&format!(
        "SELECT {AGENT_COLUMNS} FROM agents ORDER BY created_at ASC"
    ))
    .fetch_all(pool)
    .await?;
    rows.iter().map(agent_from_row).collect()
}

pub async fn update_agent_heartbeat(
    pool: &Db,
    agent_id: Uuid,
    capabilities: Option<serde_json::Value>,
) -> Result<(), Error> {
    match capabilities {
        Some(caps) => {
            sqlx::query(
                "UPDATE agents SET last_heartbeat = $2, status = 'ONLINE', capabilities = $3 WHERE id = $1",
            )
            .bind(agent_id)
            .bind(Utc::now())
            .bind(caps.to_string())
            .execute(pool)
            .await?;
        }
        None => {
            sqlx::query("UPDATE agents SET last_heartbeat = $2, status = 'ONLINE' WHERE id = $1")
                .bind(agent_id)
                .bind(Utc::now())
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

pub async fn delete_agent(pool: &Db, agent_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM agents WHERE id = $1")
        .bind(agent_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn agent_exists_by_name(pool: &Db, name: &str) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM agents WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await?;
    Ok(row.0 > 0)
}

/// Create the agent, or refresh its address and mark it online if the name exists.
pub async fn upsert_agent(
    pool: &Db,
    name: &str,
    host: &str,
    port: i32,
    api_key_hash: &str,
    capabilities: Option<serde_json::Value>,
) -> Result<Uuid, Error> {
    let now = Utc::now();
    let capabilities = capabilities
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();

    let row = sqlx::query(
        "INSERT INTO agents (id, name, host, port, api_key_hash, capabilities, status, last_heartbeat, created_at)
         VALUES ($1, $2, $3, $4, $5, $6, 'ONLINE', $7, $7)
         ON CONFLICT (name) DO UPDATE SET
             host = excluded.host,
             port = excluded.port,
             api_key_hash = excluded.api_key_hash,
             capabilities = excluded.capabilities,
             status = 'ONLINE',
             last_heartbeat = excluded.last_heartbeat
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(name)
    .bind(host)
    .bind(port)
    .bind(api_key_hash)
    .bind(capabilities)
    .bind(now)
    .fetch_one(pool)
    .await?;

    row.try_get("id")
}

/// Mark agents OFFLINE when their last heartbeat is older than `timeout_seconds`.
pub async fn mark_stale_agents_offline(pool: &Db, timeout_seconds: i64) -> Result<u64, Error> {
    let cutoff = Utc::now() - Duration::seconds(timeout_seconds);
    let result = sqlx::query(
        "UPDATE agents SET status = 'OFFLINE'
         WHERE status = 'ONLINE' AND (last_heartbeat IS NULL OR last_heartbeat < $1)",
    )
    .bind(cutoff)
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;

    #[tokio::test]
    async fn upsert_keeps_the_same_id() {
        let pool = connect_in_memory().await;
        let first = upsert_agent(&pool, "vps", "pending", 8001, "hash", None).await.unwrap();
        let second = upsert_agent(&pool, "vps", "10.0.0.5", 9000, "hash", None).await.unwrap();
        assert_eq!(first, second);

        let agent = get_agent_by_name(&pool, "vps").await.unwrap();
        assert_eq!(agent.host, "10.0.0.5");
        assert_eq!(agent.port, 9000);
        assert_eq!(agent.status, AgentStatus::ONLINE);
    }

    #[tokio::test]
    async fn stale_agents_go_offline() {
        let pool = connect_in_memory().await;
        let id = upsert_agent(&pool, "vps", "10.0.0.5", 8001, "hash", None).await.unwrap();

        assert_eq!(mark_stale_agents_offline(&pool, 90).await.unwrap(), 0);

        sqlx::query("UPDATE agents SET last_heartbeat = $1 WHERE id = $2")
            .bind(Utc::now() - Duration::seconds(600))
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();

        assert_eq!(mark_stale_agents_offline(&pool, 90).await.unwrap(), 1);
        assert_eq!(get_agent_by_id(&pool, id).await.unwrap().status, AgentStatus::OFFLINE);

        update_agent_heartbeat(&pool, id, None).await.unwrap();
        assert_eq!(get_agent_by_id(&pool, id).await.unwrap().status, AgentStatus::ONLINE);
    }
}
