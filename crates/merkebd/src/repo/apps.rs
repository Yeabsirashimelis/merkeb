use super::{domains, mounts, parse_column};
use crate::db::Db;
use chrono::Utc;
use shared::{AgentStatus, AppInfo, AppReport, AppSpec, DesiredState, ReleaseConfig};
use sqlx::sqlite::SqliteRow;
use sqlx::{Error, Row};
use uuid::Uuid;

/// The apps `$1` has a part in: their own, and those of their teams.
const SEEN: &str =
    "(a.user_id = $1 OR a.team_id IN (SELECT team_id FROM team_members WHERE user_id = $1))";
/// The same where the app's table has no other name and the user is `$2`.
const THEIRS: &str =
    "(user_id = $2 OR team_id IN (SELECT team_id FROM team_members WHERE user_id = $2))";

const APP_QUERY: &str =
    "SELECT a.id, a.name, a.desired, a.status, a.message, a.pid, a.restarts, a.health, a.serving,
            a.generation, a.reported_generation, a.created_at, a.updated_at,
            a.preview_of, a.preview, u.username AS owner, t.name AS team,
            CASE WHEN a.user_id = $1 THEN 'owner'
                 ELSE (SELECT m.role FROM team_members m
                        WHERE m.team_id = a.team_id AND m.user_id = $1) END AS role,
            ag.name AS server_name, ag.status AS server_status,
            r.version AS release_version, r.settings AS release_settings, COALESCE(a.live_port, r.port) AS release_port, CASE WHEN r.static_dir IS NOT NULL THEN 'static files in ' || r.static_dir
                 ELSE r.command END AS release_command
     FROM apps a
     JOIN users u ON u.id = a.user_id
     LEFT JOIN teams t ON t.id = a.team_id
     LEFT JOIN agents ag ON ag.id = a.agent_id
     LEFT JOIN releases r ON r.id = a.current_release_id";

fn app_from_row(row: &SqliteRow) -> Result<AppInfo, Error> {
    let server_status: Option<String> = row.try_get("server_status")?;
    let server_online = match server_status {
        Some(status) => parse_column::<AgentStatus>(status)? == AgentStatus::ONLINE,
        None => false,
    };

    let settings: Option<String> = row.try_get("release_settings")?;
    let source = settings
        .and_then(|settings| serde_json::from_str::<shared::ReleaseSettings>(&settings).ok())
        .and_then(|settings| settings.source);

    Ok(AppInfo {
        id: row.try_get("id")?,
        source,
        name: row.try_get("name")?,
        server: row.try_get("server_name")?,
        server_online,
        desired: parse_column(row.try_get("desired")?)?,
        status: parse_column(row.try_get("status")?)?,
        message: row.try_get("message")?,
        pid: row.try_get("pid")?,
        port: row.try_get("release_port")?,
        command: row.try_get("release_command")?,
        release: row.try_get("release_version")?,
        restarts: row.try_get("restarts")?,
        serving: row.try_get("serving")?,
        health: row.try_get("health")?,
        domains: Vec::new(),
        preview_of: row.try_get("preview_of")?,
        preview: row.try_get("preview")?,
        owner: row.try_get("owner")?,
        team: row.try_get("team")?,
        role: row.try_get("role")?,
        instances: Vec::new(),
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

pub async fn create(db: &Db, user_id: Uuid, name: &str, agent_id: Uuid) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    sqlx::query(
        "INSERT INTO apps (id, user_id, agent_id, name, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(id)
    .bind(user_id)
    .bind(agent_id)
    .bind(name)
    .bind(now)
    .execute(db)
    .await?;
    Ok(id)
}

/// Create the preview `label` of the app `parent`, on the same server and
/// with the secrets the app has now.
pub async fn create_preview(
    db: &Db,
    user_id: Uuid,
    name: &str,
    agent_id: Uuid,
    parent: Uuid,
    label: &str,
) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO apps (id, user_id, agent_id, name, created_at, updated_at, preview_of, preview)
         VALUES ($1, $2, $3, $4, $5, $5, $6, $7)",
    )
    .bind(id)
    .bind(user_id)
    .bind(agent_id)
    .bind(name)
    .bind(now)
    .bind(parent)
    .bind(label)
    .execute(&mut *tx)
    .await?;
    // Sealed with the server's one key, so a copy opens as the original does.
    sqlx::query(
        "INSERT INTO secrets (app_id, name, value, updated_at)
         SELECT $1, name, value, $3 FROM secrets WHERE app_id = $2",
    )
    .bind(id)
    .bind(parent)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    // It is built from the same images.
    sqlx::query(
        "INSERT INTO registries (app_id, host, username, password, updated_at)
         SELECT $1, host, username, password, $3 FROM registries WHERE app_id = $2",
    )
    .bind(id)
    .bind(parent)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// The preview `label` of an app, if it has one.
pub async fn preview(db: &Db, parent: Uuid, label: &str) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar("SELECT id FROM apps WHERE preview_of = $1 AND preview = $2")
        .bind(parent)
        .bind(label)
        .fetch_optional(db)
        .await
}

/// The previews of an app.
pub async fn previews(db: &Db, parent: Uuid) -> Result<Vec<Uuid>, Error> {
    sqlx::query_scalar("SELECT id FROM apps WHERE preview_of = $1 ORDER BY created_at ASC")
        .bind(parent)
        .fetch_all(db)
        .await
}

/// Fetch one app. Returns `RowNotFound` when it does not exist or is one
/// the user has no part in, so callers cannot tell the two apart. What
/// the user may do with it is the app's `role`.
pub async fn get(db: &Db, app_id: Uuid, user_id: Uuid) -> Result<AppInfo, Error> {
    let row = sqlx::query(&format!("{APP_QUERY} WHERE a.id = $2 AND {SEEN}"))
        .bind(user_id)
        .bind(app_id)
        .fetch_one(db)
        .await?;
    let mut app = app_from_row(&row)?;
    app.domains = domains::list(db, app.id).await?;
    app.instances = super::instances::list(db, app.id).await?;
    Ok(app)
}

pub async fn list(db: &Db, user_id: Uuid) -> Result<Vec<AppInfo>, Error> {
    let rows = sqlx::query(&format!(
        "{APP_QUERY} WHERE {SEEN} ORDER BY a.created_at ASC"
    ))
    .bind(user_id)
    .fetch_all(db)
    .await?;
    let mut apps: Vec<AppInfo> = rows.iter().map(app_from_row).collect::<Result<_, _>>()?;
    for app in &mut apps {
        app.domains = domains::list(db, app.id).await?;
        app.instances = super::instances::list(db, app.id).await?;
    }
    Ok(apps)
}

pub async fn name_taken(db: &Db, user_id: Uuid, name: &str) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM apps WHERE user_id = $1 AND name = $2")
        .bind(user_id)
        .bind(name)
        .fetch_one(db)
        .await?;
    Ok(row.0 > 0)
}

/// The agent an app is assigned to, if the app belongs to `user_id`.
/// The name of an app, whoever it belongs to.
pub async fn name_of(db: &Db, app_id: Uuid) -> Result<Option<String>, Error> {
    sqlx::query_scalar("SELECT name FROM apps WHERE id = $1")
        .bind(app_id)
        .fetch_optional(db)
        .await
}

pub async fn agent_of(db: &Db, app_id: Uuid, user_id: Uuid) -> Result<Option<Uuid>, Error> {
    let row = sqlx::query(&format!(
        "SELECT agent_id FROM apps WHERE id = $1 AND {THEIRS}"
    ))
    .bind(app_id)
    .bind(user_id)
    .fetch_one(db)
    .await?;
    row.try_get("agent_id")
}

pub async fn delete(db: &Db, app_id: Uuid, user_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query(&format!("DELETE FROM apps WHERE id = $1 AND {THEIRS}"))
        .bind(app_id)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// The port the app's current release listens on.
pub async fn release_port(db: &Db, app_id: Uuid) -> Result<Option<i64>, Error> {
    sqlx::query_scalar(
        "SELECT r.port FROM apps a JOIN releases r ON r.id = a.current_release_id WHERE a.id = $1",
    )
    .bind(app_id)
    .fetch_optional(db)
    .await
}

/// Name of another running app on the same agent that already uses `port`.
pub async fn port_conflict(
    db: &Db,
    agent_id: Uuid,
    port: i64,
    except_app: Uuid,
) -> Result<Option<String>, Error> {
    let row = sqlx::query(
        "SELECT a.name FROM apps a
         JOIN releases r ON r.id = a.current_release_id
         WHERE a.agent_id = $1 AND r.port = $2 AND a.id != $3 AND a.desired = 'RUNNING'
         LIMIT 1",
    )
    .bind(agent_id)
    .bind(port)
    .bind(except_app)
    .fetch_optional(db)
    .await?;
    row.map(|row| row.try_get("name")).transpose()
}

/// Ports handed to apps that do not ask for one. The range above it is
/// the agent's, for a new release to start in beside the old one.
const AUTOMATIC_PORTS: std::ops::RangeInclusive<i64> = 10000..=19999;

/// A port for an app that left the choice to the server: the one its last
/// release had, so the port stays the same across deploys, or else the
/// lowest one no other app on the server is using. `None` when every one
/// is taken.
pub async fn choose_port(db: &Db, agent_id: Uuid, app_id: Uuid) -> Result<Option<i64>, Error> {
    // What the other apps run on, and what their newest release asks for:
    // an app whose first deploy is still uploading has a port already.
    let rows = sqlx::query(
        "SELECT r.port FROM apps a JOIN releases r ON r.app_id = a.id
         WHERE a.agent_id = $1 AND a.id != $2
           AND (r.id = a.current_release_id
                OR r.version = (SELECT MAX(version) FROM releases WHERE app_id = a.id))",
    )
    .bind(agent_id)
    .bind(app_id)
    .fetch_all(db)
    .await?;
    let taken: std::collections::HashSet<i64> = rows
        .iter()
        .map(|row| row.try_get("port"))
        .collect::<Result<_, Error>>()?;

    let previous =
        sqlx::query("SELECT port FROM releases WHERE app_id = $1 ORDER BY version DESC LIMIT 1")
            .bind(app_id)
            .fetch_optional(db)
            .await?;
    if let Some(row) = previous {
        let port: i64 = row.try_get("port")?;
        if !taken.contains(&port) {
            return Ok(Some(port));
        }
    }

    Ok(AUTOMATIC_PORTS
        .into_iter()
        .find(|port| !taken.contains(port)))
}

/// Make `release_id` the release that should run, and ask for it to be started.
pub async fn activate_release(db: &Db, app_id: Uuid, release_id: Uuid) -> Result<(), Error> {
    sqlx::query(
        "UPDATE apps SET current_release_id = $2, desired = 'RUNNING', generation = generation + 1,
                status = 'PENDING', pid = NULL, restarts = 0, health = NULL, message = 'waiting for server',
                updated_at = $3
         WHERE id = $1",
    )
    .bind(app_id)
    .bind(release_id)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

/// Start, stop or restart an app the user owns. Bumping the generation makes
/// the agent replace the running process. Returns the number of apps changed.
pub async fn set_desired(
    db: &Db,
    app_id: Uuid,
    user_id: Uuid,
    desired: DesiredState,
) -> Result<u64, Error> {
    let result = match desired {
        DesiredState::Running => {
            sqlx::query(&format!(
                "UPDATE apps SET desired = 'RUNNING', generation = generation + 1, status = 'PENDING',
                        pid = NULL, restarts = 0, health = NULL, message = 'waiting for server', updated_at = $3
                 WHERE id = $1 AND {THEIRS} AND current_release_id IS NOT NULL"
            ))
            .bind(app_id)
            .bind(user_id)
            .bind(Utc::now())
            .execute(db)
            .await?
        }
        // An app with no server has nothing to stop it, so it is stopped here.
        DesiredState::Stopped => {
            sqlx::query(&format!(
                "UPDATE apps SET desired = 'STOPPED', generation = generation + 1, updated_at = $3,
                        status = CASE WHEN agent_id IS NULL THEN 'STOPPED' ELSE status END,
                        pid = CASE WHEN agent_id IS NULL THEN NULL ELSE pid END
                 WHERE id = $1 AND {THEIRS}"
            ))
            .bind(app_id)
            .bind(user_id)
            .bind(Utc::now())
            .execute(db)
            .await?
        }
    };
    Ok(result.rows_affected())
}

/// Replace the process of an app that is meant to be running, so that a
/// changed secret takes effect. Returns 0 when the app is stopped or has
/// never been deployed.
pub async fn restart_if_running(db: &Db, app_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query(
        "UPDATE apps SET generation = generation + 1, status = 'PENDING', pid = NULL, restarts = 0,
                health = NULL, message = 'waiting for server', updated_at = $2
         WHERE id = $1 AND desired = 'RUNNING' AND current_release_id IS NOT NULL",
    )
    .bind(app_id)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Store an agent's observation of one app. Reports about an older generation,
/// or about an app that is not assigned to this agent, are ignored.
pub async fn apply_report(db: &Db, agent_id: Uuid, report: &AppReport) -> Result<u64, Error> {
    let result = sqlx::query(
        "UPDATE apps SET status = $3, pid = $4, restarts = $5, health = $6, message = $7,
                reported_generation = $8, updated_at = $9, serving = $10, live_port = $11
         WHERE id = $1 AND agent_id = $2 AND generation = $8",
    )
    .bind(report.app_id)
    .bind(agent_id)
    .bind(report.status.as_str())
    .bind(report.pid)
    .bind(report.restarts)
    .bind(&report.health)
    .bind(&report.message)
    .bind(report.generation)
    .bind(Utc::now())
    .bind(report.serving)
    .bind(report.port)
    .execute(db)
    .await?;
    // The release that answers has run: built again some day, it must
    // not run its release command a second time.
    if result.rows_affected() > 0
        && report.status == shared::AppStatus::RUNNING
        && let Some(version) = report.serving
    {
        sqlx::query(
            "UPDATE releases SET released = 1
             WHERE app_id = $1 AND version = $2 AND released = 0",
        )
        .bind(report.app_id)
        .bind(version)
        .execute(db)
        .await?;
    }
    Ok(result.rows_affected())
}

/// Everything `agent_id` should be running or keeping stopped.
pub async fn specs_for_agent(db: &Db, agent_id: Uuid) -> Result<Vec<AppSpec>, Error> {
    super::instances::catch_up(db, agent_id).await?;
    // The apps this is the first server of, and then those it is another
    // server of: these run the release that has proved itself on the
    // first, under a generation of their own.
    let rows = sqlx::query(
        "SELECT a.id, a.name, a.generation, a.desired, 0 AS instance,
                r.id AS release_id, r.version, r.command, r.build, r.port, r.env,
                r.health_path, r.stop_timeout, r.runtime, r.release_command, r.static_dir,
                r.settings, r.released,
                CASE WHEN r.released = 0 THEN
                    (SELECT b.id FROM backups b WHERE b.id = r.backup_id)
                END AS backup_first, a.created_at AS made
         FROM apps a
         JOIN releases r ON r.id = a.current_release_id
         WHERE a.agent_id = $1 AND r.ready = 1
         UNION ALL
         SELECT a.id, a.name, i.generation, i.desired, 1 AS instance,
                r.id AS release_id, r.version, r.command, r.build, r.port, r.env,
                r.health_path, r.stop_timeout, r.runtime, NULL AS release_command, r.static_dir,
                r.settings, 1 AS released, NULL AS backup_first, a.created_at AS made
         FROM app_instances i
         JOIN apps a ON a.id = i.app_id
         JOIN releases r ON r.id = i.release_id
         WHERE i.agent_id = $1 AND r.ready = 1
         ORDER BY made ASC",
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;

    let mut specs: Vec<AppSpec> = rows
        .iter()
        .map(|row| {
            let env: String = row.try_get("env")?;
            let settings: String = row.try_get("settings")?;
            let mut config = ReleaseConfig {
                command: row.try_get("command")?,
                build: row.try_get("build")?,
                port: row.try_get("port")?,
                env: serde_json::from_str(&env).unwrap_or_default(),
                health_path: row.try_get("health_path")?,
                stop_timeout: row.try_get("stop_timeout")?,
                runtime: row.try_get("runtime")?,
                release_command: row.try_get("release_command")?,
                static_dir: row.try_get("static_dir")?,
                ..ReleaseConfig::default()
            };
            config.apply_settings(serde_json::from_str(&settings).unwrap_or_default());
            Ok(AppSpec {
                app_id: row.try_get("id")?,
                name: row.try_get("name")?,
                generation: row.try_get("generation")?,
                desired: parse_column(row.try_get("desired")?)?,
                release_id: row.try_get("release_id")?,
                release_version: row.try_get("version")?,
                config,
                domains: Vec::new(),
                mounts: Vec::new(),
                released: row.try_get("released")?,
                backup_first: row.try_get("backup_first")?,
                more_backups_first: Vec::new(),
                instance: row.try_get("instance")?,
                peers: Vec::new(),
                spread: false,
                registries: Vec::new(),
                others: Vec::new(),
                first: None,
                behind: false,
            })
        })
        .collect::<Result<_, Error>>()?;
    // An agent from before every server answered for an app's domains
    // is told what it was told then: it would not know what to do with
    // the rest.
    let answers = super::agents::lacks(db, agent_id, shared::knows::FAILOVER)
        .await?
        .is_none();
    for spec in &mut specs {
        if spec.instance && !answers {
            spec.config.jobs.clear();
            spec.spread = true;
            continue;
        }
        if spec.instance {
            // Its jobs are on the app's first server. Its domains are
            // answered for here as well, so that they go on working when
            // another of its servers is down: all but the automatic
            // address, which is the first server's by its name.
            spec.config.jobs.clear();
            spec.spread = true;
            let places = super::instances::places(db, spec.app_id).await?;
            spec.peers = places
                .iter()
                .filter(|place| place.agent_id != agent_id && place.serving)
                .map(super::instances::Place::reached)
                .collect();
            spec.others = places
                .iter()
                .filter(|place| place.agent_id != agent_id)
                .map(super::instances::Place::reached)
                .collect();
            spec.first = places.first().map(super::instances::Place::reached);
            spec.behind = places
                .iter()
                .any(|place| place.agent_id == agent_id && !place.serving);
            spec.domains = domains::list(db, spec.app_id)
                .await?
                .into_iter()
                .filter(|domain| !crate::address::is_automatic(domain))
                .collect();
            spec.mounts = mounts::for_host(db, spec.app_id).await?;
            continue;
        }
        let places = super::instances::places(db, spec.app_id).await?;
        spec.spread = places.len() > 1;
        spec.peers = places
            .iter()
            .filter(|place| place.agent_id != agent_id && place.serving)
            .filter(|place| answers || place.between.is_some())
            .map(super::instances::Place::reached)
            .collect();
        if answers {
            spec.others = places
                .iter()
                .filter(|place| place.agent_id != agent_id)
                .map(super::instances::Place::reached)
                .collect();
        }
        if !spec.released {
            spec.more_backups_first =
                crate::repo::releases::more_backups(db, spec.release_id).await?;
        }
        spec.domains = domains::list(db, spec.app_id).await?;
        spec.mounts = mounts::for_host(db, spec.app_id).await?;
    }
    Ok(specs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, releases, users};
    use shared::AppStatus;
    use std::collections::BTreeMap;

    fn config(port: i64) -> ReleaseConfig {
        ReleaseConfig {
            command: "node server.js".to_string(),
            build: Some("npm install".to_string()),
            port,
            env: BTreeMap::from([("KEY".to_string(), "value".to_string())]),
            ..ReleaseConfig::default()
        }
    }

    /// A user, a server and an app with one live release.
    async fn deployed(db: &Db, user: &str, app: &str, port: i64) -> (Uuid, Uuid, Uuid) {
        let user_id = match users::find_by_username(db, user).await.unwrap() {
            Some(existing) => existing.id,
            None => users::create(db, user, "hash", false).await.unwrap(),
        };
        let agent_id = match agents::find_by_name(db, "vps").await.unwrap() {
            Some(existing) => existing.id,
            None => agents::create(db, "vps", "key-hash").await.unwrap(),
        };
        let app_id = create(db, user_id, app, agent_id).await.unwrap();
        let (release_id, _) = releases::create(db, app_id, &config(port)).await.unwrap();
        releases::mark_ready(db, release_id, 10).await.unwrap();
        activate_release(db, app_id, release_id).await.unwrap();
        (user_id, agent_id, app_id)
    }

    #[tokio::test]
    async fn a_preview_runs_beside_its_app_with_the_apps_secrets() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "ada", "shop", 3000).await;
        crate::repo::secrets::set(&db, app_id, "API_KEY", b"sealed-1")
            .await
            .unwrap();
        crate::repo::secrets::set(&db, app_id, "TOKEN", b"sealed-2")
            .await
            .unwrap();

        assert_eq!(preview(&db, app_id, "pr-12").await.unwrap(), None);
        let name = shared::preview_name("shop", "pr-12");
        let id = create_preview(&db, user_id, &name, agent_id, app_id, "pr-12")
            .await
            .unwrap();
        assert_eq!(preview(&db, app_id, "pr-12").await.unwrap(), Some(id));
        assert_eq!(previews(&db, app_id).await.unwrap(), [id]);

        let info = get(&db, id, user_id).await.unwrap();
        assert_eq!(info.name, "shop-pr-12");
        assert_eq!(info.preview_of, Some(app_id));
        assert_eq!(info.preview.as_deref(), Some("pr-12"));
        assert_eq!(agent_of(&db, id, user_id).await.unwrap(), Some(agent_id));
        // The app itself is no preview.
        let own = get(&db, app_id, user_id).await.unwrap();
        assert_eq!((own.preview_of, own.preview), (None, None));

        // The secrets as they were when it was made, and its own from then on.
        assert_eq!(
            crate::repo::secrets::sealed_for_app(&db, id).await.unwrap(),
            [
                ("API_KEY".to_string(), b"sealed-1".to_vec()),
                ("TOKEN".to_string(), b"sealed-2".to_vec())
            ]
        );
        crate::repo::secrets::set(&db, app_id, "API_KEY", b"changed")
            .await
            .unwrap();
        assert_eq!(
            crate::repo::secrets::sealed_for_app(&db, id).await.unwrap()[0].1,
            b"sealed-1"
        );

        // One preview of a name for an app.
        assert!(
            create_preview(&db, user_id, "shop-pr-12b", agent_id, app_id, "pr-12")
                .await
                .is_err()
        );
        // And it is no app to be told about when it is down.
        let watched = crate::repo::alerts::watched(&db).await.unwrap();
        assert!(watched.iter().all(|app| app.id != id));
    }

    fn report(app_id: Uuid, generation: i64, status: AppStatus) -> AppReport {
        AppReport {
            app_id,
            generation,
            status,
            pid: Some(4242),
            restarts: 0,
            health: None,
            message: None,
            serving: None,
            port: None,
        }
    }

    #[tokio::test]
    async fn deploying_asks_the_agent_to_run_the_release() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "alice", "web", 3000).await;

        let app = get(&db, app_id, user_id).await.unwrap();
        assert_eq!(app.desired, DesiredState::Running);
        assert_eq!(app.status, AppStatus::PENDING);
        assert_eq!(app.release, Some(1));
        assert_eq!(app.port, Some(3000));
        assert_eq!(app.server.as_deref(), Some("vps"));

        let specs = specs_for_agent(&db, agent_id).await.unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].app_id, app_id);
        assert_eq!(specs[0].generation, 1);
        assert_eq!(specs[0].config.command, "node server.js");
        assert_eq!(specs[0].config.env["KEY"], "value");
    }

    #[tokio::test]
    async fn an_app_tells_what_its_release_was_made_from() {
        let db = connect_in_memory().await;
        let (user_id, _, app_id) = deployed(&db, "alice", "web", 3000).await;
        // A release from before fingerprints were recorded has none.
        assert_eq!(get(&db, app_id, user_id).await.unwrap().source, None);

        let mut next = config(3000);
        next.source = Some("abc123".to_string());
        let (release_id, _) = releases::create(&db, app_id, &next).await.unwrap();
        // Not until it is the one that runs.
        assert_eq!(get(&db, app_id, user_id).await.unwrap().source, None);
        releases::mark_ready(&db, release_id, 10).await.unwrap();
        activate_release(&db, app_id, release_id).await.unwrap();
        assert_eq!(
            get(&db, app_id, user_id).await.unwrap().source.as_deref(),
            Some("abc123")
        );
    }

    #[tokio::test]
    async fn apps_are_invisible_to_other_users() {
        let db = connect_in_memory().await;
        let (alice, _, app_id) = deployed(&db, "alice", "web", 3000).await;
        let bob = users::create(&db, "bob", "hash", false).await.unwrap();

        assert!(matches!(
            get(&db, app_id, bob).await,
            Err(Error::RowNotFound)
        ));
        assert!(list(&db, bob).await.unwrap().is_empty());
        assert_eq!(
            set_desired(&db, app_id, bob, DesiredState::Stopped)
                .await
                .unwrap(),
            0
        );
        assert_eq!(delete(&db, app_id, bob).await.unwrap(), 0);

        assert_eq!(
            get(&db, app_id, alice).await.unwrap().desired,
            DesiredState::Running
        );
    }

    #[tokio::test]
    async fn reports_apply_only_to_the_current_generation_and_owner_agent() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "alice", "web", 3000).await;

        assert_eq!(
            apply_report(&db, agent_id, &report(app_id, 1, AppStatus::RUNNING))
                .await
                .unwrap(),
            1
        );
        let app = get(&db, app_id, user_id).await.unwrap();
        assert_eq!(app.status, AppStatus::RUNNING);
        assert_eq!(app.pid, Some(4242));

        // A restart bumps the generation; a late report about the old process is dropped.
        set_desired(&db, app_id, user_id, DesiredState::Running)
            .await
            .unwrap();
        assert_eq!(
            apply_report(&db, agent_id, &report(app_id, 1, AppStatus::CRASHED))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            get(&db, app_id, user_id).await.unwrap().status,
            AppStatus::PENDING
        );

        // Another agent cannot report on this app.
        let other = agents::create(&db, "other", "other-hash").await.unwrap();
        assert_eq!(
            apply_report(&db, other, &report(app_id, 2, AppStatus::CRASHED))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn stopping_keeps_the_spec_so_the_agent_can_stop_the_process() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "alice", "web", 3000).await;

        set_desired(&db, app_id, user_id, DesiredState::Stopped)
            .await
            .unwrap();
        let specs = specs_for_agent(&db, agent_id).await.unwrap();
        assert_eq!(specs[0].desired, DesiredState::Stopped);
        assert_eq!(specs[0].generation, 2);
    }

    #[tokio::test]
    async fn chosen_ports_are_free_and_stay_with_the_app() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, first) = deployed(&db, "alice", "web", 10000).await;
        let (_, _, second) = deployed(&db, "alice", "api", 10001).await;

        // A redeploy keeps the port the app already has.
        assert_eq!(
            choose_port(&db, agent_id, first).await.unwrap(),
            Some(10000)
        );
        assert_eq!(
            choose_port(&db, agent_id, second).await.unwrap(),
            Some(10001)
        );

        // A new app gets the lowest port nobody holds.
        let third = create(&db, user_id, "worker", agent_id).await.unwrap();
        assert_eq!(
            choose_port(&db, agent_id, third).await.unwrap(),
            Some(10002)
        );
    }

    #[tokio::test]
    async fn an_app_still_uploading_its_first_release_holds_its_port() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, _) = deployed(&db, "alice", "web", 10000).await;

        // Two new apps deploy for the first time, one just after the other:
        // the first has a release recorded, with no archive yet.
        let one = create(&db, user_id, "one", agent_id).await.unwrap();
        let two = create(&db, user_id, "two", agent_id).await.unwrap();
        let port = choose_port(&db, agent_id, one).await.unwrap().unwrap();
        assert_eq!(port, 10001);
        releases::create(&db, one, &config(port)).await.unwrap();

        assert_eq!(choose_port(&db, agent_id, two).await.unwrap(), Some(10002));
    }

    #[tokio::test]
    async fn port_conflicts_are_per_server_and_ignore_stopped_apps() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, first) = deployed(&db, "alice", "web", 3000).await;
        let (_, _, second) = deployed(&db, "alice", "api", 4000).await;

        assert_eq!(
            port_conflict(&db, agent_id, 3000, second)
                .await
                .unwrap()
                .as_deref(),
            Some("web")
        );
        assert_eq!(
            port_conflict(&db, agent_id, 3000, first).await.unwrap(),
            None
        );
        assert_eq!(
            port_conflict(&db, agent_id, 5000, second).await.unwrap(),
            None
        );

        let other_server = agents::create(&db, "other", "other-hash").await.unwrap();
        assert_eq!(
            port_conflict(&db, other_server, 3000, second)
                .await
                .unwrap(),
            None
        );

        set_desired(&db, first, user_id, DesiredState::Stopped)
            .await
            .unwrap();
        assert_eq!(
            port_conflict(&db, agent_id, 3000, second).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn rollback_picks_the_previous_release_and_pruning_spares_the_current() {
        let db = connect_in_memory().await;
        let (user_id, _, app_id) = deployed(&db, "alice", "web", 3000).await;

        assert!(
            releases::rollback_target(&db, app_id, None)
                .await
                .unwrap()
                .is_none()
        );

        for _ in 0..3 {
            let (id, _) = releases::create(&db, app_id, &config(3000)).await.unwrap();
            releases::mark_ready(&db, id, 10).await.unwrap();
            activate_release(&db, app_id, id).await.unwrap();
        }
        assert_eq!(get(&db, app_id, user_id).await.unwrap().release, Some(4));

        let (target, version) = releases::rollback_target(&db, app_id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version, 3);
        activate_release(&db, app_id, target).await.unwrap();
        assert_eq!(get(&db, app_id, user_id).await.unwrap().release, Some(3));

        let (_, version) = releases::rollback_target(&db, app_id, Some(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version, 1);
        assert!(
            releases::rollback_target(&db, app_id, Some(99))
                .await
                .unwrap()
                .is_none()
        );

        // Keep two: the current release (v3) plus the newest other one (v4).
        let removed = releases::prune(&db, app_id, 2).await.unwrap();
        assert_eq!(removed.len(), 2);
        let left: Vec<i64> = releases::list(&db, app_id)
            .await
            .unwrap()
            .iter()
            .map(|r| r.version)
            .collect();
        assert_eq!(left, vec![4, 3]);
    }

    #[tokio::test]
    async fn deleting_a_server_orphans_its_apps_without_deleting_them() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "alice", "web", 3000).await;

        agents::delete(&db, agent_id).await.unwrap();
        let app = get(&db, app_id, user_id).await.unwrap();
        assert_eq!(app.server, None);
        assert!(!app.server_online);
        assert_eq!(agent_of(&db, app_id, user_id).await.unwrap(), None);
    }

    #[tokio::test]
    async fn domains_are_unique_across_apps_and_reach_the_agent() {
        let db = connect_in_memory().await;
        let (user_id, agent_id, web) = deployed(&db, "alice", "web", 3000).await;
        let (_, _, api) = deployed(&db, "bob", "api", 4000).await;

        assert!(domains::add(&db, web, "example.com").await.unwrap());
        assert!(domains::add(&db, web, "www.example.com").await.unwrap());
        // Taken, whether by the same app or someone else's.
        assert!(!domains::add(&db, web, "example.com").await.unwrap());
        assert!(!domains::add(&db, api, "example.com").await.unwrap());
        assert!(domains::belongs_to(&db, web, "example.com").await.unwrap());
        assert!(!domains::belongs_to(&db, api, "example.com").await.unwrap());

        let app = get(&db, web, user_id).await.unwrap();
        assert_eq!(app.domains, vec!["example.com", "www.example.com"]);
        let specs = specs_for_agent(&db, agent_id).await.unwrap();
        let spec = specs.iter().find(|s| s.app_id == web).unwrap();
        assert_eq!(spec.domains, vec!["example.com", "www.example.com"]);

        // Another app cannot remove it; deleting the app frees it.
        assert_eq!(domains::remove(&db, api, "example.com").await.unwrap(), 0);
        delete(&db, web, user_id).await.unwrap();
        assert!(domains::add(&db, api, "example.com").await.unwrap());
    }

    #[tokio::test]
    async fn secrets_are_stored_sealed_and_changing_one_restarts_a_running_app() {
        use crate::repo::secrets;
        use crate::vault::Vault;

        let db = connect_in_memory().await;
        let vault = Vault::for_tests();
        let (user_id, _, app_id) = deployed(&db, "alice", "web", 3000).await;

        secrets::set(&db, app_id, "API_KEY", &vault.seal("first"))
            .await
            .unwrap();
        secrets::set(&db, app_id, "API_KEY", &vault.seal("second"))
            .await
            .unwrap();
        secrets::set(&db, app_id, "DB_URL", &vault.seal("postgres://x"))
            .await
            .unwrap();

        let names: Vec<String> = secrets::list(&db, app_id)
            .await
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, vec!["API_KEY", "DB_URL"]);

        let sealed = secrets::sealed_for_app(&db, app_id).await.unwrap();
        assert_eq!(vault.unseal(&sealed[0].1).unwrap(), "second");
        assert!(!String::from_utf8_lossy(&sealed[1].1).contains("postgres"));

        // Running app: a new generation. Stopped app: left alone.
        assert_eq!(restart_if_running(&db, app_id).await.unwrap(), 1);
        assert_eq!(specs_generation(&db, app_id).await, 2);
        set_desired(&db, app_id, user_id, DesiredState::Stopped)
            .await
            .unwrap();
        assert_eq!(restart_if_running(&db, app_id).await.unwrap(), 0);

        assert_eq!(secrets::remove(&db, app_id, "API_KEY").await.unwrap(), 1);
        assert_eq!(secrets::remove(&db, app_id, "API_KEY").await.unwrap(), 0);
    }

    async fn specs_generation(db: &Db, app_id: Uuid) -> i64 {
        let row: (i64,) = sqlx::query_as("SELECT generation FROM apps WHERE id = $1")
            .bind(app_id)
            .fetch_one(db)
            .await
            .unwrap();
        row.0
    }

    /// Deploys and agents write at the same time, many of them. With the
    /// database on disk, as the server has it, none of them may fail
    /// because of the others, however slow the disk is.
    #[tokio::test]
    async fn releases_and_logs_can_be_written_concurrently() {
        use crate::repo::logs;
        use shared::LogLine;

        let dir = std::env::temp_dir().join(format!("merkebd-db-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::connect(&dir.join("merkeb.db")).await.unwrap();
        let (_, agent_id, app_id) = deployed(&db, "alice", "web", 3000).await;

        let mut tasks = Vec::new();
        for _ in 0..24 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                for _ in 0..5 {
                    releases::create(&db, app_id, &config(3000)).await.unwrap();
                }
            }));
        }
        for _ in 0..24 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                // A line for an unknown app first: it stores nothing, which
                // is the case that used to start the transaction as a reader.
                let lines = vec![
                    LogLine {
                        app_id: Uuid::new_v4(),
                        stream: "stdout".to_string(),
                        message: "ignored".to_string(),
                        at: None,
                    },
                    LogLine {
                        app_id,
                        stream: "stdout".to_string(),
                        message: "kept".to_string(),
                        at: None,
                    },
                ];
                for _ in 0..5 {
                    assert_eq!(logs::insert_batch(&db, agent_id, &lines).await.unwrap(), 1);
                    apply_report(&db, agent_id, &report(app_id, 1, AppStatus::RUNNING))
                        .await
                        .unwrap();
                }
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }

        // 1 from setup plus 24 x 5, each with its own version number.
        let versions: Vec<i64> = releases::list(&db, app_id)
            .await
            .unwrap()
            .iter()
            .map(|r| r.version)
            .collect();
        assert_eq!(versions.len(), 121);
        assert_eq!(versions.iter().max(), Some(&121));

        db.close().await;
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_release_that_ran_does_not_run_its_release_command_again() {
        use crate::repo::databases;
        use shared::database;
        let db = connect_in_memory().await;
        let (user_id, agent_id, app_id) = deployed(&db, "abebe", "shop", 3000).await;
        let config = ReleaseConfig {
            command: "node server.js".into(),
            port: 3000,
            release_command: Some("npx prisma migrate deploy".into()),
            ..ReleaseConfig::default()
        };
        let (release_id, version) = releases::create(&db, app_id, &config).await.unwrap();
        releases::mark_ready(&db, release_id, 10).await.unwrap();
        // It has a release command to run: a copy of the database first.
        assert_eq!(
            releases::about_to_run(&db, release_id).await.unwrap(),
            Some((version, "shop".to_string()))
        );
        let database_id = databases::create(&db, user_id, agent_id, "shopdb", b"sealed")
            .await
            .unwrap();
        let backup = databases::add_backup(
            &db,
            database_id,
            database::BEFORE_RELEASE,
            database::PENDING,
            0,
        )
        .await
        .unwrap();
        releases::set_backup(&db, release_id, backup).await.unwrap();
        // The app has a MySQL database as well: a copy of that one too.
        let second_id = databases::create_with(
            &db,
            user_id,
            agent_id,
            "shopdb_mysql",
            database::MYSQL,
            b"sealed",
        )
        .await
        .unwrap();
        let second = databases::add_backup(
            &db,
            second_id,
            database::BEFORE_RELEASE,
            database::PENDING,
            0,
        )
        .await
        .unwrap();
        releases::add_backup(&db, release_id, second).await.unwrap();
        activate_release(&db, app_id, release_id).await.unwrap();

        let spec = specs_for_agent(&db, agent_id).await.unwrap().remove(0);
        assert!(!spec.released);
        assert_eq!(spec.backup_first, Some(backup));
        assert_eq!(spec.more_backups_first, [second]);
        assert_eq!(
            databases::backup_progress(&db, agent_id, backup)
                .await
                .unwrap(),
            Some((database::PENDING.to_string(), None))
        );

        // The agent reports the release answering.
        let report = AppReport {
            app_id,
            generation: spec.generation,
            status: AppStatus::RUNNING,
            pid: Some(1),
            restarts: 0,
            health: None,
            message: None,
            serving: Some(version),
            port: Some(3000),
        };
        assert_eq!(apply_report(&db, agent_id, &report).await.unwrap(), 1);
        let spec = specs_for_agent(&db, agent_id).await.unwrap().remove(0);
        assert!(spec.released);
        assert_eq!(spec.backup_first, None);
        assert!(spec.more_backups_first.is_empty());
        assert_eq!(releases::about_to_run(&db, release_id).await.unwrap(), None);
    }
}
