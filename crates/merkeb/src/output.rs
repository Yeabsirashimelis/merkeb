//! Terminal output helpers. Colours are plain ANSI codes and are dropped when
//! output is not a terminal or `NO_COLOR` is set, so piped output stays clean.

use shared::{AppInfo, AppStatus, LogEntry, ReleaseInfo, ServerInfo};
use std::io::IsTerminal;
use std::sync::OnceLock;

fn colors_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal())
}

fn paint(code: &str, text: &str) -> String {
    if colors_enabled() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

fn bold(text: &str) -> String {
    paint("1", text)
}
fn dim(text: &str) -> String {
    paint("2", text)
}
fn red(text: &str) -> String {
    paint("31", text)
}
fn green(text: &str) -> String {
    paint("32", text)
}
fn yellow(text: &str) -> String {
    paint("33", text)
}
fn blue(text: &str) -> String {
    paint("34", text)
}
fn cyan(text: &str) -> String {
    paint("36", text)
}

/// Pad `text` to `width` columns. Done before colouring so escape codes do
/// not count towards the width.
fn pad(text: &str, width: usize) -> String {
    format!("{text:<width$}")
}

pub fn success(msg: &str) {
    println!("{} {msg}", green(&bold("✔")));
}

pub fn error(msg: &str) {
    eprintln!("{} {msg}", red(&bold("✖")));
}

pub fn info(msg: &str) {
    println!("{} {msg}", cyan("→"));
}

pub fn warn(msg: &str) {
    println!("{}  {msg}", yellow(&bold("⚠")));
}

pub fn hint(msg: &str) {
    println!("{}", dim(&format!("  {msg}")));
}

fn rule(width: usize) {
    println!("{}", dim(&"─".repeat(width)));
}

fn kv(key: &str, value: &str) {
    println!("  {} {value}", bold(&pad(key, 10)));
}

/// A status padded to `width` and coloured by meaning.
fn status_cell(status: AppStatus, width: usize) -> String {
    let text = pad(status.as_str(), width);
    match status {
        AppStatus::RUNNING => green(&bold(&text)),
        AppStatus::PENDING => blue(&bold(&text)),
        AppStatus::STOPPED => yellow(&bold(&text)),
        AppStatus::CRASHED | AppStatus::FAILED => red(&bold(&text)),
    }
}

fn server_label(app: &AppInfo) -> String {
    match &app.server {
        Some(name) if app.server_online => name.clone(),
        Some(name) => format!("{name} {}", red("(offline)")),
        None => red("none (server was removed)"),
    }
}

/// The detail shown by `merkeb status`.
pub fn print_app(app: &AppInfo) {
    println!("{}", bold("Application status"));
    rule(46);
    kv("Name", &app.name);
    kv("ID", &app.id.to_string());
    kv("Server", &server_label(app));
    // Shared with others, or somebody else's: whose it is and how far
    // one's own part in it goes.
    if let Some(team) = &app.team {
        let role = app.role.as_deref().unwrap_or("owner");
        let whose = match &app.owner {
            Some(owner) if role != "owner" => {
                format!("{team} (you are a {role}; it is {owner}'s)")
            }
            _ => team.clone(),
        };
        kv("Team", &whose);
    }

    let mut status = status_cell(app.status, 0);
    if !app.server_online {
        status.push_str(&dim("  (last known)"));
    }
    kv("Status", &status);
    if let Some(message) = &app.message {
        kv("Detail", message);
    }
    // The servers it runs on besides the first, each with how it is there.
    for instance in &app.instances {
        let mut state = status_cell(instance.status, 0);
        if !instance.online {
            state.push_str(&dim("  (server offline; last known)"));
        } else if instance.status == AppStatus::RUNNING && instance.serving != app.release {
            // Still on the release before: the new one has not run on the
            // first server yet, or is on its way here.
            state.push_str(&dim(&format!(
                "  (release v{})",
                instance.serving.unwrap_or(0)
            )));
        }
        if let Some(message) = &instance.message
            && instance.status != AppStatus::RUNNING
        {
            state.push_str(&dim(&format!("  {message}")));
        }
        kv(&format!("On {}", instance.server), &state);
    }
    if let Some(health) = &app.health {
        kv("Health", health);
    }
    kv(
        "Release",
        &app.release
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "none".to_string()),
    );
    // The latest release is not always the one visitors get: a deploy that
    // failed, or is still building, leaves the one before it in place.
    if let Some(serving) = app.serving
        && app.release != Some(serving)
    {
        kv(
            "Serving",
            &format!("v{serving} (v{} is not live)", app.release.unwrap_or(0)),
        );
    }
    kv(
        "Port",
        &app.port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string()),
    );
    kv(
        "PID",
        &app.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string()),
    );
    kv("Restarts", &app.restarts.to_string());
    if let Some(command) = &app.command {
        kv("Command", command);
    }
    for domain in &app.domains {
        kv("URL", &format!("https://{domain}"));
    }
    rule(46);
}

/// The table shown by `merkeb apps`.
/// The servers of an app in one cell: its first, and the others after it.
fn servers_label(app: &AppInfo) -> String {
    let mut label = server_label(app);
    for instance in &app.instances {
        label.push_str(&format!(" +{}", instance.server));
    }
    label
}

pub fn print_apps(apps: &[AppInfo]) {
    if apps.is_empty() {
        info("You have no apps yet.");
        hint("Run `merkeb init` then `merkeb deploy` in a project directory.");
        return;
    }

    let name_width = apps.iter().map(|a| a.name.len()).max().unwrap_or(4).max(4);
    println!(
        "  {} {} {} {} {}",
        bold(&pad("NAME", name_width)),
        bold(&pad("STATUS", 8)),
        bold(&pad("RELEASE", 8)),
        bold(&pad("PORT", 6)),
        bold("SERVER")
    );
    rule(name_width + 46);
    for app in apps {
        println!(
            "  {} {} {} {} {}",
            pad(&app.name, name_width),
            status_cell(app.status, 8),
            pad(
                &match (app.serving, app.release) {
                    // What visitors get, when it is not the latest release.
                    (Some(serving), Some(latest)) if serving != latest => format!("v{serving}*"),
                    (_, Some(latest)) => format!("v{latest}"),
                    _ => "-".into(),
                },
                8
            ),
            pad(
                &app.port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".into()),
                6
            ),
            match &app.team {
                Some(team) => format!("{}  {}", servers_label(app), dim(&format!("team {team}"))),
                None => servers_label(app),
            },
        );
    }
    if apps
        .iter()
        .any(|app| app.serving.is_some() && app.serving != app.release)
    {
        hint(
            "* the release that is live; a newer one failed or is still being deployed. See `merkeb status`.",
        );
    }
}

/// The table shown by `merkeb server list`.
pub fn print_servers(servers: &[ServerInfo]) {
    if servers.is_empty() {
        info("No servers yet.");
        hint(
            "Set one up with `merkeb setup user@host`, or add another with `merkeb server add <name> user@host`.",
        );
        return;
    }

    let name_width = servers
        .iter()
        .map(|s| s.name.len())
        .max()
        .unwrap_or(4)
        .max(4);
    println!(
        "  {} {} {} {} {} {} {}",
        bold(&pad("NAME", name_width)),
        bold(&pad("STATUS", 8)),
        bold(&pad("APPS", 5)),
        bold(&pad("DOMAINS", 8)),
        bold(&pad("VERSION", 8)),
        bold(&pad("SYSTEM", 16)),
        bold("HOSTNAME")
    );
    rule(name_width + 68);
    for server in servers {
        let status = pad(server.status.as_str(), 8);
        let status = match server.status {
            shared::AgentStatus::ONLINE => green(&status),
            shared::AgentStatus::OFFLINE => yellow(&status),
            shared::AgentStatus::UNHEALTHY => red(&status),
        };
        let system = match (&server.os, &server.arch) {
            (Some(os), Some(arch)) => format!("{os}/{arch}"),
            _ => "-".to_string(),
        };
        // Domains need the reverse proxy that the installer sets up.
        let domains = if server.os.is_none() {
            "-"
        } else if server.proxy {
            "yes"
        } else {
            "no"
        };
        println!(
            "  {} {status} {} {} {} {} {}",
            pad(&server.name, name_width),
            pad(&server.apps.to_string(), 5),
            pad(domains, 8),
            pad(server.version.as_deref().unwrap_or("-"), 8),
            pad(&system, 16),
            server.hostname.as_deref().unwrap_or("-"),
        );
    }
}

/// One line of app output, prefixed with its time and origin.
pub fn print_log(entry: &LogEntry) {
    let time = entry
        .created_at
        .with_timezone(&chrono::Local)
        .format("%H:%M:%S");
    let tag = match entry.stream.as_str() {
        "stderr" => red("err"),
        "system" => cyan("sys"),
        _ => green("out"),
    };
    // An app on several servers: which of them said it.
    match &entry.server {
        Some(server) => println!(
            "{} {tag} {} {}",
            dim(&time.to_string()),
            dim(&format!("[{server}]")),
            entry.message
        ),
        None => println!("{} {tag} {}", dim(&time.to_string()), entry.message),
    }
}

/// The env-var table shown by `merkeb env list`.
pub fn print_env_table(env: &std::collections::BTreeMap<String, String>) {
    if env.is_empty() {
        info("No environment variables set.");
        return;
    }
    println!("{}", bold("Environment variables"));
    rule(40);
    for (key, value) in env {
        println!("  {} = {value}", cyan(&bold(key)));
    }
    rule(40);
}

pub fn print_releases(releases: &[ReleaseInfo]) {
    if releases.is_empty() {
        info("No releases yet. Run `merkeb deploy`.");
        return;
    }
    println!(
        "  {:<9} {:<18} {:>9}  COMMAND",
        "RELEASE", "CREATED", "SIZE"
    );
    rule(60);
    for release in releases {
        let marker = if release.current { "*" } else { " " };
        let state = if release.ready {
            ""
        } else {
            "  (upload incomplete)"
        };
        println!(
            "{marker} {:<9} {:<18} {:>6} KB  {}{state}",
            format!("v{}", release.version),
            release
                .created_at
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M"),
            release.size / 1024,
            release.command,
        );
    }
    rule(60);
    println!("  * is the release that is running");
}
