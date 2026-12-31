//! `merkeb team …` — work on the same apps with other accounts.

use crate::api::ApiClient;
use crate::{config, output, project};
use anyhow::{Context, Result, bail};
use shared::{AppInfo, CreateTeam, SetMember, SetTeam, TeamDetail, TeamInfo};
use uuid::Uuid;

/// What a server from before teams answers.
fn explain_old_server(error: anyhow::Error) -> anyhow::Error {
    if crate::api::is_not_found(&error) && !format!("{error:#}").contains("No team named") {
        return anyhow::anyhow!(
            "This server runs an older merkeb that has no teams yet. Upgrade it with `merkeb server upgrade user@host`."
        );
    }
    error
}

fn print(team: &TeamDetail) {
    output::info(&format!("{} (you are {})", team.name, article(&team.role)));
    let width = team
        .members
        .iter()
        .map(|member| member.username.len())
        .max()
        .unwrap_or(4)
        .max(6);
    println!("  {:<width$}  ROLE", "MEMBER");
    for member in &team.members {
        println!("  {:<width$}  {}", member.username, member.role);
    }
    println!();
    if team.apps.is_empty() {
        output::hint(
            "No apps yet. `merkeb team share <team>` in a project's directory puts its apps in.",
        );
    } else {
        let width = team
            .apps
            .iter()
            .map(|app| app.name.len())
            .max()
            .unwrap_or(3)
            .max(3);
        println!("  {:<width$}  OWNER", "APP");
        for app in &team.apps {
            println!("  {:<width$}  {}", app.name, app.owner);
        }
    }
    if !team.databases.is_empty() {
        println!();
        println!("  Databases: {}", team.databases.join(", "));
    }
}

fn article(role: &str) -> String {
    match role {
        "owner" => "an owner".to_string(),
        other => format!("a {other}"),
    }
}

/// `merkeb team create <name>`
pub async fn create(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let team: TeamDetail = client
        .post("/teams", &CreateTeam { name })
        .await
        .map_err(explain_old_server)?;
    output::success(&format!("Team '{}' created. You are its owner.", team.name));
    output::hint(&format!(
        "Add people with `merkeb team add {} <user>`, and put a project's apps in with `merkeb team share {}` in its directory.",
        team.name, team.name
    ));
    Ok(())
}

/// `merkeb team list`
pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let teams: Vec<TeamInfo> = client.get("/teams").await.map_err(explain_old_server)?;
    if teams.is_empty() {
        output::info("You are in no team.");
        output::hint("`merkeb team create <name>` makes one.");
        return Ok(());
    }
    let width = teams
        .iter()
        .map(|team| team.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "  {:<width$}  {:<10} {:<8} APPS",
        "TEAM", "YOU ARE", "MEMBERS"
    );
    for team in teams {
        println!(
            "  {:<width$}  {:<10} {:<8} {}",
            team.name, team.role, team.members, team.apps
        );
    }
    Ok(())
}

/// `merkeb team show <name>`
pub async fn show(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let team: TeamDetail = client
        .get(&format!("/teams/{name}"))
        .await
        .map_err(explain_old_server)?;
    print(&team);
    Ok(())
}

/// `merkeb team add <team> <user> [--role developer]`
pub async fn add(team: String, user: String, role: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let detail: TeamDetail = client
        .put(
            &format!("/teams/{team}/members/{user}"),
            &SetMember { role },
        )
        .await
        .map_err(explain_old_server)?;
    let now = detail
        .members
        .iter()
        .find(|member| member.username == user)
        .map(|member| member.role.clone())
        .unwrap_or_default();
    output::success(&format!(
        "'{user}' is {} of the team '{team}'.",
        article(&now)
    ));
    output::hint(match now.as_str() {
        "viewer" => {
            "A viewer sees the team's apps, their logs and what they use, and changes nothing."
        }
        "developer" => {
            "A developer also deploys, restarts, rolls back, and sets secrets and domains."
        }
        _ => "An owner also deletes apps and databases, and says who is in the team.",
    });
    Ok(())
}

/// `merkeb team remove <team> <user>`
pub async fn remove(team: String, user: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    client
        .delete(&format!("/teams/{team}/members/{user}"))
        .await
        .map_err(explain_old_server)?;
    output::success(&format!("'{user}' is no longer in the team '{team}'."));
    output::hint("What was theirs left the team with them.");
    Ok(())
}

/// `merkeb team delete <name>`
pub async fn delete(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    client
        .delete(&format!("/teams/{name}"))
        .await
        .map_err(explain_old_server)?;
    output::success(&format!("Team '{name}' deleted."));
    output::hint("Its apps and databases keep running, and are their owners' alone again.");
    Ok(())
}

/// The apps the project in this directory runs as, with their names.
fn apps_here() -> Result<Vec<(String, Uuid)>> {
    let root = std::env::current_dir()?;
    let mut apps = Vec::new();
    match project::load(&root)? {
        Some(project) => {
            for service in project.names() {
                let config = config::load_config_in(&project.dir(&root, &service))
                    .with_context(|| format!("The service '{service}' has no merkeb.toml"))?;
                apps.push((config.name.clone(), config.require_id()?));
            }
        }
        None => {
            let config = config::load_config()?;
            apps.push((config.name.clone(), config.require_id()?));
        }
    }
    Ok(apps)
}

/// `merkeb team share <team>` — put the apps of this project into a team.
pub async fn share(team: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let apps = apps_here()?;
    for (name, id) in &apps {
        let _: AppInfo = client
            .put(
                &format!("/apps/{id}/team"),
                &SetTeam {
                    team: Some(team.clone()),
                },
            )
            .await
            .map_err(explain_old_server)
            .with_context(|| format!("'{name}' was not put into the team"))?;
    }
    let names: Vec<&str> = apps.iter().map(|(name, _)| name.as_str()).collect();
    output::success(&format!(
        "{} {} in the team '{team}', with the databases {} and {} previews.",
        names.join(", "),
        if names.len() == 1 { "is" } else { "are" },
        if names.len() == 1 {
            "it uses"
        } else {
            "they use"
        },
        if names.len() == 1 { "its" } else { "their" },
    ));
    output::hint(
        "Its members work with them from their own copy of the project: merkeb.toml says which app a directory is.",
    );
    Ok(())
}

/// `merkeb team unshare` — take the apps of this project out of their team.
pub async fn unshare() -> Result<()> {
    let client = ApiClient::from_login()?;
    let apps = apps_here()?;
    let mut taken = Vec::new();
    for (name, id) in &apps {
        let app: AppInfo = client.get(&format!("/apps/{id}")).await?;
        if app.team.is_none() {
            continue;
        }
        let _: AppInfo = client
            .delete_json(&format!("/apps/{id}/team"))
            .await
            .map_err(explain_old_server)
            .with_context(|| format!("'{name}' was not taken out of its team"))?;
        taken.push(name.as_str());
    }
    if taken.is_empty() {
        bail!("Nothing here is in a team.");
    }
    output::success(&format!(
        "{} {} in no team any more, and {} alone.",
        taken.join(", "),
        if taken.len() == 1 { "is" } else { "are" },
        if taken.len() == 1 {
            "its owner's"
        } else {
            "their owners'"
        },
    ));
    Ok(())
}
