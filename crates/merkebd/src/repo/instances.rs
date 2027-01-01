//! An app on more servers than its first. See `0024_instances.sql`.

use super::parse_column;
use crate::db::Db;
use chrono::Utc;
use shared::{AgentStatus, AppReport, AppStatus, DesiredState, InstanceInfo};
use sqlx::{Error, Row};
use uuid::Uuid;

/// The servers an app runs on besides its first, by name, oldest first.
pub async fn servers(db: &Db, app_id: Uuid) -> Result<Vec<(Uuid, String)>, Error> {
    sqlx::query_as(
        "SELECT ag.id, ag.name FROM app_instances i JOIN agents ag ON ag.id = i.agent_id
         WHERE i.app_id = $1 ORDER BY i.added_at ASC, ag.name ASC",
    )
    .bind(app_id)
    .fetch_all(db)
    .await
}

pub async fn add(db: &Db, app_id: Uuid, agent_id: Uuid) -> Result<u64, Error> {
    let now = Utc::now();
    let result = sqlx::query(
        "INSERT INTO app_instances (app_id, agent_id, added_at, updated_at)
         VALUES ($1, $2, $3, $3) ON CONFLICT DO NOTHING",
    )
    .bind(app_id)
    .bind(agent_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

pub async fn remove(db: &Db, app_id: Uuid, agent_id: Uuid) -> Result<u64, Error> {
    let result = sqlx::query("DELETE FROM app_instances WHERE app_id = $1 AND agent_id = $2")
        .bind(app_id)
        .bind(agent_id)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// What the other servers of an app say about it.
pub async fn list(db: &Db, app_id: Uuid) -> Result<Vec<InstanceInfo>, Error> {
    let rows = sqlx::query(
        "SELECT ag.name, ag.status AS server_status, i.status, i.message, i.health,
                i.restarts, i.serving, i.updated_at, i.desired
         FROM app_instances i JOIN agents ag ON ag.id = i.agent_id
         WHERE i.app_id = $1 ORDER BY i.added_at ASC, ag.name ASC",
    )
    .bind(app_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(InstanceInfo {
                server: row.try_get("name")?,
                online: parse_column::<AgentStatus>(row.try_get("server_status")?)?
                    == AgentStatus::ONLINE,
                status: parse_column(row.try_get("status")?)?,
                message: row.try_get("message")?,
                health: row.try_get("health")?,
                restarts: row.try_get("restarts")?,
                serving: row.try_get("serving")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .collect()
}

/// Bring the instances of the apps on `agent_id` up to their apps, as far
/// as they may go: to the app's release once it has run on the first
/// server, and to whether the app is meant to run at once.
///
/// An instance starts again only when something changed for it, so its
/// generation is its own.
pub async fn catch_up(db: &Db, agent_id: Uuid) -> Result<(), Error> {
    let now = Utc::now();
    // The release moved, or the app was restarted, stopped or started,
    // and the release it is on has run.
    sqlx::query(
        "UPDATE app_instances SET
            release_id = (SELECT a.current_release_id FROM apps a WHERE a.id = app_instances.app_id),
            follows = (SELECT a.generation FROM apps a WHERE a.id = app_instances.app_id),
            desired = (SELECT a.desired FROM apps a WHERE a.id = app_instances.app_id),
            generation = generation + 1, status = 'PENDING', message = NULL, updated_at = $2
         WHERE agent_id = $1 AND EXISTS (
            SELECT 1 FROM apps a JOIN releases r ON r.id = a.current_release_id
            WHERE a.id = app_instances.app_id AND r.ready = 1 AND r.released = 1
              AND (app_instances.release_id IS NOT a.current_release_id
                   OR app_instances.follows != a.generation
                   OR app_instances.desired != a.desired))",
    )
    .bind(agent_id)
    .bind(now)
    .execute(db)
    .await?;
    // Stopped or started while a release is still on its way: that much
    // is followed, on the release the instance has.
    sqlx::query(
        "UPDATE app_instances SET
            desired = (SELECT a.desired FROM apps a WHERE a.id = app_instances.app_id),
            generation = generation + 1, status = 'PENDING', message = NULL, updated_at = $2
         WHERE agent_id = $1 AND EXISTS (
            SELECT 1 FROM apps a
            WHERE a.id = app_instances.app_id AND app_instances.desired != a.desired)",
    )
    .bind(agent_id)
    .bind(now)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether a server that is up has yet to hear that this app's release
/// has proved itself, or that the app was restarted, stopped or started.
pub async fn behind(db: &Db, app_id: Uuid) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM app_instances i
         JOIN agents ag ON ag.id = i.agent_id
         JOIN apps a ON a.id = i.app_id
         JOIN releases r ON r.id = a.current_release_id
         WHERE i.app_id = $1 AND ag.status = $2 AND r.ready = 1 AND r.released = 1
           AND (i.release_id IS NOT a.current_release_id
                OR i.follows != a.generation OR i.desired != a.desired)",
    )
    .bind(app_id)
    .bind(AgentStatus::ONLINE.as_str())
    .fetch_one(db)
    .await?;
    Ok(row.0 > 0)
}

/// What an agent said about an app it is not the first server of.
pub async fn apply_report(db: &Db, agent_id: Uuid, report: &AppReport) -> Result<u64, Error> {
    let result = sqlx::query(
        "UPDATE app_instances SET status = $3, pid = $4, restarts = $5, health = $6,
                message = $7, serving = $8, live_port = $9, updated_at = $10
         WHERE app_id = $1 AND agent_id = $2 AND generation = $11",
    )
    .bind(report.app_id)
    .bind(agent_id)
    .bind(report.status.as_str())
    .bind(report.pid)
    .bind(report.restarts)
    .bind(&report.health)
    .bind(&report.message)
    .bind(report.serving)
    .bind(report.port)
    .bind(Utc::now())
    .bind(report.generation)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Where the first server of an app sends requests besides to itself:
/// the other servers that run the release it serves, are up and can be
/// reached.
///
/// The release it serves, and not the one deployed last: after a deploy
/// that failed, and while one is on its way, every server still answers
/// with the release before. While the first server serves nothing at
/// all, the others are all there is.
pub async fn peers(db: &Db, app_id: Uuid) -> Result<Vec<String>, Error> {
    let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT ag.seen_from, ag.address
         FROM app_instances i
         JOIN agents ag ON ag.id = i.agent_id
         JOIN apps a ON a.id = i.app_id
         WHERE i.app_id = $1 AND i.status = $2 AND i.desired = $3 AND ag.status = $4
           AND (a.serving IS NULL OR i.serving = a.serving)
         ORDER BY i.added_at ASC, ag.name ASC",
    )
    .bind(app_id)
    .bind(AppStatus::RUNNING.as_str())
    .bind(DesiredState::Running.as_str())
    .bind(AgentStatus::ONLINE.as_str())
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(seen, address)| seen.or(address))
        .collect())
}

/// One server of an app.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub agent_id: Uuid,
    pub name: String,
    /// Where the other servers reach it.
    pub between: Option<String>,
    /// Where the internet reaches it.
    pub public: Option<String>,
    /// Whether it answers for the app now, with the release the app's
    /// servers agree on.
    pub serving: bool,
}

impl Place {
    /// Where another server of the app asks for this one. One on the
    /// machine of the control server has no address it is seen at: the
    /// others find it where they find the control server.
    pub fn reached(&self) -> String {
        self.between
            .clone()
            .unwrap_or_else(|| shared::CONTROL_MACHINE.to_string())
    }
}

/// Every server of an app, the first one first.
///
/// Each of them answers for the app's domains, so a domain that leads to
/// all of them goes on working when one is down, the first included. A
/// server counts as serving while it runs the release the first one
/// serves; while the first serves nothing, the others do with what they
/// have.
pub async fn places(db: &Db, app_id: Uuid) -> Result<Vec<Place>, Error> {
    type Row = (Uuid, String, Option<String>, Option<String>, bool);
    let first: Option<Row> = sqlx::query_as(
        "SELECT ag.id, ag.name, ag.seen_from, ag.address,
                (a.serving IS NOT NULL AND a.desired = $2 AND ag.status = $3)
         FROM apps a JOIN agents ag ON ag.id = a.agent_id
         WHERE a.id = $1",
    )
    .bind(app_id)
    .bind(DesiredState::Running.as_str())
    .bind(AgentStatus::ONLINE.as_str())
    .fetch_optional(db)
    .await?;
    let others: Vec<Row> = sqlx::query_as(
        "SELECT ag.id, ag.name, ag.seen_from, ag.address,
                (i.status = $2 AND i.desired = $3 AND ag.status = $4
                 AND (a.serving IS NULL OR i.serving = a.serving))
         FROM app_instances i
         JOIN agents ag ON ag.id = i.agent_id
         JOIN apps a ON a.id = i.app_id
         WHERE i.app_id = $1
         ORDER BY i.added_at ASC, ag.name ASC",
    )
    .bind(app_id)
    .bind(AppStatus::RUNNING.as_str())
    .bind(DesiredState::Running.as_str())
    .bind(AgentStatus::ONLINE.as_str())
    .fetch_all(db)
    .await?;
    Ok(first
        .into_iter()
        .chain(others)
        .map(|(agent_id, name, seen, address, serving)| Place {
            agent_id,
            name,
            between: seen.or_else(|| address.clone()),
            public: address,
            serving,
        })
        .collect())
}

/// Whether this agent runs anything that other servers have a part in,
/// as the first server or as another: it then needs to prove who it is.
pub async fn takes_part(db: &Db, agent_id: Uuid) -> Result<bool, Error> {
    let row: (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM app_instances i JOIN apps a ON a.id = i.app_id
         WHERE i.agent_id = $1 OR a.agent_id = $1",
    )
    .bind(agent_id)
    .fetch_one(db)
    .await?;
    Ok(row.0 > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, logs, metrics, releases, users};
    use shared::{AppSpec, ReleaseConfig};

    struct World {
        db: Db,
        user: Uuid,
        first: Uuid,
        second: Uuid,
        app: Uuid,
    }

    fn config(command: &str) -> ReleaseConfig {
        ReleaseConfig {
            command: command.to_string(),
            release_command: Some("migrate".to_string()),
            jobs: vec![shared::JobSpec {
                name: "nightly".to_string(),
                schedule: "0 3 * * *".to_string(),
                command: "clean".to_string(),
                timeout: None,
                timezone: None,
            }],
            ..ReleaseConfig::default()
        }
    }

    /// Upload a release and make it the app's.
    async fn deploy(w: &World, command: &str) -> Uuid {
        let (release, _) = releases::create(&w.db, w.app, &config(command))
            .await
            .unwrap();
        releases::mark_ready(&w.db, release, 10).await.unwrap();
        apps::activate_release(&w.db, w.app, release).await.unwrap();
        release
    }

    /// What a server is told to run of this app, if anything.
    async fn told(w: &World, agent: Uuid) -> Option<AppSpec> {
        apps::specs_for_agent(&w.db, agent)
            .await
            .unwrap()
            .into_iter()
            .find(|spec| spec.app_id == w.app)
    }

    /// The server says the app runs, on what it was last told.
    async fn runs(w: &World, agent: Uuid) -> u64 {
        let spec = told(w, agent).await.unwrap();
        let report = AppReport {
            app_id: w.app,
            generation: spec.generation,
            status: AppStatus::RUNNING,
            pid: Some(1),
            restarts: 0,
            health: None,
            message: None,
            serving: Some(spec.release_version),
            port: Some(20001),
        };
        match apps::apply_report(&w.db, agent, &report).await.unwrap() {
            0 => apply_report(&w.db, agent, &report).await.unwrap(),
            own => own,
        }
    }

    async fn world() -> World {
        let db = connect_in_memory().await;
        let user = users::create(&db, "ada", "hash", true).await.unwrap();
        let first = agents::create(&db, "main", "key-1").await.unwrap();
        let second = agents::create(&db, "second", "key-2").await.unwrap();
        for (agent, from) in [(first, None), (second, Some("10.0.0.7".to_string()))] {
            agents::touch(&db, agent).await.unwrap();
            agents::set_seen_from(&db, agent, from).await.unwrap();
        }
        // Both run the agent of this release.
        sqlx::query("UPDATE agents SET knows = $1")
            .bind(shared::knows::ALL.join(","))
            .execute(&db)
            .await
            .unwrap();
        let app = apps::create(&db, user, "web", first).await.unwrap();
        World {
            db,
            user,
            first,
            second,
            app,
        }
    }

    #[tokio::test]
    async fn a_release_reaches_the_other_servers_once_it_has_run_on_the_first() {
        let w = world().await;
        deploy(&w, "v1").await;
        assert_eq!(add(&w.db, w.app, w.second).await.unwrap(), 1);
        assert_eq!(add(&w.db, w.app, w.second).await.unwrap(), 0);
        assert_eq!(
            servers(&w.db, w.app).await.unwrap(),
            [(w.second, "second".to_string())]
        );

        // Not before the first server has run it.
        assert!(told(&w, w.second).await.is_none());
        assert!(!behind(&w.db, w.app).await.unwrap());
        let first = told(&w, w.first).await.unwrap();
        assert!(first.spread && !first.instance && first.peers.is_empty());
        assert_eq!(first.config.release_command.as_deref(), Some("migrate"));
        assert_eq!(first.config.jobs.len(), 1);

        assert_eq!(runs(&w, w.first).await, 1);
        assert!(behind(&w.db, w.app).await.unwrap());
        let other = told(&w, w.second).await.unwrap();
        assert!(!behind(&w.db, w.app).await.unwrap());
        assert!(other.instance && other.spread);
        assert_eq!(other.config.command, "v1");
        // Its release command and its jobs are the first server's.
        assert_eq!(other.config.release_command, None);
        assert!(other.config.jobs.is_empty());
        assert!(other.released && other.domains.is_empty());
        // Asked again, nothing moved: it does not start again for nothing.
        assert_eq!(
            told(&w, w.second).await.unwrap().generation,
            other.generation
        );

        // Requests go there once it says it runs, and not before.
        assert!(peers(&w.db, w.app).await.unwrap().is_empty());
        assert_eq!(runs(&w, w.second).await, 1);
        assert_eq!(peers(&w.db, w.app).await.unwrap(), ["10.0.0.7"]);
        assert_eq!(told(&w, w.first).await.unwrap().peers, ["10.0.0.7"]);
        let seen = apps::get(&w.db, w.app, w.user).await.unwrap();
        assert_eq!(seen.instances.len(), 1);
        assert_eq!(seen.instances[0].server, "second");
        assert_eq!(seen.instances[0].status, AppStatus::RUNNING);
        assert_eq!(seen.instances[0].serving, Some(1));
        assert!(seen.instances[0].online);

        // A second release: the other server stays on the first one, and
        // keeps taking requests, until the new one has run on the first.
        deploy(&w, "v2").await;
        assert_eq!(told(&w, w.first).await.unwrap().config.command, "v2");
        let waiting = told(&w, w.second).await.unwrap();
        assert_eq!(waiting.config.command, "v1");
        assert_eq!(waiting.generation, other.generation);
        // The first server is on the new release now; the other one is
        // still on the old, so the two are not mixed behind one address
        // for longer than it takes the other to follow.
        assert_eq!(runs(&w, w.first).await, 1);
        let moved = told(&w, w.second).await.unwrap();
        assert_eq!(moved.config.command, "v2");
        assert!(moved.generation > waiting.generation);
        assert!(peers(&w.db, w.app).await.unwrap().is_empty());
        assert_eq!(runs(&w, w.second).await, 1);
        assert_eq!(peers(&w.db, w.app).await.unwrap(), ["10.0.0.7"]);

        // A release that never runs on the first server never leaves it,
        // and the other server goes on taking requests with the one before.
        deploy(&w, "broken").await;
        assert_eq!(told(&w, w.second).await.unwrap().config.command, "v2");
        assert_eq!(peers(&w.db, w.app).await.unwrap(), ["10.0.0.7"]);
        assert_eq!(told(&w, w.first).await.unwrap().peers, ["10.0.0.7"]);
        assert_eq!(
            told(&w, w.second).await.unwrap().generation,
            moved.generation
        );
        // And what the other server runs is not thrown away meanwhile.
        let pruned = releases::prune(&w.db, w.app, 1).await.unwrap();
        assert_eq!(pruned.len(), 1, "only the first release goes");
        assert_eq!(told(&w, w.second).await.unwrap().config.command, "v2");
    }

    #[tokio::test]
    async fn every_server_of_an_app_answers_for_its_domains_and_knows_the_others() {
        let w = world().await;
        deploy(&w, "v1").await;
        add(&w.db, w.app, w.second).await.unwrap();
        for domain in ["shop.example.com", "web.10.0.0.1.sslip.io"] {
            assert!(
                crate::repo::domains::add(&w.db, w.app, domain)
                    .await
                    .unwrap()
            );
        }
        assert_eq!(runs(&w, w.first).await, 1);

        // The other server has the app's own domains, not the automatic
        // address, which is the first server's by its name. Until it runs
        // the release itself, the first answers what arrives there.
        // The first server is on the control server's machine, which
        // has no address of it: the other finds it where it asks for
        // its work.
        let other = told(&w, w.second).await.unwrap();
        assert_eq!(other.domains, ["shop.example.com"]);
        assert_eq!(other.peers, ["control"]);
        assert_eq!(other.others, ["control"]);
        assert_eq!(other.first.as_deref(), Some("control"));
        assert!(other.behind);
        assert_eq!(runs(&w, w.second).await, 1);
        let other = told(&w, w.second).await.unwrap();
        assert!(!other.behind);
        assert_eq!(other.peers, ["control"]);
        // Seen from somewhere, it is named by that.
        agents::set_seen_from(&w.db, w.first, Some("10.0.0.1".to_string()))
            .await
            .unwrap();
        let other = told(&w, w.second).await.unwrap();
        assert_eq!(other.peers, ["10.0.0.1"]);
        assert_eq!(other.first.as_deref(), Some("10.0.0.1"));

        let first = told(&w, w.first).await.unwrap();
        assert_eq!(first.domains, ["shop.example.com", "web.10.0.0.1.sslip.io"]);
        assert_eq!(first.peers, ["10.0.0.7"]);
        assert_eq!(first.others, ["10.0.0.7"]);
        assert_eq!((first.first.as_deref(), first.behind), (None, false));
        let all = places(&w.db, w.app).await.unwrap();
        assert_eq!(
            all.iter()
                .map(|place| (place.name.as_str(), place.between.as_deref(), place.serving))
                .collect::<Vec<_>>(),
            [
                ("main", Some("10.0.0.1"), true),
                ("second", Some("10.0.0.7"), true)
            ]
        );

        // A new release: the other server is behind until it follows.
        deploy(&w, "v2").await;
        told(&w, w.first).await.unwrap();
        assert_eq!(runs(&w, w.first).await, 1);
        let moving = told(&w, w.second).await.unwrap();
        assert!(moving.behind);
        assert_eq!(moving.peers, ["10.0.0.1"]);
        assert_eq!(runs(&w, w.second).await, 1);
        assert!(!told(&w, w.second).await.unwrap().behind);

        // The first server is gone: the other answers alone, and still
        // knows where a certificate authority's question may belong.
        sqlx::query("UPDATE agents SET status = 'OFFLINE' WHERE id = $1")
            .bind(w.first)
            .execute(&w.db)
            .await
            .unwrap();
        let alone = told(&w, w.second).await.unwrap();
        assert!(alone.peers.is_empty());
        assert_eq!(alone.others, ["10.0.0.1"]);
        assert_eq!(alone.domains, ["shop.example.com"]);
        assert!(!alone.behind);

        // A server whose agent is from before all this is told what it
        // was told then.
        sqlx::query("UPDATE agents SET knows = '' WHERE id = $1")
            .bind(w.second)
            .execute(&w.db)
            .await
            .unwrap();
        let old = told(&w, w.second).await.unwrap();
        assert!(old.instance && old.spread);
        assert!(old.domains.is_empty() && old.peers.is_empty() && old.others.is_empty());
        assert_eq!((old.first.as_deref(), old.behind), (None, false));

        // An app on one server is told of nobody.
        remove(&w.db, w.app, w.second).await.unwrap();
        sqlx::query("UPDATE agents SET status = 'ONLINE' WHERE id = $1")
            .bind(w.first)
            .execute(&w.db)
            .await
            .unwrap();
        let single = told(&w, w.first).await.unwrap();
        assert!(!single.spread && single.others.is_empty() && single.peers.is_empty());
    }

    #[tokio::test]
    async fn stopping_restarting_and_leaving_reach_the_other_servers() {
        let w = world().await;
        deploy(&w, "v1").await;
        add(&w.db, w.app, w.second).await.unwrap();
        runs(&w, w.first).await;
        let started = told(&w, w.second).await.unwrap();
        runs(&w, w.second).await;

        apps::set_desired(&w.db, w.app, w.user, DesiredState::Stopped)
            .await
            .unwrap();
        let stopped = told(&w, w.second).await.unwrap();
        assert_eq!(stopped.desired, DesiredState::Stopped);
        assert!(stopped.generation > started.generation);
        // What it said before the stop is not taken for an answer to it.
        assert!(peers(&w.db, w.app).await.unwrap().is_empty());

        apps::set_desired(&w.db, w.app, w.user, DesiredState::Running)
            .await
            .unwrap();
        let again = told(&w, w.second).await.unwrap();
        assert_eq!(again.desired, DesiredState::Running);
        assert!(again.generation > stopped.generation);
        runs(&w, w.first).await;
        runs(&w, w.second).await;
        assert_eq!(peers(&w.db, w.app).await.unwrap(), ["10.0.0.7"]);

        // A server without a proxy cannot take part, and neither can one
        // whose agent is from before apps could be on several.
        let why = agents::cannot_share(&w.db, w.second)
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("The server 'second' has no proxy"), "{why}");
        let mut report = shared::AgentReport {
            proxy: true,
            ..Default::default()
        };
        agents::update_info(&w.db, w.second, &report).await.unwrap();
        let why = agents::cannot_share(&w.db, w.second)
            .await
            .unwrap()
            .unwrap();
        assert!(why.contains("runs an older merkeb"), "{why}");
        report.shares = true;
        agents::update_info(&w.db, w.second, &report).await.unwrap();
        assert_eq!(agents::cannot_share(&w.db, w.second).await.unwrap(), None);

        // A server that went away gets no requests.
        sqlx::query("UPDATE agents SET status = 'OFFLINE' WHERE id = $1")
            .bind(w.second)
            .execute(&w.db)
            .await
            .unwrap();
        assert!(peers(&w.db, w.app).await.unwrap().is_empty());
        assert!(!list(&w.db, w.app).await.unwrap()[0].online);
        agents::touch(&w.db, w.second).await.unwrap();

        // Taken off the server, the app is not its to run, to log or to
        // fetch any more.
        let release = told(&w, w.second).await.unwrap().release_id;
        assert_eq!(
            releases::app_for_agent(&w.db, release, w.second)
                .await
                .unwrap(),
            Some(w.app)
        );
        assert_eq!(remove(&w.db, w.app, w.second).await.unwrap(), 1);
        assert!(told(&w, w.second).await.is_none());
        assert_eq!(
            releases::app_for_agent(&w.db, release, w.second)
                .await
                .unwrap(),
            None
        );
        assert!(!takes_part(&w.db, w.second).await.unwrap());
        assert!(!takes_part(&w.db, w.first).await.unwrap());
        let alone = told(&w, w.first).await.unwrap();
        assert!(!alone.spread && alone.peers.is_empty());
    }

    #[tokio::test]
    async fn what_each_server_says_and_uses_is_kept_apart_and_counted_together() {
        let w = world().await;
        deploy(&w, "v1").await;
        let line = |message: &str| shared::LogLine {
            app_id: w.app,
            stream: "stdout".to_string(),
            message: message.to_string(),
            at: None,
        };
        // A stranger's lines and readings are dropped.
        assert_eq!(
            logs::insert_batch(&w.db, w.second, &[line("x")])
                .await
                .unwrap(),
            0
        );
        // On one server a line does not say which.
        logs::insert_batch(&w.db, w.first, &[line("alone")])
            .await
            .unwrap();

        add(&w.db, w.app, w.second).await.unwrap();
        assert!(takes_part(&w.db, w.first).await.unwrap());
        assert!(takes_part(&w.db, w.second).await.unwrap());
        logs::insert_batch(&w.db, w.first, &[line("from the first")])
            .await
            .unwrap();
        logs::insert_batch(&w.db, w.second, &[line("from the other")])
            .await
            .unwrap();
        let lines = logs::recent(&w.db, w.app, 10).await.unwrap();
        let said: Vec<(&str, Option<&str>)> = lines
            .iter()
            .map(|entry| (entry.message.as_str(), entry.server.as_deref()))
            .collect();
        assert_eq!(
            said,
            [
                ("alone", None),
                ("from the first", Some("main")),
                ("from the other", Some("second"))
            ]
        );

        let at = Utc::now();
        let usage = |cpu: f64, memory: i64| shared::AppUsage {
            app_id: w.app,
            cpu: Some(cpu),
            memory,
        };
        metrics::record(&w.db, w.first, &usage(10.0, 100), at)
            .await
            .unwrap();
        metrics::record(&w.db, w.first, &usage(30.0, 80), at)
            .await
            .unwrap();
        metrics::record(&w.db, w.second, &usage(5.0, 50), at)
            .await
            .unwrap();
        let points = metrics::list(&w.db, w.app, at - chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(points.len(), 1);
        // The highest of each server in the minute, and the two together.
        assert_eq!(points[0].cpu, Some(35.0));
        assert_eq!(points[0].memory, 150);
    }
}
