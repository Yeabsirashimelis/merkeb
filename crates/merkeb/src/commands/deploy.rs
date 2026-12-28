use crate::api::{ApiClient, is_not_found};
use crate::commands::{db_cmd, init};
use crate::config::{self, MerkebConfig};
use crate::detect;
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
    /// Whether to store `.env` as secrets on the first deploy. `None` asks.
    pub import_env: Option<bool>,
}

/// Create the app on the server the first time this project is deployed.
/// Returns its id and whether it was created just now.
async fn ensure_app(
    client: &ApiClient,
    config: &mut MerkebConfig,
    server: Option<String>,
    no_domain: bool,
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
            Err(e) if is_not_found(&e) => {
                output::warn(
                    "The app recorded in merkeb.toml no longer exists on the server. Creating it again.",
                );
                config.id = None;
            }
            Err(e) => return Err(e),
        }
    }

    let request = CreateApp {
        name: config.name.clone(),
        server: server.or_else(|| config.server.clone()),
        auto_domain: no_domain.then_some(false),
    };
    let app: AppInfo = client.post("/apps", &request).await?;

    config.id = Some(app.id);
    config.server = app.server.clone();
    config::save_config(config)
        .context("The app was created but merkeb.toml could not be updated")?;

    output::success(&format!(
        "Created app '{}' on server '{}'",
        app.name,
        app.server.as_deref().unwrap_or("?")
    ));
    Ok((app.id, true))
}

/// Variables a local `.env` holds that the deployed app should get: all of
/// them except the port, which the server decides.
fn dotenv_variables(content: &str) -> Vec<(String, String)> {
    init::parse_dotenv(content)
        .into_iter()
        .filter(|(name, value)| name != shared::PORT_ENV && !value.is_empty())
        .collect()
}

/// On the first deploy, offer to store what is in `.env` on the server as
/// secrets. The file itself is never uploaded.
async fn import_dotenv(
    client: &ApiClient,
    config: &MerkebConfig,
    app_id: Uuid,
    choice: Option<bool>,
) -> Result<()> {
    let Ok(content) = std::fs::read_to_string(".env") else {
        return Ok(());
    };
    // What merkeb.toml sets is already taken care of, and a secret of the
    // same name would override it with the value used on this computer.
    let configured = |name: &str| {
        config
            .env
            .as_ref()
            .is_some_and(|env| env.contains_key(name))
            // The same goes for the address of the database merkeb creates.
            || (config.database.is_some() && name == shared::database::URL_ENV)
    };
    let (placeholders, variables): (Vec<_>, Vec<_>) = dotenv_variables(&content)
        .into_iter()
        .filter(|(name, _)| !configured(name))
        .partition(|(_, value)| is_placeholder(value));
    // A signing key the app makes up for itself can be made up here; a
    // placeholder for anything else has no value worth sending.
    let (generated, skipped): (Vec<_>, Vec<_>) = placeholders
        .into_iter()
        .map(|(name, _)| name)
        .partition(|name| is_own_signing_secret(name));
    if variables.is_empty() && generated.is_empty() {
        if !skipped.is_empty() {
            warn_about_placeholders(&skipped);
        }
        return Ok(());
    }
    let names: Vec<&str> = variables
        .iter()
        .map(|(name, _)| name.as_str())
        .chain(generated.iter().map(String::as_str))
        .collect();

    let import = match choice {
        Some(choice) => choice,
        None if std::io::stdin().is_terminal() => {
            output::info(&format!(
                "Found .env with {} variable(s): {}",
                names.len(),
                names.join(", ")
            ));
            print!("  Store them on the server as encrypted secrets? [Y/n] ");
            std::io::stdout().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            !answer.trim().to_lowercase().starts_with('n')
        }
        None => false,
    };
    if !import {
        output::hint(
            ".env was left alone. Give the app what it needs with `merkeb secret set NAME=VALUE`.",
        );
        return Ok(());
    }

    let fresh = generated.iter().map(|name| (name.clone(), random_secret()));
    let mut stored = 0;
    for (name, value) in variables.into_iter().chain(fresh) {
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
    output::success(&format!(
        "Stored {stored} variable(s) from .env as secrets. Change them with `merkeb secret set`."
    ));
    if !generated.is_empty() {
        output::hint(&format!(
            "{} held a placeholder in .env, so a random value was generated for the server.",
            generated.join(", ")
        ));
    }
    if !skipped.is_empty() {
        warn_about_placeholders(&skipped);
    }
    Ok(())
}

fn warn_about_placeholders(names: &[String]) {
    output::warn(&format!(
        "Left out {} that still hold placeholder values in .env: {}",
        names.len(),
        names.join(", ")
    ));
    output::hint("The app runs without them. Give it real ones with `merkeb secret set NAME`.");
}

/// Whether a value is the stand-in an example file ships with, such as
/// `your-api-key`, rather than something that could work.
fn is_placeholder(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    const MARKS: &[&str] = &[
        "your-",
        "your_",
        "changeme",
        "change-me",
        "change_me",
        "change-this",
        "change_this",
        "change-in-production",
        "replace-me",
        "replace_me",
        "placeholder",
    ];
    MARKS.iter().any(|mark| value.contains(mark))
        || (value.starts_with('<') && value.ends_with('>'))
        || (value.len() >= 3 && value.chars().all(|c| c == 'x'))
        || value == "todo"
        || value == "secret"
}

/// Whether a variable is a key the app signs its own sessions or tokens
/// with. Any long random value does for those, unlike a key issued by
/// someone else.
fn is_own_signing_secret(name: &str) -> bool {
    let name = name.to_uppercase();
    const EXACT: &[&str] = &["SECRET_KEY", "SECRET_KEY_BASE", "APP_SECRET", "AUTH_SECRET"];
    const OWN: &[&str] = &["JWT", "SESSION", "COOKIE", "NEXTAUTH", "TOKEN_SECRET"];
    EXACT.contains(&name.as_str())
        || (name.contains("SECRET") && OWN.iter().any(|part| name.contains(part)))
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

/// Step one of a deploy, in the app's directory: make sure it has a
/// `merkeb.toml` and an app on the server.
async fn prepare(client: &ApiClient, options: &DeployOptions) -> Result<(MerkebConfig, Uuid)> {
    // No merkeb.toml yet: work the project out and write one.
    let mut config = if config::config_exists() {
        config::load_config()?
    } else {
        let config = init::create_config()?;
        println!();
        config
    };
    if options.no_database && config.database.take().is_some() {
        config::save_config(&config)?;
    }
    let (app_id, created) = ensure_app(
        client,
        &mut config,
        options.server.clone(),
        options.no_domain,
    )
    .await?;
    if config.database.is_some() {
        db_cmd::ensure_for_app(client, &config, app_id).await?;
    }
    if created {
        import_dotenv(client, &config, app_id, options.import_env).await?;
    }
    Ok((config, app_id))
}

/// The other services of the project that `config` mounts or refers to,
/// looked up through the project file in the parent directory.
async fn sibling_apps(
    client: &ApiClient,
    config: &MerkebConfig,
) -> Result<BTreeMap<String, AppInfo>> {
    let mut names: BTreeSet<String> = config
        .mounts
        .iter()
        .flatten()
        .map(|(_, s)| s.clone())
        .collect();
    for value in config.env.iter().flatten().map(|(_, value)| value) {
        names.extend(project::referenced_services(value));
    }
    let mut apps = BTreeMap::new();
    if names.is_empty() {
        return Ok(apps);
    }

    let here = std::env::current_dir()?;
    let root = here
        .parent()
        .context("This app refers to other services, but it has no parent directory")?;
    let project = project::load(root)?.with_context(|| {
        format!(
            "merkeb.toml refers to the service(s) {}, but the parent directory is not a merkeb project",
            names.iter().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    for name in names {
        if !project.services.contains(&name) {
            bail!(
                "merkeb.toml refers to the service '{name}', which the project does not have (it has {})",
                project.services.join(", ")
            );
        }
        let not_deployed = || {
            format!(
                "The service '{name}' has not been deployed yet. Run `merkeb deploy` in the project root to deploy them together."
            )
        };
        let id = config::load_config_in(&root.join(&name))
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

/// Step two of a deploy, in the app's directory: upload the project as a new
/// release and wait for it to run.
async fn release(
    client: &ApiClient,
    config: &MerkebConfig,
    app_id: Uuid,
    no_wait: bool,
) -> Result<Option<AppInfo>> {
    let siblings = sibling_apps(client, config).await?;

    if let Some(mounts) = &config.mounts {
        let request = MountsRequest {
            mounts: mounts
                .iter()
                .map(|(path, service)| MountTarget {
                    path: path.clone(),
                    app: siblings[service].id,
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

    output::info(&format!("Packing {}…", config.name));
    let dir = std::env::current_dir()?;
    let archive = tokio::task::spawn_blocking(move || pack::pack_project(&dir))
        .await
        .context("packing failed")??;
    let size_kb = archive.bytes.len() / 1024;

    let release: serde_json::Value = client
        .post(&format!("/apps/{app_id}/releases"), &release_config)
        .await
        .map_err(explain_old_server)?;
    let release_id = release["id"]
        .as_str()
        .context("The server did not return a release id")?;
    let version = release["version"].as_i64().unwrap_or(0);

    let after = last_log_id(client, app_id).await;

    output::info(&format!(
        "Uploading release v{version} ({} files, {size_kb} KB)…",
        archive.files
    ));
    let _: AppInfo = client
        .put_bytes(
            &format!("/apps/{app_id}/releases/{release_id}/artifact"),
            archive.bytes,
        )
        .await?;

    if no_wait {
        output::success(&format!("Release v{version} uploaded."));
        output::hint("Check progress with `merkeb status` or `merkeb logs -f`.");
        return Ok(None);
    }

    output::info("Waiting for the app to start…");
    let app = wait_until_running(client, app_id, after).await?;
    if app.status == AppStatus::RUNNING {
        print_running(&app);
    }
    Ok(Some(app))
}

/// Write the project file and a `merkeb.toml` for each service that has
/// none, wired to the others, and say what was found.
fn create_project(root: &Path, services: Vec<(String, detect::Detected)>) -> Result<Project> {
    let folder = root
        .file_name()
        .context("Could not read the directory name")?
        .to_string_lossy();
    let name = init::app_name_from(&folder);
    let wiring = project::wire(root, &services);

    output::success(&format!("Found {} services in {name}", services.len()));
    let mut notes = Vec::new();
    for (service, detected) in services
        .iter()
        .map(|(service, detected)| (service.clone(), detected.clone()))
    {
        let dir = root.join(&service);
        println!();
        output::info(&format!("{service}: {}", detected.kind));
        if dir.join(config::CONFIG_FILE).exists() {
            output::hint("has a merkeb.toml already, which is kept");
            continue;
        }
        let mut config = init::config_from(&dir, detected)?;
        config.name = init::app_name_from(&format!("{name}-{service}"));
        if let Some(found) = wiring.get(&service) {
            project::apply_wiring(&mut config, found);
            notes.extend(found.notes.iter().cloned());
        }
        config::save_config_in(&dir, &config)?;
        init::describe(&config);
    }
    for note in notes {
        output::warn(&note);
    }

    let project = Project {
        name,
        services: services.into_iter().map(|(service, _)| service).collect(),
    };
    project::save(root, &project)?;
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
    let mut prepared = Vec::new();
    for service in &project.services {
        std::env::set_current_dir(root.join(service))
            .with_context(|| format!("Could not enter the service directory '{service}'"))?;
        let (config, app_id) = prepare(client, &options).await?;
        prepared.push((service.clone(), config, app_id));
    }

    let mut needed = BTreeSet::new();
    for (_, config, _) in &prepared {
        needed.extend(config.mounts.iter().flatten().map(|(_, s)| s.clone()));
        for value in config.env.iter().flatten().map(|(_, value)| value) {
            needed.extend(project::referenced_services(value));
        }
    }
    prepared.sort_by_key(|(service, _, _)| !needed.contains(service));

    let mut running = Vec::new();
    for (service, config, app_id) in &prepared {
        println!();
        output::info(&format!("Deploying {service}…"));
        std::env::set_current_dir(root.join(service))?;
        if let Some(app) = release(client, config, *app_id, options.no_wait).await? {
            running.push((service.clone(), app));
        }
    }
    std::env::set_current_dir(root)?;

    if !running.is_empty() {
        println!();
        output::success(&format!("{} is live:", project.name));
        for (service, app) in &running {
            let address =
                public_url(app).unwrap_or_else(|| format!("port {}", app.port.unwrap_or(0)));
            output::hint(&format!("{service:<12} {address}"));
        }
    }
    Ok(())
}

pub async fn deploy_project(options: DeployOptions) -> Result<()> {
    let client = ApiClient::from_login()?;
    let root = std::env::current_dir()?;

    // A project of several services, already set up or found just now.
    let project = match project::load(&root)? {
        Some(project) => Some(project),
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
        return deploy_services(&client, &root, project, options).await;
    }

    let (config, app_id) = prepare(&client, &options).await?;
    release(&client, &config, app_id, options.no_wait).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_told_from_real_values() {
        for value in [
            "your-vapid-public-key",
            "your_api_key_here",
            "Your-App-Password",
            "JobTrack <your-email@gmail.com>",
            "<paste key>",
            "changeme",
            "super-secret-change-in-production",
            "xxxx",
        ] {
            assert!(is_placeholder(value), "{value}");
        }
        for value in [
            "smtp.gmail.com",
            "587",
            "false",
            "BPc9F0aX_real-looking-key",
            "postgresql://dev:dev@localhost:5432/shop",
            "me@yourcompany.com",
        ] {
            assert!(!is_placeholder(value), "{value}");
        }
    }

    #[test]
    fn only_the_apps_own_signing_keys_are_generated() {
        for name in [
            "JWT_SECRET",
            "SESSION_SECRET",
            "NEXTAUTH_SECRET",
            "SECRET_KEY",
            "jwt_refresh_secret",
        ] {
            assert!(is_own_signing_secret(name), "{name}");
        }
        for name in [
            "STRIPE_SECRET_KEY",
            "GITHUB_CLIENT_SECRET",
            "SMTP_PASS",
            "VAPID_PRIVATE_KEY",
            "JWT_EXPIRES_IN",
        ] {
            assert!(!is_own_signing_secret(name), "{name}");
        }
        assert_eq!(random_secret().len(), 64);
        assert_ne!(random_secret(), random_secret());
    }

    #[test]
    fn the_port_and_blank_values_are_not_taken_from_dotenv() {
        let variables =
            dotenv_variables("PORT=3001\nDATABASE_URL=postgres://x\nEMPTY=\nKEY='abc'\n");
        assert_eq!(
            variables,
            vec![
                ("DATABASE_URL".to_string(), "postgres://x".to_string()),
                ("KEY".to_string(), "abc".to_string()),
            ]
        );
    }
}
