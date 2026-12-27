use crate::config::{self, CONFIG_FILE, MerkebConfig};
use crate::output;
use anyhow::{Context, Result, bail};
use shared::runtime;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// How to build and start a project, as far as it can be guessed from its files.
#[derive(Debug, PartialEq)]
pub struct Detected {
    /// Runtime to install on the server, e.g. `node@22`.
    pub runtime: String,
    pub command: String,
    pub build: Option<String>,
}

fn detect_node(dir: &Path) -> Detected {
    let scripts = fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|json| json.get("scripts").cloned())
        .unwrap_or_default();
    let has = |name: &str| scripts.get(name).and_then(|v| v.as_str()).is_some();

    let command = if has("start") {
        "npm start".to_string()
    } else if let Some(entry) = ["server.js", "index.js", "app.js", "main.js"]
        .iter()
        .find(|f| dir.join(f).exists())
    {
        format!("node {entry}")
    } else if has("dev") {
        "npm run dev".to_string()
    } else {
        "npm start".to_string()
    };

    let build = if has("build") {
        "npm install && npm run build"
    } else {
        "npm install"
    };

    Detected {
        runtime: format!("node@{}", node_version(dir)),
        command,
        build: Some(build.to_string()),
    }
}

fn detect_python(dir: &Path) -> Detected {
    let entry = ["main.py", "app.py", "server.py", "manage.py"]
        .iter()
        .find(|f| dir.join(f).exists())
        .copied()
        .unwrap_or("main.py");
    // Packages go into a virtual environment inside the release, so two apps
    // on one server never share or overwrite each other's packages.
    let has_requirements = dir.join("requirements.txt").exists();
    let python = if has_requirements {
        ".venv/bin/python"
    } else {
        "python3"
    };
    let command = if entry == "manage.py" {
        format!("{python} manage.py runserver 0.0.0.0:$PORT")
    } else {
        format!("{python} {entry}")
    };

    Detected {
        runtime: format!("python@{}", python_version(dir)),
        command,
        build: has_requirements.then(|| {
            "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt".to_string()
        }),
    }
}

// ── Which version of the language the project wants ────────────────────────

fn default_version(tool: &str) -> String {
    runtime::default_version(tool)
        .unwrap_or("latest")
        .to_string()
}

/// The first line of a small version file, without a leading `v`.
fn version_file(dir: &Path, name: &str) -> Option<String> {
    let content = fs::read_to_string(dir.join(name)).ok()?;
    let line = content.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.trim_start_matches('v').to_string())
}

/// Whether `value` is a plain version number such as `22` or `3.12.1`.
fn is_plain_version(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_digit())
        && value.chars().all(|c| c.is_ascii_digit() || c == '.')
}

/// The leading whole number of `text`, e.g. 20 for `20.9.0`.
fn leading_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Pick a Node major version that satisfies an `engines.node` range such as
/// `>=20.9`, `^20`, `18.x` or `>=18 <21`. The default is used when it fits.
pub fn node_from_engines(range: &str, default: u32) -> Option<u32> {
    // Only the first alternative of `18 || 20` is considered.
    let range = range.split("||").next()?.trim();
    let mut lowest: Option<u32> = None;
    let mut highest: Option<u32> = None;
    let mut exact: Option<u32> = None;

    for part in range.split_whitespace() {
        let number = leading_number(part.trim_start_matches(['>', '<', '=', '^', '~', 'v']));
        let Some(number) = number else { continue };
        if part.starts_with(">=") {
            lowest = Some(number);
        } else if part.starts_with('>') {
            lowest = Some(number + 1);
        } else if part.starts_with("<=") {
            highest = Some(number);
        } else if part.starts_with('<') {
            highest = Some(number.saturating_sub(1));
        } else {
            exact = Some(number);
        }
    }

    if let Some(exact) = exact {
        return Some(exact);
    }
    match (lowest, highest) {
        (None, None) => None,
        (Some(low), None) => Some(low.max(default)),
        (None, Some(high)) => Some(high.min(default)),
        (Some(low), Some(high)) => Some(default.clamp(low, high.max(low))),
    }
}

fn node_version(dir: &Path) -> String {
    let default = default_version("node");
    for name in [".nvmrc", ".node-version"] {
        if let Some(version) = version_file(dir, name)
            && is_plain_version(&version)
        {
            return version;
        }
    }
    fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|content| serde_json::from_str::<serde_json::Value>(&content).ok())
        .and_then(|json| {
            json.get("engines")?
                .get("node")?
                .as_str()
                .map(str::to_string)
        })
        .and_then(|range| node_from_engines(&range, default.parse().ok()?))
        .map(|major| major.to_string())
        .unwrap_or(default)
}

fn python_version(dir: &Path) -> String {
    if let Some(version) = version_file(dir, ".python-version")
        && is_plain_version(&version)
    {
        return version;
    }
    // Heroku-style `runtime.txt`: `python-3.12.1`.
    if let Some(version) = version_file(dir, "runtime.txt")
        .and_then(|line| line.strip_prefix("python-").map(str::to_string))
        && is_plain_version(&version)
    {
        return version;
    }
    default_version("python")
}

fn go_version(dir: &Path) -> String {
    fs::read_to_string(dir.join("go.mod"))
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("go ")
                    .map(str::trim)
                    .map(str::to_string)
            })
        })
        .filter(|version| is_plain_version(version))
        .unwrap_or_else(|| default_version("go"))
}

fn rust_version(dir: &Path) -> String {
    let from_toml = fs::read_to_string(dir.join("rust-toolchain.toml"))
        .ok()
        .and_then(|content| content.parse::<toml::Table>().ok())
        .and_then(|file| {
            file.get("toolchain")?
                .get("channel")?
                .as_str()
                .map(str::to_string)
        });
    from_toml
        .or_else(|| version_file(dir, "rust-toolchain"))
        .filter(|channel| {
            is_plain_version(channel) || ["stable", "beta", "nightly"].contains(&channel.as_str())
        })
        .unwrap_or_else(|| default_version("rust"))
}

fn detect_go(dir: &Path) -> Detected {
    let package = if dir.join("main.go").exists() {
        ".".to_string()
    } else {
        fs::read_dir(dir.join("cmd"))
            .ok()
            .and_then(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .find(|e| e.path().join("main.go").exists())
                    .map(|e| format!("./cmd/{}", e.file_name().to_string_lossy()))
            })
            .unwrap_or_else(|| ".".to_string())
    };

    Detected {
        runtime: format!("go@{}", go_version(dir)),
        command: "./app".to_string(),
        build: Some(format!("go build -o app {package}")),
    }
}

fn detect_rust(dir: &Path) -> Detected {
    let binary = fs::read_to_string(dir.join("Cargo.toml"))
        .ok()
        .and_then(|content| content.parse::<toml::Table>().ok())
        .and_then(|manifest| {
            manifest
                .get("package")?
                .get("name")?
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| "app".to_string());

    Detected {
        runtime: format!("rust@{}", rust_version(dir)),
        command: format!("./target/release/{binary}"),
        build: Some("cargo build --release".to_string()),
    }
}

/// Guess the runtime, start command and build step of the project in `dir`.
pub fn detect(dir: &Path) -> Option<Detected> {
    if dir.join("package.json").exists() {
        Some(detect_node(dir))
    } else if dir.join("Cargo.toml").exists() {
        Some(detect_rust(dir))
    } else if dir.join("go.mod").exists() {
        Some(detect_go(dir))
    } else if dir.join("requirements.txt").exists()
        || dir.join("pyproject.toml").exists()
        || dir.join("main.py").exists()
        || dir.join("app.py").exists()
    {
        Some(detect_python(dir))
    } else {
        None
    }
}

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

pub fn init_project() -> Result<()> {
    if config::config_exists() {
        bail!("{CONFIG_FILE} already exists. Edit it, or delete it to start over.");
    }

    let dir = std::env::current_dir()?;
    let Some(detected) = detect(&dir) else {
        bail!(
            "Could not tell what kind of project this is (no package.json, Cargo.toml, go.mod or requirements.txt).\n  Create {CONFIG_FILE} by hand with at least:\n    name = \"my-app\"\n    command = \"<command that starts it>\""
        );
    };

    let folder = dir
        .file_name()
        .context("Could not read the directory name")?
        .to_string_lossy();

    let env = fs::read_to_string(".env").ok().map(|c| parse_dotenv(&c));
    let imported = env.as_ref().map(|e| e.len()).unwrap_or(0);

    let config = MerkebConfig {
        name: app_name_from(&folder),
        runtime: Some(detected.runtime.clone()),
        command: detected.command,
        build: detected.build,
        port: None,
        server: None,
        health_path: None,
        stop_timeout: None,
        id: None,
        env: env.filter(|e| !e.is_empty()),
    };
    config::save_config(&config)?;

    let runtime = detected.runtime;
    let language = runtime.split('@').next().unwrap_or(&runtime);
    output::success(&format!("Created {CONFIG_FILE} for a {language} project"));
    output::hint(&format!("name     {}", config.name));
    output::hint(&format!(
        "runtime  {runtime} (installed on the server for you)"
    ));
    output::hint(&format!("command  {}", config.command));
    if let Some(build) = &config.build {
        output::hint(&format!("build    {build}"));
    }
    output::hint("port     chosen by the server and given to the app as $PORT");
    if imported > 0 {
        output::hint(&format!(
            "env      {imported} variable(s) imported from .env"
        ));
    }
    println!();
    output::info("Your app must listen on the port in the PORT environment variable.");
    output::hint(
        "If it always listens on a fixed port instead, add `port = <number>` to merkeb.toml.",
    );
    output::hint("Check the command and build step in merkeb.toml, then run `merkeb deploy`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-init-{}", uuid::Uuid::new_v4()));
        for (name, content) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    #[test]
    fn node_prefers_the_start_script_and_adds_a_build() {
        let dir = project(&[(
            "package.json",
            r#"{"scripts":{"start":"node server.js","build":"tsc"}}"#,
        )]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.runtime, "node@24");
        assert_eq!(detected.command, "npm start");
        assert_eq!(
            detected.build.as_deref(),
            Some("npm install && npm run build")
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn node_without_scripts_runs_the_entry_file() {
        let dir = project(&[("package.json", "{}"), ("index.js", "")]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.command, "node index.js");
        assert_eq!(detected.build.as_deref(), Some("npm install"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn python_installs_requirements_when_present() {
        let dir = project(&[("requirements.txt", "flask"), ("app.py", "")]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.runtime, "python@3.13");
        assert_eq!(detected.command, ".venv/bin/python app.py");
        assert_eq!(
            detected.build.as_deref(),
            Some("python3 -m venv .venv && .venv/bin/pip install -r requirements.txt")
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn go_builds_the_cmd_package() {
        let dir = project(&[("go.mod", "module x"), ("cmd/api/main.go", "package main")]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.command, "./app");
        assert_eq!(detected.build.as_deref(), Some("go build -o app ./cmd/api"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn rust_runs_the_release_binary() {
        let dir = project(&[("Cargo.toml", "[package]\nname = \"my-api\"\n")]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.command, "./target/release/my-api");
        assert_eq!(detected.build.as_deref(), Some("cargo build --release"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn versions_come_from_the_project_files() {
        let node = project(&[("package.json", "{}"), (".nvmrc", "v20.11.0\n")]);
        assert_eq!(detect(&node).unwrap().runtime, "node@20.11.0");

        let engines = project(&[("package.json", r#"{"engines":{"node":"^22"}}"#)]);
        assert_eq!(detect(&engines).unwrap().runtime, "node@22");

        // A name such as `lts/*` is not a version: fall back to the default.
        let lts = project(&[("package.json", "{}"), (".nvmrc", "lts/*")]);
        assert_eq!(detect(&lts).unwrap().runtime, "node@24");

        let python = project(&[("app.py", ""), ("runtime.txt", "python-3.11.9")]);
        let detected = detect(&python).unwrap();
        assert_eq!(detected.runtime, "python@3.11.9");
        assert_eq!(detected.command, "python3 app.py");

        let go = project(&[("go.mod", "module x\n\ngo 1.22.3\n"), ("main.go", "")]);
        assert_eq!(detect(&go).unwrap().runtime, "go@1.22.3");

        let rust = project(&[
            ("Cargo.toml", "[package]\nname = \"api\"\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85\"\n"),
        ]);
        assert_eq!(detect(&rust).unwrap().runtime, "rust@1.85");

        for dir in [node, engines, lts, python, go, rust] {
            fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn engine_ranges_pick_a_version_that_fits() {
        assert_eq!(node_from_engines(">=20.9.0", 24), Some(24));
        assert_eq!(node_from_engines(">=26", 24), Some(26));
        assert_eq!(node_from_engines("^20", 24), Some(20));
        assert_eq!(node_from_engines("18.x", 24), Some(18));
        assert_eq!(node_from_engines(">=18 <21", 24), Some(20));
        assert_eq!(node_from_engines("<=22", 24), Some(22));
        assert_eq!(node_from_engines("18 || 20", 24), Some(18));
        assert_eq!(node_from_engines("*", 24), None);
    }

    #[test]
    fn unknown_projects_are_not_guessed() {
        let dir = project(&[("README.md", "hi")]);
        assert_eq!(detect(&dir), None);
        fs::remove_dir_all(dir).ok();
    }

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
}
