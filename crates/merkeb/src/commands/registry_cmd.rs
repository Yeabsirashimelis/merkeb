//! `merkeb registry`: log an app in at the registries its private images
//! come from.

use crate::api::ApiClient;
use crate::config;
use crate::output;
use anyhow::{Context, Result, bail};
use shared::{RegistryInfo, RegistryLogin};
use std::io::{Read, Write};

/// The host as logins are kept under, or why it is not one.
fn host_of(text: &str) -> Result<String> {
    shared::registry_host(text).with_context(|| {
        format!(
            "`{text}` is not the name of a registry. Give its host, as in `ghcr.io` or `registry.example.com:5000`."
        )
    })
}

/// `merkeb registry login HOST`: the password is asked for, read from
/// standard input with `--password-stdin`, or taken from
/// `MERKEB_REGISTRY_PASSWORD`, so that it is in no shell history.
pub async fn login(host: String, username: Option<String>, password_stdin: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;
    let host = host_of(&host)?;

    let username = match username {
        Some(username) => username.trim().to_string(),
        None => {
            print!("Username at {host}: ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            answer.trim().to_string()
        }
    };
    if username.is_empty() {
        bail!("A username is needed. Give it with `--username`.");
    }
    let password = if password_stdin {
        let mut all = String::new();
        std::io::stdin()
            .read_to_string(&mut all)
            .context("Could not read the password from standard input")?;
        all.trim_end_matches(['\r', '\n']).to_string()
    } else {
        match std::env::var("MERKEB_REGISTRY_PASSWORD") {
            Ok(password) => password,
            Err(_) => rpassword::prompt_password(format!(
                "Password or access token of {username} at {host}: "
            ))
            .context("Could not read the password. Use `--password-stdin` instead.")?,
        }
    };
    if password.is_empty() {
        bail!("Nothing entered.");
    }

    let _: Vec<RegistryInfo> = client
        .put(
            &format!("/apps/{app_id}/registries/{host}"),
            &RegistryLogin { username, password },
        )
        .await?;
    output::success(&format!(
        "Logged in at {host} (kept encrypted on the server)."
    ));
    output::hint("The next `merkeb deploy` fetches the app's private images from there.");
    Ok(())
}

/// The lines of `merkeb registry list`.
fn table(logins: &[RegistryInfo]) -> Vec<String> {
    let width = |of: fn(&RegistryInfo) -> &str, title: &str| {
        logins
            .iter()
            .map(|login| of(login).len())
            .chain([title.len()])
            .max()
            .unwrap_or(0)
    };
    let host = width(|login| &login.host, "REGISTRY");
    let user = width(|login| &login.username, "USERNAME");
    let mut lines = vec![
        format!("  {:<host$}  {:<user$}  SINCE", "REGISTRY", "USERNAME")
            .trim_end()
            .to_string(),
    ];
    for login in logins {
        lines.push(format!(
            "  {:<host$}  {:<user$}  {}",
            login.host,
            login.username,
            login
                .updated_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
        ));
    }
    lines
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;
    let logins: Vec<RegistryInfo> = client.get(&format!("/apps/{app_id}/registries")).await?;
    if logins.is_empty() {
        output::info("This app is logged in at no registry.");
        output::hint(
            "A Dockerfile that starts from a private image needs `merkeb registry login <host>`.",
        );
        return Ok(());
    }
    for line in table(&logins) {
        println!("{line}");
    }
    output::hint("Passwords are never shown. Log in again to change one.");
    Ok(())
}

pub async fn logout(host: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app_id = config::load_config()?.require_id()?;
    let host = host_of(&host)?;
    client
        .delete(&format!("/apps/{app_id}/registries/{host}"))
        .await?;
    output::success(&format!("Logged out at {host}."));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_are_listed_in_columns_without_their_passwords() {
        let at = chrono::Utc::now();
        let login = |host: &str, username: &str| RegistryInfo {
            host: host.to_string(),
            username: username.to_string(),
            updated_at: at,
        };
        let since = at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert_eq!(
            table(&[
                login("ghcr.io", "ada"),
                login("registry.example.com:5000", "deploy-bot")
            ]),
            [
                "  REGISTRY                   USERNAME    SINCE".to_string(),
                format!("  ghcr.io                    ada         {since}"),
                format!("  registry.example.com:5000  deploy-bot  {since}"),
            ]
        );
    }

    #[test]
    fn a_registry_is_named_by_its_host() {
        assert_eq!(host_of("GHCR.io").unwrap(), "ghcr.io");
        assert_eq!(host_of("https://index.docker.io/").unwrap(), "docker.io");
        let said = host_of("ghcr.io/team/image").unwrap_err().to_string();
        assert!(said.contains("is not the name of a registry"), "{said}");
    }
}
