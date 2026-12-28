use crate::db::Db;
use chrono::{Duration, Utc};
use shared::AuditEntry;
use sqlx::Error;
use sqlx::Row;

pub async fn add(
    db: &Db,
    actor: Option<&str>,
    action: &str,
    request: &str,
    status: u16,
    address: Option<&str>,
) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO audit (at, actor, action, request, status, address)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Utc::now())
    .bind(actor)
    .bind(action)
    .bind(request)
    .bind(i64::from(status))
    .bind(address)
    .execute(db)
    .await
    .map(|_| ())
}

/// The newest entries first, of one user when `actor` is given.
pub async fn list(db: &Db, actor: Option<&str>, limit: i64) -> Result<Vec<AuditEntry>, Error> {
    let rows = sqlx::query(
        "SELECT id, at, actor, action, request, status, address FROM audit
         WHERE $1 IS NULL OR actor = $1
         ORDER BY id DESC LIMIT $2",
    )
    .bind(actor)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(AuditEntry {
                id: row.try_get("id")?,
                at: row.try_get("at")?,
                user: row.try_get("actor")?,
                action: row.try_get("action")?,
                request: row.try_get("request")?,
                status: row.try_get("status")?,
                address: row.try_get("address")?,
            })
        })
        .collect()
}

/// Forget what is older than `keep`.
pub async fn prune(db: &Db, keep: Duration) -> Result<u64, Error> {
    sqlx::query("DELETE FROM audit WHERE at < $1")
        .bind(Utc::now() - keep)
        .execute(db)
        .await
        .map(|done| done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;

    #[tokio::test]
    async fn entries_are_listed_newest_first_and_forgotten_when_old() {
        let db = connect_in_memory().await;
        add(
            &db,
            Some("abebe"),
            "created the app 'shop'",
            "POST /apps",
            201,
            Some("203.0.113.9"),
        )
        .await
        .unwrap();
        add(
            &db,
            Some("sara"),
            "logged in",
            "POST /auth/login",
            401,
            None,
        )
        .await
        .unwrap();
        add(
            &db,
            Some("abebe"),
            "deleted the app 'shop'",
            "DELETE /apps/x",
            200,
            None,
        )
        .await
        .unwrap();

        let all = list(&db, None, 10).await.unwrap();
        let actions: Vec<&str> = all.iter().map(|entry| entry.action.as_str()).collect();
        assert_eq!(
            actions,
            [
                "deleted the app 'shop'",
                "logged in",
                "created the app 'shop'"
            ]
        );
        assert_eq!(all[1].status, 401);
        assert_eq!(all[2].address.as_deref(), Some("203.0.113.9"));
        assert_eq!(list(&db, Some("abebe"), 10).await.unwrap().len(), 2);
        assert_eq!(list(&db, None, 1).await.unwrap().len(), 1);

        assert_eq!(prune(&db, Duration::days(1)).await.unwrap(), 0);
        sqlx::query("UPDATE audit SET at = $1 WHERE actor = 'sara'")
            .bind(Utc::now() - Duration::days(400))
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(prune(&db, Duration::days(365)).await.unwrap(), 1);
        assert_eq!(list(&db, None, 10).await.unwrap().len(), 2);
    }
}
