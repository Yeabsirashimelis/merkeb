//! `merkeb alerts …` — where you are told when an app or a server goes down.

use crate::api::ApiClient;
use crate::{auth, output};
use anyhow::{Context, Result, bail};
use shared::{AlertInfo, NewAlert};

/// What an alert is for, as the list says it.
fn scope(alert: &AlertInfo) -> &'static str {
    if alert.everything {
        "everybody's apps"
    } else {
        "your apps"
    }
}

/// The lines of the list.
fn table(alerts: &[AlertInfo]) -> Vec<String> {
    let width = |of: &dyn Fn(&AlertInfo) -> usize, least: usize| {
        alerts.iter().map(of).max().unwrap_or(0).max(least)
    };
    let name = width(&|alert| alert.name.len(), 4);
    let kind = width(&|alert| alert.kind.len(), 4);
    let host = width(&|alert| alert.host.len(), 5);
    let mut lines = vec![format!(
        "  {:<name$}  {:<kind$}  {:<host$}  {:<16}  LAST MESSAGE (UTC)",
        "NAME", "KIND", "WHERE", "FOR"
    )];
    for alert in alerts {
        lines.push(format!(
            "  {:<name$}  {:<kind$}  {:<host$}  {:<16}  {}",
            alert.name,
            alert.kind,
            alert.host,
            scope(alert),
            alert
                .last_ok
                .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "never".to_string())
        ));
        if let Some(why) = &alert.last_error {
            let waiting = match alert.waiting {
                0 => String::new(),
                1 => " One message is still being tried.".to_string(),
                more => format!(" {more} messages are still being tried."),
            };
            lines.push(format!(
                "  {:<name$}  The last one did not arrive: {why}{waiting}",
                ""
            ));
        }
    }
    lines
}

pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let alerts: Vec<AlertInfo> = client.get("/alerts").await?;
    if alerts.is_empty() {
        output::info("You are not told when an app or a server goes down.");
        output::hint(
            "Add a webhook of Slack, Discord or Telegram, an ntfy topic, or any address that takes a POST:",
        );
        output::hint("  merkeb alerts add <address>");
        return Ok(());
    }
    for line in table(&alerts) {
        println!("{line}");
    }
    Ok(())
}

pub async fn add(
    url: Option<String>,
    name: Option<String>,
    format: Option<String>,
    everything: bool,
) -> Result<()> {
    let client = ApiClient::from_login()?;
    // Whoever has the address can post there, so it need not be typed
    // where the shell keeps it.
    let url = match url.or_else(|| std::env::var("MERKEB_ALERT_URL").ok()) {
        Some(url) => url,
        None => auth::read_password(None, "Address of the webhook (not shown): ")
            .context("Pass the address as an argument or in MERKEB_ALERT_URL.")?,
    };
    if url.trim().is_empty() {
        bail!("No address was given.");
    }
    let added: AlertInfo = client
        .post(
            "/alerts",
            &NewAlert {
                name,
                url: url.trim().to_string(),
                format,
                everything,
            },
        )
        .await?;
    output::success(&format!(
        "Alert '{}' added: a test message arrived at {} ({}).",
        added.name, added.host, added.kind
    ));
    output::hint(&format!(
        "It is told when one of {} goes down, did not start after a deploy, keeps being restarted, or is back, when one of its scheduled jobs fails, and when a server it runs on goes offline.",
        scope(&added)
    ));
    output::hint(&format!(
        "`merkeb alerts test {0}` sends another test message; `merkeb alerts remove {0}` ends it.",
        added.name
    ));
    Ok(())
}

pub async fn test(name: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let names = match name {
        Some(name) => vec![name],
        None => {
            let alerts: Vec<AlertInfo> = client.get("/alerts").await?;
            if alerts.is_empty() {
                bail!("You have no alerts. Add one with `merkeb alerts add <address>`.");
            }
            alerts.into_iter().map(|alert| alert.name).collect()
        }
    };
    let mut refused = 0;
    for name in &names {
        match client
            .post_empty::<serde_json::Value>(&format!("/alerts/{name}/test"))
            .await
        {
            Ok(_) => output::success(&format!("A test message was sent to '{name}'.")),
            Err(e) => {
                refused += 1;
                output::warn(&format!("'{name}': {e:#}"));
            }
        }
    }
    if refused > 0 {
        bail!(
            "{refused} of {} alert{} did not take the test message.",
            names.len(),
            if names.len() == 1 { "" } else { "s" }
        );
    }
    Ok(())
}

pub async fn remove(name: String) -> Result<()> {
    let client = ApiClient::from_login()?;
    client.delete(&format!("/alerts/{name}")).await?;
    output::success(&format!("Alert '{name}' removed."));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(name: &str, kind: &str, host: &str) -> AlertInfo {
        AlertInfo {
            name: name.to_string(),
            kind: kind.to_string(),
            host: host.to_string(),
            everything: false,
            created_at: "2030-01-01T00:00:00Z".parse().unwrap(),
            last_ok: Some("2030-01-02T03:04:05Z".parse().unwrap()),
            last_error: None,
            waiting: 0,
        }
    }

    #[test]
    fn the_list_shows_where_each_goes_and_never_its_address() {
        let mut second = alert("ops", "json", "hooks.example.com");
        second.everything = true;
        second.last_ok = None;
        second.last_error = Some("hooks.example.com answered 500.".to_string());
        second.waiting = 2;
        let lines = table(&[alert("discord", "discord", "discord.com"), second]);
        assert_eq!(
            lines,
            [
                "  NAME     KIND     WHERE              FOR               LAST MESSAGE (UTC)",
                "  discord  discord  discord.com        your apps         2030-01-02 03:04",
                "  ops      json     hooks.example.com  everybody's apps  never",
                "           The last one did not arrive: hooks.example.com answered 500. 2 messages are still being tried.",
            ]
        );
    }
}
