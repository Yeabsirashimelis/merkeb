use crate::config::{self, CONFIG_FILE, MerkebConfig};
use crate::detect::{self, Detected};
use crate::output;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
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

/// Read `KEY=VALUE` lines from a `.env` file.
pub fn parse_dotenv(content: &str) -> BTreeMap<String, String> {
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("export ").unwrap_or(line).split_once('='))
        .map(|(key, value)| {
            let value = value.trim();
            let unquoted = value
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(value);
            (key.trim().to_string(), unquoted.to_string())
        })
        .filter(|(key, _)| !key.is_empty())
        .collect()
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
        install: None,
        build: detected.build,
        release: detected.release,
        start_timeout: None,
        memory: None,
        worker: false,
        persist: Vec::new(),
        port: None,
        server: None,
        health_path: None,
        stop_timeout: None,
        id: None,
        database: detect::database(dir).map(str::to_string),
        mounts: None,
        env: None,
    })
}

/// Look at the project in the current directory, write `merkeb.toml` for it
/// and say what was found. Used by `merkeb init`, and by `merkeb deploy` in a
/// project that has no `merkeb.toml` yet.
pub fn create_config() -> Result<MerkebConfig> {
    let dir = std::env::current_dir()?;
    let Some(detected) = detect::detect(&dir) else {
        bail!(
            "Could not tell what kind of project this is (no package.json, requirements.txt, go.mod, Cargo.toml or index.html).\n  Create {CONFIG_FILE} by hand with at least:\n    name = \"my-app\"\n    command = \"<command that starts it>\""
        );
    };

    let kind = detected.kind.clone();
    let config = config_from(&dir, detected)?;
    config::save_config(&config)?;

    output::success(&format!("Created {CONFIG_FILE} for a {kind} project"));
    describe(&config);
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
    if let Some(build) = &config.build {
        output::hint(&format!("build    {build}"));
    }
    if let Some(release) = &config.release {
        output::hint(&format!("release  {release} (runs before each start)"));
    }
    match &config.r#static {
        Some(dir) if dir == "." => output::hint("serves   the files in this directory"),
        Some(dir) => output::hint(&format!("serves   the files in {dir}/ after the build")),
        None => output::hint(&format!("command  {}", config.command)),
    }
    if config.database.is_some() {
        output::hint("database PostgreSQL (created on the server for you, backed up daily)");
    }
    for (path, service) in config.mounts.iter().flatten() {
        output::hint(&format!("serves   {service} under {path}"));
    }
    for (name, value) in config.env.iter().flatten() {
        output::hint(&format!("env      {name} = {value}"));
    }
}

pub fn init_project() -> Result<()> {
    if config::config_exists() {
        bail!("{CONFIG_FILE} already exists. Edit it, or delete it to start over.");
    }
    let config = create_config()?;

    println!();
    if config.r#static.is_none() {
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
    fn dotenv_parsing_handles_quotes_comments_and_export() {
        let env = parse_dotenv(
            "# comment\nPLAIN=value\nQUOTED=\"two words\"\nSINGLE='x'\nexport EXPORTED=1\nURL=postgres://u:p@h/db?a=b\n\nBROKEN\n",
        );
        assert_eq!(env["PLAIN"], "value");
        assert_eq!(env["QUOTED"], "two words");
        assert_eq!(env["SINGLE"], "x");
        assert_eq!(env["EXPORTED"], "1");
        assert_eq!(env["URL"], "postgres://u:p@h/db?a=b");
        assert_eq!(env.len(), 5);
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
}
