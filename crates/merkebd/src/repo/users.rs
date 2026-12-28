use crate::db::Db;
use chrono::Utc;
use shared::{TokenInfo, UserInfo};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

pub struct UserRecord {
    pub id: Uuid,
    pub username: String,
    pub password_hash: String,
    pub is_admin: bool,
    /// Login tokens issued under an earlier value no longer work.
    pub token_epoch: i64,
}

const USER_COLUMNS: &str = "id, username, password_hash, is_admin, token_epoch";

fn record(row: &SqliteRow) -> Result<UserRecord, Error> {
    Ok(UserRecord {
        id: row.try_get("id")?,
        username: row.try_get("username")?,
        password_hash: row.try_get("password_hash")?,
        is_admin: row.try_get("is_admin")?,
        token_epoch: row.try_get("token_epoch")?,
    })
}

pub async fn count(db: &Db) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(db)
        .await
}

pub async fn find_by_username(db: &Db, username: &str) -> Result<Option<UserRecord>, Error> {
    sqlx::query(&format!(
        "SELECT {USER_COLUMNS} FROM users WHERE username = $1"
    ))
    .bind(username)
    .fetch_optional(db)
    .await?
    .as_ref()
    .map(record)
    .transpose()
}

pub async fn find_by_id(db: &Db, id: Uuid) -> Result<Option<UserRecord>, Error> {
    sqlx::query(&format!("SELECT {USER_COLUMNS} FROM users WHERE id = $1"))
        .bind(id)
        .fetch_optional(db)
        .await?
        .as_ref()
        .map(record)
        .transpose()
}

/// Add an account an administrator asked for.
pub async fn create(
    db: &Db,
    username: &str,
    password_hash: &str,
    is_admin: bool,
) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, created_at) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(username)
    .bind(password_hash)
    .bind(is_admin)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(id)
}

/// Add an account somebody registered for themselves. The first account of
/// a server is its administrator; after it, registering works only when
/// `open` says anyone may. Both are decided by the statement that inserts,
/// so two people registering at the same moment cannot both come first.
/// Returns the id and whether the account is the administrator, or `None`
/// when registration is closed.
pub async fn register(
    db: &Db,
    username: &str,
    password_hash: &str,
    open: bool,
) -> Result<Option<(Uuid, bool)>, Error> {
    let id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT INTO users (id, username, password_hash, is_admin, created_at)
         SELECT $1, $2, $3, NOT EXISTS (SELECT 1 FROM users), $4
         WHERE $5 OR NOT EXISTS (SELECT 1 FROM users)",
    )
    .bind(id)
    .bind(username)
    .bind(password_hash)
    .bind(Utc::now())
    .bind(open)
    .execute(db)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(None);
    }
    let is_admin: bool = sqlx::query_scalar("SELECT is_admin FROM users WHERE id = $1")
        .bind(id)
        .fetch_one(db)
        .await?;
    Ok(Some((id, is_admin)))
}

/// Change a password. Every login made with the old one stops working.
/// Returns the value new logins are issued under.
pub async fn set_password(db: &Db, id: Uuid, password_hash: &str) -> Result<i64, Error> {
    sqlx::query_scalar(
        "UPDATE users SET password_hash = $2, token_epoch = token_epoch + 1 WHERE id = $1
         RETURNING token_epoch",
    )
    .bind(id)
    .bind(password_hash)
    .fetch_one(db)
    .await
}

/// End every login of a user.
pub async fn end_logins(db: &Db, id: Uuid) -> Result<i64, Error> {
    sqlx::query_scalar(
        "UPDATE users SET token_epoch = token_epoch + 1 WHERE id = $1 RETURNING token_epoch",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

pub async fn count_admins(db: &Db) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE is_admin = 1")
        .fetch_one(db)
        .await
}

/// How many apps and databases a user owns.
pub async fn owned(db: &Db, id: Uuid) -> Result<(i64, i64), Error> {
    let apps = sqlx::query_scalar("SELECT COUNT(*) FROM apps WHERE user_id = $1")
        .bind(id)
        .fetch_one(db)
        .await?;
    let databases = sqlx::query_scalar("SELECT COUNT(*) FROM databases WHERE user_id = $1")
        .bind(id)
        .fetch_one(db)
        .await?;
    Ok((apps, databases))
}

/// The names of the apps both users have: these stand in the way of one
/// taking over the other's.
pub async fn shared_app_names(db: &Db, from: Uuid, to: Uuid) -> Result<Vec<String>, Error> {
    sqlx::query_scalar(
        "SELECT name FROM apps WHERE user_id = $1
           AND name IN (SELECT name FROM apps WHERE user_id = $2) ORDER BY name",
    )
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await
}

/// Remove an account, handing its apps and databases to `heir`.
pub async fn remove(db: &Db, id: Uuid, heir: Uuid) -> Result<(), Error> {
    let mut tx = db.begin().await?;
    for table in ["apps", "databases"] {
        sqlx::query(&format!(
            "UPDATE {table} SET user_id = $2 WHERE user_id = $1"
        ))
        .bind(id)
        .bind(heir)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn list(db: &Db) -> Result<Vec<UserInfo>, Error> {
    let rows =
        sqlx::query("SELECT id, username, is_admin, created_at FROM users ORDER BY created_at ASC")
            .fetch_all(db)
            .await?;
    let mut users = Vec::new();
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        users.push(UserInfo {
            id,
            username: row.try_get("username")?,
            is_admin: row.try_get("is_admin")?,
            created_at: row.try_get("created_at")?,
            servers: servers_of(db, id).await?,
        });
    }
    Ok(users)
}

// ── Access tokens ──────────────────────────────────────────────────────────

/// Store a new access token. `None` when the user has one of that name.
pub async fn add_token(
    db: &Db,
    user_id: Uuid,
    name: &str,
    token_hash: &str,
) -> Result<Option<Uuid>, Error> {
    let id = Uuid::new_v4();
    let result = sqlx::query(
        "INSERT OR IGNORE INTO api_tokens (id, user_id, name, token_hash, created_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(user_id)
    .bind(name)
    .bind(token_hash)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok((result.rows_affected() > 0).then_some(id))
}

pub async fn tokens(db: &Db, user_id: Uuid) -> Result<Vec<TokenInfo>, Error> {
    let rows = sqlx::query(
        "SELECT id, name, created_at, last_used_at FROM api_tokens
         WHERE user_id = $1 ORDER BY created_at",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(TokenInfo {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                created_at: row.try_get("created_at")?,
                last_used_at: row.try_get("last_used_at")?,
            })
        })
        .collect()
}

pub async fn remove_token(db: &Db, user_id: Uuid, name: &str) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM api_tokens WHERE user_id = $1 AND name = $2")
        .bind(user_id)
        .bind(name)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// The user an access token belongs to. Notes that it was used, at most
/// once a minute, so that a busy script does not write on every request.
pub async fn find_by_token(db: &Db, token_hash: &str) -> Result<Option<UserRecord>, Error> {
    let row = sqlx::query(
        "SELECT u.id, u.username, u.password_hash, u.is_admin, u.token_epoch,
                t.id AS token_id, t.last_used_at
         FROM api_tokens t JOIN users u ON u.id = t.user_id WHERE t.token_hash = $1",
    )
    .bind(token_hash)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let used: Option<chrono::DateTime<Utc>> = row.try_get("last_used_at")?;
    if used.is_none_or(|used| Utc::now() - used > chrono::Duration::minutes(1)) {
        let token_id: Uuid = row.try_get("token_id")?;
        sqlx::query("UPDATE api_tokens SET last_used_at = $2 WHERE id = $1")
            .bind(token_id)
            .bind(Utc::now())
            .execute(db)
            .await?;
    }
    record(&row).map(Some)
}

// ── Who may use which server ───────────────────────────────────────────────

pub async fn grant(db: &Db, agent_id: Uuid, user_id: Uuid) -> Result<(), Error> {
    sqlx::query("INSERT OR IGNORE INTO server_access (agent_id, user_id) VALUES ($1, $2)")
        .bind(agent_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn revoke(db: &Db, agent_id: Uuid, user_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM server_access WHERE agent_id = $1 AND user_id = $2")
        .bind(agent_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Whether a user who is not an administrator may deploy to a server.
pub async fn may_use(db: &Db, agent_id: Uuid, user_id: Uuid) -> Result<bool, Error> {
    let found: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM server_access WHERE agent_id = $1 AND user_id = $2")
            .bind(agent_id)
            .bind(user_id)
            .fetch_optional(db)
            .await?;
    Ok(found.is_some())
}

/// The names of the servers a user was given.
pub async fn servers_of(db: &Db, user_id: Uuid) -> Result<Vec<String>, Error> {
    sqlx::query_scalar(
        "SELECT a.name FROM server_access s JOIN agents a ON a.id = s.agent_id
         WHERE s.user_id = $1 ORDER BY a.name",
    )
    .bind(user_id)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory as test_db;

    #[tokio::test]
    async fn only_the_first_to_register_is_the_administrator() {
        let db = test_db().await;
        let (_, first) = register(&db, "ada", "hash", false).await.unwrap().unwrap();
        assert!(first);
        // Registration is closed once there is an administrator.
        assert!(register(&db, "bob", "hash", false).await.unwrap().is_none());
        // Opened by configuration, others get in, as ordinary users.
        let (_, second) = register(&db, "bob", "hash", true).await.unwrap().unwrap();
        assert!(!second);
        assert_eq!(count_admins(&db).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_changed_password_ends_earlier_logins() {
        let db = test_db().await;
        let (id, _) = register(&db, "ada", "old", false).await.unwrap().unwrap();
        let before = find_by_id(&db, id).await.unwrap().unwrap().token_epoch;
        let after = set_password(&db, id, "new").await.unwrap();
        assert_eq!(after, before + 1);
        let user = find_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(user.password_hash, "new");
        assert_eq!(end_logins(&db, id).await.unwrap(), after + 1);
    }

    #[tokio::test]
    async fn access_tokens_are_found_by_their_digest_and_can_be_removed() {
        let db = test_db().await;
        let (id, _) = register(&db, "ada", "hash", false).await.unwrap().unwrap();
        assert!(
            add_token(&db, id, "ci", "digest-1")
                .await
                .unwrap()
                .is_some()
        );
        // One name, one token.
        assert!(
            add_token(&db, id, "ci", "digest-2")
                .await
                .unwrap()
                .is_none()
        );

        let found = find_by_token(&db, "digest-1").await.unwrap().unwrap();
        assert_eq!(found.username, "ada");
        assert!(find_by_token(&db, "digest-2").await.unwrap().is_none());
        let listed = tokens(&db, id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].last_used_at.is_some());

        assert_eq!(remove_token(&db, id, "ci").await.unwrap(), 1);
        assert!(find_by_token(&db, "digest-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn removing_a_user_hands_their_apps_on() {
        let db = test_db().await;
        let (admin, _) = register(&db, "ada", "hash", false).await.unwrap().unwrap();
        let bob = create(&db, "bob", "hash", false).await.unwrap();
        let agent = crate::repo::agents::create(&db, "main", "key")
            .await
            .unwrap();
        crate::repo::apps::create(&db, bob, "shop", agent)
            .await
            .unwrap();
        crate::repo::apps::create(&db, admin, "blog", agent)
            .await
            .unwrap();
        grant(&db, agent, bob).await.unwrap();
        assert!(may_use(&db, agent, bob).await.unwrap());
        assert_eq!(servers_of(&db, bob).await.unwrap(), ["main"]);

        assert_eq!(owned(&db, bob).await.unwrap(), (1, 0));
        assert!(shared_app_names(&db, bob, admin).await.unwrap().is_empty());
        remove(&db, bob, admin).await.unwrap();
        assert!(find_by_id(&db, bob).await.unwrap().is_none());
        assert_eq!(owned(&db, admin).await.unwrap(), (2, 0));
        assert!(!may_use(&db, agent, bob).await.unwrap());
    }
}
