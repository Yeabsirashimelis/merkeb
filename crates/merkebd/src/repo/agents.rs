use super::parse_column;
use crate::db::Db;
use chrono::{Duration, Utc};
use shared::{AgentReport, ServerInfo};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

const SERVER_QUERY: &str =
    "SELECT a.id, a.name, a.status, a.last_heartbeat, a.hostname, a.os, a.arch,
            a.version, a.created_at, a.proxy, a.containers, a.address,
            (SELECT COUNT(*) FROM apps WHERE apps.agent_id = a.id) AS app_count
     FROM agents a";

fn server_from_row(row: &SqliteRow) -> Result<ServerInfo, Error> {
    Ok(ServerInfo {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
        status: parse_column(row.try_get("status")?)?,
        last_seen: row.try_get("last_heartbeat")?,
        hostname: row.try_get("hostname")?,
        os: row.try_get("os")?,
        arch: row.try_get("arch")?,
        version: row.try_get("version")?,
        apps: row.try_get("app_count")?,
        proxy: row.try_get("proxy")?,
        containers: row.try_get("containers")?,
        address: row.try_get("address")?,
        created_at: row.try_get("created_at")?,
    })
}

pub async fn create(db: &Db, name: &str, api_key_hash: &str) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO agents (id, name, api_key_hash, created_at) VALUES ($1, $2, $3, $4)")
        .bind(id)
        .bind(name)
        .bind(api_key_hash)
        .bind(Utc::now())
        .execute(db)
        .await?;
    Ok(id)
}

pub async fn list(db: &Db) -> Result<Vec<ServerInfo>, Error> {
    let rows = sqlx::query(&format!("{SERVER_QUERY} ORDER BY a.created_at ASC"))
        .fetch_all(db)
        .await?;
    rows.iter().map(server_from_row).collect()
}

pub async fn find_by_name(db: &Db, name: &str) -> Result<Option<ServerInfo>, Error> {
    let row = sqlx::query(&format!("{SERVER_QUERY} WHERE a.name = $1"))
        .bind(name)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(server_from_row).transpose()
}

pub async fn delete(db: &Db, id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM agents WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Replace the API key of an existing server.
/// Issue a key to replace a server's key. The one in use keeps working
/// until the new one is first presented.
pub async fn set_key(db: &Db, id: Uuid, api_key_hash: &str) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET pending_key_hash = $2 WHERE id = $1")
        .bind(id)
        .bind(api_key_hash)
        .execute(db)
        .await?;
    Ok(())
}

/// Record that the agent just contacted the server.
pub async fn touch(db: &Db, id: Uuid) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET last_heartbeat = $2, status = 'ONLINE' WHERE id = $1")
        .bind(id)
        .bind(Utc::now())
        .execute(db)
        .await?;
    Ok(())
}

/// Store what the agent says about the machine it runs on.
pub async fn update_info(db: &Db, id: Uuid, report: &AgentReport) -> Result<(), Error> {
    sqlx::query(
        "UPDATE agents SET last_heartbeat = $2, status = 'ONLINE',
                hostname = COALESCE($3, hostname), os = COALESCE($4, os),
                arch = COALESCE($5, arch), version = COALESCE($6, version), proxy = $7,
                containers = $8, shares = $9, knows = $10
         WHERE id = $1",
    )
    .bind(id)
    .bind(Utc::now())
    .bind(&report.hostname)
    .bind(&report.os)
    .bind(&report.arch)
    .bind(&report.version)
    .bind(report.proxy)
    .bind(report.containers)
    .bind(report.shares)
    .bind(report.knows.join(","))
    .execute(db)
    .await?;
    Ok(())
}

/// Remember the public address the agent's machine was last seen at.
pub async fn set_address(db: &Db, id: Uuid, address: Option<&str>) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET address = $2 WHERE id = $1 AND address IS NOT $2")
        .bind(id)
        .bind(address)
        .execute(db)
        .await?;
    Ok(())
}

/// Remember where the agent connects from, whatever kind of address it
/// is: the other servers reach this one there.
pub async fn set_seen_from(db: &Db, id: Uuid, address: Option<String>) -> Result<(), Error> {
    sqlx::query("UPDATE agents SET seen_from = $2 WHERE id = $1 AND seen_from IS NOT $2")
        .bind(id)
        .bind(address)
        .execute(db)
        .await?;
    Ok(())
}

/// Whether the server can serve domains, and its public address if known.
pub async fn reach(db: &Db, id: Uuid) -> Result<(bool, Option<String>), Error> {
    let row = sqlx::query("SELECT proxy, address FROM agents WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(match row {
        Some(row) => (row.try_get("proxy")?, row.try_get("address")?),
        None => (false, None),
    })
}

/// The name of the server, when its agent does not say it can do `what`
/// (one of [`shared::knows`]): it is from before that.
pub async fn lacks(db: &Db, id: Uuid, what: &str) -> Result<Option<String>, Error> {
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT name, knows FROM agents WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(
        row.and_then(|(name, knows)| {
            (!knows.split(',').any(|known| known == what)).then_some(name)
        }),
    )
}

/// Whether the agent on this server can build a Dockerfile, and what the
/// server is called.
pub async fn can_contain(db: &Db, id: Uuid) -> Result<(bool, String), Error> {
    let row = sqlx::query("SELECT containers, name FROM agents WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(match row {
        Some(row) => (row.try_get("containers")?, row.try_get("name")?),
        None => (false, String::new()),
    })
}

/// Why an app that is on other servers too cannot run on this one, if
/// it cannot: the server has no proxy, or its agent is from before apps
/// could be on several.
pub async fn cannot_share(db: &Db, id: Uuid) -> Result<Option<String>, Error> {
    let row = sqlx::query("SELECT name, proxy, shares FROM agents WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await?;
    let name: String = row.try_get("name")?;
    let proxy: bool = row.try_get("proxy")?;
    let shares: bool = row.try_get("shares")?;
    Ok(if !proxy {
        Some(format!(
            "The server '{name}' has no proxy to pass requests between servers with: it was not set up by `merkeb setup` or `merkeb server add`."
        ))
    } else if !shares {
        Some(format!(
            "The server '{name}' runs an older merkeb that cannot run an app on several servers yet. Upgrade it with `merkeb server upgrade user`."
        ))
    } else {
        None
    })
}

/// Whether the agent on this server manages a reverse proxy.
pub async fn has_proxy(db: &Db, id: Uuid) -> Result<bool, Error> {
    let row = sqlx::query("SELECT proxy FROM agents WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(match row {
        Some(row) => row.try_get("proxy")?,
        None => false,
    })
}

/// Mark agents OFFLINE when they have not been heard from for `timeout_seconds`.
pub async fn mark_stale_offline(db: &Db, timeout_seconds: i64) -> Result<u64, Error> {
    let cutoff = Utc::now() - Duration::seconds(timeout_seconds);
    let result = sqlx::query(
        "UPDATE agents SET status = 'OFFLINE'
         WHERE status = 'ONLINE' AND (last_heartbeat IS NULL OR last_heartbeat < $1)",
    )
    .bind(cutoff)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use shared::AgentStatus;

    #[tokio::test]
    async fn new_servers_start_offline_and_come_online_on_contact() {
        let db = connect_in_memory().await;
        let id = create(&db, "vps", "hash").await.unwrap();

        let server = find_by_name(&db, "vps").await.unwrap().unwrap();
        assert_eq!(server.status, AgentStatus::OFFLINE);
        assert_eq!(server.apps, 0);

        touch(&db, id).await.unwrap();
        let server = find_by_name(&db, "vps").await.unwrap().unwrap();
        assert_eq!(server.status, AgentStatus::ONLINE);
        assert!(server.last_seen.is_some());
    }

    #[tokio::test]
    async fn stale_servers_go_offline() {
        let db = connect_in_memory().await;
        let id = create(&db, "vps", "hash").await.unwrap();
        touch(&db, id).await.unwrap();
        assert_eq!(mark_stale_offline(&db, 90).await.unwrap(), 0);

        sqlx::query("UPDATE agents SET last_heartbeat = $1 WHERE id = $2")
            .bind(Utc::now() - Duration::seconds(600))
            .bind(id)
            .execute(&db)
            .await
            .unwrap();

        assert_eq!(mark_stale_offline(&db, 90).await.unwrap(), 1);
        let server = find_by_name(&db, "vps").await.unwrap().unwrap();
        assert_eq!(server.status, AgentStatus::OFFLINE);
    }

    #[tokio::test]
    async fn names_and_keys_are_unique() {
        let db = connect_in_memory().await;
        create(&db, "vps", "hash-a").await.unwrap();
        assert!(create(&db, "vps", "hash-b").await.is_err());
        assert!(create(&db, "other", "hash-a").await.is_err());
    }
}
