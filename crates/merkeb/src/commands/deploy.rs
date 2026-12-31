use crate::api::{ApiClient, is_not_found};
use crate::commands::{db_cmd, init};
use crate::config::{self, MerkebConfig};
use crate::detect;
use crate::dotenv;
use crate::output;
use crate::pack;
use crate::project::{self, Project};
use anyhow::{Context, Result, bail};
use shared::{
    AppInfo, AppStatus, CreateApp, DesiredState, LogEntry, MountTarget, MountsRequest,
    SecretChange, SecretValue,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// How long `merkeb deploy` waits for the app to come up. Builds can be slow.
const WAIT_LIMIT: Duration = Duration::from_secs(20 * 60);

pub struct DeployOptions {
    /// Server to deploy to, for the first deploy.
    pub server: Option<String>,
    pub no_wait: bool,
    pub no_domain: bool,
    /// Do not create the database the project was found to need.
    pub no_database: bool,
    /// Whether to store what `.env` holds as secrets. `None` asks.
    pub import_env: Option<bool>,
    /// Create the app here although merkeb.toml names one this login
    /// cannot see.
    pub new_app: bool,
    /// Make a new release even when nothing changed since the last one.
    pub force: bool,
    /// Deploy a preview of this name beside the app, not the app.
    pub preview: Option<String>,
}

/// Things made up once and used by every service of a project in one run:
/// a signing key two services share must be the same in both.
#[derive(Default)]
struct Shared {
    generated: BTreeMap<String, String>,
    /// Apps that were given something only a new start brings to them:
    /// secrets, a database.
    restart: BTreeSet<Uuid>,
}

/// Have the app run on the servers `merkeb.toml` lists besides its first,
/// and on no others.
async fn place(client: &ApiClient, config: &MerkebConfig, app_id: Uuid) -> Result<()> {
    // A preview runs beside its app's first server only.
    if config::preview_label().is_some() {
        return Ok(());
    }
    let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;
    let first = app.server.clone().unwrap_or_default();
    let mut wanted: Vec<String> = Vec::new();
    for name in &config.also_on {
        let name = name.trim();
        if name == first {
            continue;
        }
        if name.is_empty() {
            bail!("`also_on` in merkeb.toml has an empty name in it.");
        }
        if !wanted.iter().any(|has| has == name) {
            wanted.push(name.to_string());
        }
    }
    let mut now: Vec<&str> = app
        .instances
        .iter()
        .map(|instance| instance.server.as_str())
        .collect();
    let mut asked: Vec<&str> = wanted.iter().map(String::as_str).collect();
    now.sort_unstable();
    asked.sort_unstable();
    if now == asked {
        return Ok(());
    }
    let added: Vec<&str> = asked
        .iter()
        .filter(|name| !now.contains(name))
        .copied()
        .collect();
    let left: Vec<&str> = now
        .iter()
        .filter(|name| !asked.contains(name))
        .copied()
        .collect();
    let mut servers = vec![first.clone()];
    servers.extend(wanted.iter().cloned());
    let _: AppInfo = client
        .put(
            &format!("/apps/{app_id}/servers"),
            &shared::SetServers { servers },
        )
        .await
        .map_err(|e| {
            if is_not_found(&e) && !format!("{e:#}").contains("Server '") {
                anyhow::anyhow!(
                    "This server runs an older merkeb that cannot run an app on several servers yet. Upgrade it with `merkeb server upgrade user@host`, or take `also_on` out of merkeb.toml."
                )
            } else {
                e
            }
        })?;
    if !added.is_empty() {
        output::info(&format!(
            "{} now also runs on {}: '{first}' shares the requests out. A release goes there once it runs on '{first}'.",
            app.name,
            added.join(", ")
        ));
    }
    if !left.is_empty() {
        output::info(&format!(
            "{} no longer runs on {}.",
            app.name,
            left.join(", ")
        ));
    }
    Ok(())
}

/// How long the other servers of an app are waited for after its first
/// runs a release: each has to fetch it, build it and start it.
const OTHERS_LIMIT: Duration = Duration::from_secs(900);

/// Wait until the app's other servers run the release its first one
/// runs, and say how each of them did.
async fn wait_for_others(client: &ApiClient, app: &AppInfo) -> Result<()> {
    if app.instances.is_empty() {
        return Ok(());
    }
    let first = app.server.as_deref().unwrap_or("?");
    output::info(&format!(
        "Running on '{first}'. Waiting for {}…",
        app.instances
            .iter()
            .map(|instance| format!("'{}'", instance.server))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let started = Instant::now();
    let mut said: BTreeSet<String> = BTreeSet::new();
    let mut failed: Vec<String> = Vec::new();
    loop {
        let app: AppInfo = client.get(&format!("/apps/{}", app.id)).await?;
        for instance in &app.instances {
            if said.contains(&instance.server) {
                continue;
            }
            let reason = instance.message.as_deref().unwrap_or("no details");
            let verdict = if !instance.online {
                Some(Err(
                    "is offline. The release starts there by itself when the server is back"
                        .to_string(),
                ))
            } else if instance.status == AppStatus::RUNNING && instance.serving == app.release {
                Some(Ok(()))
            } else if matches!(instance.status, AppStatus::FAILED | AppStatus::CRASHED)
                && instance.serving != app.release
            {
                Some(Err(format!("did not start the release: {reason}")))
            } else {
                None
            };
            match verdict {
                Some(Ok(())) => {
                    output::success(&format!("Running on '{}'", instance.server));
                    said.insert(instance.server.clone());
                }
                Some(Err(why)) => {
                    failed.push(format!("'{}' {why}", instance.server));
                    said.insert(instance.server.clone());
                }
                None => {}
            }
        }
        if said.len() >= app.instances.len() {
            break;
        }
        if started.elapsed() > OTHERS_LIMIT {
            for instance in &app.instances {
                if !said.contains(&instance.server) {
                    failed.push(format!(
                        "'{}' is still not running it after {} minutes (last status: {})",
                        instance.server,
                        OTHERS_LIMIT.as_secs() / 60,
                        instance.status
                    ));
                }
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    if failed.is_empty() {
        return Ok(());
    }
    bail!(
        "The release runs on '{first}', but {}.\n  '{first}' answers every request meanwhile. See `merkeb status` and `merkeb logs`.",
        failed.join("; ")
    );
}

/// Create the app on the server the first time this project is deployed.
/// Returns its id and whether it was created just now.
async fn ensure_app(
    client: &ApiClient,
    config: &mut MerkebConfig,
    server: Option<String>,
    no_domain: bool,
    new_app: bool,
) -> Result<(Uuid, bool)> {
    if let Some(id) = config.id {
        match client.get::<AppInfo>(&format!("/apps/{id}")).await {
            Ok(app) => {
                if let Some(wanted) = &server
                    && app.server.as_deref() != Some(wanted.as_str())
                {
                    bail!(
                        "This app already runs on '{}'. To move it, run `merkeb delete` and deploy again with --server {wanted}.",
                        app.server.as_deref().unwrap_or("no server")
                    );
                }
                return Ok((id, false));
            }
            // `merkeb delete` takes the id out of merkeb.toml, so one that
            // is still there and unknown here belongs to another server or
            // account. Creating the app again in silence would leave two.
            Err(e) if is_not_found(&e) && !new_app => {
                let login = crate::auth::require_login()?;
                bail!(
                    "merkeb.toml belongs to an app that {} on {} does not have. You may be logged in to another server or account than the one it was deployed with, or it was deleted from another computer.\n  Log in to the right one, or create it here as a new app with `merkeb deploy --new`.",
                    login
                        .username
                        .map(|name| format!("'{name}'"))
                        .unwrap_or_else(|| "this login".to_string()),
                    client.server()
                );
            }
            Err(e) if is_not_found(&e) => {
                config.id = None;
                config.server = None;
            }
            Err(e) => return Err(e),
        }
    }

    let preview_of = config::preview_parent(Path::new("."));
    let request = CreateApp {
        name: config.name.clone(),
        server: server.or_else(|| config.server.clone()),
        auto_domain: no_domain.then_some(false),
        preview_of,
        preview: preview_of.and_then(|_| config::preview_label()),
    };
    let app: AppInfo = match client.post("/apps", &request).await {
        Ok(app) => app,
        Err(e)
            if e.downcast_ref::<crate::api::ApiFailure>()
                .is_some_and(|f| f.status == reqwest::StatusCode::CONFLICT) =>
        {
            // The name is taken by an app of this account. It may be this
            // very project, deployed from another computer.
            let existing: Vec<AppInfo> = client.get("/apps").await.unwrap_or_default();
            match existing.iter().find(|app| app.name == config.name) {
                Some(app) => bail!(
                    "You already have an app named '{}' (on server '{}'). If this directory is that app, add this line to merkeb.toml and deploy again:\n    id = \"{}\"\n  If it is another app, give it another `name` in merkeb.toml.",
                    app.name,
                    app.server.as_deref().unwrap_or("?"),
                    app.id
                ),
                None => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    // A server from before previews made an app like any other of it.
    if preview_of.is_some() && app.preview_of != preview_of {
        let _ = client.delete(&format!("/apps/{}", app.id)).await;
        bail!(
            "This server runs an older merkeb that does not make previews yet. Upgrade it with `merkeb server upgrade user@host`, then deploy again."
        );
    }

    config.id = Some(app.id);
    config.server = app.server.clone();
    config::save_config(config)
        .context("The app was created but merkeb.toml could not be updated")?;

    let what = if preview_of.is_some() {
        "Created the preview"
    } else {
        "Created app"
    };
    output::success(&format!(
        "{what} '{}' on server '{}'",
        app.name,
        app.server.as_deref().unwrap_or("?")
    ));
    Ok((app.id, true))
}

/// What the `.env` files hold for an app that its server does not have.
#[derive(Default)]
struct Offer {
    /// Variables to store as they are.
    store: Vec<(String, String)>,
    /// Signing keys that hold a placeholder: a value is made up for them.
    generate: Vec<String>,
    /// Left out, and why.
    left_out: Vec<(String, dotenv::LeftOut)>,
    files: Vec<String>,
}

/// Names the user said no to before, per app, so the question is not asked
/// again at every deploy. Kept on this computer.
fn declined_path() -> Result<std::path::PathBuf> {
    Ok(crate::auth::merkeb_home()?.join("env-declined.json"))
}

fn declined(app_id: Uuid) -> BTreeSet<String> {
    declined_path()
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<BTreeMap<String, BTreeSet<String>>>(&text).ok())
        .and_then(|mut all| all.remove(&app_id.to_string()))
        .unwrap_or_default()
}

fn remember_declined(app_id: Uuid, names: &[String]) {
    let Ok(path) = declined_path() else { return };
    let mut all: BTreeMap<String, BTreeSet<String>> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    all.entry(app_id.to_string())
        .or_default()
        .extend(names.iter().cloned());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string_pretty(&all) {
        let _ = std::fs::write(path, text);
    }
}

/// Work out what to offer from the `.env` files of the app in `dir`.
/// `on_server` are the names the server has already; `asked_for` is whether
/// the user passed `--import-env`, which offers again what was declined.
fn offer_from(
    dir: &Path,
    config: &MerkebConfig,
    on_server: &BTreeSet<String>,
    declined: &BTreeSet<String>,
) -> Offer {
    let (mut variables, files) = dotenv::load(dir);
    let mut files: Vec<String> = files.iter().map(|file| file.to_string()).collect();

    // A project's services often share one `.env` in the project's root.
    // Of that one, a service gets what its own code reads.
    if let Some((root, _, name)) = project::find(dir)
        && name != project::ROOT
    {
        let (shared, shared_files) = dotenv::load(&root);
        if !shared.is_empty() {
            let source = project::source_text(dir, &[]);
            let mut used = false;
            for (name, value) in shared {
                if !variables.contains_key(&name) && source.contains(&name) {
                    variables.insert(name, value);
                    used = true;
                }
            }
            if used {
                let up = "../".repeat(name.split('/').count());
                files.extend(shared_files.iter().map(|file| format!("{up}{file}")));
            }
        }
    }

    let configured = |name: &str| {
        // What merkeb.toml sets is taken care of there, and a secret of the
        // same name would override it with the value used on this computer.
        config
            .env
            .as_ref()
            .is_some_and(|env| env.contains_key(name))
            // The same goes for the database merkeb creates.
            || (config.database.is_some() && shared::database::provided_names().contains(&name))
    };
    let mut offer = Offer {
        files,
        ..Offer::default()
    };
    for (name, value) in variables {
        if name == shared::PORT_ENV
            || value.is_empty()
            || configured(&name)
            || on_server.contains(&name)
            || declined.contains(&name)
        {
            continue;
        }
        match dotenv::left_out(&name, &value) {
            Some(dotenv::LeftOut::Placeholder) if dotenv::is_own_signing_secret(&name) => {
                offer.generate.push(name)
            }
            Some(why) => offer.left_out.push((name, why)),
            None => offer.store.push((name, value)),
        }
    }
    offer
}

fn explain_left_out(left_out: &[(String, dotenv::LeftOut)]) {
    let named = |why: dotenv::LeftOut| -> Vec<&str> {
        left_out
            .iter()
            .filter(|(_, reason)| *reason == why)
            .map(|(name, _)| name.as_str())
            .collect()
    };
    let development = named(dotenv::LeftOut::Development);
    if !development.is_empty() {
        output::hint(&format!(
            "Not sent, because they switch the app to development: {}.",
            development.join(", ")
        ));
    }
    let local = named(dotenv::LeftOut::ThisComputer);
    if !local.is_empty() {
        output::warn(&format!(
            "Not sent, because they point at this computer: {}.",
            local.join(", ")
        ));
        output::hint(
            "If the app needs them on the server, give it real addresses with `merkeb secret set NAME=VALUE`.",
        );
    }
    let placeholders = named(dotenv::LeftOut::Placeholder);
    if !placeholders.is_empty() {
        output::warn(&format!(
            "Not sent, because they still hold placeholder values: {}.",
            placeholders.join(", ")
        ));
        output::hint("Give the app real ones with `merkeb secret set NAME`.");
    }
}

/// Offer to store what the `.env` files hold on the server as secrets:
/// everything the server does not have yet, at every deploy. The files
/// themselves are never uploaded.
async fn import_dotenv(
    client: &ApiClient,
    config: &MerkebConfig,
    app_id: Uuid,
    choice: Option<bool>,
    first_deploy: bool,
    shared: &mut Shared,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    let on_server: BTreeSet<String> = client
        .get::<Vec<shared::SecretInfo>>(&format!("/apps/{app_id}/secrets"))
        .await?
        .into_iter()
        .map(|secret| secret.name)
        .collect();
    // `--import-env` offers again what was said no to.
    let declined = if choice == Some(true) {
        BTreeSet::new()
    } else {
        declined(app_id)
    };
    let offer = offer_from(&dir, config, &on_server, &declined);

    if offer.store.is_empty() && offer.generate.is_empty() {
        // Said once, when the app is new: not at every deploy.
        if first_deploy && !offer.left_out.is_empty() {
            output::info(&format!("Looked at {}:", offer.files.join(", ")));
            explain_left_out(&offer.left_out);
        }
        return Ok(());
    }
    let names: Vec<String> = offer
        .store
        .iter()
        .map(|(name, _)| name.clone())
        .chain(offer.generate.iter().cloned())
        .collect();

    let import = match choice {
        Some(choice) => choice,
        None if std::io::stdin().is_terminal() => {
            output::info(&format!(
                "{} {} {} variable(s) the server does not have: {}",
                offer.files.join(", "),
                if offer.files.len() == 1 {
                    "has"
                } else {
                    "have"
                },
                names.len(),
                names.join(", ")
            ));
            print!("  Store them on the server as encrypted secrets? [Y/n] ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            !answer.trim().to_lowercase().starts_with('n')
        }
        None => {
            // Nobody to ask. Saying nothing would leave the app without
            // them and nobody the wiser.
            output::warn(&format!(
                "{} {} {} variable(s) the server does not have: {}",
                offer.files.join(", "),
                if offer.files.len() == 1 {
                    "has"
                } else {
                    "have"
                },
                names.len(),
                names.join(", ")
            ));
            output::hint(
                "They were not sent. Deploy with --import-env to store them as secrets, or with --no-import-env to leave them out for good.",
            );
            return Ok(());
        }
    };
    if !import {
        remember_declined(app_id, &names);
        output::hint(
            "Left alone, and not asked about again. Give the app what it needs with `merkeb secret set NAME=VALUE`, or deploy with --import-env.",
        );
        return Ok(());
    }

    let fresh: Vec<(String, String)> = offer
        .generate
        .iter()
        .map(|name| {
            let value = shared
                .generated
                .entry(name.clone())
                .or_insert_with(random_secret)
                .clone();
            (name.clone(), value)
        })
        .collect();
    let mut stored = 0;
    for (name, value) in offer.store.into_iter().chain(fresh) {
        let saved: Result<SecretChange> = client
            .put(
                &format!("/apps/{app_id}/secrets/{name}?restart=false"),
                &SecretValue { value },
            )
            .await;
        match saved {
            Ok(_) => stored += 1,
            Err(e) => output::warn(&format!("{name} was not stored: {e:#}")),
        }
    }
    if stored > 0 {
        shared.restart.insert(app_id);
    }
    output::success(&format!(
        "Stored {stored} variable(s) as secrets. Change them with `merkeb secret set`."
    ));
    if !offer.generate.is_empty() {
        output::hint(&format!(
            "{} held a placeholder, so a random value was made for the server.",
            offer.generate.join(", ")
        ));
    }
    explain_left_out(&offer.left_out);
    Ok(())
}

fn random_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

/// Id of the newest log line, so only lines from this deploy are shown.
async fn last_log_id(client: &ApiClient, app_id: Uuid) -> i64 {
    client
        .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?limit=1"))
        .await
        .ok()
        .and_then(|logs| logs.last().map(|l| l.id))
        .unwrap_or(0)
}

/// Print output as it arrives and return once the app is up or has failed.
pub async fn wait_until_running(
    client: &ApiClient,
    app_id: Uuid,
    mut after: i64,
) -> Result<AppInfo> {
    let started = Instant::now();

    loop {
        tokio::time::sleep(Duration::from_millis(800)).await;

        if let Ok(lines) = client
            .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?after={after}&limit=500"))
            .await
        {
            for line in &lines {
                output::print_log(line);
                after = line.id;
            }
        }

        let app: AppInfo = client.get(&format!("/apps/{app_id}")).await?;

        // The state can get here before the lines that explain it: wait for
        // them, so that what went wrong is on the screen above the verdict.
        if matches!(app.status, AppStatus::FAILED | AppStatus::CRASHED) {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            if let Ok(lines) = client
                .get::<Vec<LogEntry>>(&format!("/apps/{app_id}/logs?after={after}&limit=500"))
                .await
            {
                for line in &lines {
                    output::print_log(line);
                    after = line.id;
                }
            }
        }

        if !app.server_online {
            // Not a success: nothing was started, and a script that deploys
            // must not go on as if it had been.
            bail!(
                "Server '{}' is offline, so the release was stored but is not running. It starts by itself when the server is back; check with `merkeb status`.",
                app.server.as_deref().unwrap_or("?")
            );
        }

        match app.status {
            AppStatus::RUNNING => return Ok(app),
            AppStatus::FAILED if app.serving.is_some() => {
                bail!(
                    "The deploy failed: {}\n  Your site was not interrupted. See the output above, or run `merkeb logs`.",
                    app.message.as_deref().unwrap_or("no details")
                );
            }
            AppStatus::FAILED | AppStatus::CRASHED => {
                bail!(
                    "The app did not start: {}\n  See the output above, or run `merkeb logs`.",
                    app.message.as_deref().unwrap_or("no details")
                );
            }
            AppStatus::STOPPED if app.desired == DesiredState::Running => {
                bail!(
                    "The app exited right after starting ({}).\n  A server process should keep running. Check `command` in merkeb.toml.",
                    app.message.as_deref().unwrap_or("no details")
                );
            }
            _ => {}
        }

        if started.elapsed() > WAIT_LIMIT {
            bail!(
                "Still not running after {} minutes (last status: {}). The deploy continues on the server; check `merkeb status`.",
                WAIT_LIMIT.as_secs() / 60,
                app.status
            );
        }
    }
}

/// A server from before ports could be chosen for the app refuses port 0.
fn explain_old_server(error: anyhow::Error) -> anyhow::Error {
    if error.to_string().contains("`command` cannot be empty") {
        return error.context(
            "This server runs an older merkeb that does not build Dockerfiles yet. Upgrade it with `merkeb server upgrade user@host`, then deploy again",
        );
    }
    if error.to_string().contains("`port` must be between") {
        error.context(
            "This server runs an older merkeb that needs a port. Upgrade it with `merkeb server upgrade user@host`, or add `port = 3000` to merkeb.toml",
        )
    } else {
        error
    }
}

pub fn print_running(app: &AppInfo) {
    output::success(&format!(
        "{} is running (release v{})",
        app.name,
        app.release.unwrap_or(0)
    ));
    // An app with an address is reached there; its port is the proxy's business.
    if let Some(port) = app.port
        && app.domains.is_empty()
    {
        output::hint(&format!(
            "Listening on port {port} on server '{}'",
            app.server.as_deref().unwrap_or("?")
        ));
    }
    for domain in &app.domains {
        output::hint(&format!("https://{domain}"));
    }
}

/// Open each of the app's addresses the way its visitors will, and say
/// what is in the way when one does not open. The app itself is running
/// either way.
async fn check_address(client: &ApiClient, app: &AppInfo) {
    let urls: Vec<String> = app
        .domains
        .iter()
        .map(|domain| format!("https://{domain}"))
        .collect();
    // All at once: each may wait a while for its certificate.
    let asked: Vec<_> = urls
        .iter()
        .map(|url| {
            let url = url.clone();
            tokio::spawn(async move { crate::reach::address(&url).await })
        })
        .collect();
    let mut answers = Vec::new();
    for answer in asked {
        answers.push(answer.await.unwrap_or(crate::reach::Address::Works));
    }
    let mut logs: Option<Vec<LogEntry>> = None;
    for (url, answer) in urls.iter().zip(answers) {
        match answer {
            crate::reach::Address::Works => {}
            crate::reach::Address::Unreachable => {
                output::warn(&format!(
                    "{url} does not open from this computer: nothing answers there on port 443."
                ));
                output::hint(
                    "If it is a domain of your own, check that its DNS record points at the server. Otherwise allow incoming TCP 80 and 443 in your hosting provider's firewall (security group, network security group, security list).",
                );
            }
            crate::reach::Address::NoCertificate => {
                // The agent writes the reason into the app's log once it
                // knows.
                if logs.is_none() {
                    logs = client
                        .get::<Vec<LogEntry>>(&format!("/apps/{}/logs?limit=300", app.id))
                        .await
                        .ok();
                }
                let reason = logs.iter().flatten().rev().find(|line| {
                    line.message
                        .starts_with(&format!("{url} has no certificate yet"))
                });
                match reason {
                    Some(reason) => output::warn(&reason.message),
                    None => {
                        output::warn(&format!(
                            "{url} has no certificate yet, so browsers will refuse it for now."
                        ));
                        output::hint(
                            "The server asks for one as soon as the address exists, which mostly takes under a minute. If it stays this way, `merkeb logs` says why within a few minutes.",
                        );
                    }
                }
            }
        }
    }
}

/// The address people reach an app at: its own domain when it has one,
/// otherwise the automatic one.
pub fn public_url(app: &AppInfo) -> Option<String> {
    app.domains
        .iter()
        .rev()
        .find(|domain| !domain.ends_with(".sslip.io"))
        .or(app.domains.first())
        .map(|domain| format!("https://{domain}"))
}

/// What in a configuration cannot be had without a domain: an address to
/// fill in, or other services served under this one's address.
fn needs_address(config: &MerkebConfig) -> Option<String> {
    config
        .env
        .iter()
        .flatten()
        .find_map(|(_, value)| project::wanted_address(value))
        .or_else(|| {
            config
                .mounts
                .iter()
                .flatten()
                .next()
                .map(|(path, _)| format!("the mount at {path}"))
        })
}

/// `--no-domain` on a project that is wired by addresses: said before
/// anything is created, not when the first release cannot be filled in.
fn refuse_no_domain(config: &MerkebConfig, options: &DeployOptions) -> Result<()> {
    if options.no_domain
        && config.id.is_none()
        && let Some(what) = needs_address(config)
    {
        bail!(
            "'{}' is set up with {what} in its merkeb.toml, which needs the app to have an address, and --no-domain creates it without one.\n  Deploy without --no-domain, or take that out of merkeb.toml first.",
            config.name
        );
    }
    Ok(())
}

/// Step one of a deploy, in the app's directory: make sure it has a
/// `merkeb.toml` and an app on the server.
async fn prepare(
    client: &ApiClient,
    options: &DeployOptions,
    shared: &mut Shared,
) -> Result<(MerkebConfig, Uuid)> {
    // No merkeb.toml yet: work the project out and write one.
    let mut config = if config::config_exists() {
        config::load_config()?
    } else if config::preview_label().is_some() {
        bail!(
            "There is no merkeb.toml here, and a preview is of an app that is there. Run `merkeb deploy` once, and commit the merkeb.toml it writes."
        );
    } else {
        let config = init::create_config()?;
        println!();
        config
    };
    if options.no_database && config.database.take().is_some() {
        config::save_config(&config)?;
    }
    refuse_no_domain(&config, options)?;
    let (app_id, created) = ensure_app(
        client,
        &mut config,
        options.server.clone(),
        options.no_domain,
        options.new_app,
    )
    .await?;
    place(client, &config, app_id).await?;
    if config.database.is_some() && db_cmd::ensure_for_app(client, &config, app_id, created).await?
    {
        shared.restart.insert(app_id);
    }
    import_dotenv(client, &config, app_id, options.import_env, created, shared).await?;
    Ok((config, app_id))
}

/// The other services of the project that `config` mounts or refers to,
/// looked up through the project this app is a service of.
async fn sibling_apps(
    client: &ApiClient,
    config: &MerkebConfig,
) -> Result<BTreeMap<String, AppInfo>> {
    let mut names: BTreeSet<String> = config
        .mounts
        .iter()
        .flatten()
        .map(|(_, to)| to.service().to_string())
        .collect();
    for value in config.env.iter().flatten().map(|(_, value)| value) {
        names.extend(project::referenced_services(value));
    }
    let mut apps = BTreeMap::new();
    if names.is_empty() {
        return Ok(apps);
    }

    let here = std::env::current_dir()?;
    let (root, project, _) = project::find(&here).with_context(|| {
        format!(
            "merkeb.toml refers to the service(s) {}, but this directory is not part of a merkeb project: the directory above has no merkeb.toml that lists it under `services`",
            names.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    for name in names {
        if !project.has(&name) {
            bail!(
                "merkeb.toml refers to the service '{name}', which the project does not have (it has {})",
                project.names().join(", ")
            );
        }
        let not_deployed = || {
            format!(
                "The service '{name}' has not been deployed yet. Run `merkeb deploy` in the project root to deploy them together."
            )
        };
        let id = config::load_config_in(&project.dir(&root, &name))
            .ok()
            .and_then(|sibling| sibling.id)
            .with_context(not_deployed)?;
        let app: AppInfo = client
            .get(&format!("/apps/{id}"))
            .await
            .with_context(not_deployed)?;
        apps.insert(name, app);
    }
    Ok(apps)
}

/// What a release is made from, in one value: its files and its settings.
fn fingerprint(archive_sha256: &str, config: &shared::ReleaseConfig) -> String {
    let mut all = serde_json::to_vec(config).unwrap_or_default();
    all.push(0);
    all.extend_from_slice(archive_sha256.as_bytes());
    crate::releases::sha256_hex(&all)
}

/// A size as people say it.
fn readable(bytes: u64) -> String {
    if bytes >= 10 * 1024 * 1024 {
        format!("{} MB", bytes / 1024 / 1024)
    } else {
        format!("{} KB", bytes.div_ceil(1024))
    }
}

/// Say what packing did that is not plain to see.
fn explain_packing(archive: &pack::Archive) {
    let list = |names: &[String]| {
        let shown: Vec<&str> = names.iter().take(6).map(String::as_str).collect();
        match names.len() - shown.len() {
            0 => shown.join(", "),
            more => format!("{} and {more} more", shown.join(", ")),
        }
    };
    if !archive.kept_back.is_empty() {
        output::warn(&format!(
            "Not uploaded, because they hold passwords or keys of this computer: {}",
            list(&archive.kept_back)
        ));
        output::hint(
            "If the app needs one on the server, add a line `!<name>` to .merkebignore, or store its values with `merkeb secret set`.",
        );
    }
    if !archive.secrets.is_empty() {
        output::warn(&format!(
            "Uploaded with the project, and holding a key or a password: {}",
            list(&archive.secrets)
        ));
        output::hint(
            "That is right if the app or its install reads them on the server. To keep one here, name it in .merkebignore.",
        );
    }
    if !archive.mended.is_empty() {
        output::info(&format!(
            "Windows line endings were made Unix ones in the copy that is uploaded: {}",
            list(&archive.mended)
        ));
    }
}

/// Step two of a deploy, in the app's directory: upload the project as a new
/// release and wait for it to run.
async fn release(
    client: &ApiClient,
    config: &MerkebConfig,
    app_id: Uuid,
    no_wait: bool,
    force: bool,
) -> Result<Option<AppInfo>> {
    let siblings = sibling_apps(client, config).await?;

    if let Some(mounts) = &config.mounts {
        let request = MountsRequest {
            mounts: mounts
                .iter()
                .map(|(path, to)| MountTarget {
                    path: path.clone(),
                    app: siblings[to.service()].id,
                    strip: to.strip(),
                })
                .collect(),
        };
        let _: serde_json::Value = client
            .put(&format!("/apps/{app_id}/mounts"), &request)
            .await?;
    }

    // Fill in the addresses the configuration refers to.
    let mut release_config = config.release_config();
    if release_config
        .env
        .values()
        .any(|value| value.contains("${"))
    {
        let own: AppInfo = client.get(&format!("/apps/{app_id}")).await?;
        let own_url = public_url(&own);
        let urls: BTreeMap<String, String> = siblings
            .iter()
            .filter_map(|(name, app)| Some((name.clone(), public_url(app)?)))
            .collect();
        for (name, value) in release_config.env.iter_mut() {
            *value = project::expand(value, own_url.as_deref(), &urls)
                .with_context(|| format!("Could not fill in {name} in merkeb.toml"))?;
        }
    }

    let dir = std::env::current_dir()?;
    if let Some(dockerfile) = release_config.contained()
        && !dir.join(dockerfile).is_file()
    {
        bail!(
            "`dockerfile` in merkeb.toml names '{dockerfile}', and there is no such file in the project."
        );
    }
    output::info(&format!("Packing {}…", config.name));
    // The other services of a project that lie inside this app's directory
    // are apps of their own: they are not part of this one.
    let apart: Vec<std::path::PathBuf> = config
        .services
        .iter()
        .flatten()
        .filter_map(|service| service.split('/').next().map(|top| dir.join(top)))
        .collect();
    let options = pack::Options {
        apart,
        builds: release_config
            .build
            .as_deref()
            .is_some_and(|build| !build.trim().is_empty()),
        static_dir: release_config.static_dir.clone(),
    };
    let archive = tokio::task::spawn_blocking(move || pack::pack_project(&dir, &options))
        .await
        .context("packing failed")??;

    // The same files with the same settings as the release that is
    // running: there is nothing to deploy.
    let source = fingerprint(&archive.sha256, &release_config);
    if !force {
        let now: AppInfo = client.get(&format!("/apps/{app_id}")).await?;
        if now.source.as_deref() == Some(source.as_str())
            && now.desired == shared::DesiredState::Running
            && now.status == shared::AppStatus::RUNNING
        {
            output::success(&format!(
                "{} has not changed: release v{} keeps running",
                config.name,
                now.release.unwrap_or_default()
            ));
            if let Some(url) = public_url(&now) {
                output::hint(&url);
            }
            return Ok(Some(now));
        }
    }
    release_config.source = Some(source);
    explain_packing(&archive);

    let release: serde_json::Value = client
        .post_with(
            &format!("/apps/{app_id}/releases"),
            &release_config,
            (shared::ARCHIVE_SIZE_HEADER, archive.size.to_string()),
        )
        .await
        .map_err(explain_old_server)?;
    let release_id = release["id"]
        .as_str()
        .context("The server did not return a release id")?;
    let version = release["version"].as_i64().unwrap_or(0);
    // A server from before Dockerfiles drops the setting unread, and would
    // start the app without its container.
    if release_config.dockerfile.is_some() && release["dockerfile"].as_bool() != Some(true) {
        bail!(
            "This server runs an older merkeb that does not build Dockerfiles yet. Upgrade it with `merkeb server upgrade user@host`, then deploy again."
        );
    }

    let after = last_log_id(client, app_id).await;

    output::info(&format!(
        "Uploading release v{version} ({} files, {})…",
        archive.files,
        readable(archive.size)
    ));
    let _: AppInfo = client
        .upload(
            &format!("/apps/{app_id}/releases/{release_id}/artifact"),
            archive.path(),
        )
        .await?;
    drop(archive);

    if no_wait {
        output::success(&format!("Release v{version} uploaded."));
        output::hint("Check progress with `merkeb status` or `merkeb logs -f`.");
        return Ok(None);
    }

    output::info("Waiting for the app to start…");
    let app = wait_until_running(client, app_id, after).await?;
    if app.status == AppStatus::RUNNING {
        wait_for_others(client, &app).await?;
        print_running(&app);
        check_address(client, &app).await;
    }
    Ok(Some(app))
}

/// Write the project file and a `merkeb.toml` for each service that has
/// none, wired to the others, and say what was found.
pub fn create_project(root: &Path, services: Vec<(String, detect::Detected)>) -> Result<Project> {
    let folder = root
        .file_name()
        .context("Could not read the directory name")?
        .to_string_lossy();
    let name = init::app_name_from(&folder);
    let wiring = project::wire(root, &services);
    let below: Vec<String> = services
        .iter()
        .map(|(service, _)| service.clone())
        .filter(|service| service != project::ROOT)
        .collect();
    let root_app = below.len() < services.len();

    // Nothing is written when one of them cannot be deployed as it is.
    for (service, detected) in &services {
        if let Some(problem) = &detected.problem {
            bail!(
                "{service} ({}) cannot be deployed as it is.\n  {problem}",
                detected.kind
            );
        }
    }

    output::success(&format!("Found {} services in {name}", services.len()));
    let mut notes = Vec::new();
    for (service, detected) in services {
        let dir = project::service_dir(root, &service);
        println!();
        if service == project::ROOT {
            output::info(&format!("{service} (this directory): {}", detected.kind));
        } else {
            output::info(&format!("{service}: {}", detected.kind));
        }
        if dir.join(config::CONFIG_FILE).exists() {
            output::hint("has a merkeb.toml already, which is kept");
            continue;
        }
        let found_out = detected.clone();
        let mut config = init::config_from(&dir, detected)?;
        config.name = if service == project::ROOT {
            name.clone()
        } else {
            init::service_app_name(&name, &service)
        };
        if service == project::ROOT {
            config.services = Some(below.clone());
        }
        if let Some(found) = wiring.get(&service) {
            project::apply_wiring(&mut config, found);
            notes.extend(found.notes.iter().cloned());
        }
        config::save_config_in(&dir, &config)?;
        init::describe(&config);
        init::explain(&found_out);
    }
    for note in notes {
        output::warn(&note);
    }

    let project = Project {
        name,
        services: below,
        root_app,
    };
    if !root_app {
        project::save(root, &project)?;
    }
    println!();
    Ok(project)
}

/// Deploy every service of a project: create the apps first, so each has an
/// address the others can be given, then release them, the ones others
/// depend on first.
async fn deploy_services(
    client: &ApiClient,
    root: &Path,
    project: Project,
    options: DeployOptions,
) -> Result<()> {
    // Before any app is created: all of them can be, or none is.
    for service in &project.names() {
        if let Ok(config) = config::load_config_in(&project.dir(root, service)) {
            refuse_no_domain(&config, &options)?;
        }
    }
    let mut prepared = Vec::new();
    let mut shared = Shared::default();
    for service in &project.names() {
        std::env::set_current_dir(project.dir(root, service))
            .with_context(|| format!("Could not enter the service directory '{service}'"))?;
        let (config, app_id) = prepare(client, &options, &mut shared)
            .await
            .with_context(|| format!("The service '{service}' could not be set up"))?;
        prepared.push((service.clone(), config, app_id));
    }

    let mut needed = BTreeSet::new();
    for (_, config, _) in &prepared {
        needed.extend(
            config
                .mounts
                .iter()
                .flatten()
                .map(|(_, to)| to.service().to_string()),
        );
        for value in config.env.iter().flatten().map(|(_, value)| value) {
            needed.extend(project::referenced_services(value));
        }
    }
    prepared.sort_by_key(|(service, _, _)| !needed.contains(service));

    // One that fails does not keep the others from being deployed: they
    // are apps of their own, and what went wrong is said at the end.
    let mut running = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    for (service, config, app_id) in &prepared {
        println!();
        output::info(&format!("Deploying {service}…"));
        std::env::set_current_dir(project.dir(root, service))?;
        let force = options.force || shared.restart.contains(app_id);
        match release(client, config, *app_id, options.no_wait, force).await {
            Ok(Some(app)) if app.status == shared::AppStatus::RUNNING => {
                running.push((service.clone(), app));
            }
            Ok(Some(app)) => failed.push((
                service.clone(),
                app.message
                    .unwrap_or_else(|| format!("it is {}", app.status.as_str().to_lowercase())),
            )),
            Ok(None) => {}
            Err(e) => {
                output::error(&format!("{service}: {e:#}"));
                failed.push((service.clone(), format!("{e:#}")));
            }
        }
    }
    std::env::set_current_dir(root)?;

    println!();
    if !running.is_empty() {
        let all = if failed.is_empty() { "" } else { ", in part" };
        output::success(&format!("{} is live{all}:", project.name));
        for (service, app) in &running {
            let address =
                public_url(app).unwrap_or_else(|| format!("port {}", app.port.unwrap_or(0)));
            output::hint(&format!("{service:<12} {address}"));
        }
    }
    if !failed.is_empty() {
        output::error(&format!(
            "{} of {} services did not deploy:",
            failed.len(),
            prepared.len()
        ));
        for (service, why) in &failed {
            let first = why.lines().next().unwrap_or_default();
            output::hint(&format!("{service:<12} {first}"));
        }
        output::hint(
            "`merkeb logs` in a service's directory shows what happened. `merkeb deploy` here tries again; what has not changed is left running.",
        );
        bail!("{} did not deploy completely", project.name);
    }
    Ok(())
}

pub async fn deploy_project(mut options: DeployOptions) -> Result<()> {
    let client = ApiClient::from_login()?;
    let Some(label) = options.preview.clone() else {
        return deploy_here(&client, options).await;
    };
    let label = label.trim().to_string();
    if !shared::preview_label_ok(&label) {
        bail!(
            "'{label}' cannot be the name of a preview. Use 1 to 20 lowercase letters, digits and '-', such as pr-12."
        );
    }
    let existing: Vec<AppInfo> = client.get("/apps").await?;
    config::start_preview(
        &label,
        existing
            .iter()
            .filter(|app| app.preview.as_deref() == Some(label.as_str()))
            .filter_map(|app| Some((app.preview_of?, app.id)))
            .collect(),
    );
    // Its secrets are the app's own, copied when it is made: nothing of
    // this computer is asked for.
    options.import_env = Some(false);
    let deployed = deploy_here(&client, options).await;
    // Where it is, also when a part of it did not come up.
    let said =
        crate::commands::preview_cmd::report(&client, &label, &config::preview_parents()).await;
    deployed.and(said)
}

async fn deploy_here(client: &ApiClient, options: DeployOptions) -> Result<()> {
    let root = std::env::current_dir()?;

    // A project of several services, already set up or found just now.
    let project = match project::load(&root)? {
        Some(project) => Some(project),
        None if !config::config_exists() && config::preview_label().is_some() => None,
        None if !config::config_exists() => {
            let services = project::detect_services(&root);
            if services.is_empty() {
                None
            } else {
                Some(create_project(&root, services)?)
            }
        }
        None => None,
    };
    if let Some(project) = project {
        return deploy_services(client, &root, project, options).await;
    }

    let mut shared = Shared::default();
    let (config, app_id) = prepare(client, &options, &mut shared).await?;
    let force = options.force || shared.restart.contains(&app_id);
    release(client, &config, app_id, options.no_wait, force).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(files: &[(&str, &str)], config: &str, on_server: &[&str]) -> Offer {
        let root = std::env::temp_dir().join(format!("merkeb-offer-{}", Uuid::new_v4()));
        for (name, content) in files {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let config = config::parse_config(config).unwrap();
        let on_server = on_server.iter().map(|name| name.to_string()).collect();
        let offer = offer_from(&root.join("api"), &config, &on_server, &BTreeSet::new());
        std::fs::remove_dir_all(root).ok();
        offer
    }

    #[test]
    fn only_what_the_server_lacks_and_can_use_is_offered() {
        let offer = offered(
            &[
                (
                    "api/.env",
                    "PORT=3001\nNODE_ENV=development\nSMTP_HOST=smtp.example.com\nJWT_SECRET=your-secret\nSTRIPE_KEY=your-stripe-key\nFRONTEND=http://localhost:3000\nDATABASE_URL=postgres://dev@localhost/shop\nAPI_URL=http://localhost:3001\nOLD=1\nEMPTY=\n",
                ),
                // Written for production: wins over .env.
                ("api/.env.production", "SMTP_HOST=smtp.real.example.com\n"),
            ],
            "name = \"api\"\ncommand = \"x\"\ndatabase = \"postgres\"\n[env]\nAPI_URL = \"${url}\"\n",
            &["OLD"],
        );
        assert_eq!(
            offer.store,
            [("SMTP_HOST".to_string(), "smtp.real.example.com".to_string())]
        );
        assert_eq!(offer.generate, ["JWT_SECRET"]);
        let mut left: Vec<&str> = offer
            .left_out
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        left.sort_unstable();
        assert_eq!(left, ["FRONTEND", "NODE_ENV", "STRIPE_KEY"]);
        assert_eq!(offer.files, [".env", ".env.production"]);
    }

    #[test]
    fn a_service_gets_what_it_reads_of_the_projects_shared_env_file() {
        let offer = offered(
            &[
                ("merkeb.toml", "name = \"shop\"\nservices = [\"api\"]\n"),
                (
                    ".env",
                    "MAIL_FROM=shop@example.com\nWEB_ONLY=1\nSHARED=root\n",
                ),
                ("api/.env", "SHARED=own\n"),
                (
                    "api/index.js",
                    "send(process.env.MAIL_FROM, process.env.SHARED)\n",
                ),
            ],
            "name = \"api\"\ncommand = \"x\"\n",
            &[],
        );
        assert_eq!(
            offer.store,
            [
                ("MAIL_FROM".to_string(), "shop@example.com".to_string()),
                ("SHARED".to_string(), "own".to_string()),
            ]
        );
        assert_eq!(offer.files, [".env", "../.env"]);
    }

    #[test]
    fn a_release_is_the_same_only_with_the_same_files_and_settings() {
        let config = config::parse_config("name = \"api\"\ncommand = \"node x\"\n")
            .unwrap()
            .release_config();
        let same = fingerprint("files", &config);
        assert_eq!(same, fingerprint("files", &config));
        assert_ne!(same, fingerprint("other files", &config));
        let mut changed = config.clone();
        changed.env.insert("A".to_string(), "b".to_string());
        assert_ne!(same, fingerprint("files", &changed));
    }

    #[test]
    fn made_up_secrets_are_long_and_differ() {
        assert_eq!(random_secret().len(), 64);
        assert_ne!(random_secret(), random_secret());
    }
}
