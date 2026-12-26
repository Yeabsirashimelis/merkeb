use crate::db::Db;
use chrono::Utc;
use shared::UserInfo;
use sqlx::{Error, Row};
use uuid::Uuid;

pub struct UserRecord {
    pub id: Uuid,
    pub username: String,
    pub password_hash: String,
    pub is_admin: bool,
}

pub async fn count(db: &Db) -> Result<i64, Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM users")
        .fetch_one(db)
        .await?;
    Ok(row.0)
}

pub async fn find_by_username(db: &Db, username: &str) -> Result<Option<UserRecord>, Error> {
    let row =
        sqlx::query("SELECT id, username, password_hash, is_admin FROM users WHERE username = $1")
            .bind(username)
            .fetch_optional(db)
            .await?;

    row.map(|row| {
        Ok(UserRecord {
            id: row.try_get("id")?,
            username: row.try_get("username")?,
            password_hash: row.try_get("password_hash")?,
            is_admin: row.try_get("is_admin")?,
        })
    })
    .transpose()
}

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

pub async fn list(db: &Db) -> Result<Vec<UserInfo>, Error> {
    let rows =
        sqlx::query("SELECT id, username, is_admin, created_at FROM users ORDER BY created_at ASC")
            .fetch_all(db)
            .await?;

    rows.iter()
        .map(|row| {
            Ok(UserInfo {
                id: row.try_get("id")?,
                username: row.try_get("username")?,
                is_admin: row.try_get("is_admin")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect()
}
