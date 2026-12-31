use crate::db::Db;
use chrono::Utc;
use shared::{TeamApp, TeamDetail, TeamInfo, TeamMember};
use sqlx::{Error, Row};
use uuid::Uuid;

/// Create a team with `creator` as its first owner.
pub async fn create(db: &Db, name: &str, creator: Uuid) -> Result<Uuid, Error> {
    let id = Uuid::new_v4();
    let now = Utc::now();
    let mut tx = db.begin().await?;
    sqlx::query("INSERT INTO teams (id, name, created_at) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(name)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, role, added_at) VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(creator)
    .bind(shared::team::OWNER)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn find(db: &Db, name: &str) -> Result<Option<Uuid>, Error> {
    sqlx::query_scalar("SELECT id FROM teams WHERE name = $1")
        .bind(name)
        .fetch_optional(db)
        .await
}

/// What a user is in a team, if they are in it.
pub async fn role_of(db: &Db, team_id: Uuid, user_id: Uuid) -> Result<Option<String>, Error> {
    sqlx::query_scalar("SELECT role FROM team_members WHERE team_id = $1 AND user_id = $2")
        .bind(team_id)
        .bind(user_id)
        .fetch_optional(db)
        .await
}

/// Add a user to a team, or change what they are in it.
pub async fn set_member(db: &Db, team_id: Uuid, user_id: Uuid, role: &str) -> Result<(), Error> {
    sqlx::query(
        "INSERT INTO team_members (team_id, user_id, role, added_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT (team_id, user_id) DO UPDATE SET role = excluded.role",
    )
    .bind(team_id)
    .bind(user_id)
    .bind(role)
    .bind(Utc::now())
    .execute(db)
    .await?;
    Ok(())
}

/// Take a user out of a team. What is theirs leaves the team with them:
/// it would otherwise be in the hands of a team they are not in.
pub async fn remove_member(db: &Db, team_id: Uuid, user_id: Uuid) -> Result<u64, Error> {
    let mut tx = db.begin().await?;
    let removed = sqlx::query("DELETE FROM team_members WHERE team_id = $1 AND user_id = $2")
        .bind(team_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    for table in ["apps", "databases"] {
        sqlx::query(&format!(
            "UPDATE {table} SET team_id = NULL WHERE team_id = $1 AND user_id = $2"
        ))
        .bind(team_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(removed)
}

pub async fn count_owners(db: &Db, team_id: Uuid) -> Result<i64, Error> {
    sqlx::query_scalar("SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND role = $2")
        .bind(team_id)
        .bind(shared::team::OWNER)
        .fetch_one(db)
        .await
}

/// Delete a team. What was in it stays with its owners, and with them
/// alone.
pub async fn delete(db: &Db, team_id: Uuid) -> Result<(), Error> {
    let mut tx = db.begin().await?;
    for table in ["apps", "databases"] {
        sqlx::query(&format!(
            "UPDATE {table} SET team_id = NULL WHERE team_id = $1"
        ))
        .bind(team_id)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM teams WHERE id = $1")
        .bind(team_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// The teams a user is in.
pub async fn list_for(db: &Db, user_id: Uuid) -> Result<Vec<TeamInfo>, Error> {
    let rows = sqlx::query(
        "SELECT t.name, m.role,
                (SELECT COUNT(*) FROM team_members o WHERE o.team_id = t.id) AS members,
                (SELECT COUNT(*) FROM apps a WHERE a.team_id = t.id) AS apps
           FROM team_members m JOIN teams t ON t.id = m.team_id
          WHERE m.user_id = $1 ORDER BY t.name",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(TeamInfo {
                name: row.try_get("name")?,
                role: row.try_get("role")?,
                members: row.try_get("members")?,
                apps: row.try_get("apps")?,
            })
        })
        .collect()
}

/// A team as one of its members sees it.
pub async fn detail(db: &Db, team_id: Uuid, name: &str, role: &str) -> Result<TeamDetail, Error> {
    let members = sqlx::query(
        "SELECT u.username, m.role FROM team_members m JOIN users u ON u.id = m.user_id
          WHERE m.team_id = $1 ORDER BY u.username",
    )
    .bind(team_id)
    .fetch_all(db)
    .await?
    .iter()
    .map(|row| {
        Ok(TeamMember {
            username: row.try_get("username")?,
            role: row.try_get("role")?,
        })
    })
    .collect::<Result<_, Error>>()?;
    let apps = sqlx::query(
        "SELECT a.name, u.username FROM apps a JOIN users u ON u.id = a.user_id
          WHERE a.team_id = $1 ORDER BY a.name",
    )
    .bind(team_id)
    .fetch_all(db)
    .await?
    .iter()
    .map(|row| {
        Ok(TeamApp {
            name: row.try_get("name")?,
            owner: row.try_get("username")?,
        })
    })
    .collect::<Result<_, Error>>()?;
    let databases =
        sqlx::query_scalar("SELECT name FROM databases WHERE team_id = $1 ORDER BY name")
            .bind(team_id)
            .fetch_all(db)
            .await?;
    Ok(TeamDetail {
        name: name.to_string(),
        role: role.to_string(),
        members,
        apps,
        databases,
    })
}

/// The teams that would be left with members and no owner if a user went.
pub async fn only_owner_of(db: &Db, user_id: Uuid) -> Result<Vec<String>, Error> {
    sqlx::query_scalar(
        "SELECT t.name FROM teams t JOIN team_members m ON m.team_id = t.id
          WHERE m.user_id = $1 AND m.role = $2
            AND NOT EXISTS (SELECT 1 FROM team_members o
                             WHERE o.team_id = t.id AND o.role = $2 AND o.user_id <> $1)
            AND EXISTS (SELECT 1 FROM team_members o
                         WHERE o.team_id = t.id AND o.user_id <> $1)
          ORDER BY t.name",
    )
    .bind(user_id)
    .bind(shared::team::OWNER)
    .fetch_all(db)
    .await
}

/// Before a user is removed: the teams they are alone in go. In the
/// others, what was theirs stays, as their heir's.
pub async fn forget_user(db: &Db, user_id: Uuid) -> Result<(), Error> {
    let teams: Vec<Uuid> =
        sqlx::query_scalar("SELECT team_id FROM team_members WHERE user_id = $1")
            .bind(user_id)
            .fetch_all(db)
            .await?;
    for team_id in teams {
        let others: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM team_members WHERE team_id = $1 AND user_id <> $2",
        )
        .bind(team_id)
        .bind(user_id)
        .fetch_one(db)
        .await?;
        if others == 0 {
            delete(db, team_id).await?;
        }
    }
    Ok(())
}

/// The owner of an app and the team it is in.
pub async fn of_app(db: &Db, app_id: Uuid) -> Result<(Uuid, Option<Uuid>), Error> {
    let row = sqlx::query("SELECT user_id, team_id FROM apps WHERE id = $1")
        .bind(app_id)
        .fetch_one(db)
        .await?;
    Ok((row.try_get("user_id")?, row.try_get("team_id")?))
}

/// Put an app into a team, or take it out of the one it is in. The
/// databases it uses that are its owner's go with it; one that another
/// app of the team still uses stays.
pub async fn set_app_team(db: &Db, app_id: Uuid, team: Option<Uuid>) -> Result<(), Error> {
    let (owner, before) = of_app(db, app_id).await?;
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE apps SET team_id = $2 WHERE id = $1")
        .bind(app_id)
        .bind(team)
        .execute(&mut *tx)
        .await?;
    match team {
        Some(team) => {
            sqlx::query(
                "UPDATE databases SET team_id = $3 WHERE user_id = $2
                    AND id IN (SELECT database_id FROM database_apps WHERE app_id = $1)",
            )
            .bind(app_id)
            .bind(owner)
            .bind(team)
            .execute(&mut *tx)
            .await?;
        }
        None => {
            sqlx::query(
                "UPDATE databases SET team_id = NULL WHERE team_id = $3 AND user_id = $2
                    AND id IN (SELECT database_id FROM database_apps WHERE app_id = $1)
                    AND id NOT IN (SELECT l.database_id FROM database_apps l
                                     JOIN apps a ON a.id = l.app_id
                                    WHERE a.team_id = $3 AND a.id <> $1)",
            )
            .bind(app_id)
            .bind(owner)
            .bind(before)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await
}

/// What a user is to a database: its owner, or what they are in the team
/// it is in.
pub async fn role_for_database(
    db: &Db,
    database_id: Uuid,
    user_id: Uuid,
) -> Result<(Option<String>, Option<String>), Error> {
    let row = sqlx::query(
        "SELECT CASE WHEN d.user_id = $2 THEN 'owner'
                     ELSE (SELECT m.role FROM team_members m
                            WHERE m.team_id = d.team_id AND m.user_id = $2) END AS role,
                t.name AS team
           FROM databases d LEFT JOIN teams t ON t.id = d.team_id WHERE d.id = $1",
    )
    .bind(database_id)
    .bind(user_id)
    .fetch_one(db)
    .await?;
    Ok((row.try_get("role")?, row.try_get("team")?))
}

/// Give a database the team of an app it was made for.
pub async fn database_follows_app(db: &Db, database_id: Uuid, app_id: Uuid) -> Result<(), Error> {
    sqlx::query(
        "UPDATE databases SET team_id = (SELECT team_id FROM apps WHERE id = $2) WHERE id = $1",
    )
    .bind(database_id)
    .bind(app_id)
    .execute(db)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, alerts, apps, databases, users};
    use crate::routes::apps::{Need, permit};
    use shared::team::{DEVELOPER, OWNER, VIEWER};

    struct World {
        db: Db,
        ada: Uuid,
        bob: Uuid,
        eve: Uuid,
        agent: Uuid,
    }

    async fn world() -> World {
        let db = connect_in_memory().await;
        let ada = users::create(&db, "ada", "hash", false).await.unwrap();
        let bob = users::create(&db, "bob", "hash", false).await.unwrap();
        let eve = users::create(&db, "eve", "hash", false).await.unwrap();
        let agent = agents::create(&db, "vps", "key-hash").await.unwrap();
        World {
            db,
            ada,
            bob,
            eve,
            agent,
        }
    }

    async fn role(db: &Db, app: Uuid, user: Uuid) -> Option<String> {
        apps::get(db, app, user).await.ok().and_then(|app| app.role)
    }

    #[test]
    fn a_role_allows_what_it_is_for_and_no_more() {
        for (role, look, change, own) in [
            (Some(OWNER), true, true, true),
            (Some(DEVELOPER), true, true, false),
            (Some(VIEWER), true, false, false),
            (Some("admin"), false, false, false),
            (None, false, false, false),
        ] {
            assert_eq!(
                permit(role, Need::Look, "web", Some("core")).is_ok(),
                look,
                "{role:?}"
            );
            assert_eq!(
                permit(role, Need::Change, "web", Some("core")).is_ok(),
                change,
                "{role:?}"
            );
            assert_eq!(
                permit(role, Need::Own, "web", Some("core")).is_ok(),
                own,
                "{role:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_app_in_a_team_is_its_members_as_far_as_their_role_goes() {
        let w = world().await;
        let app = apps::create(&w.db, w.ada, "web", w.agent).await.unwrap();
        let other = apps::create(&w.db, w.ada, "private", w.agent)
            .await
            .unwrap();
        let data = databases::create_with(&w.db, w.ada, w.agent, "web_db", "postgres", b"x")
            .await
            .unwrap();
        databases::attach(&w.db, data, app).await.unwrap();
        let kept = databases::create_with(&w.db, w.ada, w.agent, "private_db", "postgres", b"x")
            .await
            .unwrap();
        databases::attach(&w.db, kept, other).await.unwrap();

        // Nobody but its owner has a part in it.
        assert_eq!(role(&w.db, app, w.ada).await.as_deref(), Some(OWNER));
        assert_eq!(role(&w.db, app, w.bob).await, None);
        assert!(apps::list(&w.db, w.bob).await.unwrap().is_empty());

        let team = create(&w.db, "core", w.ada).await.unwrap();
        assert_eq!(
            role_of(&w.db, team, w.ada).await.unwrap().as_deref(),
            Some(OWNER)
        );
        set_member(&w.db, team, w.bob, DEVELOPER).await.unwrap();
        set_member(&w.db, team, w.eve, VIEWER).await.unwrap();
        // In a team, and still nothing of Ada's is theirs: it was not put in.
        assert_eq!(role(&w.db, app, w.bob).await, None);

        set_app_team(&w.db, app, Some(team)).await.unwrap();
        assert_eq!(role(&w.db, app, w.ada).await.as_deref(), Some(OWNER));
        assert_eq!(role(&w.db, app, w.bob).await.as_deref(), Some(DEVELOPER));
        assert_eq!(role(&w.db, app, w.eve).await.as_deref(), Some(VIEWER));
        let seen = apps::get(&w.db, app, w.bob).await.unwrap();
        assert_eq!(seen.owner.as_deref(), Some("ada"));
        assert_eq!(seen.team.as_deref(), Some("core"));
        // The app that was not put in stays out of sight.
        assert_eq!(role(&w.db, other, w.bob).await, None);
        let listed = apps::list(&w.db, w.bob).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "web");

        // Its database went with it, the other one did not.
        assert!(
            databases::find(&w.db, w.bob, "web_db")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            databases::find(&w.db, w.bob, "private_db")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            role_for_database(&w.db, data, w.eve).await.unwrap(),
            (Some(VIEWER.to_string()), Some("core".to_string()))
        );
        let listed = databases::list(&w.db, w.bob).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].team.as_deref(), Some("core"));

        // The server it is on can be asked for by a member, and the app
        // can be stopped by one.
        assert_eq!(
            apps::agent_of(&w.db, app, w.bob).await.unwrap(),
            Some(w.agent)
        );
        assert!(apps::agent_of(&w.db, other, w.bob).await.is_err());
        assert_eq!(
            apps::set_desired(&w.db, other, w.bob, shared::DesiredState::Stopped)
                .await
                .unwrap(),
            0
        );

        // A role is changed by setting it again.
        set_member(&w.db, team, w.eve, OWNER).await.unwrap();
        assert_eq!(role(&w.db, app, w.eve).await.as_deref(), Some(OWNER));
        assert_eq!(count_owners(&w.db, team).await.unwrap(), 2);

        let all = list_for(&w.db, w.bob).await.unwrap();
        assert_eq!(
            all,
            [TeamInfo {
                name: "core".to_string(),
                role: DEVELOPER.to_string(),
                members: 3,
                apps: 1
            }]
        );
        let whole = detail(&w.db, team, "core", DEVELOPER).await.unwrap();
        assert_eq!(whole.members.len(), 3);
        assert_eq!(
            whole.apps,
            [TeamApp {
                name: "web".to_string(),
                owner: "ada".to_string()
            }]
        );
        assert_eq!(whole.databases, ["web_db"]);

        // Taken out again, it is Ada's alone, and so is its database.
        set_app_team(&w.db, app, None).await.unwrap();
        assert_eq!(role(&w.db, app, w.bob).await, None);
        assert!(
            databases::find(&w.db, w.bob, "web_db")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(role(&w.db, app, w.ada).await.as_deref(), Some(OWNER));
    }

    #[tokio::test]
    async fn a_database_two_apps_of_a_team_use_stays_until_the_last_leaves() {
        let w = world().await;
        let team = create(&w.db, "core", w.ada).await.unwrap();
        set_member(&w.db, team, w.bob, DEVELOPER).await.unwrap();
        let web = apps::create(&w.db, w.ada, "web", w.agent).await.unwrap();
        let worker = apps::create(&w.db, w.ada, "worker", w.agent).await.unwrap();
        let data = databases::create_with(&w.db, w.ada, w.agent, "shop", "postgres", b"x")
            .await
            .unwrap();
        databases::attach(&w.db, data, web).await.unwrap();
        databases::attach(&w.db, data, worker).await.unwrap();
        set_app_team(&w.db, web, Some(team)).await.unwrap();
        set_app_team(&w.db, worker, Some(team)).await.unwrap();

        set_app_team(&w.db, web, None).await.unwrap();
        assert!(
            databases::find(&w.db, w.bob, "shop")
                .await
                .unwrap()
                .is_some()
        );
        set_app_team(&w.db, worker, None).await.unwrap();
        assert!(
            databases::find(&w.db, w.bob, "shop")
                .await
                .unwrap()
                .is_none()
        );

        // One made for an app of a team is the team's from the start.
        set_app_team(&w.db, web, Some(team)).await.unwrap();
        let cache = databases::create_with(&w.db, w.bob, w.agent, "cache", "redis", b"x")
            .await
            .unwrap();
        databases::attach(&w.db, cache, web).await.unwrap();
        database_follows_app(&w.db, cache, web).await.unwrap();
        assert!(
            databases::find(&w.db, w.ada, "cache")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn who_leaves_a_team_takes_what_is_theirs_and_a_deleted_team_gives_all_back() {
        let w = world().await;
        let team = create(&w.db, "core", w.ada).await.unwrap();
        set_member(&w.db, team, w.bob, DEVELOPER).await.unwrap();
        let adas = apps::create(&w.db, w.ada, "web", w.agent).await.unwrap();
        let bobs = apps::create(&w.db, w.bob, "api", w.agent).await.unwrap();
        set_app_team(&w.db, adas, Some(team)).await.unwrap();
        set_app_team(&w.db, bobs, Some(team)).await.unwrap();
        assert_eq!(role(&w.db, bobs, w.ada).await.as_deref(), Some(OWNER));

        assert_eq!(remove_member(&w.db, team, w.bob).await.unwrap(), 1);
        assert_eq!(role(&w.db, adas, w.bob).await, None);
        // His app left with him: the team has no hold on it any more.
        assert_eq!(role(&w.db, bobs, w.ada).await, None);
        assert_eq!(role(&w.db, bobs, w.bob).await.as_deref(), Some(OWNER));
        assert_eq!(remove_member(&w.db, team, w.bob).await.unwrap(), 0);

        // Ada is the only owner, and with Eve in it the team needs one.
        assert!(only_owner_of(&w.db, w.ada).await.unwrap().is_empty());
        set_member(&w.db, team, w.eve, VIEWER).await.unwrap();
        assert_eq!(only_owner_of(&w.db, w.ada).await.unwrap(), ["core"]);
        assert!(only_owner_of(&w.db, w.eve).await.unwrap().is_empty());

        delete(&w.db, team).await.unwrap();
        assert_eq!(find(&w.db, "core").await.unwrap(), None);
        assert_eq!(role(&w.db, adas, w.eve).await, None);
        assert_eq!(role(&w.db, adas, w.ada).await.as_deref(), Some(OWNER));
        assert!(list_for(&w.db, w.ada).await.unwrap().is_empty());

        // A team somebody is alone in goes when they do.
        create(&w.db, "solo", w.eve).await.unwrap();
        let shared = create(&w.db, "pair", w.eve).await.unwrap();
        set_member(&w.db, shared, w.ada, OWNER).await.unwrap();
        forget_user(&w.db, w.eve).await.unwrap();
        assert_eq!(find(&w.db, "solo").await.unwrap(), None);
        assert!(find(&w.db, "pair").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_members_of_a_team_are_told_when_its_app_goes_down() {
        let w = world().await;
        let now = Utc::now();
        for (user, name) in [(w.ada, "a"), (w.bob, "b"), (w.eve, "e")] {
            alerts::add(
                &w.db,
                user,
                name,
                "webhook",
                "example.com",
                b"x",
                false,
                now,
            )
            .await
            .unwrap();
        }
        let app = apps::create(&w.db, w.ada, "web", w.agent).await.unwrap();
        assert_eq!(alerts::for_app(&w.db, w.ada, app).await.unwrap().len(), 1);
        let team = create(&w.db, "core", w.ada).await.unwrap();
        set_member(&w.db, team, w.bob, VIEWER).await.unwrap();
        set_app_team(&w.db, app, Some(team)).await.unwrap();
        // Ada and Bob, and not Eve, who is not in the team.
        assert_eq!(alerts::for_app(&w.db, w.ada, app).await.unwrap().len(), 2);
        assert_eq!(alerts::for_server(&w.db, w.agent).await.unwrap().len(), 2);
    }
}
