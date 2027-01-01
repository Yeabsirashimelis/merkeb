//! Telling people when an app or a server goes down, and when it is back.
//!
//! A destination is an address that takes a POST: a webhook of Slack,
//! Discord, Microsoft Teams or Telegram, an ntfy topic, or anything else,
//! which is sent JSON. Or it is a mail server, which is handed a mail. Every ten seconds the watcher compares what is
//! known of each app and server with what was last said about it, and
//! puts a message in line when that changed. Messages a destination
//! refuses are tried again for about an hour.

use crate::db::Db;
use crate::repo::alerts::{self as store, Destination, Watched, WatchedServer};
use crate::state::AppState;
use crate::vault::Vault;
use chrono::{DateTime, Duration, Utc};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use shared::{AppStatus, DesiredState};
use std::net::{IpAddr, SocketAddr};

/// How often apps and servers are looked at, and messages sent.
const EVERY: std::time::Duration = std::time::Duration::from_secs(10);
/// After the server starts, agents need a moment to be heard from again
/// before one of them counts as gone.
const SETTLING: i64 = 90;
/// An app that keeps being restarted is told of this often at most.
const RESTARTS_EVERY: i64 = 60 * 60;
/// Waits before a refused message is tried again; after the last it is
/// given up.
const RETRIES: [i64; 6] = [10, 30, 120, 600, 1800, 1800];
/// Longest text sent: Discord takes 2000 characters.
const LONGEST: usize = 1500;

/// What kind of address a destination is, which decides what is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Slack,
    Discord,
    Teams,
    Telegram,
    Ntfy,
    Email,
    Json,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::Slack,
        Kind::Discord,
        Kind::Teams,
        Kind::Telegram,
        Kind::Ntfy,
        Kind::Email,
        Kind::Json,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Slack => "slack",
            Kind::Discord => "discord",
            Kind::Teams => "teams",
            Kind::Email => "email",
            Kind::Telegram => "telegram",
            Kind::Ntfy => "ntfy",
            Kind::Json => "json",
        }
    }

    pub fn named(name: &str) -> Option<Self> {
        Kind::ALL.into_iter().find(|kind| kind.as_str() == name)
    }

    /// The kind an address is of, by where it points.
    pub fn of(url: &Url) -> Self {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        let path = url.path();
        if matches!(url.scheme(), "smtp" | "smtps") {
            Kind::Email
        } else if host == "hooks.slack.com" {
            Kind::Slack
        // A webhook of a Teams channel, as Teams made them and as its
        // workflows make them now.
        } else if host.ends_with(".webhook.office.com")
            || host.ends_with(".logic.azure.com")
            || host.ends_with(".api.powerplatform.com")
        {
            Kind::Teams
        } else if (host == "discord.com"
            || host == "discordapp.com"
            || host.ends_with(".discord.com"))
            && path.starts_with("/api/webhooks/")
        {
            Kind::Discord
        } else if host == "api.telegram.org" {
            Kind::Telegram
        } else if host == "ntfy.sh" {
            Kind::Ntfy
        } else {
            Kind::Json
        }
    }
}

/// Something that happened, as it is kept in line and sent.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Event {
    /// `app_down`, `release_failed`, `app_restarted`, `app_recovered`,
    /// `job_failed`, `server_offline`, `server_online` or `test`.
    pub event: String,
    pub app: Option<String>,
    pub server: Option<String>,
    /// The whole of it in words.
    pub text: String,
    pub at: DateTime<Utc>,
}

impl Event {
    /// A run of a scheduled job that did not end well.
    pub fn job_failed(
        app: &str,
        server: &str,
        job: &str,
        outcome: &str,
        at: DateTime<Utc>,
    ) -> Self {
        Event {
            event: "job_failed".to_string(),
            app: Some(app.to_string()),
            server: Some(server.to_string()),
            text: shortened(&format!(
                "The job {job} of {app} on {server} failed: {outcome}. `merkeb logs` shows what it wrote."
            )),
            at,
        }
    }

    pub fn test(username: &str, at: DateTime<Utc>) -> Self {
        Event {
            event: "test".to_string(),
            app: None,
            server: None,
            text: format!(
                "merkeb: this is where {username} is told when an app or a server goes down."
            ),
            at,
        }
    }
}

/// What is wrong with an app, as far as alerts go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    Fine,
    /// It does not answer.
    Down,
    /// Its newest release did not start; the one before still answers.
    ReleaseFailed,
}

impl Condition {
    fn stored(self) -> Option<&'static str> {
        match self {
            Condition::Fine => None,
            Condition::Down => Some("down"),
            Condition::ReleaseFailed => Some("release"),
        }
    }
}

/// The condition of an app, or `None` while it cannot be told: it is
/// starting, or being deployed.
pub fn condition(app: &Watched) -> Option<Condition> {
    if app.desired != DesiredState::Running {
        return Some(Condition::Fine);
    }
    match app.status {
        AppStatus::RUNNING => Some(Condition::Fine),
        AppStatus::CRASHED => Some(Condition::Down),
        AppStatus::FAILED if app.serving.is_some() => Some(Condition::ReleaseFailed),
        AppStatus::FAILED => Some(Condition::Down),
        AppStatus::PENDING | AppStatus::STOPPED => None,
    }
}

fn shortened(text: &str) -> String {
    if text.chars().count() <= LONGEST {
        return text.to_string();
    }
    let kept: String = text.chars().take(LONGEST).collect();
    format!("{kept}…")
}

fn because(message: Option<&str>) -> String {
    match message.map(str::trim).filter(|message| !message.is_empty()) {
        Some(message) => format!(": {message}"),
        None => ".".to_string(),
    }
}

/// What to say about an app, and what to note as said. `None`: nothing new.
pub fn app_event(app: &Watched, now: DateTime<Utc>) -> Option<(Event, Option<&'static str>)> {
    let condition = condition(app)?;
    if condition.stored() == app.alerted.as_deref() {
        return None;
    }
    let (kind, text) = match condition {
        Condition::Down => (
            "app_down",
            format!(
                "{} is down on {}{}",
                app.name,
                app.server,
                because(app.message.as_deref())
            ),
        ),
        Condition::ReleaseFailed => (
            "release_failed",
            format!(
                "{} on {}: release v{} did not start, and v{} keeps answering{}",
                app.name,
                app.server,
                app.release.unwrap_or_default(),
                app.serving.unwrap_or_default(),
                because(app.message.as_deref())
            ),
        ),
        // Stopped on purpose: there is nothing to tell.
        Condition::Fine if app.desired != DesiredState::Running => {
            return Some((silent(now), None));
        }
        Condition::Fine => (
            "app_recovered",
            format!("{} is running again on {}.", app.name, app.server),
        ),
    };
    Some((
        Event {
            event: kind.to_string(),
            app: Some(app.name.clone()),
            server: Some(app.server.clone()),
            text: shortened(&text),
            at: now,
        },
        condition.stored(),
    ))
}

/// A change that is noted without anybody being told.
fn silent(now: DateTime<Utc>) -> Event {
    Event {
        event: String::new(),
        app: None,
        server: None,
        text: String::new(),
        at: now,
    }
}

/// What to say about an app that was started again after it stopped by
/// itself, and the number of restarts to note. The outer `None`: nothing
/// to note either.
pub fn restart_event(app: &Watched, now: DateTime<Utc>) -> Option<(Option<Event>, i64)> {
    if app.restarts == app.alerted_restarts {
        return None;
    }
    // Fewer than were told of: it was deployed or started anew, and the
    // count began again.
    if app.restarts < app.alerted_restarts {
        return Some((None, app.restarts));
    }
    if app.desired != DesiredState::Running {
        return None;
    }
    match app.status {
        AppStatus::RUNNING => {}
        // It is down, and that is what is told: the restarts that led
        // there are not told of on top when it is back.
        AppStatus::CRASHED | AppStatus::FAILED => return Some((None, app.restarts)),
        AppStatus::PENDING | AppStatus::STOPPED => return None,
    }
    let recently = app
        .alerted_restart_at
        .is_some_and(|told| now - told < Duration::seconds(RESTARTS_EVERY));
    if recently {
        return None;
    }
    let times = if app.restarts == 1 {
        "once".to_string()
    } else {
        format!("{} times", app.restarts)
    };
    Some((
        Some(Event {
            event: "app_restarted".to_string(),
            app: Some(app.name.clone()),
            server: Some(app.server.clone()),
            text: format!(
                "{} on {} stopped by itself and was started again ({times} since it was last deployed or started). `merkeb logs` shows why.",
                app.name, app.server
            ),
            at: now,
        }),
        app.restarts,
    ))
}

/// What to say about a server, and whether it then counts as told to be
/// offline.
pub fn server_event(
    server: &WatchedServer,
    now: DateTime<Utc>,
    started: DateTime<Utc>,
) -> Option<(Event, bool)> {
    let (kind, text) = match (server.online, server.alerted) {
        (false, false) => {
            // One that never connected was never there to go away.
            let heard = server.last_heartbeat?;
            if now - started < Duration::seconds(SETTLING) {
                return None;
            }
            let apps = if server.apps.is_empty() {
                "No app is meant to run on it.".to_string()
            } else {
                format!(
                    "Its apps cannot be watched until it is back: {}.",
                    server.apps.join(", ")
                )
            };
            (
                "server_offline",
                format!(
                    "The server {} is offline: last heard from at {} UTC. {apps}",
                    server.name,
                    heard.format("%Y-%m-%d %H:%M")
                ),
            )
        }
        (true, true) => (
            "server_online",
            format!("The server {} is online again.", server.name),
        ),
        _ => return None,
    };
    Some((
        Event {
            event: kind.to_string(),
            app: None,
            server: Some(server.name.clone()),
            text: shortened(&text),
            at: now,
        },
        !server.online,
    ))
}

/// Put what happened to an app in line for whoever is told about it.
pub async fn tell_owner(
    db: &Db,
    owner: uuid::Uuid,
    app: uuid::Uuid,
    event: &Event,
) -> Result<(), sqlx::Error> {
    let to = store::for_app(db, owner, app).await?;
    store::queue(
        db,
        &to,
        &serde_json::to_string(event).unwrap_or_default(),
        event.at,
    )
    .await
}

/// Look at every app and server, and put in line what there is to say.
pub async fn watch(db: &Db, now: DateTime<Utc>, started: DateTime<Utc>) -> Result<(), sqlx::Error> {
    for app in store::watched(db).await? {
        if let Some((event, alerted)) = app_event(&app, now) {
            if !event.event.is_empty() {
                let to = store::for_app(db, app.owner, app.id).await?;
                store::queue(
                    db,
                    &to,
                    &serde_json::to_string(&event).unwrap_or_default(),
                    now,
                )
                .await?;
            }
            store::set_alerted(db, &app, alerted).await?;
        }
        if let Some((event, restarts)) = restart_event(&app, now) {
            // Told to nobody, it does not count as told: whoever adds an
            // alert a minute later hears of the next one.
            let mut told = None;
            if let Some(event) = &event {
                let to = store::for_app(db, app.owner, app.id).await?;
                store::queue(
                    db,
                    &to,
                    &serde_json::to_string(event).unwrap_or_default(),
                    now,
                )
                .await?;
                told = (!to.is_empty()).then_some(now);
            }
            store::set_restarts(db, &app, restarts, told).await?;
        }
    }
    for server in store::watched_servers(db).await? {
        if let Some((event, offline)) = server_event(&server, now, started) {
            let to = store::for_server(db, server.id).await?;
            store::queue(
                db,
                &to,
                &serde_json::to_string(&event).unwrap_or_default(),
                now,
            )
            .await?;
            store::set_server_alerted(db, server.id, offline).await?;
        }
    }
    Ok(())
}

/// An address somebody gave, checked as far as it can be without asking
/// it anything.
pub fn parse(address: &str, admin: bool) -> Result<Url, String> {
    let url = Url::parse(address.trim())
        .map_err(|_| "That is not an address. It starts with https://".to_string())?;
    match url.scheme() {
        "https" => {}
        // A mail server: what is said stays between the server and it
        // either way, as the mail is handed over encrypted.
        "smtp" | "smtps" => {
            if url.host_str().is_none_or(str::is_empty) {
                return Err("The address names no mail server.".to_string());
            }
            mail_parties(&url)?;
            return Ok(url);
        }
        // An administrator can reach whatever the server can anyway, such
        // as a receiver on the machine itself.
        "http" if admin => {}
        "http" => {
            return Err(
                "The address has to start with https://, so that what is sent stays between the server and it."
                    .to_string(),
            );
        }
        _ => return Err("That is not an address. It starts with https://".to_string()),
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("The address names no host.".to_string());
    }
    if Kind::of(&url) == Kind::Telegram {
        let chat = url
            .query_pairs()
            .any(|(name, value)| name == "chat_id" && !value.is_empty());
        if !url.path().ends_with("/sendMessage") || !chat {
            return Err(
                "For Telegram the address is https://api.telegram.org/bot<token>/sendMessage?chat_id=<chat>"
                    .to_string(),
            );
        }
    }
    Ok(url)
}

/// Whether an address is one of the wider internet, and not this machine,
/// its network or its provider's.
fn public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || a == 0
                // Shared address space of providers, and what is reserved.
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local and link-local addresses.
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80)
        }
    }
}

/// The port mail is handed in at when the address names none.
fn mail_port(url: &Url) -> Option<u16> {
    url.port().or(match url.scheme() {
        "smtps" => Some(465),
        "smtp" => Some(587),
        _ => None,
    })
}

/// Part of an address as it was meant, with what had to be written
/// as `%40` and the like turned back.
fn plain(part: &str) -> String {
    percent_encoding::percent_decode_str(part)
        .decode_utf8_lossy()
        .into_owned()
}

/// Who a mail server's address sends to, and in whose name.
fn mail_parties(
    url: &Url,
) -> Result<(Vec<lettre::message::Mailbox>, lettre::message::Mailbox), String> {
    let mut to = Vec::new();
    let mut from = None;
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "to" => {
                for address in value.split(',').map(str::trim).filter(|a| !a.is_empty()) {
                    to.push(
                        address
                            .parse::<lettre::Address>()
                            .map_err(|_| format!("'{address}' is not an email address."))?,
                    );
                }
            }
            "from" => from = Some(value.trim().to_string()),
            _ => {}
        }
    }
    if to.is_empty() {
        return Err(
            "The address of a mail server says who the mail is for: smtps://user:password@smtp.example.com?to=you@example.com"
                .to_string(),
        );
    }
    // Most mail servers take mail only in the name of who logged in.
    let user = plain(url.username());
    let from = match from {
        Some(from) => from,
        None if user.contains('@') => user,
        None => format!("merkeb@{}", url.host_str().unwrap_or("localhost")),
    };
    let from = from.parse::<lettre::Address>().map_err(|_| {
        format!("'{from}' is not an email address to send from. Name one with &from=…")
    })?;
    Ok((
        to.into_iter()
            .map(|address| lettre::message::Mailbox::new(None, address))
            .collect(),
        lettre::message::Mailbox::new(Some("merkeb".to_string()), from),
    ))
}

/// Hand an event to a mail server as a mail. `trusted` is a certificate
/// to believe besides the usual ones.
async fn mail(
    url: &Url,
    host: &str,
    target: SocketAddr,
    event: &Event,
    anywhere: bool,
    trusted: Option<&[u8]>,
) -> Result<(), (String, bool)> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::transport::smtp::client::{Certificate, Tls, TlsParameters};
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

    let told = |why: String| (why, false);
    let (to, from) = mail_parties(url).map_err(told)?;
    // The subject is what a phone shows: the start of it, on one line.
    let line = event.text.lines().next().unwrap_or_default();
    let subject: String = match line.chars().count() > 120 {
        true => line.chars().take(117).chain("...".chars()).collect(),
        false => line.to_string(),
    };
    let mut message = Message::builder().from(from).subject(subject);
    for address in to {
        message = message.to(address);
    }
    let message = message
        .header(lettre::message::header::ContentType::TEXT_PLAIN)
        .body(format!("{}\r\n", event.text))
        .map_err(|e| told(format!("The mail could not be written: {e}")))?;

    let mut parameters = TlsParameters::builder(host.trim_matches(['[', ']']).to_string());
    if let Some(pem) = trusted {
        parameters = parameters
            .add_root_certificate(Certificate::from_pem(pem).map_err(|e| told(e.to_string()))?);
    }
    let parameters = parameters.build().map_err(|e| told(e.to_string()))?;
    let tls = match url.scheme() {
        "smtps" => Tls::Wrapper(parameters),
        // A mail server on the machine itself or its network, which only
        // an administrator may name, often speaks without encryption.
        _ if anywhere && !public(target.ip()) => Tls::Opportunistic(parameters),
        _ => Tls::Required(parameters),
    };
    // Asked at the very address the name was found at.
    let mut transport =
        AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(target.ip().to_string())
            .port(target.port())
            .tls(tls)
            .timeout(Some(std::time::Duration::from_secs(15)));
    if !url.username().is_empty() {
        transport = transport.credentials(Credentials::new(
            plain(url.username()),
            plain(url.password().unwrap_or_default()),
        ));
    }
    transport
        .build()
        .send(message)
        .await
        .map(|_| ())
        .map_err(|e| {
            // Nothing answered at that address: it refused the connection
            // or could not be reached. Anything else is an answer, also
            // a certificate that is not believed.
            let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&e);
            let mut unanswered = false;
            while let Some(error) = cause {
                if let Some(io) = error.downcast_ref::<std::io::Error>() {
                    use std::io::ErrorKind::*;
                    unanswered = matches!(
                        io.kind(),
                        ConnectionRefused
                            | HostUnreachable
                            | NetworkUnreachable
                            | AddrNotAvailable
                            | TimedOut
                    );
                    break;
                }
                cause = error.source();
            }
            (format!("{host} did not take the mail: {e}"), unanswered)
        })
}

/// What is sent to a destination for an event: the address, the body and
/// its kind, and a title for where there is one.
fn message(kind: Kind, url: &Url, event: &Event) -> (Url, Vec<u8>, &'static str) {
    let json = |value: serde_json::Value| serde_json::to_vec(&value).unwrap_or_default();
    match kind {
        Kind::Slack => (
            url.clone(),
            json(serde_json::json!({ "text": event.text })),
            "application/json",
        ),
        Kind::Discord => (
            url.clone(),
            json(serde_json::json!({ "content": event.text })),
            "application/json",
        ),
        Kind::Telegram => {
            let chat = url
                .query_pairs()
                .find(|(name, _)| name == "chat_id")
                .map(|(_, value)| value.to_string())
                .unwrap_or_default();
            let mut bare = url.clone();
            bare.set_query(None);
            (
                bare,
                json(serde_json::json!({ "chat_id": chat, "text": event.text })),
                "application/json",
            )
        }
        Kind::Ntfy => (
            url.clone(),
            event.text.clone().into_bytes(),
            "text/plain; charset=utf-8",
        ),
        // A card with the text on it: what a Teams channel shows.
        Kind::Teams => (
            url.clone(),
            json(serde_json::json!({
                "type": "message",
                "attachments": [{
                    "contentType": "application/vnd.microsoft.card.adaptive",
                    "contentUrl": null,
                    "content": {
                        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                        "type": "AdaptiveCard",
                        "version": "1.2",
                        "body": [{ "type": "TextBlock", "text": event.text, "wrap": true }],
                    },
                }],
            })),
            "application/json",
        ),
        // A mail is not posted anywhere: `mail` hands it over.
        Kind::Json | Kind::Email => (
            url.clone(),
            serde_json::to_vec(event).unwrap_or_default(),
            "application/json",
        ),
    }
}

/// Send an event to an address. `anywhere` lets it go to this machine and
/// its network too, which only an administrator's destination may.
pub async fn send(url: &Url, kind: Kind, event: &Event, anywhere: bool) -> Result<(), String> {
    send_trusting(url, kind, event, anywhere, None).await
}

async fn send_trusting(
    url: &Url,
    kind: Kind,
    event: &Event,
    anywhere: bool,
    trusted: Option<&[u8]>,
) -> Result<(), String> {
    let host = url.host_str().ok_or("The address names no host.")?;
    let port = url
        .port_or_known_default()
        .or_else(|| mail_port(url))
        .ok_or("The address names no port.")?;
    // The name is looked up once, and what is asked is that very address:
    // a name that answers differently a moment later leads nowhere else.
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host.trim_matches(['[', ']']), port))
        .await
        .map_err(|_| format!("{host} could not be found."))?
        .collect();
    let target = found
        .iter()
        .find(|address| anywhere || public(address.ip()))
        .copied()
        .ok_or_else(|| {
            if found.is_empty() {
                format!("{host} could not be found.")
            } else {
                format!(
                    "{host} is on this server or its own network, where only an administrator's alerts may go."
                )
            }
        })?;
    if matches!(url.scheme(), "smtp" | "smtps") {
        // A name with several addresses: the next is tried where one
        // does not answer at all, as mail programs do. What is told is
        // what an address that answered said, before one that did not.
        let mut unanswered = None;
        for target in found
            .iter()
            .filter(|address| anywhere || public(address.ip()))
        {
            match mail(url, host, *target, event, anywhere, trusted).await {
                Ok(()) => return Ok(()),
                Err((why, true)) => unanswered = Some(why),
                Err((why, false)) => return Err(why),
            }
        }
        return Err(unanswered.unwrap_or_else(|| format!("{host} could not be found.")));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("merkeb/", env!("CARGO_PKG_VERSION")))
        .resolve(host, target)
        .build()
        .map_err(|e| e.to_string())?;
    let (to, body, content_type) = message(kind, url, event);
    let mut request = client
        .post(to)
        .header(reqwest::header::CONTENT_TYPE, content_type)
        .body(body);
    if kind == Kind::Ntfy {
        request = request.header("Title", "merkeb");
    }
    let response = request.send().await.map_err(|e| {
        if e.is_timeout() {
            format!("{host} did not answer within 15 seconds.")
        } else if e.is_connect() {
            format!("{host} could not be reached.")
        } else {
            // Without the address, which is a secret.
            format!("Sending to {host} failed: {}", e.without_url())
        }
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let said = response.text().await.unwrap_or_default();
    let said: String = said.trim().chars().take(200).collect();
    Err(if said.is_empty() {
        format!("{host} answered {status}.")
    } else {
        format!("{host} answered {status}: {said}")
    })
}

/// Send to a stored destination.
pub async fn send_to(
    vault: &Vault,
    destination: &Destination,
    event: &Event,
) -> Result<(), String> {
    let address = vault.unseal(&destination.url)?;
    let url = Url::parse(&address).map_err(|_| "The stored address cannot be read.".to_string())?;
    let kind = Kind::named(&destination.kind).unwrap_or(Kind::Json);
    send(&url, kind, event, destination.admin).await
}

/// Send what is due. What is refused is tried again later, a few times.
pub async fn deliver(db: &Db, vault: &Vault, now: DateTime<Utc>) -> Result<(), sqlx::Error> {
    for due in store::due(db, now).await? {
        let outcome = match serde_json::from_str::<Event>(&due.event) {
            Ok(event) => send_to(vault, &due.destination, &event).await,
            Err(_) => Err("The message could not be read.".to_string()),
        };
        match outcome {
            Ok(()) => {
                store::done(db, due.id).await?;
                store::delivered(db, due.destination.id, Ok(now)).await?;
            }
            Err(why) => {
                match RETRIES.get(due.attempts as usize) {
                    Some(wait) => store::retry(db, due.id, now + Duration::seconds(*wait)).await?,
                    None => {
                        eprintln!(
                            "Alert to '{}' given up after {} tries: {why}",
                            due.destination.name,
                            due.attempts + 1
                        );
                        store::done(db, due.id).await?;
                    }
                }
                store::delivered(db, due.destination.id, Err(&why)).await?;
            }
        }
    }
    Ok(())
}

/// Watch and deliver for as long as the server runs.
pub async fn run(state: actix_web::web::Data<AppState>) {
    let started = Utc::now();
    loop {
        tokio::time::sleep(EVERY).await;
        let now = Utc::now();
        if let Err(e) = watch(&state.db, now, started).await {
            eprintln!("Looking for what to alert about failed: {e}");
        }
        if let Err(e) = deliver(&state.db, &state.vault, now).await {
            eprintln!("Sending alerts failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn app() -> Watched {
        Watched {
            on: None,
            id: Uuid::new_v4(),
            owner: Uuid::new_v4(),
            name: "shop".to_string(),
            server: "main".to_string(),
            desired: DesiredState::Running,
            status: AppStatus::RUNNING,
            message: None,
            serving: Some(3),
            release: Some(3),
            restarts: 0,
            alerted: None,
            alerted_restarts: 0,
            alerted_restart_at: None,
        }
    }

    fn now() -> DateTime<Utc> {
        "2030-01-02T03:04:05Z".parse().unwrap()
    }

    #[test]
    fn an_address_tells_its_kind() {
        let kind = |address: &str| Kind::of(&Url::parse(address).unwrap());
        assert_eq!(
            kind("https://hooks.slack.com/services/T0/B0/x"),
            Kind::Slack
        );
        assert_eq!(
            kind("https://discord.com/api/webhooks/1/abc"),
            Kind::Discord
        );
        assert_eq!(
            kind("https://discordapp.com/api/webhooks/1/abc"),
            Kind::Discord
        );
        assert_eq!(kind("https://discord.com/invite/abc"), Kind::Json);
        assert_eq!(
            kind("https://api.telegram.org/bot1:x/sendMessage?chat_id=5"),
            Kind::Telegram
        );
        assert_eq!(kind("https://ntfy.sh/my-topic"), Kind::Ntfy);
        assert_eq!(kind("https://example.com/hook"), Kind::Json);
        // Not what merely looks like it.
        assert_eq!(kind("https://hooks.slack.com.example.com/x"), Kind::Json);
        assert_eq!(
            kind("https://contoso.webhook.office.com/webhookb2/a@b/IncomingWebhook/c/d"),
            Kind::Teams
        );
        assert_eq!(
            kind(
                "https://prod-12.westeurope.logic.azure.com:443/workflows/abc/triggers/manual/paths/invoke?sig=x"
            ),
            Kind::Teams
        );
        assert_eq!(
            kind(
                "https://default1234.ab.environment.api.powerplatform.com/powerautomate/automations/direct/workflows/abc/triggers/manual/paths/invoke?sig=x"
            ),
            Kind::Teams
        );
        assert_eq!(kind("https://webhook.office.com.example.com/x"), Kind::Json);
        assert_eq!(
            kind("smtps://me%40example.com:secret@smtp.example.com?to=me@example.com"),
            Kind::Email
        );
        assert_eq!(
            kind("smtp://mail.example.com:587?to=me@example.com"),
            Kind::Email
        );
        for kind in Kind::ALL {
            assert_eq!(Kind::named(kind.as_str()), Some(kind));
        }
        assert_eq!(Kind::named("pager"), None);
    }

    #[test]
    fn an_address_has_to_be_one_that_keeps_what_is_sent_private() {
        assert!(parse("https://example.com/hook", false).is_ok());
        assert!(parse("  https://example.com/hook\n", false).is_ok());
        assert!(
            parse("http://example.com/hook", false)
                .unwrap_err()
                .contains("https://")
        );
        assert!(parse("http://127.0.0.1:9000/hook", true).is_ok());
        for bad in [
            "",
            "example.com/hook",
            "ftp://example.com/x",
            "file:///etc/passwd",
            "https://",
        ] {
            assert!(parse(bad, true).is_err(), "{bad}");
        }
        assert!(
            parse(
                "https://api.telegram.org/bot1:x/sendMessage?chat_id=5",
                false
            )
            .is_ok()
        );
        for bad in [
            "https://api.telegram.org/bot1:x/sendMessage",
            "https://api.telegram.org/bot1:x/getMe?chat_id=5",
            "https://api.telegram.org/bot1:x/sendMessage?chat_id=",
        ] {
            assert!(
                parse(bad, false).unwrap_err().contains("chat_id=<chat>"),
                "{bad}"
            );
        }
    }

    #[test]
    fn this_machine_and_its_network_are_not_the_wider_internet() {
        for inside in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "0.0.0.0",
            "100.64.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "ff02::1",
        ] {
            assert!(!public(inside.parse().unwrap()), "{inside}");
        }
        for outside in [
            "8.8.8.8",
            "1.1.1.1",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(public(outside.parse().unwrap()), "{outside}");
        }
    }

    #[test]
    fn each_kind_is_sent_what_it_takes() {
        let event = Event {
            event: "app_down".to_string(),
            app: Some("shop".to_string()),
            server: Some("main".to_string()),
            text: "shop is down on main.".to_string(),
            at: now(),
        };
        let sent = |kind: Kind, address: &str| {
            let (to, body, content) = message(kind, &Url::parse(address).unwrap(), &event);
            (to.to_string(), String::from_utf8(body).unwrap(), content)
        };
        let (to, body, content) = sent(Kind::Slack, "https://hooks.slack.com/services/x");
        assert_eq!(to, "https://hooks.slack.com/services/x");
        assert_eq!(body, r#"{"text":"shop is down on main."}"#);
        assert_eq!(content, "application/json");
        assert_eq!(
            sent(Kind::Discord, "https://discord.com/api/webhooks/1/x").1,
            r#"{"content":"shop is down on main."}"#
        );
        let (to, body, _) = sent(
            Kind::Telegram,
            "https://api.telegram.org/bot1:x/sendMessage?chat_id=-100",
        );
        assert_eq!(to, "https://api.telegram.org/bot1:x/sendMessage");
        assert_eq!(body, r#"{"chat_id":"-100","text":"shop is down on main."}"#);
        let (_, body, content) = sent(Kind::Ntfy, "https://ntfy.sh/topic");
        assert_eq!(
            (body.as_str(), content),
            ("shop is down on main.", "text/plain; charset=utf-8")
        );
        let (_, body, _) = sent(Kind::Json, "https://example.com/hook");
        assert_eq!(
            body,
            r#"{"event":"app_down","app":"shop","server":"main","text":"shop is down on main.","at":"2030-01-02T03:04:05Z"}"#
        );
    }

    #[test]
    fn an_app_that_goes_down_is_told_of_once_and_again_when_it_is_back() {
        // Nothing is wrong, and nothing was said.
        assert_eq!(app_event(&app(), now()), None);

        let mut down = app();
        down.status = AppStatus::CRASHED;
        down.serving = None;
        down.message = Some("exited with code 1, 5 times in a row".to_string());
        let (event, noted) = app_event(&down, now()).unwrap();
        assert_eq!(event.event, "app_down");
        assert_eq!(
            event.text,
            "shop is down on main: exited with code 1, 5 times in a row"
        );
        assert_eq!(noted, Some("down"));
        // Said once.
        down.alerted = Some("down".to_string());
        assert_eq!(app_event(&down, now()), None);
        // While it starts again nothing can be told yet.
        down.status = AppStatus::PENDING;
        assert_eq!(app_event(&down, now()), None);

        down.status = AppStatus::RUNNING;
        down.serving = Some(3);
        let (event, noted) = app_event(&down, now()).unwrap();
        assert_eq!((event.event.as_str(), noted), ("app_recovered", None));
        assert_eq!(event.text, "shop is running again on main.");
    }

    #[test]
    fn a_release_that_did_not_start_is_not_an_app_that_is_down() {
        let mut failed = app();
        failed.status = AppStatus::FAILED;
        failed.release = Some(4);
        failed.message =
            Some("the health check /health did not pass within 60 seconds".to_string());
        let (event, noted) = app_event(&failed, now()).unwrap();
        assert_eq!(
            (event.event.as_str(), noted),
            ("release_failed", Some("release"))
        );
        assert_eq!(
            event.text,
            "shop on main: release v4 did not start, and v3 keeps answering: the health check /health did not pass within 60 seconds"
        );
        // With nothing answering it is down.
        failed.serving = None;
        failed.message = None;
        let (event, _) = app_event(&failed, now()).unwrap();
        assert_eq!(
            (event.event.as_str(), event.text.as_str()),
            ("app_down", "shop is down on main.")
        );
    }

    #[test]
    fn an_app_stopped_on_purpose_is_not_told_of() {
        let mut stopped = app();
        stopped.desired = DesiredState::Stopped;
        stopped.status = AppStatus::STOPPED;
        assert_eq!(app_event(&stopped, now()), None);
        // One that was down and is then stopped: noted, and nobody told.
        stopped.alerted = Some("down".to_string());
        let (event, noted) = app_event(&stopped, now()).unwrap();
        assert!(event.event.is_empty());
        assert_eq!(noted, None);
    }

    #[test]
    fn restarts_are_told_of_and_not_more_than_once_an_hour() {
        assert_eq!(restart_event(&app(), now()), None);

        let mut restarted = app();
        restarted.restarts = 1;
        let (event, noted) = restart_event(&restarted, now()).unwrap();
        let event = event.unwrap();
        assert_eq!((event.event.as_str(), noted), ("app_restarted", 1));
        assert!(
            event
                .text
                .starts_with("shop on main stopped by itself and was started again (once since")
        );

        // Again ten minutes later: not yet.
        restarted.alerted_restarts = 1;
        restarted.alerted_restart_at = Some(now());
        restarted.restarts = 4;
        assert_eq!(
            restart_event(&restarted, now() + Duration::minutes(10)),
            None
        );
        // After the hour, with all of them.
        let (event, noted) = restart_event(&restarted, now() + Duration::minutes(61)).unwrap();
        assert!(event.unwrap().text.contains("(4 times since"));
        assert_eq!(noted, 4);

        // While it is down, that is what is told instead, and the
        // restarts that led there are noted without a word.
        let mut down = restarted.clone();
        down.status = AppStatus::CRASHED;
        assert_eq!(
            restart_event(&down, now() + Duration::minutes(61)),
            Some((None, 4))
        );
        // While it is being started again, nothing can be told yet.
        down.status = AppStatus::PENDING;
        assert_eq!(restart_event(&down, now() + Duration::minutes(61)), None);

        // Deployed anew, the count begins again, and nobody is told.
        restarted.restarts = 0;
        assert_eq!(restart_event(&restarted, now()), Some((None, 0)));
    }

    #[test]
    fn a_server_that_goes_away_is_told_of_but_not_while_the_server_settles() {
        let started = now() - Duration::minutes(10);
        let mut server = WatchedServer {
            id: Uuid::new_v4(),
            name: "main".to_string(),
            online: true,
            last_heartbeat: Some(now() - Duration::minutes(2)),
            alerted: false,
            apps: vec!["api".to_string(), "shop".to_string()],
        };
        assert!(server_event(&server, now(), started).is_none());

        server.online = false;
        let (event, offline) = server_event(&server, now(), started).unwrap();
        assert!(offline);
        assert_eq!(
            event.text,
            "The server main is offline: last heard from at 2030-01-02 03:02 UTC. Its apps cannot be watched until it is back: api, shop."
        );
        // Right after this server started, every agent is yet to be heard.
        assert!(server_event(&server, now(), now() - Duration::seconds(30)).is_none());
        // One that never connected was never there.
        server.last_heartbeat = None;
        assert!(server_event(&server, now(), started).is_none());

        server.last_heartbeat = Some(now());
        server.alerted = true;
        assert!(server_event(&server, now(), started).is_none());
        server.online = true;
        let (event, offline) = server_event(&server, now(), started).unwrap();
        assert!(!offline);
        assert_eq!(event.text, "The server main is online again.");
    }

    #[test]
    fn a_long_message_is_cut() {
        let mut down = app();
        down.status = AppStatus::CRASHED;
        down.message = Some("x".repeat(5000));
        let (event, _) = app_event(&down, now()).unwrap();
        assert_eq!(event.text.chars().count(), LONGEST + 1);
        assert!(event.text.ends_with('…'));
    }
}

#[cfg(test)]
mod flow {
    //! From an agent's report to a message at a receiver.
    use super::*;
    use crate::db::connect_in_memory;
    use crate::repo::{agents, apps, releases, users};
    use shared::{AppReport, ReleaseConfig};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    /// A receiver on this machine: keeps what it is sent, and answers with
    /// the statuses it is given, then with 200.
    struct Receiver {
        port: u16,
        got: Arc<Mutex<Vec<String>>>,
        answers: Arc<Mutex<Vec<u16>>>,
    }

    impl Receiver {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let got = Arc::new(Mutex::new(Vec::new()));
            let answers = Arc::new(Mutex::new(Vec::new()));
            let (kept, statuses) = (got.clone(), answers.clone());
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 4096];
                    loop {
                        let read = stream.read(&mut buffer).await.unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&buffer[..read]);
                        let text = String::from_utf8_lossy(&request).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break;
                            }
                        }
                    }
                    kept.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&request).to_string());
                    let status = {
                        let mut statuses = statuses.lock().unwrap();
                        if statuses.is_empty() {
                            200
                        } else {
                            statuses.remove(0)
                        }
                    };
                    let _ = stream
                        .write_all(
                            format!("HTTP/1.1 {status} X\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno")
                                .as_bytes(),
                        )
                        .await;
                }
            });
            Receiver { port, got, answers }
        }

        fn address(&self) -> String {
            format!("http://127.0.0.1:{}/hook", self.port)
        }

        /// The bodies it was sent.
        fn bodies(&self) -> Vec<String> {
            self.got
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.split_once("\r\n\r\n").unwrap().1.to_string())
                .collect()
        }
    }

    struct World {
        db: Db,
        vault: Vault,
        owner: Uuid,
        agent: Uuid,
        app: Uuid,
    }

    async fn world() -> World {
        let db = connect_in_memory().await;
        let owner = users::create(&db, "abebe", "hash", true).await.unwrap();
        let agent = agents::create(&db, "main", "key-hash").await.unwrap();
        let app = apps::create(&db, owner, "shop", agent).await.unwrap();
        let config = ReleaseConfig {
            command: "node server.js".to_string(),
            port: 3000,
            ..ReleaseConfig::default()
        };
        let (release, _) = releases::create(&db, app, &config).await.unwrap();
        releases::mark_ready(&db, release, 10).await.unwrap();
        apps::activate_release(&db, app, release).await.unwrap();
        // The server is heard from.
        agents::update_info(&db, agent, &shared::AgentReport::default())
            .await
            .unwrap();
        World {
            db,
            vault: Vault::for_tests(),
            owner,
            agent,
            app,
        }
    }

    impl World {
        async fn destination(&self, user: Uuid, name: &str, address: &str) {
            let url = Url::parse(address).unwrap();
            store::add(
                &self.db,
                user,
                name,
                Kind::of(&url).as_str(),
                url.host_str().unwrap(),
                &self.vault.seal(url.as_str()),
                false,
                now(),
            )
            .await
            .unwrap()
            .unwrap();
        }

        /// What the agent says of the app.
        async fn report(&self, status: AppStatus, restarts: i64, message: Option<&str>) {
            let generation: i64 = sqlx::query_scalar("SELECT generation FROM apps WHERE id = $1")
                .bind(self.app)
                .fetch_one(&self.db)
                .await
                .unwrap();
            let report = AppReport {
                app_id: self.app,
                generation,
                status,
                pid: Some(1),
                restarts,
                health: None,
                message: message.map(str::to_string),
                serving: (status == AppStatus::RUNNING).then_some(1),
                port: Some(3000),
            };
            assert_eq!(
                apps::apply_report(&self.db, self.agent, &report)
                    .await
                    .unwrap(),
                1
            );
        }

        async fn waiting(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM alert_outbox")
                .fetch_one(&self.db)
                .await
                .unwrap()
        }

        async fn round(&self, at: DateTime<Utc>) {
            watch(&self.db, at, at - Duration::minutes(10))
                .await
                .unwrap();
            deliver(&self.db, &self.vault, at).await.unwrap();
        }
    }

    fn now() -> DateTime<Utc> {
        "2030-01-02T03:04:05Z".parse().unwrap()
    }

    #[tokio::test]
    async fn an_app_that_goes_down_on_another_of_its_servers_is_told_of_with_that_server() {
        let world = world().await;
        let receiver = Receiver::start().await;
        world
            .destination(world.owner, "hook", &receiver.address())
            .await;
        let second = agents::create(&world.db, "second", "key-2").await.unwrap();
        agents::update_info(&world.db, second, &shared::AgentReport::default())
            .await
            .unwrap();
        crate::repo::instances::add(&world.db, world.app, second)
            .await
            .unwrap();
        world.report(AppStatus::RUNNING, 0, None).await;
        // What the other server is told, and what it says back.
        let said = |status: AppStatus, restarts: i64, message: Option<&'static str>| {
            let db = world.db.clone();
            let app = world.app;
            async move {
                let spec = apps::specs_for_agent(&db, second)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|spec| spec.app_id == app)
                    .expect("the release has run on the first server");
                let report = AppReport {
                    app_id: app,
                    generation: spec.generation,
                    status,
                    pid: Some(1),
                    restarts,
                    health: None,
                    message: message.map(str::to_string),
                    serving: (status == AppStatus::RUNNING).then_some(1),
                    port: Some(20001),
                };
                let taken = crate::repo::instances::apply_report(&db, second, &report)
                    .await
                    .unwrap();
                assert_eq!(taken, 1);
            }
        };
        said(AppStatus::RUNNING, 0, None).await;
        world.round(now()).await;
        assert!(receiver.bodies().is_empty());

        said(
            AppStatus::CRASHED,
            5,
            Some("exited with code 1, 5 times in a row"),
        )
        .await;
        world.round(now()).await;
        world.round(now() + Duration::seconds(10)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let event: Event = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(event.event, "app_down");
        assert_eq!(event.server.as_deref(), Some("second"));
        assert_eq!(
            event.text,
            "shop is down on second: exited with code 1, 5 times in a row"
        );
        // The first server runs it all the while, and is not spoken of.
        world.report(AppStatus::RUNNING, 0, None).await;
        world.round(now() + Duration::seconds(15)).await;
        assert_eq!(receiver.bodies().len(), 1);

        said(AppStatus::RUNNING, 5, None).await;
        world.round(now() + Duration::seconds(20)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        let event: Event = serde_json::from_str(&bodies[1]).unwrap();
        assert_eq!(event.event, "app_recovered");
        assert_eq!(event.server.as_deref(), Some("second"));

        // The server itself going away is told of with the app named.
        let servers = store::watched_servers(&world.db).await.unwrap();
        let other = servers
            .iter()
            .find(|server| server.name == "second")
            .unwrap();
        assert_eq!(other.apps, ["shop"]);
        assert_eq!(store::for_server(&world.db, second).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_app_that_goes_down_and_comes_back_is_told_of_once_each() {
        let world = world().await;
        let receiver = Receiver::start().await;
        world
            .destination(world.owner, "hook", &receiver.address())
            .await;

        world.report(AppStatus::RUNNING, 0, None).await;
        world.round(now()).await;
        assert!(receiver.bodies().is_empty());

        world
            .report(
                AppStatus::CRASHED,
                5,
                Some("exited with code 1, 5 times in a row"),
            )
            .await;
        world.round(now()).await;
        world.round(now() + Duration::seconds(10)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let event: Event = serde_json::from_str(&bodies[0]).unwrap();
        assert_eq!(event.event, "app_down");
        assert_eq!(event.app.as_deref(), Some("shop"));
        assert_eq!(event.server.as_deref(), Some("main"));
        assert_eq!(
            event.text,
            "shop is down on main: exited with code 1, 5 times in a row"
        );
        assert_eq!(world.waiting().await, 0);
        let listed = store::list(&world.db, world.owner).await.unwrap();
        assert_eq!(listed[0].last_ok, Some(now()));
        assert_eq!(listed[0].last_error, None);
        assert_eq!(listed[0].host, "127.0.0.1");

        // Back, after two more tries: one message says so, and the
        // restarts that led to its being down are not told of on top.
        world.report(AppStatus::CRASHED, 7, None).await;
        world.round(now() + Duration::seconds(15)).await;
        world.report(AppStatus::RUNNING, 7, None).await;
        world.round(now() + Duration::seconds(20)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(
            bodies[1].contains("\"event\":\"app_recovered\""),
            "{}",
            bodies[1]
        );

        // It stops by itself once more and is started again.
        world.report(AppStatus::RUNNING, 8, None).await;
        world.round(now() + Duration::seconds(30)).await;
        world.round(now() + Duration::seconds(40)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        assert!(
            bodies[2].contains("\"event\":\"app_restarted\""),
            "{}",
            bodies[2]
        );
    }

    #[tokio::test]
    async fn a_message_that_is_refused_is_tried_again_and_given_up_in_the_end() {
        let world = world().await;
        let receiver = Receiver::start().await;
        world
            .destination(world.owner, "hook", &receiver.address())
            .await;
        world.report(AppStatus::CRASHED, 5, None).await;

        receiver.answers.lock().unwrap().push(500);
        world.round(now()).await;
        assert_eq!(receiver.bodies().len(), 1);
        assert_eq!(world.waiting().await, 1);
        let listed = store::list(&world.db, world.owner).await.unwrap();
        assert_eq!(listed[0].waiting, 1);
        assert_eq!(
            listed[0].last_error.as_deref(),
            Some("127.0.0.1 answered 500 Internal Server Error: no")
        );
        // Not before its time.
        world.round(now() + Duration::seconds(5)).await;
        assert_eq!(receiver.bodies().len(), 1);
        world.round(now() + Duration::seconds(11)).await;
        assert_eq!(receiver.bodies().len(), 2);
        assert_eq!(world.waiting().await, 0);
        assert_eq!(
            store::list(&world.db, world.owner).await.unwrap()[0].last_error,
            None
        );

        // A destination that never takes it: tried as often as there are
        // waits, and once more.
        world.report(AppStatus::RUNNING, 0, None).await;
        receiver
            .answers
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(410, RETRIES.len() + 1));
        let mut at = now() + Duration::seconds(20);
        for _ in 0..=RETRIES.len() {
            world.round(at).await;
            at += Duration::seconds(1801);
        }
        assert_eq!(receiver.bodies().len(), 2 + RETRIES.len() + 1);
        assert_eq!(world.waiting().await, 0);
        assert!(
            store::list(&world.db, world.owner).await.unwrap()[0]
                .last_error
                .as_deref()
                .unwrap()
                .starts_with("127.0.0.1 answered 410")
        );
    }

    #[tokio::test]
    async fn only_an_administrator_s_alerts_go_to_this_machine() {
        let world = world().await;
        let receiver = Receiver::start().await;
        let user = users::create(&world.db, "bob", "hash", false)
            .await
            .unwrap();
        // Bob's own app, and an address on the server itself.
        let app = apps::create(&world.db, user, "blog", world.agent)
            .await
            .unwrap();
        world.destination(user, "inside", &receiver.address()).await;
        sqlx::query(
            "UPDATE apps SET desired = 'RUNNING', status = 'CRASHED', reported_generation = generation WHERE id = $1",
        )
        .bind(app)
        .execute(&world.db)
        .await
        .unwrap();

        world.round(now()).await;
        assert!(receiver.bodies().is_empty(), "it was sent to this machine");
        let listed = store::list(&world.db, user).await.unwrap();
        assert!(
            listed[0]
                .last_error
                .as_deref()
                .unwrap()
                .contains("only an administrator's alerts may go"),
            "{listed:?}"
        );
        // The owner of another app hears nothing of Bob's.
        assert!(
            store::for_app(&world.db, user, uuid::Uuid::nil())
                .await
                .unwrap()
                .len()
                == 1
        );

        // Removed, what waited for it goes with it.
        assert_eq!(world.waiting().await, 1);
        assert_eq!(store::remove(&world.db, user, "inside").await.unwrap(), 1);
        assert_eq!(world.waiting().await, 0);
    }

    #[tokio::test]
    async fn an_administrator_can_hear_of_everybody_s_apps_and_of_servers() {
        let world = world().await;
        let receiver = Receiver::start().await;
        let user = users::create(&world.db, "bob", "hash", false)
            .await
            .unwrap();
        let other = agents::create(&world.db, "second", "key-hash-2")
            .await
            .unwrap();
        apps::create(&world.db, user, "blog", other).await.unwrap();
        world
            .destination(world.owner, "hook", &receiver.address())
            .await;

        // Its own apps only, until it asks for all.
        assert!(
            store::for_app(&world.db, user, uuid::Uuid::nil())
                .await
                .unwrap()
                .is_empty()
        );
        sqlx::query("UPDATE alert_destinations SET everything = 1")
            .execute(&world.db)
            .await
            .unwrap();
        assert_eq!(
            store::for_app(&world.db, user, uuid::Uuid::nil())
                .await
                .unwrap()
                .len(),
            1
        );

        // The server `main` goes away, and comes back.
        sqlx::query("UPDATE agents SET status = 'OFFLINE' WHERE id = $1")
            .bind(world.agent)
            .execute(&world.db)
            .await
            .unwrap();
        world.round(now()).await;
        world.round(now() + Duration::seconds(10)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(
            bodies[0].contains("\"event\":\"server_offline\""),
            "{}",
            bodies[0]
        );
        assert!(bodies[0].contains("Its apps cannot be watched until it is back: shop."));
        // `second` was never heard from: it is not one that went away.

        agents::update_info(&world.db, world.agent, &shared::AgentReport::default())
            .await
            .unwrap();
        world.round(now() + Duration::seconds(20)).await;
        let bodies = receiver.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[1].contains("The server main is online again."));
    }
}

#[cfg(test)]
mod mail_tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

    fn event() -> Event {
        Event {
            event: "app_down".to_string(),
            app: Some("shop".to_string()),
            server: Some("main".to_string()),
            text: "shop on main is down: it stopped by itself. Größe: 3 MB.".to_string(),
            at: "2030-01-02T03:04:05Z".parse().unwrap(),
        }
    }

    /// One conversation of a mail server that takes everything, and
    /// keeps what it was told.
    async fn converse<S: AsyncRead + AsyncWrite + Unpin>(stream: S, kept: Arc<Mutex<Vec<String>>>) {
        let mut stream = BufReader::new(stream);
        let _ = stream.get_mut().write_all(b"220 test ESMTP\r\n").await;
        let mut line = String::new();
        loop {
            line.clear();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let said = line.trim_end().to_string();
            let word = said
                .split(' ')
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            let answer: &[u8] = match word.as_str() {
                "EHLO" => b"250-test\r\n250 AUTH PLAIN LOGIN\r\n",
                "AUTH" => b"235 welcome\r\n",
                "DATA" => {
                    let _ = stream.get_mut().write_all(b"354 go on\r\n").await;
                    let mut mail = String::new();
                    loop {
                        line.clear();
                        if stream.read_line(&mut line).await.unwrap_or(0) == 0 || line == ".\r\n" {
                            break;
                        }
                        mail.push_str(&line);
                    }
                    kept.lock().unwrap().push(format!("DATA {mail}"));
                    b"250 queued\r\n"
                }
                "QUIT" => {
                    let _ = stream.get_mut().write_all(b"221 bye\r\n").await;
                    return;
                }
                _ => b"250 ok\r\n",
            };
            if word != "DATA" {
                kept.lock().unwrap().push(said);
            }
            if stream.get_mut().write_all(answer).await.is_err() {
                return;
            }
        }
    }

    /// A mail server on this machine that speaks without encryption.
    async fn plain_server() -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let keeps = kept.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(converse(stream, keeps.clone()));
            }
        });
        (port, kept)
    }

    /// One that speaks only encrypted, as `localhost`, with a certificate
    /// of an authority of its own. Returns that authority's certificate.
    async fn encrypted_server() -> (u16, Arc<Mutex<Vec<String>>>, String) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let ca_key = KeyPair::generate().unwrap();
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
        let issuer = Issuer::new(ca, ca_key);
        let key = KeyPair::generate().unwrap();
        let cert = CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .signed_by(&key, &issuer)
            .unwrap();
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        // On 127.0.0.1 alone: where `localhost` is also ::1, nothing
        // answers there, and the next address is tried.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let kept = Arc::new(Mutex::new(Vec::new()));
        let keeps = kept.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, keeps) = (acceptor.clone(), keeps.clone());
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        converse(stream, keeps).await;
                    }
                });
            }
        });
        (port, kept, ca_pem)
    }

    #[tokio::test]
    async fn an_event_is_handed_to_a_mail_server_as_a_mail() {
        let (port, kept) = plain_server().await;
        let url = parse(
            &format!(
                "smtp://ops%40example.com:pa%3Ass@127.0.0.1:{port}?to=a@example.com,b@example.com"
            ),
            true,
        )
        .unwrap();
        assert_eq!(Kind::of(&url), Kind::Email);
        send(&url, Kind::Email, &event(), true).await.unwrap();

        let kept = kept.lock().unwrap().clone();
        let said = |start: &str| {
            kept.iter()
                .find(|line| line.to_ascii_uppercase().starts_with(start))
                .cloned()
                .unwrap_or_else(|| panic!("nothing began with {start}: {kept:?}"))
        };
        // It logged in as who the address names, with what was written
        // as %40 and %3A turned back.
        assert_eq!(said("AUTH"), "AUTH PLAIN AG9wc0BleGFtcGxlLmNvbQBwYTpzcw==");
        assert!(said("MAIL FROM").contains("<ops@example.com>"), "{kept:?}");
        let to: Vec<&String> = kept
            .iter()
            .filter(|line| line.to_ascii_uppercase().starts_with("RCPT TO"))
            .collect();
        assert_eq!(to.len(), 2, "{kept:?}");
        assert!(to[0].contains("<a@example.com>") && to[1].contains("<b@example.com>"));
        let mail = said("DATA");
        assert!(mail.contains("From: merkeb <ops@example.com>"), "{mail}");
        assert!(mail.contains("To: a@example.com, b@example.com"), "{mail}");
        assert!(mail.contains("Subject: "), "{mail}");
        assert!(mail.contains("shop on main is down"), "{mail}");
        assert!(
            mail.contains("Content-Type: text/plain; charset=utf-8"),
            "{mail}"
        );

        // One who is no administrator cannot name a mail server on this
        // machine or its network.
        let refused = send(&url, Kind::Email, &event(), false).await.unwrap_err();
        assert!(refused.contains("only an administrator"), "{refused}");
    }

    #[tokio::test]
    async fn mail_is_handed_over_encrypted_to_a_server_that_proves_its_name() {
        let (port, kept, authority) = encrypted_server().await;
        let url = parse(
            &format!("smtps://localhost:{port}?to=a@example.com&from=alerts@example.com"),
            true,
        )
        .unwrap();
        // A certificate nobody vouches for is not believed.
        let refused = send(&url, Kind::Email, &event(), true).await.unwrap_err();
        assert!(refused.contains("did not take the mail"), "{refused}");
        assert!(
            !refused.contains("refused"),
            "it was not asked at all: {refused}"
        );
        assert!(kept.lock().unwrap().is_empty());

        send_trusting(
            &url,
            Kind::Email,
            &event(),
            true,
            Some(authority.as_bytes()),
        )
        .await
        .unwrap();
        let kept = kept.lock().unwrap().clone();
        assert!(
            kept.iter()
                .any(|line| line.contains("<alerts@example.com>")),
            "{kept:?}"
        );
        // Nobody logged in: the address named nobody.
        assert!(
            !kept.iter().any(|line| line.starts_with("AUTH")),
            "{kept:?}"
        );

        // The same server under another name is not the one that was meant.
        let other = parse(
            &format!("smtps://127.0.0.1:{port}?to=a@example.com&from=alerts@example.com"),
            true,
        )
        .unwrap();
        let refused = send_trusting(
            &other,
            Kind::Email,
            &event(),
            true,
            Some(authority.as_bytes()),
        )
        .await
        .unwrap_err();
        assert!(refused.contains("did not take the mail"), "{refused}");
    }

    #[test]
    fn the_address_of_a_mail_server_says_who_the_mail_is_for() {
        // Anybody may name a mail server: the mail is handed over encrypted.
        let url = parse("smtp://mail.example.com?to=me@example.com", false).unwrap();
        assert_eq!(mail_port(&url), Some(587));
        let url = parse(
            "smtps://me%40example.com:x@mail.example.com?to=me@example.com",
            false,
        )
        .unwrap();
        assert_eq!(mail_port(&url), Some(465));
        let (to, from) = mail_parties(&url).unwrap();
        assert_eq!(to.len(), 1);
        // Sent in the name of who logs in, unless the address says otherwise.
        assert_eq!(from.email.to_string(), "me@example.com");
        let url = parse(
            "smtps://apikey:x@mail.example.com:2465?to=me@example.com",
            false,
        )
        .unwrap();
        assert_eq!(mail_port(&url), Some(2465));
        assert_eq!(
            mail_parties(&url).unwrap().1.email.to_string(),
            "merkeb@mail.example.com"
        );

        let nobody = parse("smtps://mail.example.com", false).unwrap_err();
        assert!(nobody.contains("?to=you@example.com"), "{nobody}");
        let wrong = parse("smtps://mail.example.com?to=not-an-address", false).unwrap_err();
        assert!(wrong.contains("is not an email address"), "{wrong}");
        let wrong = parse(
            "smtps://mail.example.com?to=a@example.com&from=nobody",
            false,
        )
        .unwrap_err();
        assert!(wrong.contains("to send from"), "{wrong}");
    }

    #[test]
    fn a_teams_channel_is_sent_a_card_with_the_text() {
        let url = Url::parse("https://contoso.webhook.office.com/webhookb2/x").unwrap();
        let (to, body, kind) = message(Kind::Teams, &url, &event());
        assert_eq!(to, url);
        assert_eq!(kind, "application/json");
        let sent: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(sent["type"], "message");
        let card = &sent["attachments"][0];
        assert_eq!(
            card["contentType"],
            "application/vnd.microsoft.card.adaptive"
        );
        assert_eq!(card["content"]["type"], "AdaptiveCard");
        assert_eq!(card["content"]["body"][0]["type"], "TextBlock");
        assert_eq!(card["content"]["body"][0]["text"], event().text);
        assert_eq!(card["content"]["body"][0]["wrap"], true);
    }
}
