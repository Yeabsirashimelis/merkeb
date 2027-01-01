use crate::config::{self, CONFIG_FILE, MerkebConfig};
use crate::detect::{self, Detected};
use crate::output;
use anyhow::{Context, Result, bail};
use std::path::Path;

/// Turn a directory name into a valid app name: lowercase letters, digits,
/// `-` and `_`, starting with a letter or digit.
pub fn app_name_from(dir_name: &str) -> String {
    let mut name: String = dir_name
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    name = name.trim_matches(|c| c == '-' || c == '_').to_string();
    name.truncate(48);
    if name.is_empty() {
        "app".to_string()
    } else {
        name
    }
}

/// The name of the app of one service of a project: the project's name
/// and the service's, whole. A long project name gives way, so that two
/// services never come out with the same name.
pub fn service_app_name(project: &str, service: &str) -> String {
    const LONGEST: usize = 48;
    let mut service = app_name_from(service);
    service.truncate(24);
    let service = service.trim_end_matches(['-', '_']);
    let mut project = app_name_from(project);
    project.truncate(LONGEST - 1 - service.len());
    let project = project.trim_end_matches(['-', '_']);
    format!("{project}-{service}")
}

/// The configuration for what was detected in `dir`, named after the
/// directory.
pub fn config_from(dir: &Path, detected: Detected) -> Result<MerkebConfig> {
    let folder = dir
        .file_name()
        .context("Could not read the directory name")?
        .to_string_lossy();
    Ok(MerkebConfig {
        name: app_name_from(&folder),
        runtime: detected.runtime,
        command: detected.command.unwrap_or_default(),
        r#static: detected.static_dir,
        dockerfile: detected.dockerfile,
        install: detected.install,
        build: detected.build,
        release: detected.release,
        start_timeout: None,
        memory: None,
        worker: false,
        persist: detected.persist,
        port: detected.port,
        server: None,
        also_on: Vec::new(),
        timezone: None,
        health_path: None,
        stop_timeout: None,
        id: None,
        services: None,
        database: crate::config::Wanted::of(&detect::databases(dir)),
        mounts: None,
        env: (!detected.env.is_empty()).then_some(detected.env),
        jobs: None,
    })
}

/// Why the project in `dir` cannot be set up by itself, when nothing in it
/// could be recognised.
pub fn unrecognised(dir: &Path) -> String {
    match detect::unsupported(dir) {
        Some(language) => format!(
            "This is a {language} project. merkeb installs Node.js, Bun, Deno, Python, Go and Rust on the server by itself, and {language} is not one of them.\n  Add a Dockerfile to the project and merkeb builds and runs that. Or, if {language} is installed on the server, create {CONFIG_FILE} by hand with at least\n    name = \"my-app\"\n    command = \"<command that starts it, listening on $PORT>\""
        ),
        None => format!(
            "Could not tell what kind of project this is (no package.json, requirements.txt, pyproject.toml, go.mod, Cargo.toml, deno.json, index.html or Dockerfile).\n  Create {CONFIG_FILE} by hand with at least:\n    name = \"my-app\"\n    command = \"<command that starts it>\""
        ),
    }
}

/// Say what the person deploying should know about what was detected.
pub fn explain(detected: &Detected) {
    for note in &detected.notes {
        output::warn(note);
    }
}

/// Look at the project in the current directory, write `merkeb.toml` for it
/// and say what was found. Used by `merkeb init`, and by `merkeb deploy` in a
/// project that has no `merkeb.toml` yet.
pub fn create_config() -> Result<MerkebConfig> {
    let dir = std::env::current_dir()?;
    let Some(detected) = detect::detect(&dir) else {
        bail!("{}", unrecognised(&dir));
    };
    // Nothing is written for a project that could only be run on a guess.
    if let Some(problem) = &detected.problem {
        bail!(
            "This {} project cannot be deployed as it is.\n  {problem}",
            detected.kind
        );
    }

    let kind = detected.kind.clone();
    let notes = detected.clone();
    let config = config_from(&dir, detected)?;
    config::save_config(&config)?;

    output::success(&format!("Created {CONFIG_FILE} for a {kind} project"));
    describe(&config);
    explain(&notes);
    Ok(config)
}

/// Print what a configuration will do, one line per setting.
pub fn describe(config: &MerkebConfig) {
    output::hint(&format!("name     {}", config.name));
    if let Some(runtime) = &config.runtime {
        output::hint(&format!(
            "runtime  {runtime} (installed on the server for you)"
        ));
    }
    if let Some(install) = &config.install {
        output::hint(&format!(
            "install  {install} (skipped when dependencies did not change)"
        ));
    }
    if let Some(build) = &config.build {
        output::hint(&format!("build    {build}"));
    }
    if let Some(release) = &config.release {
        output::hint(&format!("release  {release} (runs before each start)"));
    }
    if let Some(dockerfile) = &config.dockerfile {
        output::hint(&format!(
            "builds   {dockerfile} on the server, and runs the app as a container"
        ));
    }
    match &config.r#static {
        Some(dir) if dir == "." => output::hint("serves   the files in this directory"),
        Some(dir) => output::hint(&format!("serves   the files in {dir}/ after the build")),
        None if config.dockerfile.is_some() && config.command.trim().is_empty() => {}
        None => output::hint(&format!("command  {}", config.command)),
    }
    if let Some(port) = config.port {
        output::hint(&format!("port     {port}"));
    }
    if !config.persist.is_empty() {
        output::hint(&format!(
            "persist  {} (kept from one deploy to the next)",
            config.persist.join(", ")
        ));
    }
    for engine in config.engines() {
        output::hint(&format!(
            "database {} (created on the server for you, backed up daily)",
            shared::database::engine_title(engine)
        ));
    }
    for (path, to) in config.mounts.iter().flatten() {
        output::hint(&format!(
            "serves   {} under {path}{}",
            to.service(),
            if to.strip() {
                " (passed on without it)"
            } else {
                ""
            }
        ));
    }
    for (name, value) in config.env.iter().flatten() {
        output::hint(&format!("env      {name} = {value}"));
    }
}

pub fn init_project() -> Result<()> {
    if config::config_exists() {
        bail!("{CONFIG_FILE} already exists. Edit it, or delete it to start over.");
    }
    // A project of several services gets a merkeb.toml for each.
    let dir = std::env::current_dir()?;
    let services = crate::project::detect_services(&dir);
    if !services.is_empty() {
        crate::commands::deploy::create_project(&dir, services)?;
        output::hint(
            "Change anything that is wrong in the merkeb.toml files, then run `merkeb deploy` here to deploy them together.",
        );
        return Ok(());
    }
    let config = create_config()?;

    println!();
    if config.r#static.is_none()
        && config.port.is_none()
        && !config.worker
        && !config.command.contains("$PORT")
    {
        output::info("Your app must listen on the port in the PORT environment variable.");
        output::hint(
            "If it always listens on a fixed port instead, add `port = <number>` to merkeb.toml.",
        );
    }
    output::hint("Change anything that is wrong in merkeb.toml, then run `merkeb deploy`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_names_are_made_valid() {
        assert_eq!(app_name_from("My Cool App"), "my-cool-app");
        assert_eq!(app_name_from("api_v2"), "api_v2");
        assert_eq!(app_name_from("--weird--"), "weird");
        assert_eq!(app_name_from("!!!"), "app");
    }

    #[test]
    fn a_static_site_needs_no_command() {
        let config = config_from(
            Path::new("/work/My Site"),
            Detected {
                kind: "Vite static site".to_string(),
                runtime: Some("node@24".to_string()),
                build: Some("npm ci && npm run build".to_string()),
                static_dir: Some("dist".to_string()),
                ..Detected::default()
            },
        )
        .unwrap();
        assert_eq!(config.name, "my-site");
        assert_eq!(config.command, "");
        assert_eq!(config.r#static.as_deref(), Some("dist"));
        assert_eq!(config.port, None);
    }

    #[test]
    fn services_of_a_long_project_keep_names_of_their_own() {
        let long = "the-quarterly-reporting-dashboard-for-the-regional-offices";
        let api = service_app_name(long, "api");
        let web = service_app_name(long, "web");
        assert_ne!(api, web);
        assert_eq!(api, "the-quarterly-reporting-dashboard-for-the-re-api");
        assert!(api.len() <= 48 && web.len() <= 48);
        assert_eq!(service_app_name("shop", "Admin Panel"), "shop-admin-panel");
    }
}
