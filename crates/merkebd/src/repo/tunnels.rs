//! The way from an app's other servers to its database.
//!
//! A database answers on its own server only, the first server of the
//! apps that use it. Where such an app runs on other servers too, each
//! of them has a port on 127.0.0.1 that leads to the database, through
//! the port the servers already ask each other on.

use super::databases::{self, Stored};
use crate::db::Db;
use sqlx::Error;
use std::ops::RangeInclusive;
use uuid::Uuid;

/// Ports on a server that lead to databases on another. Apart from the
/// ports apps are given and from the ones databases listen on.
pub const PORTS: RangeInclusive<i64> = 20000..=20999;

/// A database another server reaches, and where.
pub struct Reached {
    pub database: Stored,
    /// The port on that other server.
    pub port: i64,
    /// Where the database's own server is found: where the control server
    /// saw it, or the address it was set up with. `None` when it is the
    /// machine of the control server itself, which a server finds where
    /// it finds the control server.
    pub to: Option<String>,
}

/// The apps of this server that it is not the first server of.
async fn apps_here(db: &Db, agent_id: Uuid) -> Result<Vec<Uuid>, Error> {
    let rows: Vec<(Uuid,)> =
        sqlx::query_as("SELECT app_id FROM app_instances WHERE agent_id = $1 ORDER BY added_at")
            .bind(agent_id)
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// The apps this server is the first of that run on others too.
async fn apps_shared(db: &Db, agent_id: Uuid) -> Result<Vec<Uuid>, Error> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT DISTINCT a.id FROM apps a JOIN app_instances i ON i.app_id = a.id
         WHERE a.agent_id = $1",
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// The databases another server of an app reaches from `agent_id`, each
/// with its port there. A database that is new to the server is given a
/// port, and one no app there uses any more gives its port back.
pub async fn reached_from(db: &Db, agent_id: Uuid) -> Result<Vec<Reached>, Error> {
    let mut wanted: Vec<Stored> = Vec::new();
    let mut ready: Vec<Uuid> = Vec::new();
    for app in apps_here(db, agent_id).await? {
        for stored in databases::of_app(db, app).await? {
            // One on this very server is reached as it always was.
            if stored.agent_id != agent_id && !wanted.iter().any(|w| w.id == stored.id) {
                if stored.status == shared::database::READY {
                    ready.push(stored.id);
                }
                wanted.push(stored);
            }
        }
    }
    let had: Vec<(Uuid, i64)> =
        sqlx::query_as("SELECT database_id, port FROM database_tunnels WHERE agent_id = $1")
            .bind(agent_id)
            .fetch_all(db)
            .await?;
    for (database, _) in &had {
        if !wanted.iter().any(|w| w.id == *database) {
            sqlx::query("DELETE FROM database_tunnels WHERE agent_id = $1 AND database_id = $2")
                .bind(agent_id)
                .bind(database)
                .execute(db)
                .await?;
        }
    }
    let mut taken: Vec<i64> = had
        .iter()
        .filter(|(database, _)| wanted.iter().any(|w| w.id == *database))
        .map(|(_, port)| *port)
        .collect();
    let mut reached = Vec::new();
    for stored in wanted {
        let port = match had.iter().find(|(database, _)| *database == stored.id) {
            Some((_, port)) => *port,
            None => {
                let Some(port) = PORTS.clone().find(|port| !taken.contains(port)) else {
                    eprintln!(
                        "No port is left on a server to reach the database '{}' through",
                        stored.name
                    );
                    continue;
                };
                // Two requests of one server at once: the first one's
                // port stands.
                sqlx::query(
                    "INSERT OR IGNORE INTO database_tunnels (database_id, agent_id, port)
                     VALUES ($1, $2, $3)",
                )
                .bind(stored.id)
                .bind(agent_id)
                .bind(port)
                .execute(db)
                .await?;
                let (port,): (i64,) = sqlx::query_as(
                    "SELECT port FROM database_tunnels WHERE database_id = $1 AND agent_id = $2",
                )
                .bind(stored.id)
                .bind(agent_id)
                .fetch_one(db)
                .await?;
                taken.push(port);
                port
            }
        };
        if !ready.contains(&stored.id) {
            continue;
        }
        let (seen, address): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT seen_from, address FROM agents WHERE id = $1")
                .bind(stored.agent_id)
                .fetch_one(db)
                .await?;
        reached.push(Reached {
            database: stored,
            port,
            to: seen.or(address),
        });
    }
    Ok(reached)
}

/// The port on `agent_id` that leads to a database on another server.
#[cfg(test)]
pub async fn port(db: &Db, database_id: Uuid, agent_id: Uuid) -> Result<Option<i64>, Error> {
    let row: Option<(i64,)> = sqlx::query_as(
        "SELECT port FROM database_tunnels WHERE database_id = $1 AND agent_id = $2",
    )
    .bind(database_id)
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(port,)| port))
}

/// The databases on `agent_id` that other servers reach: those of the
/// apps it is the first server of that run elsewhere too.
pub async fn opened_on(db: &Db, agent_id: Uuid) -> Result<Vec<Stored>, Error> {
    let mut opened: Vec<Stored> = Vec::new();
    for app in apps_shared(db, agent_id).await? {
        for stored in databases::ready_for_app(db, app).await? {
            if stored.agent_id == agent_id && !opened.iter().any(|o| o.id == stored.id) {
                opened.push(stored);
            }
        }
    }
    Ok(opened)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, instances, users};

    async fn database(db: &Db, user: Uuid, agent: Uuid, name: &str, app: Uuid) -> Uuid {
        let id = databases::create(db, user, agent, name, b"sealed")
            .await
            .unwrap();
        databases::set_status(db, id, shared::database::READY, None, Some(5432))
            .await
            .unwrap();
        databases::attach(db, id, app).await.unwrap();
        id
    }

    #[tokio::test]
    async fn another_server_of_an_app_is_given_a_port_to_its_database_and_keeps_it() {
        let db = connect_in_memory().await;
        let user = users::create(&db, "alice", "hash", true).await.unwrap();
        let first = agents::create(&db, "main", "k1").await.unwrap();
        let second = agents::create(&db, "second", "k2").await.unwrap();
        let web = apps::create(&db, user, "web", first).await.unwrap();
        let api = apps::create(&db, user, "api", first).await.unwrap();
        let web_db = database(&db, user, first, "web_db", web).await;
        let api_db = database(&db, user, first, "api_db", api).await;

        // An app on one server: nothing leads anywhere.
        assert!(reached_from(&db, second).await.unwrap().is_empty());
        assert!(opened_on(&db, first).await.unwrap().is_empty());

        instances::add(&db, web, second).await.unwrap();
        let reached = reached_from(&db, second).await.unwrap();
        assert_eq!(reached.len(), 1);
        assert_eq!(reached[0].database.id, web_db);
        assert_eq!(reached[0].port, *PORTS.start());
        assert_eq!(port(&db, web_db, second).await.unwrap(), Some(20000));
        // The first server opens that database and no other, and has no
        // port of its own to it.
        let opened = opened_on(&db, first).await.unwrap();
        assert_eq!(opened.iter().map(|o| o.id).collect::<Vec<_>>(), [web_db]);
        assert!(reached_from(&db, first).await.unwrap().is_empty());

        // A second database there takes the next port; the first keeps its own.
        instances::add(&db, api, second).await.unwrap();
        let reached = reached_from(&db, second).await.unwrap();
        let ports: Vec<(Uuid, i64)> = reached.iter().map(|r| (r.database.id, r.port)).collect();
        assert!(ports.contains(&(web_db, 20000)), "{ports:?}");
        assert!(ports.contains(&(api_db, 20001)), "{ports:?}");

        // A database that is not ready is not led to, and keeps its port.
        databases::set_status(&db, web_db, shared::database::CREATING, None, None)
            .await
            .unwrap();
        let reached = reached_from(&db, second).await.unwrap();
        assert_eq!(reached.len(), 1);
        assert_eq!(port(&db, web_db, second).await.unwrap(), Some(20000));

        // The app leaves the server: its port is free again.
        instances::remove(&db, web, second).await.unwrap();
        reached_from(&db, second).await.unwrap();
        assert_eq!(port(&db, web_db, second).await.unwrap(), None);
        assert_eq!(port(&db, api_db, second).await.unwrap(), Some(20001));
    }
}
