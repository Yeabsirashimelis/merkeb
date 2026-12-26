use crate::db::Db;
use crate::models::{AppStatus, Application, PatchApplication};
use chrono::Utc;
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, QueryBuilder, Row, Sqlite};
use uuid::Uuid;

const APP_COLUMNS: &str = "id, name, command, status, port, working_dir, pid, env_vars, agent_id";

fn app_from_row(row: &SqliteRow) -> Result<Application, Error> {
    let status: String = row.try_get("status")?;
    let env_vars: String = row.try_get("env_vars")?;

    Ok(Application {
        id: Some(row.try_get("id")?),
        name: row.try_get("name")?,
        command: row.try_get("command")?,
        status: status
            .parse::<AppStatus>()
            .map_err(|e| Error::Decode(e.into()))?,
        port: row.try_get("port")?,
        working_dir: row.try_get("working_dir")?,
        pid: row.try_get("pid")?,
        env_vars: serde_json::from_str(&env_vars).ok(),
        agent_id: row.try_get("agent_id")?,
    })
}

pub async fn delete_application(pool: &Db, app_id: Uuid, user_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM apps WHERE id = $1 AND user_id = $2")
        .bind(app_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(result.rows_affected())
}

pub async fn mark_stale_apps_stopped(pool: &Db) -> Result<(), Error> {
    sqlx::query("UPDATE apps SET status = 'STOPPED', pid = NULL WHERE status != 'STOPPED'")
        .execute(pool)
        .await?;
    Ok(())
}

/// Whether another live app on the same agent already uses `port`.
pub async fn is_port_in_use(pool: &Db, port: i32, agent_id: Option<Uuid>) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM apps WHERE port = $1 AND status != 'STOPPED' AND agent_id IS $2",
    )
    .bind(port)
    .bind(agent_id)
    .fetch_one(pool)
    .await?;
    Ok(row.0 > 0)
}

pub async fn insert_application(pool: &Db, app: &Application, user_id: Uuid) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let env_vars = app
        .env_vars
        .clone()
        .unwrap_or_else(|| serde_json::json!({}))
        .to_string();

    sqlx::query(
        "INSERT INTO apps (id, name, command, status, port, working_dir, env_vars, user_id, agent_id, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(&app.name)
    .bind(&app.command)
    .bind(app.status.as_str())
    .bind(app.port)
    .bind(&app.working_dir)
    .bind(env_vars)
    .bind(user_id)
    .bind(app.agent_id)
    .bind(now)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(id)
}

pub async fn get_applications(pool: &Db, user_id: Uuid) -> Result<Vec<Application>, Error> {
    let rows = sqlx::query(&format!(
        "SELECT {APP_COLUMNS} FROM apps WHERE user_id = $1 ORDER BY created_at ASC"
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    rows.iter().map(app_from_row).collect()
}

pub async fn get_application(pool: &Db, app_id: Uuid, user_id: Uuid) -> Result<Application, Error> {
    let row = sqlx::query(&format!(
        "SELECT {APP_COLUMNS} FROM apps WHERE id = $1 AND user_id = $2"
    ))
    .bind(app_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    app_from_row(&row)
}

/// Lookup without an owner check. Only for requests authenticated as an agent.
pub async fn get_application_internal(pool: &Db, app_id: Uuid) -> Result<Application, Error> {
    let row = sqlx::query(&format!("SELECT {APP_COLUMNS} FROM apps WHERE id = $1"))
        .bind(app_id)
        .fetch_one(pool)
        .await?;

    app_from_row(&row)
}

pub async fn clear_pid(pool: &Db, app_id: Uuid) -> Result<(), Error> {
    sqlx::query("UPDATE apps SET pid = NULL WHERE id = $1")
        .bind(app_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Apply the fields present in `patch`. When `owner` is given the update only
/// touches an app that belongs to that user. Returns the number of rows changed.
pub async fn patch_application(
    pool: &Db,
    app_id: Uuid,
    owner: Option<Uuid>,
    patch: &PatchApplication,
) -> Result<u64, Error> {
    let mut query: QueryBuilder<Sqlite> = QueryBuilder::new("UPDATE apps SET updated_at = ");
    query.push_bind(Utc::now());

    if let Some(name) = &patch.name {
        query.push(", name = ").push_bind(name);
    }
    if let Some(command) = &patch.command {
        query.push(", command = ").push_bind(command);
    }
    if let Some(status) = &patch.status {
        query.push(", status = ").push_bind(status.as_str());
    }
    if let Some(port) = patch.port {
        query.push(", port = ").push_bind(port);
    }
    if let Some(working_dir) = &patch.working_dir {
        query.push(", working_dir = ").push_bind(working_dir);
    }
    if let Some(pid) = patch.pid {
        query.push(", pid = ").push_bind(pid);
    }
    if let Some(env_vars) = &patch.env_vars {
        query.push(", env_vars = ").push_bind(env_vars.to_string());
    }
    if let Some(agent_id) = patch.agent_id {
        query.push(", agent_id = ").push_bind(agent_id);
    }

    query.push(" WHERE id = ").push_bind(app_id);
    if let Some(user_id) = owner {
        query.push(" AND user_id = ").push_bind(user_id);
    }

    let result = query.build().execute(pool).await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;

    async fn user(pool: &Db, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO users (id, username, password_hash, created_at) VALUES ($1, $2, 'x', $3)")
            .bind(id)
            .bind(name)
            .bind(Utc::now())
            .execute(pool)
            .await
            .unwrap();
        id
    }

    fn app(name: &str, port: i32) -> Application {
        Application {
            id: None,
            name: name.to_string(),
            command: "node server.js".to_string(),
            status: AppStatus::PENDING,
            port,
            working_dir: "/srv/app".to_string(),
            pid: None,
            env_vars: Some(serde_json::json!({ "KEY": "value" })),
            agent_id: None,
        }
    }

    fn empty_patch() -> PatchApplication {
        PatchApplication {
            name: None,
            command: None,
            status: None,
            port: None,
            working_dir: None,
            pid: None,
            env_vars: None,
            agent_id: None,
        }
    }

    #[tokio::test]
    async fn insert_and_read_back() {
        let pool = connect_in_memory().await;
        let owner = user(&pool, "alice").await;
        let id = insert_application(&pool, &app("web", 3000), owner).await.unwrap();

        let stored = get_application(&pool, id, owner).await.unwrap();
        assert_eq!(stored.name, "web");
        assert_eq!(stored.port, 3000);
        assert_eq!(stored.status, AppStatus::PENDING);
        assert_eq!(stored.env_vars.unwrap()["KEY"], "value");
    }

    #[tokio::test]
    async fn apps_are_scoped_to_their_owner() {
        let pool = connect_in_memory().await;
        let alice = user(&pool, "alice").await;
        let bob = user(&pool, "bob").await;
        let id = insert_application(&pool, &app("web", 3000), alice).await.unwrap();

        assert!(get_application(&pool, id, bob).await.is_err());
        assert!(get_applications(&pool, bob).await.unwrap().is_empty());

        let mut patch = empty_patch();
        patch.name = Some("hijacked".to_string());
        assert_eq!(patch_application(&pool, id, Some(bob), &patch).await.unwrap(), 0);
        assert_eq!(delete_application(&pool, id, bob).await.unwrap(), 0);

        assert_eq!(get_application(&pool, id, alice).await.unwrap().name, "web");
    }

    #[tokio::test]
    async fn patch_updates_only_given_fields() {
        let pool = connect_in_memory().await;
        let owner = user(&pool, "alice").await;
        let id = insert_application(&pool, &app("web", 3000), owner).await.unwrap();

        let mut patch = empty_patch();
        patch.status = Some(AppStatus::RUNNING);
        patch.pid = Some(4242);
        assert_eq!(patch_application(&pool, id, Some(owner), &patch).await.unwrap(), 1);

        let stored = get_application(&pool, id, owner).await.unwrap();
        assert_eq!(stored.status, AppStatus::RUNNING);
        assert_eq!(stored.pid, Some(4242));
        assert_eq!(stored.name, "web");
    }

    #[tokio::test]
    async fn port_conflicts_are_per_agent() {
        let pool = connect_in_memory().await;
        let owner = user(&pool, "alice").await;
        insert_application(&pool, &app("web", 3000), owner).await.unwrap();

        assert!(is_port_in_use(&pool, 3000, None).await.unwrap());
        assert!(!is_port_in_use(&pool, 3001, None).await.unwrap());
        assert!(!is_port_in_use(&pool, 3000, Some(Uuid::new_v4())).await.unwrap());
    }
}
