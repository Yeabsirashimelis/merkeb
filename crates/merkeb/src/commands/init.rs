use crate::config::{self, CONFIG_FILE, DEFAULT_PORT, MerkebConfig};
use crate::output;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// How to build and start a project, as far as it can be guessed from its files.
#[derive(Debug, PartialEq)]
pub struct Detected {
    pub runtime: &'static str,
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
        runtime: "node",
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
    let command = if entry == "manage.py" {
        "python3 manage.py runserver 0.0.0.0:$PORT".to_string()
    } else {
        format!("python3 {entry}")
    };

    Detected {
        runtime: "python",
        command,
        build: dir
            .join("requirements.txt")
            .exists()
            .then(|| "pip install -r requirements.txt".to_string()),
    }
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
        runtime: "go",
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
        runtime: "rust",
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
        runtime: Some(detected.runtime.to_string()),
        command: detected.command,
        build: detected.build,
        port: Some(DEFAULT_PORT),
        server: None,
        health_path: None,
        stop_timeout: None,
        id: None,
        env: env.filter(|e| !e.is_empty()),
    };
    config::save_config(&config)?;

    output::success(&format!(
        "Created {CONFIG_FILE} for a {} project",
        detected.runtime
    ));
    output::hint(&format!("name     {}", config.name));
    output::hint(&format!("command  {}", config.command));
    if let Some(build) = &config.build {
        output::hint(&format!("build    {build}"));
    }
    output::hint(&format!("port     {}", config.port_or_default()));
    if imported > 0 {
        output::hint(&format!(
            "env      {imported} variable(s) imported from .env"
        ));
    }
    println!();
    output::info("Your app must listen on the port in the PORT environment variable.");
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
        assert_eq!(detected.runtime, "node");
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
        assert_eq!(detected.runtime, "python");
        assert_eq!(detected.command, "python3 app.py");
        assert_eq!(
            detected.build.as_deref(),
            Some("pip install -r requirements.txt")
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
