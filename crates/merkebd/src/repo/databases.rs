use crate::db::Db;
use chrono::{DateTime, Duration, Utc};
use shared::database::{self, BackupInfo, DatabaseInfo, RestoreInfo, RestoreJob};
use sqlx::{Error, Row};
use uuid::Uuid;

/// A database as stored, with what only the server may see.
pub struct Stored {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub name: String,
    pub engine: String,
    /// Encrypted.
    pub password: Vec<u8>,
    pub port: Option<i64>,
    pub status: String,
}

fn stored(row: &sqlx::sqlite::SqliteRow) -> Result<Stored, Error> {
    Ok(Stored {
        id: row.try_get("id")?,
        agent_id: row.try_get("agent_id")?,
        name: row.try_get("name")?,
        engine: row.try_get("engine")?,
        password: row.try_get("password")?,
        port: row.try_get("port")?,
        status: row.try_get("status")?,
    })
}

const STORED: &str = "SELECT id, agent_id, name, engine, password, port, status FROM databases";

pub async fn name_taken(db: &Db, name: &str) -> Result<bool, Error> {
    let row = sqlx::query("SELECT 1 FROM databases WHERE name = $1")
        .bind(name)
        .fetch_optional(db)
        .await?;
    Ok(row.is_some())
}

/// A PostgreSQL database.
#[cfg(test)]
pub async fn create(
    db: &Db,
    user_id: Uuid,
    agent_id: Uuid,
    name: &str,
    sealed_password: &[u8],
) -> Result<Uuid, Error> {
    create_with(
        db,
        user_id,
        agent_id,
        name,
        database::POSTGRES,
        sealed_password,
    )
    .await
}

pub async fn create_with(
    db: &Db,
    user_id: Uuid,
    agent_id: Uuid,
    name: &str,
    engine: &str,
    sealed_password: &[u8],
) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO databases (id, user_id, agent_id, name, engine, password, status, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)",
    )
    .bind(id)
    .bind(user_id)
    .bind(agent_id)
    .bind(name)
    .bind(engine)
    .bind(sealed_password)
    .bind(database::CREATING)
    .bind(now)
    .execute(db)
    .await?;
    Ok(id)
}

/// The user's database of that name.
pub async fn find(db: &Db, user_id: Uuid, name: &str) -> Result<Option<Stored>, Error> {
    let row = sqlx::query(&format!(
        "{STORED} WHERE name = $2 AND (user_id = $1 OR team_id IN
            (SELECT team_id FROM team_members WHERE user_id = $1))"
    ))
    .bind(user_id)
    .bind(name)
    .fetch_optional(db)
    .await?;
    row.as_ref().map(stored).transpose()
}

/// A database on the given agent's server.
pub async fn find_for_agent(db: &Db, agent_id: Uuid, id: Uuid) -> Result<Option<Stored>, Error> {
    let row = sqlx::query(&format!("{STORED} WHERE agent_id = $1 AND id = $2"))
        .bind(agent_id)
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(stored).transpose()
}

pub async fn for_agent(db: &Db, agent_id: Uuid) -> Result<Vec<Stored>, Error> {
    let rows = sqlx::query(&format!("{STORED} WHERE agent_id = $1 ORDER BY name"))
        .bind(agent_id)
        .fetch_all(db)
        .await?;
    rows.iter().map(stored).collect()
}

pub async fn count_for_agent(db: &Db, agent_id: Uuid) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM databases WHERE agent_id = $1")
        .bind(agent_id)
        .fetch_one(db)
        .await
}

async fn info(db: &Db, row: &sqlx::sqlite::SqliteRow) -> Result<DatabaseInfo, Error> {
    let id: Uuid = row.try_get("id")?;
    let apps: Vec<String> = sqlx::query_scalar(
        "SELECT a.name FROM database_apps d JOIN apps a ON a.id = d.app_id
         WHERE d.database_id = $1 ORDER BY a.name",
    )
    .bind(id)
    .fetch_all(db)
    .await?;
    let last_backup: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM backups WHERE database_id = $1 AND status = $2",
    )
    .bind(id)
    .bind(database::READY)
    .fetch_one(db)
    .await?;
    Ok(DatabaseInfo {
        id,
        name: row.try_get("name")?,
        engine: row.try_get("engine")?,
        server: row.try_get("server")?,
        status: row.try_get("status")?,
        message: row.try_get("message")?,
        apps,
        last_backup,
        team: row.try_get("team")?,
        created_at: row.try_get("created_at")?,
    })
}

const INFO: &str =
    "SELECT d.id, d.name, d.engine, g.name AS server, d.status, d.message, d.created_at,
            t.name AS team
     FROM databases d JOIN agents g ON g.id = d.agent_id
     LEFT JOIN teams t ON t.id = d.team_id";

pub async fn get(db: &Db, id: Uuid) -> Result<DatabaseInfo, Error> {
    let row = sqlx::query(&format!("{INFO} WHERE d.id = $1"))
        .bind(id)
        .fetch_one(db)
        .await?;
    info(db, &row).await
}

pub async fn list(db: &Db, user_id: Uuid) -> Result<Vec<DatabaseInfo>, Error> {
    let rows = sqlx::query(&format!(
        "{INFO} WHERE d.user_id = $1 OR d.team_id IN
            (SELECT team_id FROM team_members WHERE user_id = $1) ORDER BY d.name"
    ))
    .bind(user_id)
    .fetch_all(db)
    .await?;
    let mut databases = Vec::with_capacity(rows.len());
    for row in &rows {
        databases.push(info(db, row).await?);
    }
    Ok(databases)
}

/// Record what the agent reported. The port is kept when none is given.
pub async fn set_status(
    db: &Db,
    id: Uuid,
    status: &str,
    message: Option<&str>,
    port: Option<i64>,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE databases SET status = $2, message = $3, port = COALESCE($4, port), updated_at = $5
         WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(message)
    .bind(port)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete(db: &Db, id: Uuid) -> Result<(), Error> {
    sqlx::query("DELETE FROM databases WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

// ── Apps given the address ─────────────────────────────────────────────────

/// The names of the databases an app uses.
pub async fn names_for_app(db: &Db, app_id: Uuid) -> Result<Vec<String>, Error> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT d.name FROM database_apps da JOIN databases d ON d.id = da.database_id
         WHERE da.app_id = $1 ORDER BY d.name ASC",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

/// Connect an app to a database, in place of any of the same engine it was
/// connected to: an app has one database of each engine at most.
pub async fn attach(db: &Db, id: Uuid, app_id: Uuid) -> Result<(), Error> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "DELETE FROM database_apps WHERE app_id = $1 AND database_id <> $2 AND database_id IN
            (SELECT id FROM databases WHERE engine = (SELECT engine FROM databases WHERE id = $2))",
    )
    .bind(app_id)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT OR IGNORE INTO database_apps (app_id, database_id) VALUES ($1, $2)")
        .bind(app_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

pub async fn detach(db: &Db, id: Uuid, app_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM database_apps WHERE app_id = $1 AND database_id = $2")
        .bind(app_id)
        .bind(id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

pub async fn attached_apps(db: &Db, id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar("SELECT app_id FROM database_apps WHERE database_id = $1")
        .bind(id)
        .fetch_all(db)
        .await
}

/// Every database an app is connected to, whatever state it is in.
pub async fn of_app(db: &Db, app_id: Uuid) -> Result<Vec<Stored>, Error> {
    let rows = sqlx::query(
        "SELECT d.id, d.agent_id, d.name, d.engine, d.password, d.port, d.status
         FROM database_apps l JOIN databases d ON d.id = l.database_id
         WHERE l.app_id = $1",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(stored).collect()
}

/// The databases an app is connected to that are ready to be used. The
/// one `DATABASE_URL` speaks of comes first.
pub async fn ready_for_app(db: &Db, app_id: Uuid) -> Result<Vec<Stored>, Error> {
    let rows = sqlx::query(
        "SELECT d.id, d.agent_id, d.name, d.engine, d.password, d.port, d.status
         FROM database_apps l JOIN databases d ON d.id = l.database_id
         WHERE l.app_id = $1 AND d.status = $2",
    )
    .bind(app_id)
    .bind(database::READY)
    .fetch_all(db)
    .await?;
    let mut ready = rows.iter().map(stored).collect::<Result<Vec<_>, _>>()?;
    ready.sort_by_key(|stored| (database::rank(&stored.engine), stored.name.clone()));
    Ok(ready)
}

// ── Backups ────────────────────────────────────────────────────────────────

fn backup(row: &sqlx::sqlite::SqliteRow) -> Result<BackupInfo, Error> {
    Ok(BackupInfo {
        id: row.try_get("id")?,
        reason: row.try_get("reason")?,
        status: row.try_get("status")?,
        message: row.try_get("message")?,
        size: row.try_get("size")?,
        created_at: row.try_get("created_at")?,
        offsite: row.try_get("offsite")?,
        note: row.try_get("note")?,
    })
}

const BACKUP: &str = "SELECT id, reason, status, message, size, created_at, offsite_at IS NOT NULL AS offsite, note FROM backups";

/// Say what a backup was made for.
pub async fn note_backup(db: &Db, id: Uuid, note: &str) -> Result<(), Error> {
    sqlx::query("UPDATE backups SET note = $2 WHERE id = $1")
        .bind(id)
        .bind(note)
        .execute(db)
        .await
        .map(|_| ())
}

/// How far a backup on one of an agent's databases is.
pub async fn backup_progress(
    db: &Db,
    agent_id: Uuid,
    id: Uuid,
) -> Result<Option<(String, Option<String>)>, Error> {
    let row = sqlx::query(
        "SELECT b.status, b.message FROM backups b
         JOIN databases d ON d.id = b.database_id
         WHERE b.id = $1 AND d.agent_id = $2",
    )
    .bind(id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    row.map(|row| Ok((row.try_get("status")?, row.try_get("message")?)))
        .transpose()
}

pub async fn add_backup(
    db: &Db,
    database_id: Uuid,
    reason: &str,
    status: &str,
    size: i64,
) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO backups (id, database_id, reason, status, size, created_at, finished_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(database_id)
    .bind(reason)
    .bind(status)
    .bind(size)
    .bind(now)
    .bind((status != database::PENDING).then_some(now))
    .execute(db)
    .await?;
    Ok(id)
}

pub async fn backups(db: &Db, database_id: Uuid) -> Result<Vec<BackupInfo>, Error> {
    let rows = sqlx::query(&format!(
        "{BACKUP} WHERE database_id = $1 ORDER BY created_at DESC"
    ))
    .bind(database_id)
    .fetch_all(db)
    .await?;
    rows.iter().map(backup).collect()
}

pub async fn backup_of(db: &Db, database_id: Uuid, id: Uuid) -> Result<Option<BackupInfo>, Error> {
    let row = sqlx::query(&format!("{BACKUP} WHERE database_id = $1 AND id = $2"))
        .bind(database_id)
        .bind(id)
        .fetch_optional(db)
        .await?;
    row.as_ref().map(backup).transpose()
}

/// The database a backup belongs to, when it is on the given agent's server.
pub async fn backup_for_agent(db: &Db, agent_id: Uuid, id: Uuid) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT b.database_id FROM backups b JOIN databases d ON d.id = b.database_id
         WHERE b.id = $1 AND d.agent_id = $2",
    )
    .bind(id)
    .bind(agent_id)
    .fetch_optional(db)
    .await
}

pub async fn finish_backup(
    db: &Db,
    id: Uuid,
    status: &str,
    size: i64,
    message: Option<&str>,
) -> Result<bool, Error> {
    // Only a backup that is still being made can be finished. A second
    // answer about the same one, whatever it says, changes nothing.
    let result = sqlx::query(
        "UPDATE backups SET status = $2, size = $3, message = $4, finished_at = $5
         WHERE id = $1 AND status = $6",
    )
    .bind(id)
    .bind(status)
    .bind(size)
    .bind(message)
    .bind(Utc::now())
    .bind(database::PENDING)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn delete_backup(db: &Db, id: Uuid) -> Result<(), Error> {
    sqlx::query("DELETE FROM backups WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Backups the agent still has to make. Those taken before a restore are
/// made as part of the restore.
pub async fn pending_backups(db: &Db, database_id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT id FROM backups WHERE database_id = $1 AND status = $2 AND reason NOT IN ($3, $4)
         ORDER BY created_at",
    )
    .bind(database_id)
    .bind(database::PENDING)
    .bind(database::BEFORE_RESTORE)
    // A dump being uploaded by its owner is theirs to finish.
    .bind(database::UPLOADED)
    .fetch_all(db)
    .await
}

/// Ready databases whose last automatic backup, or creation when there is
/// none, is older than `every`.
pub async fn due_for_backup(db: &Db, every: Duration, retry: Duration) -> Result<Vec<Uuid>, Error> {
    // Due when the last automatic backup that worked is older than `every`,
    // none is waiting to be made (a server that is offline for a week gets
    // one backup when it is back, not seven), and the last one that failed
    // is at least `retry` old.
    sqlx::query_scalar(
        "SELECT d.id FROM databases d
         WHERE d.status = $1
           AND NOT EXISTS (SELECT 1 FROM backups b
                           WHERE b.database_id = d.id AND b.reason = $2 AND b.status = $4)
           AND COALESCE(
                 (SELECT MAX(b.created_at) FROM backups b
                  WHERE b.database_id = d.id AND b.reason = $2 AND b.status = $1),
                 d.created_at) < $3
           AND COALESCE(
                 (SELECT MAX(b.created_at) FROM backups b
                  WHERE b.database_id = d.id AND b.reason = $2 AND b.status = $5),
                 '') < $6",
    )
    .bind(database::READY)
    .bind(database::AUTOMATIC)
    .bind(Utc::now() - every)
    .bind(database::PENDING)
    .bind(database::FAILED)
    .bind(Utc::now() - retry)
    .fetch_all(db)
    .await
}

/// Remove the backups of a database made for `reason` beyond the newest
/// `keep` finished ones, and return them so their files can be removed. A
/// backup that is waiting to be restored stays.
pub async fn prune(
    db: &Db,
    database_id: Uuid,
    reason: &str,
    keep: i64,
) -> Result<Vec<Uuid>, Error> {
    let old: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM backups
         WHERE database_id = $1 AND reason = $2 AND status != $3
           AND id NOT IN (SELECT backup_id FROM restores WHERE status = $3)
         ORDER BY (status = $4) DESC, created_at DESC LIMIT -1 OFFSET $5",
    )
    .bind(database_id)
    .bind(reason)
    .bind(database::PENDING)
    .bind(database::READY)
    .bind(keep)
    .fetch_all(db)
    .await?;
    for id in &old {
        delete_backup(db, *id).await?;
    }
    Ok(old)
}

// ── Restores ───────────────────────────────────────────────────────────────

pub async fn add_restore(
    db: &Db,
    database_id: Uuid,
    backup_id: Uuid,
    safety_backup_id: Uuid,
) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO restores (id, database_id, backup_id, safety_backup_id, status, created_at)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(id)
    .bind(database_id)
    .bind(backup_id)
    .bind(safety_backup_id)
    .bind(database::PENDING)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(id)
}

pub async fn restore_of(
    db: &Db,
    database_id: Uuid,
    id: Uuid,
) -> Result<Option<RestoreInfo>, Error> {
    let row = sqlx::query(
        "SELECT id, backup_id, safety_backup_id, status, message FROM restores
         WHERE database_id = $1 AND id = $2",
    )
    .bind(database_id)
    .bind(id)
    .fetch_optional(db)
    .await?;
    row.map(|row| {
        Ok(RestoreInfo {
            id: row.try_get("id")?,
            backup: row.try_get("backup_id")?,
            safety_backup: row.try_get("safety_backup_id")?,
            status: row.try_get("status")?,
            message: row.try_get("message")?,
        })
    })
    .transpose()
}

pub async fn pending_restores(db: &Db, database_id: Uuid) -> Result<Vec<RestoreJob>, Error> {
    let rows = sqlx::query(
        "SELECT id, backup_id, safety_backup_id, created_at FROM restores
         WHERE database_id = $1 AND status = $2 ORDER BY created_at",
    )
    .bind(database_id)
    .bind(database::PENDING)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(RestoreJob {
                id: row.try_get("id")?,
                backup: row.try_get("backup_id")?,
                safety_backup: row.try_get("safety_backup_id")?,
                requested_at: row.try_get("created_at")?,
            })
        })
        .collect()
}

/// Whether the restore is on the given agent's server.
pub async fn restore_for_agent(db: &Db, agent_id: Uuid, id: Uuid) -> Result<bool, Error> {
    let row = sqlx::query(
        "SELECT 1 FROM restores r JOIN databases d ON d.id = r.database_id
         WHERE r.id = $1 AND d.agent_id = $2",
    )
    .bind(id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    Ok(row.is_some())
}

pub async fn finish_restore(
    db: &Db,
    id: Uuid,
    status: &str,
    message: Option<&str>,
) -> Result<bool, Error> {
    let result = sqlx::query(
        "UPDATE restores SET status = $2, message = $3, finished_at = $4
         WHERE id = $1 AND status = $5",
    )
    .bind(id)
    .bind(status)
    .bind(message)
    .bind(Utc::now())
    .bind(database::PENDING)
    .execute(db)
    .await?;
    Ok(result.rows_affected() > 0)
}

/// Let the agent take the step of a restore that cannot be taken back.
/// `false` when the restore is no longer wanted: cancelled, or ended.
pub async fn commit_restore(db: &Db, id: Uuid) -> Result<bool, Error> {
    let result = sqlx::query("UPDATE restores SET committed = 1 WHERE id = $1 AND status = $2")
        .bind(id)
        .bind(database::PENDING)
        .execute(db)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Cancel the restore of a database that is waiting, if the agent has not
/// been told to go ahead. Returns the backup made for it, to be removed.
pub async fn cancel_restore(db: &Db, database_id: Uuid) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(
        "UPDATE restores SET status = $2, message = $3, finished_at = $4
         WHERE database_id = $1 AND status = $5 AND committed = 0
         RETURNING safety_backup_id",
    )
    .bind(database_id)
    .bind(database::FAILED)
    .bind("Cancelled before anything was changed.")
    .bind(Utc::now())
    .bind(database::PENDING)
    .fetch_optional(db)
    .await
}

/// The database a restore belongs to and the backup that holds what the
/// database had before it.
pub async fn restore_safety(db: &Db, restore_id: Uuid) -> Result<Option<(Uuid, Uuid)>, Error> {
    let row = sqlx::query("SELECT database_id, safety_backup_id FROM restores WHERE id = $1")
        .bind(restore_id)
        .fetch_optional(db)
        .await?;
    row.map(|row| {
        Ok((
            row.try_get("database_id")?,
            row.try_get("safety_backup_id")?,
        ))
    })
    .transpose()
}

/// Whether a restore of the database is waiting or under way.
pub async fn restore_pending(db: &Db, database_id: Uuid) -> Result<bool, Error> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM restores WHERE database_id = $1 AND status = $2")
            .bind(database_id)
            .bind(database::PENDING)
            .fetch_one(db)
            .await?;
    Ok(count > 0)
}

/// Whether a restore that is waiting or under way reads or writes a backup.
pub async fn backup_in_use(db: &Db, backup_id: Uuid) -> Result<bool, Error> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM restores
         WHERE status = $2 AND (backup_id = $1 OR safety_backup_id = $1)",
    )
    .bind(backup_id)
    .bind(database::PENDING)
    .fetch_one(db)
    .await?;
    Ok(count > 0)
}

/// How many backups of a database were made for `reason`.
pub async fn count_backups(db: &Db, database_id: Uuid, reason: &str) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM backups WHERE database_id = $1 AND reason = $2")
        .bind(database_id)
        .bind(reason)
        .fetch_one(db)
        .await
}

/// The status of a backup on one of an agent's databases, and the database.
pub async fn backup_state_for_agent(
    db: &Db,
    agent_id: Uuid,
    backup_id: Uuid,
) -> Result<Option<(Uuid, String)>, Error> {
    let row = sqlx::query(
        "SELECT b.database_id, b.status FROM backups b
         JOIN databases d ON d.id = b.database_id
         WHERE b.id = $1 AND d.agent_id = $2",
    )
    .bind(backup_id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    row.map(|row| Ok((row.try_get("database_id")?, row.try_get("status")?)))
        .transpose()
}

/// Every database on an agent's server, for removing their backup files.
pub async fn ids_for_agent(db: &Db, agent_id: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar("SELECT id FROM databases WHERE agent_id = $1")
        .bind(agent_id)
        .fetch_all(db)
        .await
}

/// Remove records nothing will ever finish or look at again, and return the
/// backups among them (database, backup) so their files can go too:
///
/// - uploads that were cut short and the copies of restores that never ran,
///   once they are `stale` old;
/// - the records of restores that ended longer than `kept` ago.
pub async fn sweep(db: &Db, stale: Duration, kept: Duration) -> Result<Vec<(Uuid, Uuid)>, Error> {
    let rows = sqlx::query(
        "SELECT database_id, id FROM backups
         WHERE status = $1 AND reason IN ($2, $3) AND created_at < $4
           AND id NOT IN (SELECT safety_backup_id FROM restores WHERE status = $1)",
    )
    .bind(database::PENDING)
    .bind(database::UPLOADED)
    .bind(database::BEFORE_RESTORE)
    .bind(Utc::now() - stale)
    .fetch_all(db)
    .await?;
    let mut removed = Vec::new();
    for row in rows {
        let (database_id, id): (Uuid, Uuid) = (row.try_get("database_id")?, row.try_get("id")?);
        delete_backup(db, id).await?;
        removed.push((database_id, id));
    }
    sqlx::query("DELETE FROM restores WHERE status != $1 AND finished_at < $2")
        .bind(database::PENDING)
        .bind(Utc::now() - kept)
        .execute(db)
        .await?;
    Ok(removed)
}

/// Give up on databases no server made in time, and say why one that is
/// to be dropped is still there. Returns how many records changed.
pub async fn unstick(db: &Db, creating: Duration, deleting: Duration) -> Result<u64, Error> {
    let now = Utc::now();
    let failed = sqlx::query(
        "UPDATE databases SET status = $1, updated_at = $2,
                message = 'The server ''' || COALESCE((SELECT name FROM agents WHERE id = agent_id), '?')
                    || ''' did not make this database within ' || $3 || ' minutes. Check that the server is connected (`merkeb server list`), then delete the database and create it again.'
         WHERE status = $4 AND updated_at < $5",
    )
    .bind(database::FAILED)
    .bind(now)
    .bind(creating.num_minutes())
    .bind(database::CREATING)
    .bind(now - creating)
    .execute(db)
    .await?
    .rows_affected();
    let waiting = sqlx::query(
        "UPDATE databases SET
                message = 'Waiting for the server ''' || COALESCE((SELECT name FROM agents WHERE id = agent_id), '?')
                    || ''', which is not connected, to drop it. It goes as soon as the server is back. If the server is gone for good, `merkeb server remove <server> --force` forgets it and everything on it.'
         WHERE status = $1 AND message IS NULL AND updated_at < $2
           AND agent_id IN (SELECT id FROM agents WHERE status != 'ONLINE')",
    )
    .bind(database::DELETING)
    .bind(now - deleting)
    .execute(db)
    .await?
    .rows_affected();
    Ok(failed + waiting)
}

// ── Copies outside the server ──────────────────────────────────────────────

/// The oldest finished backup that has no copy outside the server yet.
pub async fn next_uncopied(db: &Db, skip: &[Uuid]) -> Result<Option<(Uuid, Uuid)>, Error> {
    let rows = sqlx::query(
        "SELECT database_id, id FROM backups
         WHERE status = $1 AND offsite_at IS NULL ORDER BY created_at",
    )
    .bind(database::READY)
    .fetch_all(db)
    .await?;
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        if !skip.contains(&id) {
            return Ok(Some((row.try_get("database_id")?, id)));
        }
    }
    Ok(None)
}

pub async fn mark_copied(db: &Db, id: Uuid) -> Result<(), Error> {
    sqlx::query("UPDATE backups SET offsite_at = $1, offsite_error = NULL WHERE id = $2")
        .bind(Utc::now())
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn copy_failed(db: &Db, id: Uuid, error: &str) -> Result<(), Error> {
    sqlx::query("UPDATE backups SET offsite_error = $1 WHERE id = $2")
        .bind(error)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn backup_exists(db: &Db, id: Uuid) -> Result<bool, Error> {
    let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM backups WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(found.is_some())
}

/// Whether a backup has a copy outside the server.
pub async fn is_copied(db: &Db, id: Uuid) -> Result<bool, Error> {
    let at: Option<Option<chrono::DateTime<Utc>>> =
        sqlx::query_scalar("SELECT offsite_at FROM backups WHERE id = $1")
            .bind(id)
            .fetch_optional(db)
            .await?;
    Ok(at.flatten().is_some())
}

/// Finished backups with a copy, finished backups without, and the last
/// reason a copy failed.
pub async fn copy_counts(db: &Db) -> Result<(i64, i64, Option<String>), Error> {
    let row = sqlx::query(
        "SELECT COALESCE(SUM(offsite_at IS NOT NULL), 0) AS copied,
                COALESCE(SUM(offsite_at IS NULL), 0) AS waiting
         FROM backups WHERE status = $1",
    )
    .bind(database::READY)
    .fetch_one(db)
    .await?;
    let error: Option<String> = sqlx::query_scalar(
        "SELECT offsite_error FROM backups
         WHERE status = $1 AND offsite_at IS NULL AND offsite_error IS NOT NULL
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(database::READY)
    .fetch_optional(db)
    .await?;
    Ok((row.try_get("copied")?, row.try_get("waiting")?, error))
}

/// Forget every copy: the storage they were in is no longer the one in use.
pub async fn forget_copies(db: &Db) -> Result<(), Error> {
    sqlx::query("UPDATE backups SET offsite_at = NULL, offsite_error = NULL")
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM offsite_removals")
        .execute(db)
        .await?;
    sqlx::query("DELETE FROM offsite_releases")
        .execute(db)
        .await?;
    Ok(())
}

pub async fn removals(db: &Db) -> Result<Vec<String>, Error> {
    sqlx::query_scalar("SELECT key FROM offsite_removals LIMIT 200")
        .fetch_all(db)
        .await
}

pub async fn removal_done(db: &Db, key: &str) -> Result<(), Error> {
    sqlx::query("DELETE FROM offsite_removals WHERE key = $1")
        .bind(key)
        .execute(db)
        .await?;
    Ok(())
}

/// The newest finished backup of a database.
pub async fn newest_ready(db: &Db, database_id: Uuid) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT id FROM backups WHERE database_id = $1 AND status = $2
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(database_id)
    .bind(database::READY)
    .fetch_optional(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, users};

    async fn setup(db: &Db) -> (Uuid, Uuid, Uuid) {
        let user = users::create(db, "alice", "hash", false).await.unwrap();
        let agent = agents::create(db, "vps", "key").await.unwrap();
        let id = create(db, user, agent, "shop", b"sealed").await.unwrap();
        (user, agent, id)
    }

    #[tokio::test]
    async fn an_app_gets_its_database_once_it_is_ready() {
        let db = connect_in_memory().await;
        let (user, agent, id) = setup(&db).await;
        let app = apps::create(&db, user, "web", agent).await.unwrap();
        attach(&db, id, app).await.unwrap();

        assert!(ready_for_app(&db, app).await.unwrap().is_empty());
        set_status(&db, id, database::READY, None, Some(5433))
            .await
            .unwrap();
        let ready = ready_for_app(&db, app).await.unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(
            (ready[0].name.as_str(), ready[0].port),
            ("shop", Some(5433))
        );

        // A MySQL database beside it: the app has both, PostgreSQL first.
        let mysql = create_with(&db, user, agent, "shop_mysql", database::MYSQL, b"sealed")
            .await
            .unwrap();
        attach(&db, mysql, app).await.unwrap();
        set_status(&db, mysql, database::READY, None, Some(3306))
            .await
            .unwrap();
        let ready = ready_for_app(&db, app).await.unwrap();
        let names: Vec<&str> = ready.iter().map(|stored| stored.name.as_str()).collect();
        assert_eq!(names, ["shop", "shop_mysql"]);
        assert_eq!(ready[1].engine, database::MYSQL);
        // Connected a second time, nothing changes.
        attach(&db, mysql, app).await.unwrap();
        assert_eq!(ready_for_app(&db, app).await.unwrap().len(), 2);
        // Another of the same engine takes the place of the first of it,
        // and leaves the other engine's alone.
        let other = create(&db, user, agent, "other", b"sealed").await.unwrap();
        set_status(&db, other, database::READY, None, Some(5433))
            .await
            .unwrap();
        attach(&db, other, app).await.unwrap();
        let ready = ready_for_app(&db, app).await.unwrap();
        let names: Vec<&str> = ready.iter().map(|stored| stored.name.as_str()).collect();
        assert_eq!(names, ["other", "shop_mysql"]);
        assert!(get(&db, id).await.unwrap().apps.is_empty());
        attach(&db, id, app).await.unwrap();
        detach(&db, mysql, app).await.unwrap();
        detach(&db, other, app).await.unwrap();

        let info = get(&db, id).await.unwrap();
        assert_eq!(info.apps, ["web"]);
        assert_eq!(info.server, "vps");

        // Deleting the app leaves the database alone.
        apps::delete(&db, app, user).await.unwrap();
        assert!(get(&db, id).await.unwrap().apps.is_empty());
        assert!(find(&db, user, "shop").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn databases_belong_to_their_user_and_server() {
        let db = connect_in_memory().await;
        let (user, agent, id) = setup(&db).await;
        let bob = users::create(&db, "bob", "hash", false).await.unwrap();
        let other = agents::create(&db, "other", "key2").await.unwrap();

        assert!(find(&db, bob, "shop").await.unwrap().is_none());
        assert!(list(&db, bob).await.unwrap().is_empty());
        assert_eq!(list(&db, user).await.unwrap().len(), 1);
        assert!(name_taken(&db, "shop").await.unwrap());
        assert!(find_for_agent(&db, other, id).await.unwrap().is_none());
        assert!(find_for_agent(&db, agent, id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_agent_is_given_the_work_that_waits() {
        let db = connect_in_memory().await;
        let (_, agent, id) = setup(&db).await;
        set_status(&db, id, database::READY, None, None)
            .await
            .unwrap();

        let manual = add_backup(&db, id, database::MANUAL, database::PENDING, 0)
            .await
            .unwrap();
        assert_eq!(pending_backups(&db, id).await.unwrap(), [manual]);
        assert_eq!(
            backup_for_agent(&db, agent, manual).await.unwrap(),
            Some(id)
        );

        finish_backup(&db, manual, database::READY, 2048, None)
            .await
            .unwrap();
        assert!(pending_backups(&db, id).await.unwrap().is_empty());
        assert!(get(&db, id).await.unwrap().last_backup.is_some());

        // The copy made before a restore is part of the restore.
        let safety = add_backup(&db, id, database::BEFORE_RESTORE, database::PENDING, 0)
            .await
            .unwrap();
        let restore = add_restore(&db, id, manual, safety).await.unwrap();
        assert!(pending_backups(&db, id).await.unwrap().is_empty());
        let jobs = pending_restores(&db, id).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].backup, jobs[0].safety_backup), (manual, safety));

        finish_restore(&db, restore, database::READY, None)
            .await
            .unwrap();
        assert!(pending_restores(&db, id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_restore_can_be_cancelled_until_the_agent_is_told_to_go_ahead() {
        let db = connect_in_memory().await;
        let (_, _, id) = setup(&db).await;
        let backup = add_backup(&db, id, database::MANUAL, database::READY, 1)
            .await
            .unwrap();

        // Cancelled while it waits: the agent is then refused.
        let safety = add_backup(&db, id, database::BEFORE_RESTORE, database::PENDING, 0)
            .await
            .unwrap();
        let first = add_restore(&db, id, backup, safety).await.unwrap();
        assert_eq!(cancel_restore(&db, id).await.unwrap(), Some(safety));
        assert!(!commit_restore(&db, first).await.unwrap());
        assert!(!restore_pending(&db, id).await.unwrap());
        assert_eq!(cancel_restore(&db, id).await.unwrap(), None);

        // Told to go ahead: it can no longer be cancelled, and asking the
        // server again (after an agent restart) gets the same answer.
        let safety = add_backup(&db, id, database::BEFORE_RESTORE, database::PENDING, 0)
            .await
            .unwrap();
        let second = add_restore(&db, id, backup, safety).await.unwrap();
        assert!(commit_restore(&db, second).await.unwrap());
        assert!(commit_restore(&db, second).await.unwrap());
        assert_eq!(cancel_restore(&db, id).await.unwrap(), None);
        assert!(restore_pending(&db, id).await.unwrap());
        assert!(
            finish_restore(&db, second, database::READY, None)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn daily_backups_are_due_after_a_day_and_old_ones_go() {
        let db = connect_in_memory().await;
        let (_, _, id) = setup(&db).await;
        set_status(&db, id, database::READY, None, None)
            .await
            .unwrap();

        // Created just now: nothing is due within the day.
        assert!(
            due_for_backup(&db, Duration::hours(24), Duration::hours(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            due_for_backup(&db, Duration::zero(), Duration::zero())
                .await
                .unwrap(),
            [id]
        );

        // One that is waiting to be made is enough: a server that is away
        // for days does not collect a backup for each of them.
        let waiting = add_backup(&db, id, database::AUTOMATIC, database::PENDING, 0)
            .await
            .unwrap();
        assert!(
            due_for_backup(&db, Duration::zero(), Duration::zero())
                .await
                .unwrap()
                .is_empty()
        );
        // One that failed is tried again, but not at once.
        assert!(
            finish_backup(&db, waiting, database::FAILED, 0, Some("no space"))
                .await
                .unwrap()
        );
        assert!(
            due_for_backup(&db, Duration::zero(), Duration::hours(1))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            due_for_backup(&db, Duration::zero(), Duration::zero())
                .await
                .unwrap(),
            [id]
        );
        // A second answer about a finished backup changes nothing.
        assert!(
            !finish_backup(&db, waiting, database::READY, 5, None)
                .await
                .unwrap()
        );
        delete_backup(&db, waiting).await.unwrap();
        assert_eq!(
            due_for_backup(&db, Duration::zero(), Duration::zero())
                .await
                .unwrap(),
            [id]
        );

        let mut made = Vec::new();
        for _ in 0..4 {
            let backup = add_backup(&db, id, database::AUTOMATIC, database::READY, 10)
                .await
                .unwrap();
            made.push(backup);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let kept_manual = add_backup(&db, id, database::MANUAL, database::READY, 10)
            .await
            .unwrap();
        assert!(
            due_for_backup(&db, Duration::hours(24), Duration::hours(1))
                .await
                .unwrap()
                .is_empty()
        );

        let removed = prune(&db, id, database::AUTOMATIC, 2).await.unwrap();
        assert_eq!(removed.len(), 2);
        assert!(removed.contains(&made[0]) && removed.contains(&made[1]));
        let left: Vec<Uuid> = backups(&db, id)
            .await
            .unwrap()
            .iter()
            .map(|b| b.id)
            .collect();
        assert_eq!(left.len(), 3);
        assert!(left.contains(&kept_manual));

        // A backup that is about to be restored is not removed.
        let safety = add_backup(&db, id, database::BEFORE_RESTORE, database::PENDING, 0)
            .await
            .unwrap();
        add_restore(&db, id, made[2], safety).await.unwrap();
        assert!(prune(&db, id, database::AUTOMATIC, 0).await.unwrap() == [made[3]]);
    }

    #[tokio::test]
    async fn a_copy_is_noted_for_removal_however_its_backup_goes() {
        let db = connect_in_memory().await;
        let (_, _, id) = setup(&db).await;
        let kept = add_backup(&db, id, database::MANUAL, database::READY, 1)
            .await
            .unwrap();
        let copied = add_backup(&db, id, database::MANUAL, database::READY, 1)
            .await
            .unwrap();
        let uncopied = add_backup(&db, id, database::MANUAL, database::READY, 1)
            .await
            .unwrap();
        assert_eq!(next_uncopied(&db, &[]).await.unwrap(), Some((id, kept)));
        assert_eq!(
            next_uncopied(&db, &[kept]).await.unwrap(),
            Some((id, copied))
        );
        mark_copied(&db, kept).await.unwrap();
        mark_copied(&db, copied).await.unwrap();
        copy_failed(&db, uncopied, "refused").await.unwrap();
        assert_eq!(
            copy_counts(&db).await.unwrap(),
            (2, 1, Some("refused".to_string()))
        );
        assert!(backup_of(&db, id, copied).await.unwrap().unwrap().offsite);
        assert!(!backup_of(&db, id, uncopied).await.unwrap().unwrap().offsite);

        // Deleted by hand: only a backup that had a copy leaves a note.
        delete_backup(&db, copied).await.unwrap();
        delete_backup(&db, uncopied).await.unwrap();
        assert_eq!(
            removals(&db).await.unwrap(),
            [crate::offsite::backup_key(id, copied)]
        );
        // Gone with its database.
        delete(&db, id).await.unwrap();
        let mut noted = removals(&db).await.unwrap();
        noted.sort();
        let mut expected = vec![
            crate::offsite::backup_key(id, copied),
            crate::offsite::backup_key(id, kept),
        ];
        expected.sort();
        assert_eq!(noted, expected);
        removal_done(&db, &noted[0]).await.unwrap();
        assert_eq!(removals(&db).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_database_nobody_works_on_says_so() {
        let db = connect_in_memory().await;
        let (user, agent, making) = setup(&db).await;
        let going = create(&db, user, agent, "old", b"sealed").await.unwrap();
        set_status(&db, going, database::DELETING, None, None)
            .await
            .unwrap();
        let (long, short) = (Duration::minutes(30), Duration::minutes(5));

        // Still within the time a server gets.
        assert_eq!(unstick(&db, long, short).await.unwrap(), 0);
        sqlx::query("UPDATE databases SET updated_at = $1")
            .bind(Utc::now() - Duration::minutes(40))
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(unstick(&db, long, short).await.unwrap(), 2);

        let failed = get(&db, making).await.unwrap();
        assert_eq!(failed.status, database::FAILED);
        let why = failed.message.unwrap();
        assert!(
            why.contains("'vps' did not make this database within 30 minutes"),
            "{why}"
        );
        // The one to be dropped stays to be dropped, and says what it waits for.
        let waiting = get(&db, going).await.unwrap();
        assert_eq!(waiting.status, database::DELETING);
        assert!(waiting.message.unwrap().contains("which is not connected"));
        // Said once.
        assert_eq!(unstick(&db, long, short).await.unwrap(), 0);
    }
}
