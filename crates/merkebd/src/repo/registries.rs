//! Logins at container registries, kept per app.

use crate::db::Db;
use chrono::Utc;
use shared::RegistryInfo;
use sqlx::{Error, Row};
use uuid::Uuid;

/// Keep a login, its password already encrypted, in place of any the app
/// had at that registry.
pub async fn set(
    db: &Db,
    app_id: Uuid,
    host: &str,
    username: &str,
    sealed: &[u8],
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO registries (app_id, host, username, password, updated_at) VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (app_id, host) DO UPDATE SET username = excluded.username,
             password = excluded.password, updated_at = excluded.updated_at",
    )
    .bind(app_id)
    .bind(host)
    .bind(username)
    .bind(sealed)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn remove(db: &Db, app_id: Uuid, host: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM registries WHERE app_id = $1 AND host = $2")
        .bind(app_id)
        .bind(host)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Where the app is logged in and as whom: passwords are never sent back.
pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<RegistryInfo>, Error> {
    let rows = sqlx::query(
        "SELECT host, username, updated_at FROM registries WHERE app_id = $1 ORDER BY host",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(RegistryInfo {
                host: row.try_get("host")?,
                username: row.try_get("username")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .collect()
}

/// Host, username and encrypted password, for what a server is told.
pub async fn sealed_for_app(
    db: &Db,
    app_id: Uuid,
) -> Result<Vec<(String, String, Vec<u8>)>, Error> {
    let rows = sqlx::query(
        "SELECT host, username, password FROM registries WHERE app_id = $1 ORDER BY host",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get("host")?,
                row.try_get("username")?,
                row.try_get("password")?,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::{agents, apps, users};

    #[tokio::test]
    async fn a_login_is_kept_per_app_and_host_and_a_preview_starts_with_its_apps() {
        let db = crate::db::connect_in_memory().await;
        let user = users::create(&db, "u", "hash", false).await.unwrap();
        let agent = agents::create(&db, "main", "key").await.unwrap();
        let app = apps::create(&db, user, "web", agent).await.unwrap();

        set(&db, app, "ghcr.io", "first", b"sealed-1")
            .await
            .unwrap();
        set(&db, app, "ghcr.io", "second", b"sealed-2")
            .await
            .unwrap();
        set(&db, app, "docker.io", "hub", b"sealed-3")
            .await
            .unwrap();
        let shown: Vec<(String, String)> = list(&db, app)
            .await
            .unwrap()
            .into_iter()
            .map(|login| (login.host, login.username))
            .collect();
        assert_eq!(
            shown,
            [
                ("docker.io".to_string(), "hub".to_string()),
                ("ghcr.io".to_string(), "second".to_string())
            ]
        );
        assert_eq!(
            sealed_for_app(&db, app).await.unwrap()[1],
            (
                "ghcr.io".to_string(),
                "second".to_string(),
                b"sealed-2".to_vec()
            )
        );

        // A preview builds from the same images.
        let preview = apps::create_preview(&db, user, "web-pr-1", agent, app, "pr-1")
            .await
            .unwrap();
        assert_eq!(sealed_for_app(&db, preview).await.unwrap().len(), 2);

        assert_eq!(remove(&db, app, "ghcr.io").await.unwrap(), 1);
        assert_eq!(remove(&db, app, "ghcr.io").await.unwrap(), 0);
        assert_eq!(list(&db, app).await.unwrap().len(), 1);
        // The preview's are its own from then on.
        assert_eq!(sealed_for_app(&db, preview).await.unwrap().len(), 2);
    }
}
