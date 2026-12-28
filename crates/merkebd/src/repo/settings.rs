use crate::db::Db;
use sqlx::Error;

pub const OFFSITE: &str = "offsite";
pub const RECOVERY_KEY: &str = "recovery_key";
/// When the server's own data was last copied off the server.
pub const SNAPSHOT_AT: &str = "snapshot_at";
pub const SNAPSHOT_ERROR: &str = "snapshot_error";
/// The copies of the server's own data that are kept, newest last.
pub const SNAPSHOTS: &str = "snapshots";

pub async fn get(db: &Db, name: &str) -> Result<Option<Vec<u8>>, Error> {
    sqlx::query_scalar("SELECT value FROM settings WHERE name = $1")
        .bind(name)
        .fetch_optional(db)
        .await
}

pub async fn text(db: &Db, name: &str) -> Result<Option<String>, Error> {
    Ok(get(db, name)
        .await?
        .and_then(|value| String::from_utf8(value).ok()))
}

pub async fn set(db: &Db, name: &str, value: &[u8]) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO settings (name, value) VALUES ($1, $2)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value",
    )
    .bind(name)
    .bind(value)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn remove(db: &Db, name: &str) -> Result<(), Error> {
    sqlx::query("DELETE FROM settings WHERE name = $1")
        .bind(name)
        .execute(db)
        .await?;
    Ok(())
}
