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

pub async fn create(
    db: &Db,
    user_id: Uuid,
    agent_id: Uuid,
    name: &str,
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
    .bind(database::POSTGRES)
    .bind(sealed_password)
    .bind(database::CREATING)
    .bind(now)
    .execute(db)
    .await?;
    Ok(id)
}

/// The user's database of that name.
pub async fn find(db: &Db, user_id: Uuid, name: &str) -> Result<Option<Stored>, Error> {
    let row = sqlx::query(&format!("{STORED} WHERE user_id = $1 AND name = $2"))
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
        created_at: row.try_get("created_at")?,
    })
}

const INFO: &str =
    "SELECT d.id, d.name, d.engine, g.name AS server, d.status, d.message, d.created_at
     FROM databases d JOIN agents g ON g.id = d.agent_id";

pub async fn get(db: &Db, id: Uuid) -> Result<DatabaseInfo, Error> {
    let row = sqlx::query(&format!("{INFO} WHERE d.id = $1"))
        .bind(id)
        .fetch_one(db)
        .await?;
    info(db, &row).await
}

pub async fn list(db: &Db, user_id: Uuid) -> Result<Vec<DatabaseInfo>, Error> {
    let rows = sqlx::query(&format!("{INFO} WHERE d.user_id = $1 ORDER BY d.name"))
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

/// Connect an app to a database, in place of any it was connected to.
pub async fn attach(db: &Db, id: Uuid, app_id: Uuid) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO database_apps (app_id, database_id) VALUES ($1, $2)
         ON CONFLICT (app_id) DO UPDATE SET database_id = excluded.database_id",
    )
    .bind(app_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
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

/// The database an app is connected to, once it is ready to be used.
pub async fn ready_for_app(db: &Db, app_id: Uuid) -> Result<Option<Stored>, Error> {
    let row = sqlx::query(
        "SELECT d.id, d.agent_id, d.name, d.engine, d.password, d.port, d.status
         FROM database_apps l JOIN databases d ON d.id = l.database_id
         WHERE l.app_id = $1 AND d.status = $2",
    )
    .bind(app_id)
    .bind(database::READY)
    .fetch_optional(db)
    .await?;
    row.as_ref().map(stored).transpose()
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
    })
}

const BACKUP: &str = "SELECT id, reason, status, message, size, created_at FROM backups";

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
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE backups SET status = $2, size = $3, message = $4, finished_at = $5 WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(size)
    .bind(message)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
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
        "SELECT id FROM backups WHERE database_id = $1 AND status = $2 AND reason != $3
         ORDER BY created_at",
    )
    .bind(database_id)
    .bind(database::PENDING)
    .bind(database::BEFORE_RESTORE)
    .fetch_all(db)
    .await
}

/// Ready databases whose last automatic backup, or creation when there is
/// none, is older than `every`.
pub async fn due_for_backup(db: &Db, every: Duration) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar(
        "SELECT d.id FROM databases d
         WHERE d.status = $1
           AND COALESCE(
                 (SELECT MAX(b.created_at) FROM backups b
                  WHERE b.database_id = d.id AND b.reason = $2),
                 d.created_at) < $3",
    )
    .bind(database::READY)
    .bind(database::AUTOMATIC)
    .bind(Utc::now() - every)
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
        "SELECT id, backup_id, safety_backup_id FROM restores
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
) -> Result<(), Error> {
    sqlx::query("UPDATE restores SET status = $2, message = $3, finished_at = $4 WHERE id = $1")
        .bind(id)
        .bind(status)
        .bind(message)
        .bind(Utc::now())
        .execute(db)
        .await?;
    Ok(())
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

        assert!(ready_for_app(&db, app).await.unwrap().is_none());
        set_status(&db, id, database::READY, None, Some(5433))
            .await
            .unwrap();
        let ready = ready_for_app(&db, app).await.unwrap().unwrap();
        assert_eq!((ready.name.as_str(), ready.port), ("shop", Some(5433)));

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
    async fn daily_backups_are_due_after_a_day_and_old_ones_go() {
        let db = connect_in_memory().await;
        let (_, _, id) = setup(&db).await;
        set_status(&db, id, database::READY, None, None)
            .await
            .unwrap();

        // Created just now: nothing is due within the day.
        assert!(
            due_for_backup(&db, Duration::hours(24))
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(due_for_backup(&db, Duration::zero()).await.unwrap(), [id]);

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
            due_for_backup(&db, Duration::hours(24))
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
}
