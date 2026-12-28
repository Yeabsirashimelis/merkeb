//! Projects made of several services, such as a front end and an API in
//! sibling directories.
//!
//! The project root holds a `merkeb.toml` that only names the services:
//!
//! ```toml
//! name = "shop"
//! services = ["backend", "frontend"]
//! ```
//!
//! Each service directory has an ordinary `merkeb.toml` and is its own app.
//! What ties them together is found by looking for the `http://localhost:…`
//! addresses they use to reach each other during development.

use crate::config::{CONFIG_FILE, MerkebConfig};
use crate::detect::{self, Detected};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// The root `merkeb.toml` of a project with several services.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub struct Project {
    pub name: String,
    /// Directories of the services, relative to the project root.
    pub services: Vec<String>,
}

/// Read `merkeb.toml` in `dir` as a project file. `None` when there is no
/// file, or it describes a single app.
pub fn load(dir: &Path) -> Result<Option<Project>> {
    let path = dir.join(CONFIG_FILE);
    let Ok(content) = fs::read_to_string(&path) else {
        return Ok(None);
    };
    let table: toml::Table = content
        .parse()
        .with_context(|| format!("{} is not valid", path.display()))?;
    if !table.contains_key("services") {
        return Ok(None);
    }
    let project: Project =
        toml::from_str(&content).with_context(|| format!("{} is not valid", path.display()))?;
    if project.services.is_empty() {
        bail!("`services` in {} is empty", path.display());
    }
    for service in &project.services {
        if !dir.join(service).is_dir() {
            bail!(
                "{} lists the service '{service}', but there is no such directory",
                path.display()
            );
        }
    }
    Ok(Some(project))
}

pub fn save(dir: &Path, project: &Project) -> Result<()> {
    let content = toml::to_string_pretty(project).context("Failed to serialize merkeb.toml")?;
    fs::write(dir.join(CONFIG_FILE), content).context("Failed to write merkeb.toml")
}

/// Directories never looked into for services or source code.
const SKIPPED: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "vendor",
    "__pycache__",
    "venv",
];

/// Whether the project in `dir` can itself be run, as opposed to being a
/// wrapper around services in its subdirectories.
fn runs_by_itself(dir: &Path) -> bool {
    let Some(detected) = detect::detect(dir) else {
        return false;
    };
    if !dir.join("package.json").exists() {
        return true;
    }
    // A package.json that only holds scripts to start the others has neither
    // a start script nor a framework.
    let package: serde_json::Value = fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default();
    let has_start = package
        .get("scripts")
        .and_then(|scripts| scripts.get("start"))
        .is_some();
    has_start || detected.static_dir.is_some() || detected.kind != "Node.js"
}

/// The services of the project in `dir`: its subdirectories that hold an
/// app, when there are at least two and the root is not an app itself.
pub fn detect_services(dir: &Path) -> Vec<(String, Detected)> {
    if runs_by_itself(dir) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut services: Vec<(String, Detected)> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || SKIPPED.contains(&name.as_str()) {
                return None;
            }
            // A directory of plain files is not a service of its own.
            let detected = detect::detect(&entry.path()).filter(|d| d.runtime.is_some())?;
            Some((name, detected))
        })
        .collect();
    services.sort_by(|a, b| a.0.cmp(&b.0));
    if services.len() < 2 {
        return Vec::new();
    }
    services
}

// ── How the services reach each other ──────────────────────────────────────

/// A `http://localhost:<port>` address found in a service's files.
#[derive(Debug, PartialEq)]
struct Reference {
    /// File and line, for messages.
    place: String,
    /// The environment variable the address is a fallback or value of.
    variable: Option<String>,
    port: u16,
    /// What follows the port, e.g. `/api`.
    path: String,
}

const SOURCE_EXTENSIONS: &[&str] = &[
    "js", "jsx", "ts", "tsx", "mjs", "cjs", "vue", "svelte", "py",
];

/// Ways code reads an environment variable, each ending where the name starts.
const ENV_READS: &[&str] = &[
    "process.env.",
    "process.env[\"",
    "process.env['",
    "import.meta.env.",
    "os.environ.get(\"",
    "os.environ.get('",
    "os.getenv(\"",
    "os.getenv('",
    "os.environ[\"",
    "os.environ['",
];

fn variable_name(text: &str) -> Option<String> {
    let name: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The local addresses on one line of a file.
fn references_in_line(line: &str, is_dotenv: bool) -> Vec<(Option<String>, u16, String)> {
    let mut found = Vec::new();
    for host in ["http://localhost:", "http://127.0.0.1:"] {
        let mut rest = line;
        let mut offset = 0;
        while let Some(at) = rest.find(host) {
            let after = &rest[at + host.len()..];
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(port) = digits.parse::<u16>() {
                let path: String = after[digits.len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
                    .collect();
                let before = &line[..offset + at];
                let variable = if is_dotenv {
                    before
                        .trim_start_matches("export ")
                        .split('=')
                        .next()
                        .and_then(|name| variable_name(name.trim()))
                } else {
                    // The read closest to the address is the one it backs up.
                    ENV_READS
                        .iter()
                        .filter_map(|read| {
                            before
                                .rfind(read)
                                .map(|position| (position, &before[position + read.len()..]))
                        })
                        .max_by_key(|(position, _)| *position)
                        .and_then(|(_, text)| variable_name(text))
                };
                found.push((variable, port, path.trim_end_matches('/').to_string()));
            }
            offset += at + host.len();
            rest = &rest[at + host.len()..];
        }
    }
    found
}

/// Every local address in the source and `.env` files of a service.
fn references(dir: &Path) -> Vec<Reference> {
    let walker = WalkBuilder::new(dir)
        .hidden(false)
        .git_ignore(true)
        .require_git(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            name != ".git" && !SKIPPED.contains(&name.as_ref()) && name != ".next"
        })
        .build();

    let mut found = Vec::new();
    for entry in walker.filter_map(|entry| entry.ok()).take(5000) {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dotenv = name == ".env" || name.starts_with(".env.");
        let is_source = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e));
        if !(is_dotenv || is_source) || name.contains(".test.") || name.contains(".spec.") {
            continue;
        }
        if fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > 512 * 1024 {
            continue;
        }
        let Ok(content) = fs::read_to_string(path) else {
            continue;
        };
        let shown = path.strip_prefix(dir).unwrap_or(path).display().to_string();
        for (number, line) in content.lines().enumerate() {
            if is_dotenv && line.trim_start().starts_with('#') {
                continue;
            }
            for (variable, port, path) in references_in_line(line, is_dotenv) {
                found.push(Reference {
                    place: format!("{}:{}", shown.replace('\\', "/"), number + 1),
                    variable,
                    port,
                    path,
                });
            }
        }
    }
    // The real .env is skipped by .gitignore: read it directly as well.
    if let Ok(content) = fs::read_to_string(dir.join(".env")) {
        for (number, line) in content.lines().enumerate() {
            if line.trim_start().starts_with('#') {
                continue;
            }
            for (variable, port, path) in references_in_line(line, true) {
                let place = format!(".env:{}", number + 1);
                if !found.iter().any(|r: &Reference| r.place == place) {
                    found.push(Reference {
                        place,
                        variable,
                        port,
                        path,
                    });
                }
            }
        }
    }
    found
}

/// The text of every source file of the app in `dir`, to look names up in.
pub fn source_text(dir: &Path) -> String {
    let walker = WalkBuilder::new(dir)
        .git_ignore(true)
        .require_git(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !SKIPPED.contains(&name.as_ref()) && name != ".next"
        })
        .build();
    let mut text = String::new();
    for entry in walker.filter_map(|entry| entry.ok()).take(5000) {
        let path = entry.path();
        let is_source = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e));
        if !is_source || !path.is_file() {
            continue;
        }
        if fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) > 512 * 1024 {
            continue;
        }
        if let Ok(content) = fs::read_to_string(path) {
            text.push_str(&content);
            text.push('\n');
        }
        // Enough to look names up in; nobody's source is this long.
        if text.len() > 32 * 1024 * 1024 {
            break;
        }
    }
    text
}

/// A number written right after a `PORT` fallback: `PORT) || 3001`,
/// `PORT ?? 3001`, `get("PORT", 8000)`.
fn port_fallback(line: &str) -> Option<u16> {
    let at = line.find("PORT")?;
    let after = &line[at + 4..];
    let rest = after.trim_start_matches(['"', '\'', ')', ']', ' ']);
    let rest = rest
        .strip_prefix("||")
        .or_else(|| rest.strip_prefix("??"))
        .or_else(|| rest.strip_prefix(','))?
        .trim_start_matches([' ', '"', '\'']);
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|port| *port >= 1024)
}

/// The port a service listens on during development.
fn dev_port(dir: &Path, detected: &Detected) -> Option<u16> {
    // The service's own .env says so.
    if let Some(port) = fs::read_to_string(dir.join(".env"))
        .ok()
        .and_then(|content| {
            crate::commands::init::parse_dotenv(&content)
                .get("PORT")
                .and_then(|port| port.parse::<u16>().ok())
        })
    {
        return Some(port);
    }

    // Or its code has a fallback for when PORT is not set.
    let walker = WalkBuilder::new(dir)
        .git_ignore(true)
        .require_git(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !SKIPPED.contains(&name.as_ref())
        })
        .build();
    for entry in walker.filter_map(|entry| entry.ok()).take(5000) {
        let path = entry.path();
        let is_source = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOURCE_EXTENSIONS.contains(&e));
        if !is_source || !path.is_file() {
            continue;
        }
        if let Some(port) = fs::read_to_string(path)
            .ok()
            .and_then(|content| content.lines().find_map(port_fallback))
        {
            return Some(port);
        }
    }

    // Or it is whatever the framework starts on.
    let kind = detected.kind.as_str();
    if kind.starts_with("Vite") {
        Some(5173)
    } else if kind.starts_with("Astro") {
        Some(4321)
    } else if kind == "Django" || kind == "FastAPI" {
        Some(8000)
    } else if kind == "Flask" {
        Some(5000)
    } else if dir.join("package.json").exists() {
        Some(3000)
    } else {
        None
    }
}

/// What to add to a service's `merkeb.toml` so it finds the others once
/// deployed.
#[derive(Debug, Default, PartialEq)]
pub struct Wiring {
    /// Environment variables, with `${url}` and `${service.url}` to be
    /// filled in at deploy time.
    pub env: BTreeMap<String, String>,
    /// Paths of this service's address served by another service.
    pub mounts: BTreeMap<String, String>,
    /// Things that could not be fixed from outside the code.
    pub notes: Vec<String>,
}

/// Whether the service has pages or routes of its own under `prefix`, which a
/// mount there would hide.
fn owns_path(dir: &Path, prefix: &str) -> bool {
    let prefix = prefix.trim_start_matches('/');
    ["app", "src/app", "pages", "src/pages"]
        .iter()
        .any(|root| dir.join(root).join(prefix).exists())
}

/// Work out the wiring of each service from the local addresses in its files.
pub fn wire(root: &Path, services: &[(String, Detected)]) -> BTreeMap<String, Wiring> {
    let ports: Vec<(String, Option<u16>)> = services
        .iter()
        .map(|(name, detected)| (name.clone(), dev_port(&root.join(name), detected)))
        .collect();
    let owner_of = |port: u16| {
        ports
            .iter()
            .find(|(_, p)| *p == Some(port))
            .map(|(name, _)| name.clone())
    };

    let mut wiring: BTreeMap<String, Wiring> = BTreeMap::new();
    let mut direct: Vec<(String, String, String, u16)> = Vec::new();
    for (name, _) in services {
        let dir = root.join(name);
        let entry = wiring.entry(name.clone()).or_default();
        for reference in references(&dir) {
            let Some(target) = owner_of(reference.port) else {
                continue;
            };
            let Some(variable) = reference.variable else {
                if target != *name {
                    direct.push((name.clone(), target, reference.place, reference.port));
                }
                continue;
            };
            if variable == shared::PORT_ENV {
                continue;
            }
            let prefix = reference
                .path
                .split('/')
                .find(|part| !part.is_empty())
                .map(|part| format!("/{part}"));
            let value = if target == *name {
                format!("${{url}}{}", reference.path)
            } else if let Some(prefix) = prefix.filter(|prefix| !owns_path(&dir, prefix)) {
                // Serve the other service under this one's address, so the
                // browser sees one origin and no cross-origin rules apply.
                entry.mounts.insert(prefix, target.clone());
                format!("${{url}}{}", reference.path)
            } else {
                format!("${{{target}.url}}{}", reference.path)
            };
            entry.env.entry(variable).or_insert(value);
        }
    }

    // An address written straight into the code cannot be changed from here.
    // It only matters when the two services end up on different origins.
    for (name, target, place, port) in direct {
        let same_origin = wiring[&name].mounts.values().any(|t| *t == target)
            || wiring
                .get(&target)
                .is_some_and(|w| w.mounts.values().any(|t| *t == name));
        if !same_origin {
            wiring.entry(name.clone()).or_default().notes.push(format!(
                "{name}/{place} uses http://localhost:{port} directly. Once deployed it must be the address of {target}: read it from an environment variable."
            ));
        }
    }
    wiring
}

/// Add detected wiring to a service's configuration.
pub fn apply_wiring(config: &mut MerkebConfig, wiring: &Wiring) {
    if !wiring.env.is_empty() {
        let env = config.env.get_or_insert_with(BTreeMap::new);
        for (name, value) in &wiring.env {
            env.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    if !wiring.mounts.is_empty() {
        let mounts = config.mounts.get_or_insert_with(BTreeMap::new);
        for (path, service) in &wiring.mounts {
            mounts
                .entry(path.clone())
                .or_insert_with(|| service.clone());
        }
    }
}

// ── Filling in addresses at deploy time ────────────────────────────────────

/// The services other than this one that `value` refers to as `${name.url}`.
pub fn referenced_services(value: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { break };
        if let Some(name) = after[..end].strip_suffix(".url") {
            names.push(name.to_string());
        }
        rest = &after[end + 1..];
    }
    names
}

/// Replace `${url}` with this app's address and `${name.url}` with the
/// address of the service `name`.
pub fn expand(
    value: &str,
    own_url: Option<&str>,
    services: &BTreeMap<String, String>,
) -> Result<String> {
    let mut result = String::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        result.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            result.push_str(&rest[start..]);
            return Ok(result);
        };
        let key = &after[..end];
        if key == "url" {
            result.push_str(own_url.context(
                "This app has no address to put in ${url}. Give it one with `merkeb domain add`.",
            )?);
        } else if let Some(name) = key.strip_suffix(".url") {
            let url = services.get(name).with_context(|| {
                format!(
                    "${{{key}}} needs the address of the service '{name}', which is not deployed or has no address. Deploy from the project root."
                )
            })?;
            result.push_str(url);
        } else {
            // Not ours: leave it for the shell or the app.
            result.push_str(&rest[start..start + 2 + end + 1]);
        }
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-project-{}", uuid::Uuid::new_v4()));
        for (name, content) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    const WRAPPER: &str = r#"{"scripts":{"dev":"concurrently a b","build":"x"},"devDependencies":{"concurrently":"9"}}"#;
    const API: &str =
        r#"{"scripts":{"build":"tsc","start":"node dist/index.js"},"dependencies":{"hono":"4"}}"#;
    const WEB: &str =
        r#"{"scripts":{"build":"next build","start":"next start"},"dependencies":{"next":"16"}}"#;

    fn shop() -> PathBuf {
        project(&[
            ("package.json", WRAPPER),
            ("backend/package.json", API),
            (
                "backend/src/index.ts",
                "app.use(cors({ origin: 'http://localhost:3000' }))\nconst port = Number(process.env.PORT) || 3001\nconst base = process.env.API_BASE_URL || 'http://localhost:3001'\n",
            ),
            ("frontend/package.json", WEB),
            (
                "frontend/src/lib/api.ts",
                "const API_URL = process.env.NEXT_PUBLIC_API_URL || 'http://localhost:3001/api'\n",
            ),
            ("docs/readme.md", "notes"),
        ])
    }

    #[test]
    fn subdirectories_with_apps_are_services() {
        let dir = shop();
        let services = detect_services(&dir);
        let names: Vec<&str> = services.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["backend", "frontend"]);
        assert_eq!(services[0].1.kind, "Hono");
        assert_eq!(services[1].1.kind, "Next.js");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_app_with_a_helper_directory_is_not_a_project() {
        let dir = project(&[
            ("package.json", WEB),
            ("scripts/package.json", API),
            ("tools/package.json", API),
        ]);
        assert!(detect_services(&dir).is_empty());
        fs::remove_dir_all(dir).ok();

        // One service is just an app in a subdirectory.
        let single = project(&[("package.json", WRAPPER), ("backend/package.json", API)]);
        assert!(detect_services(&single).is_empty());
        fs::remove_dir_all(single).ok();
    }

    #[test]
    fn local_addresses_become_real_ones() {
        let dir = shop();
        let services = detect_services(&dir);
        let wiring = wire(&dir, &services);

        // The front end calls the API under /api: serve the API there.
        let frontend = &wiring["frontend"];
        assert_eq!(frontend.env["NEXT_PUBLIC_API_URL"], "${url}/api");
        assert_eq!(frontend.mounts["/api"], "backend");

        // The API builds links to itself.
        let backend = &wiring["backend"];
        assert_eq!(backend.env["API_BASE_URL"], "${url}");
        assert!(backend.mounts.is_empty());
        // Its hard-coded front end address is harmless on a shared origin.
        assert!(backend.notes.is_empty(), "{:?}", backend.notes);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_front_end_with_its_own_api_routes_gets_the_other_address() {
        let dir = shop();
        fs::create_dir_all(dir.join("frontend/src/app/api/health")).unwrap();
        let wiring = wire(&dir, &detect_services(&dir));
        let frontend = &wiring["frontend"];
        assert_eq!(frontend.env["NEXT_PUBLIC_API_URL"], "${backend.url}/api");
        assert!(frontend.mounts.is_empty());
        // Now the origins differ, so the hard-coded address is a problem.
        assert_eq!(wiring["backend"].notes.len(), 1);
        assert!(wiring["backend"].notes[0].contains("backend/src/index.ts:1"));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn addresses_are_read_with_their_variable_and_path() {
        assert_eq!(
            references_in_line(
                "const u = process.env.NEXT_PUBLIC_API_URL || 'http://localhost:3001/api'",
                false
            ),
            [(
                Some("NEXT_PUBLIC_API_URL".to_string()),
                3001,
                "/api".to_string()
            )]
        );
        assert_eq!(
            references_in_line("origin: \"http://localhost:3000\",", false),
            [(None, 3000, String::new())]
        );
        assert_eq!(
            references_in_line(
                "API = os.environ.get(\"API_URL\", \"http://127.0.0.1:8000/v1/\")",
                false
            ),
            [(Some("API_URL".to_string()), 8000, "/v1".to_string())]
        );
        assert_eq!(
            references_in_line("VITE_API=http://localhost:4000", true),
            [(Some("VITE_API".to_string()), 4000, String::new())]
        );
        // A port that is only known at run time is not an address.
        assert!(references_in_line("console.log(`http://localhost:${port}`)", false).is_empty());
    }

    #[test]
    fn port_fallbacks_are_recognised() {
        assert_eq!(
            port_fallback("const port = Number(process.env.PORT) || 3001"),
            Some(3001)
        );
        assert_eq!(
            port_fallback("const port = process.env.PORT ?? 4000;"),
            Some(4000)
        );
        assert_eq!(
            port_fallback("port = int(os.environ.get(\"PORT\", 8000))"),
            Some(8000)
        );
        assert_eq!(port_fallback("const PORT = 1"), None);
        assert_eq!(port_fallback("listen(process.env.PORT)"), None);
    }

    #[test]
    fn placeholders_are_filled_in() {
        let services = BTreeMap::from([("backend".to_string(), "https://api.test".to_string())]);
        assert_eq!(
            expand("${url}/api", Some("https://shop.test"), &services).unwrap(),
            "https://shop.test/api"
        );
        assert_eq!(
            expand("${backend.url}/v1 and ${HOME}", None, &services).unwrap(),
            "https://api.test/v1 and ${HOME}"
        );
        assert!(expand("${url}", None, &services).is_err());
        assert!(
            expand("${worker.url}", None, &services)
                .unwrap_err()
                .to_string()
                .contains("'worker'")
        );
        assert_eq!(
            referenced_services("${backend.url}/x ${url} ${a.url}"),
            ["backend", "a"]
        );
    }

    #[test]
    fn project_files_are_told_apart_from_app_files() {
        let dir = project(&[
            ("merkeb.toml", "name = \"shop\"\nservices = [\"backend\"]\n"),
            ("backend/package.json", API),
        ]);
        let project = load(&dir).unwrap().unwrap();
        assert_eq!(project.services, ["backend"]);

        fs::write(dir.join("merkeb.toml"), "name = \"x\"\ncommand = \"y\"\n").unwrap();
        assert_eq!(load(&dir).unwrap(), None);

        fs::write(
            dir.join("merkeb.toml"),
            "name = \"x\"\nservices = [\"missing\"]\n",
        )
        .unwrap();
        assert!(load(&dir).is_err());
        fs::remove_dir_all(dir).ok();
    }
}
