use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use std::path::Path;
use std::time::Duration;

/// The database handle used across the server.
pub type Db = sqlx::SqlitePool;

/// Open (creating if needed) the SQLite database and apply pending migrations.
pub async fn connect(path: &Path) -> Result<Db, sqlx::Error> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(10));

    // One connection, which everything takes its turn at. SQLite lets one
    // writer in at a time and makes the others try again and again with no
    // queue between them, so with several connections a burst of writes on
    // a slow disk left one of them waiting until it gave up: "database is
    // locked", and a deploy failed. Here the turns are taken in the order
    // they were asked for, and nothing in the server waits on itself.
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(120))
        .connect_with(options)
        .await?;

    sqlx::migrate!("./migrations").run(&pool).await?;

    Ok(pool)
}

/// An in-memory database with the full schema, for unit tests.
#[cfg(test)]
pub async fn connect_in_memory() -> Db {
    let options = SqliteConnectOptions::new()
        .in_memory(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("open in-memory database");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply migrations");
    pool
}
