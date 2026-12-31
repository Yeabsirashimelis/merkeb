//! Previews: a project deployed a second time, beside the apps it runs
//! as, to look at a change before it is merged.

use crate::api::ApiClient;
use crate::commands::deploy::public_url;
use crate::{config, output, project};
use anyhow::{Result, bail};
use shared::AppInfo;
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use uuid::Uuid;

/// The apps the project in this directory runs as, by what its
/// `merkeb.toml` files name. `None` outside a project.
fn apps_here() -> Result<Option<Vec<Uuid>>> {
    let root = std::env::current_dir()?;
    if let Some(project) = project::load(&root)? {
        return Ok(Some(
            project
                .names()
                .iter()
                .filter_map(|service| config::load_config_in(&project.dir(&root, service)).ok())
                .filter_map(|config| config.id)
                .collect(),
        ));
    }
    if config::config_exists() {
        return Ok(Some(config::load_config()?.id.into_iter().collect()));
    }
    Ok(None)
}

/// The previews of the project here, or all of them outside a project.
async fn previews(client: &ApiClient) -> Result<Vec<AppInfo>> {
    let all: Vec<AppInfo> = client.get("/apps").await?;
    let of = apps_here()?;
    Ok(all
        .into_iter()
        .filter(|app| match (&of, app.preview_of) {
            (Some(of), Some(parent)) => of.contains(&parent),
            (None, Some(_)) => true,
            (_, None) => false,
        })
        .collect())
}

fn state(app: &AppInfo) -> String {
    match &app.message {
        Some(message) if app.status != shared::AppStatus::RUNNING => {
            format!("{} ({message})", app.status.as_str().to_lowercase())
        }
        _ => app.status.as_str().to_lowercase(),
    }
}

/// `merkeb preview list`
pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let found = previews(&client).await?;
    if found.is_empty() {
        output::info("There are no previews.");
        output::hint(
            "`merkeb deploy --preview <name>` makes one, and `merkeb github --previews` one for every pull request.",
        );
        return Ok(());
    }
    let mut by_label: BTreeMap<String, Vec<&AppInfo>> = BTreeMap::new();
    for app in &found {
        by_label
            .entry(app.preview.clone().unwrap_or_default())
            .or_default()
            .push(app);
    }
    for (label, apps) in by_label {
        output::info(&format!(
            "{label}, made {}",
            apps[0].created_at.format("%Y-%m-%d %H:%M UTC")
        ));
        for app in apps {
            let address = public_url(app).unwrap_or_else(|| match app.port {
                Some(port) => format!("port {port}"),
                None => "not deployed".to_string(),
            });
            output::hint(&format!("{:<28} {:<10} {address}", app.name, state(app)));
        }
    }
    Ok(())
}

/// `merkeb preview delete <name>`
pub async fn delete(label: String, yes: bool) -> Result<()> {
    let label = label.trim().to_string();
    let client = ApiClient::from_login()?;
    if apps_here()?.is_none() {
        bail!(
            "Run this in the project the preview is of: outside one, it could be the preview of any."
        );
    }
    let found: Vec<AppInfo> = previews(&client)
        .await?
        .into_iter()
        .filter(|app| app.preview.as_deref() == Some(label.as_str()))
        .collect();
    if found.is_empty() {
        output::info(&format!(
            "There is no preview '{label}': nothing to delete."
        ));
        return Ok(());
    }
    let names: Vec<&str> = found.iter().map(|app| app.name.as_str()).collect();
    if !yes {
        print!(
            "Delete the preview '{label}' ({}), with its releases, logs and the databases made for it? [y/N] ",
            names.join(", ")
        );
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
            output::info("Nothing deleted.");
            return Ok(());
        }
    }
    for app in &found {
        client.delete(&format!("/apps/{}", app.id)).await?;
    }
    output::success(&format!(
        "The preview '{label}' is deleted ({}), with the databases made for it.",
        names.join(", ")
    ));
    Ok(())
}

/// Say where the previews of this run are, and write the same where a
/// workflow asked for it (`MERKEB_PREVIEW_SUMMARY`), to put under the
/// pull request.
pub async fn report(client: &ApiClient, label: &str, of: &[Uuid]) -> Result<()> {
    let all: Vec<AppInfo> = client.get("/apps").await?;
    let found: Vec<&AppInfo> = all
        .iter()
        .filter(|app| {
            app.preview.as_deref() == Some(label)
                && app.preview_of.is_some_and(|parent| of.contains(&parent))
        })
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    let mut text = format!("**Preview `{label}`**, deployed by merkeb\n\n");
    for app in &found {
        let line = match (public_url(app), app.status == shared::AppStatus::RUNNING) {
            (Some(url), true) => format!("- {}: {url}\n", app.name),
            (None, true) => format!(
                "- {}: running on port {}, without an address\n",
                app.name,
                app.port.unwrap_or(0)
            ),
            (_, false) => format!("- {}: {}\n", app.name, state(app)),
        };
        text.push_str(&line);
    }
    text.push_str("\nIt is deleted when the pull request is closed.\n");
    if let Some(path) = std::env::var_os("MERKEB_PREVIEW_SUMMARY").filter(|path| !path.is_empty()) {
        std::fs::write(&path, &text)?;
    }
    println!();
    output::info(&format!("Preview '{label}':"));
    for app in &found {
        let address = public_url(app).unwrap_or_else(|| format!("port {}", app.port.unwrap_or(0)));
        output::hint(&format!("{:<28} {:<10} {address}", app.name, state(app)));
    }
    output::hint(&format!(
        "`merkeb preview delete {label}` removes it, with the databases made for it."
    ));
    Ok(())
}
