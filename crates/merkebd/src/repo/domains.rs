use crate::db::Db;
use chrono::Utc;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Attach a domain to an app. Returns false when the domain is already in
/// use, by this app or any other.
pub async fn add(db: &Db, app_id: Uuid, domain: &str) -> Result<bool, Error> {
    let result = sqlx::query(
        "INSERT INTO domains (domain, app_id, created_at) VALUES ($1, $2, $3)
         ON CONFLICT (domain) DO NOTHING",
    )
    .bind(domain)
    .bind(app_id)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn remove(db: &Db, app_id: Uuid, domain: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM domains WHERE app_id = $1 AND domain = $2")
        .bind(app_id)
        .bind(domain)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<String>, Error> {
    let rows =
        sqlx::query("SELECT domain FROM domains WHERE app_id = $1 ORDER BY created_at, domain")
            .bind(app_id)
            .fetch_all(db)
            .await?;
    rows.iter().map(|row| row.try_get("domain")).collect()
}

/// Whether `domain` already belongs to `app_id`.
pub async fn belongs_to(db: &Db, app_id: Uuid, domain: &str) -> Result<bool, Error> {
    let row: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM domains WHERE app_id = $1 AND domain = $2")
            .bind(app_id)
            .bind(domain)
            .fetch_one(db)
            .await?;
    Ok(row.0 > 0)
}
/// How many domains an app has.
pub async fn count(db: &Db, app_id: Uuid) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM domains WHERE app_id = $1")
        .bind(app_id)
        .fetch_one(db)
        .await
}

/// Move the automatic addresses of the apps on a server to the address
/// the server has now. A name that is taken there stays as it was.
pub async fn follow_address(db: &Db, agent_id: Uuid, old: &str, new: &str) -> Result<u64, Error> {
    let zone = crate::address::ZONE;
    let result = sqlx::query(
        "UPDATE OR IGNORE domains
         SET domain = substr(domain, 1, length(domain) - length($1)) || $2
         WHERE domain LIKE '%' || $1
           AND app_id IN (SELECT id FROM apps WHERE agent_id = $3)",
    )
    .bind(format!(".{}.{zone}", crate::address::label(old)))
    .bind(format!(".{}.{zone}", crate::address::label(new)))
    .bind(agent_id)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, users};

    #[tokio::test]
    async fn automatic_addresses_follow_their_server() {
        let db = connect_in_memory().await;
        let user = users::create(&db, "alice", "hash", false).await.unwrap();
        let moved = agents::create(&db, "main", "key").await.unwrap();
        let stays = agents::create(&db, "second", "key2").await.unwrap();
        let web = apps::create(&db, user, "web", moved).await.unwrap();
        let api = apps::create(&db, user, "api", stays).await.unwrap();
        for (app, domain) in [
            (web, "web.1.2.3.4.sslip.io"),
            (web, "shop.example.com"),
            // Made from the same address, but on a server that did not move.
            (api, "api.1.2.3.4.sslip.io"),
        ] {
            add(&db, app, domain).await.unwrap();
        }

        assert_eq!(
            follow_address(&db, moved, "1.2.3.4", "5.6.7.8")
                .await
                .unwrap(),
            1
        );
        let mut now = list(&db, web).await.unwrap();
        now.sort();
        assert_eq!(now, ["shop.example.com", "web.5.6.7.8.sslip.io"]);
        assert_eq!(list(&db, api).await.unwrap(), ["api.1.2.3.4.sslip.io"]);
        // Nothing left to move the second time.
        assert_eq!(
            follow_address(&db, moved, "1.2.3.4", "5.6.7.8")
                .await
                .unwrap(),
            0
        );
    }
}
