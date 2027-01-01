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
            "Add a webhook of Slack, Discord, Microsoft Teams or Telegram, an ntfy topic, or any address that takes a POST:",
        );
        output::hint("  merkeb alerts add <address>");
        output::hint("Or be told by email:");
        output::hint(
            "  merkeb alerts add --email you@example.com --smtp smtp.example.com --smtp-user you@example.com",
        );
        return Ok(());
    }
    for line in table(&alerts) {
        println!("{line}");
    }
    Ok(())
}

/// Where to send email to, and through which mail server.
#[derive(Default)]
pub struct Mail {
    pub to: Vec<String>,
    /// `host` or `host:port`.
    pub server: Option<String>,
    pub user: Option<String>,
    pub from: Option<String>,
}

/// The address of a mail server as the control server takes it:
/// `smtps://user:password@host?to=…`. Port 465 is spoken to encrypted
/// from the first byte; any other port begins plain and turns encrypted
/// before anything is said.
pub fn mail_address(mail: &Mail, password: Option<&str>) -> Result<String> {
    let Some(server) = mail
        .server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        bail!(
            "Say which mail server sends the email: --smtp smtp.example.com. Your mail provider names it, with the user and password to log in with."
        );
    };
    if mail.to.is_empty() {
        bail!("Say who the email is for: --email you@example.com");
    }
    // An IPv6 address is written in brackets, and has colons of its own.
    let split = match server.starts_with('[') {
        true => server
            .rsplit_once("]:")
            .map(|(host, port)| (&server[..host.len() + 1], port)),
        false => server.rsplit_once(':'),
    };
    let (host, port) = match split {
        Some((host, port)) => match port.parse::<u16>() {
            Ok(port) => (host, Some(port)),
            Err(_) => bail!("'{port}' is not a port: --smtp smtp.example.com:587"),
        },
        None => (server, None),
    };
    let scheme = match port {
        None | Some(465) => "smtps",
        Some(_) => "smtp",
    };
    let mut url = reqwest::Url::parse(&format!("{scheme}://{host}"))
        .map_err(|_| anyhow::anyhow!("'{host}' is not the name of a mail server."))?;
    if let Some(port) = port {
        let _ = url.set_port(Some(port));
    }
    if let Some(user) = mail.user.as_deref().filter(|user| !user.is_empty()) {
        let _ = url.set_username(user);
        let _ = url.set_password(password);
    }
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("to", &mail.to.join(","));
        if let Some(from) = mail.from.as_deref().filter(|from| !from.is_empty()) {
            query.append_pair("from", from);
        }
    }
    Ok(url.to_string())
}

pub async fn add(
    url: Option<String>,
    name: Option<String>,
    format: Option<String>,
    mail: Mail,
    everything: bool,
) -> Result<()> {
    let client = ApiClient::from_login()?;
    let by_mail = !mail.to.is_empty() || mail.server.is_some();
    if by_mail && url.is_some() {
        bail!("Give an address, or --email with --smtp, not both: they are two alerts.");
    }
    let url = if by_mail {
        let password = match mail.user.as_deref().filter(|user| !user.is_empty()) {
            Some(_) => Some(match std::env::var("MERKEB_SMTP_PASSWORD") {
                Ok(password) => password,
                Err(_) => {
                    auth::read_password(None, "Password of the mail account (not shown): ")
                        .context("Put the password of the mail account in MERKEB_SMTP_PASSWORD.")?
                }
            }),
            None => None,
        };
        Some(mail_address(&mail, password.as_deref())?)
    } else {
        url
    };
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

    #[test]
    fn email_options_become_the_address_of_a_mail_server() {
        let mail = |server: &str, user: Option<&str>, from: Option<&str>| Mail {
            to: vec!["a@example.com".to_string(), "b@example.com".to_string()],
            server: Some(server.to_string()),
            user: user.map(str::to_string),
            from: from.map(str::to_string),
        };
        // Port 465 unless another is named; what would break an address
        // is written so that it does not.
        assert_eq!(
            mail_address(
                &mail("smtp.example.com", Some("me@example.com"), None),
                Some("p@ss:w/rd")
            )
            .unwrap(),
            "smtps://me%40example.com:p%40ss%3Aw%2Frd@smtp.example.com?to=a%40example.com%2Cb%40example.com"
        );
        assert_eq!(
            mail_address(
                &mail("smtp.example.com:587", None, Some("alerts@example.com")),
                None
            )
            .unwrap(),
            "smtp://smtp.example.com:587?to=a%40example.com%2Cb%40example.com&from=alerts%40example.com"
        );
        assert!(
            mail_address(&mail("smtp.example.com:465", None, None), None)
                .unwrap()
                .starts_with("smtps://smtp.example.com:465?")
        );
        assert!(
            mail_address(&mail("[2001:db8::1]:2525", None, None), None)
                .unwrap()
                .starts_with("smtp://[2001:db8::1]:2525?")
        );
        let wrong = mail_address(&mail("smtp.example.com:mail", None, None), None).unwrap_err();
        assert!(wrong.to_string().contains("is not a port"), "{wrong}");
        let none = Mail {
            to: vec!["a@example.com".to_string()],
            ..Mail::default()
        };
        assert!(
            mail_address(&none, None)
                .unwrap_err()
                .to_string()
                .contains("--smtp")
        );
        let nobody = Mail {
            server: Some("smtp.example.com".to_string()),
            ..Mail::default()
        };
        assert!(
            mail_address(&nobody, None)
                .unwrap_err()
                .to_string()
                .contains("--email")
        );
    }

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
