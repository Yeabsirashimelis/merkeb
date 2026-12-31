//! Projects made of several services, such as a front end and an API in
//! sibling directories.
//!
//! The project root holds a `merkeb.toml` that names the services:
//!
//! ```toml
//! name = "shop"
//! services = ["backend", "frontend"]
//! ```
//!
//! Each service directory has an ordinary `merkeb.toml` and is its own app.
//! When the root is an app itself, with other services in directories below
//! it, its `merkeb.toml` holds both its settings and `services`, and the
//! others know it as `root`.
//!
//! What ties them together is found by looking for the `http://localhost:…`
//! addresses they use to reach each other during development, and for the
//! proxy a front end's development server is set up with.

use crate::config::{CONFIG_FILE, MerkebConfig, MountTo};
use crate::detect::{self, Detected};
use crate::dotenv;
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// What the other services call the app in the project's root.
pub const ROOT: &str = "root";

/// The root `merkeb.toml` of a project with several services.
#[derive(Debug, Deserialize, Serialize, PartialEq)]
pub struct Project {
    pub name: String,
    /// Directories of the services, relative to the project root.
    pub services: Vec<String>,
    /// Whether the root is an app as well, known to the others as `root`.
    #[serde(skip)]
    pub root_app: bool,
}

impl Project {
    /// Every service by name, the root app first when there is one.
    pub fn names(&self) -> Vec<String> {
        self.root_app
            .then(|| ROOT.to_string())
            .into_iter()
            .chain(self.services.iter().cloned())
            .collect()
    }

    pub fn has(&self, service: &str) -> bool {
        (self.root_app && service == ROOT) || self.services.iter().any(|s| s == service)
    }

    /// Where the files of a service are.
    pub fn dir(&self, root: &Path, service: &str) -> PathBuf {
        if self.root_app && service == ROOT {
            root.to_path_buf()
        } else {
            root.join(service)
        }
    }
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
    let mut project: Project =
        toml::from_str(&content).with_context(|| format!("{} is not valid", path.display()))?;
    project.root_app = table.contains_key("command") || table.contains_key("static");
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
        if project.root_app && service == ROOT {
            bail!(
                "{} is an app with a service in the directory 'root'. `root` is what the other services call the app in the project's root: rename the directory.",
                path.display()
            );
        }
    }
    Ok(Some(project))
}

/// The project the app in `here` is a service of: where its root is, the
/// project, and what the app is called in it.
pub fn find(here: &Path) -> Option<(PathBuf, Project, String)> {
    if let Ok(Some(project)) = load(here) {
        // A root that only lists services is not one itself.
        return project
            .root_app
            .then(|| (here.to_path_buf(), project, ROOT.to_string()));
    }
    let mut below = Vec::new();
    let mut dir = here;
    // Services sit right under the root, or one level down in `apps/`.
    for _ in 0..2 {
        let parent = dir.parent()?;
        below.insert(0, dir.file_name()?.to_string_lossy().to_string());
        if let Ok(Some(project)) = load(parent) {
            let name = below.join("/");
            if project.services.contains(&name) {
                return Some((parent.to_path_buf(), project, name));
            }
        }
        dir = parent;
    }
    None
}

pub fn save(dir: &Path, project: &Project) -> Result<()> {
    let content = toml::to_string_pretty(project).context("Failed to serialize merkeb.toml")?;
    fs::write(dir.join(CONFIG_FILE), content).context("Failed to write merkeb.toml")
}

// ── Which directories are services ─────────────────────────────────────────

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
    ".venv",
    ".next",
    ".git",
    ".merkeb-tools",
];

/// Directories that hold something other than an app to put on a server,
/// whatever files are in them.
const NOT_SERVICES: &[&str] = &[
    "docs",
    "doc",
    "documentation",
    "examples",
    "example",
    "samples",
    "demo",
    "demos",
    "shared",
    "common",
    "lib",
    "libs",
    "packages",
    "mobile",
    "ios",
    "android",
    "e2e",
    "test",
    "tests",
    "__tests__",
    "cypress",
    "playwright",
    "scripts",
    "tools",
    "infra",
    "infrastructure",
    "deploy",
    "deployment",
    "docker",
    "k8s",
    "terraform",
    "migrations",
    "prisma",
    "config",
    "types",
    "utils",
    "public",
    "static",
    "assets",
];

/// Directories whose subdirectories are the services.
const GROUPS: &[&str] = &["apps", "services"];

fn package_json(dir: &Path) -> serde_json::Value {
    fs::read_to_string(dir.join("package.json"))
        .ok()
        .and_then(|content| serde_json::from_str(&content).ok())
        .unwrap_or_default()
}

fn script<'a>(package: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    package.get("scripts")?.get(name)?.as_str()
}

fn depends_on(package: &serde_json::Value, name: &str) -> bool {
    ["dependencies", "devDependencies"]
        .iter()
        .any(|section| package.get(section).and_then(|d| d.get(name)).is_some())
}

/// The app in a subdirectory, when it holds one that goes on a server.
fn service_in(dir: &Path) -> Option<Detected> {
    let detected = detect::detect(dir)?;
    // A directory of plain files is not a service of its own. Nor is one
    // with nothing but a Dockerfile, which is as often a tool of the
    // project as a part of it; with a language merkeb knows of, it is.
    let contained = detected.dockerfile.is_some() && detect::unsupported(dir).is_some();
    if detected.runtime.is_none() && !contained {
        return None;
    }
    let package = package_json(dir);
    // Apps for phones are built for a store, not run on a server.
    if depends_on(&package, "react-native") || depends_on(&package, "expo") {
        return None;
    }
    // A package without a framework or a `start` script is a library the
    // others use, even when it names a file to load.
    if matches!(detected.kind.as_str(), "Node.js" | "Bun") && script(&package, "start").is_none() {
        return None;
    }
    if detected.problem.is_some() {
        // A library has nothing that runs. An app that only has a
        // development server is still an app: it is kept, and reported.
        let meant_to_run = ["dev", "start", "serve"]
            .iter()
            .any(|name| script(&package, name).is_some());
        if !meant_to_run || package.get("workspaces").is_some() {
            return None;
        }
    }
    Some(detected)
}

fn subdirectories(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut found: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_dir())
                .map(|entry| {
                    (
                        entry.file_name().to_string_lossy().to_string(),
                        entry.path(),
                    )
                })
                .filter(|(name, _)| !name.starts_with('.') && !SKIPPED.contains(&name.as_str()))
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// Ways a `start` script only starts other things: the scripts of the
/// directories below, or every package of a workspace.
const STARTS_OTHERS: &[&str] = &[
    "concurrently",
    "npm-run-all",
    "run-p ",
    "run-s ",
    "--prefix ",
    "cd ",
    "turbo ",
    "lerna ",
    "nx ",
    "pnpm -r",
    "pnpm --filter",
    "pnpm -F",
    "yarn workspace",
    "--workspace",
    " -w ",
    "docker compose",
    "docker-compose",
];

/// Whether the project in `dir` can itself be run, as opposed to being a
/// wrapper around services in its subdirectories.
fn root_app(dir: &Path) -> Option<Detected> {
    let detected = detect::detect(dir).filter(|detected| detected.problem.is_none())?;
    if !dir.join("package.json").exists() || detected.kind == "Django" {
        return Some(detected);
    }
    // A package.json that only holds scripts to start the others has neither
    // a start script of its own nor a framework.
    let package = package_json(dir);
    if package.get("workspaces").is_some() {
        return None;
    }
    let start = script(&package, "start");
    if start.is_some_and(|start| STARTS_OTHERS.iter().any(|other| start.contains(other))) {
        return None;
    }
    (start.is_some() || detected.static_dir.is_some() || detected.kind != "Node.js")
        .then_some(detected)
}

/// Whether the root app's own code or scripts use the directory of a
/// service: an API that serves `client/build`, a build script that runs
/// `npm run build --prefix client`. Such a pair is one app.
fn root_uses(dir: &Path, services: &[(String, Detected)]) -> bool {
    let tops: Vec<String> = services
        .iter()
        .filter_map(|(name, _)| name.split('/').next().map(str::to_string))
        .collect();
    let excluded: Vec<PathBuf> = tops.iter().map(|top| dir.join(top)).collect();
    let mut text = source_text(dir, &excluded);
    let package = package_json(dir);
    if let Some(scripts) = package.get("scripts") {
        text.push_str(&scripts.to_string());
    }
    tops.iter().any(|top| {
        [
            format!("'{top}'"),
            format!("\"{top}\""),
            format!("'{top}/"),
            format!("\"{top}/"),
            format!("/{top}/"),
            format!("--prefix {top}"),
            format!("cd {top}"),
        ]
        .iter()
        .any(|mention| text.contains(mention))
    })
}

/// The services of the project in `dir`: the subdirectories that hold an
/// app, together with the root when it is one too. Empty for a single app.
pub fn detect_services(dir: &Path) -> Vec<(String, Detected)> {
    let mut services: Vec<(String, Detected)> = Vec::new();
    for (name, path) in subdirectories(dir) {
        if GROUPS.contains(&name.as_str()) {
            for (child, child_path) in subdirectories(&path) {
                if let Some(detected) = service_in(&child_path) {
                    services.push((format!("{name}/{child}"), detected));
                }
            }
        } else if !NOT_SERVICES.contains(&name.as_str())
            && let Some(detected) = service_in(&path)
        {
            services.push((name, detected));
        }
    }

    match root_app(dir) {
        Some(root) => {
            if services.is_empty()
                || services.iter().any(|(name, _)| name == ROOT)
                || root_uses(dir, &services)
            {
                return Vec::new();
            }
            services.insert(0, (ROOT.to_string(), root));
            services
        }
        None if services.len() < 2 => Vec::new(),
        None => services,
    }
}

/// Where the files of a detected service are.
pub fn service_dir(root: &Path, service: &str) -> PathBuf {
    if service == ROOT {
        root.to_path_buf()
    } else {
        root.join(service)
    }
}

/// The directories of the other services that lie inside this one's: for
/// the root app, all of them.
fn inside(root: &Path, service: &str, services: &[(String, Detected)]) -> Vec<PathBuf> {
    if service != ROOT {
        return Vec::new();
    }
    services
        .iter()
        .filter(|(name, _)| name != ROOT)
        .filter_map(|(name, _)| name.split('/').next().map(|top| root.join(top)))
        .collect()
}

// ── How the services reach each other ──────────────────────────────────────

/// An address on the developer's own computer found in a service's files.
#[derive(Debug, PartialEq, Clone)]
struct Reference {
    /// File and line, for messages.
    place: String,
    /// The environment variable the address is a fallback or value of.
    variable: Option<String>,
    /// `localhost`, or the name the address uses for another container.
    host: String,
    port: Option<u16>,
    /// What follows the port, e.g. `/api`.
    path: String,
    /// `ws://` rather than `http://`.
    socket: bool,
    /// The address as written, for messages.
    written: String,
    /// Whether the line is about which origins may call, as opposed to
    /// an address that is called or sent to a browser.
    allows_origin: bool,
}

const SOURCE_EXTENSIONS: &[&str] = &[
    "js", "jsx", "ts", "tsx", "mjs", "cjs", "vue", "svelte", "py", "go", "rs",
];
/// Files without code that still hold addresses.
const DATA_EXTENSIONS: &[&str] = &["json", "html"];

/// Ways code reads an environment variable, each ending where the name starts.
const ENV_READS: &[&str] = &[
    "process.env.",
    "process.env[\"",
    "process.env['",
    "import.meta.env.",
    "Deno.env.get(\"",
    "Deno.env.get('",
    "os.environ.get(\"",
    "os.environ.get('",
    "os.getenv(\"",
    "os.getenv('",
    "os.environ[\"",
    "os.environ['",
    "env::var(\"",
    "os.Getenv(\"",
];

fn variable_name(text: &str) -> Option<String> {
    let name: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Whether what stands between the name of a variable and an address says
/// "or else": `) || '`, `", "`, `") or "`. Anything else, such as
/// `=== 'production' ? … : '`, means the address is not that variable's.
fn is_fallback(between: &str) -> bool {
    let text: String = between.chars().filter(|c| !c.is_whitespace()).collect();
    let text = text.trim_start_matches(['"', '\'', ']', ')', '!']);
    let text = text.strip_prefix("asstring)").unwrap_or(text);
    const CONNECTORS: &[&str] = &[
        "||",
        "??",
        ",default=",
        ",",
        "or",
        ".unwrap_or_else(|_|",
        ".unwrap_or(",
    ];
    let Some(rest) = CONNECTORS.iter().find_map(|c| text.strip_prefix(c)) else {
        return false;
    };
    let rest = rest
        .strip_prefix("String::from(")
        .or_else(|| rest.strip_prefix("str("))
        .unwrap_or(rest);
    rest.chars().all(|c| matches!(c, '"' | '\'' | '`' | '('))
}

/// The variable an address is the fallback of, from the text before it.
fn variable_before(before: &str) -> Option<String> {
    // The read closest to the address is the one it could back up.
    let read = ENV_READS
        .iter()
        .filter_map(|read| before.rfind(read).map(|at| (at, at + read.len())))
        .max_by_key(|(at, _)| *at);
    if let Some((_, name_at)) = read {
        let name = variable_name(&before[name_at..])?;
        return is_fallback(&before[name_at + name.len()..]).then_some(name);
    }

    // A helper of the project's own: `getEnv("API_URL", "http://…`,
    // `config('API_URL', default='http://…`.
    let text: String = before.chars().filter(|c| !c.is_whitespace()).collect();
    let text = text.trim_end_matches(['"', '\'', '`']);
    let text = text.strip_suffix("default=").unwrap_or(text);
    let text = text.strip_suffix(',')?;
    let text = text.strip_suffix(['"', '\''])?;
    let name: String = text
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == '_')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let quoted = text[..text.len() - name.len()].ends_with(['"', '\'']);
    (quoted && name.len() >= 3 && name.starts_with(|c: char| c.is_ascii_uppercase()))
        .then_some(name)
}

/// An address found on a line: where it starts, and what it says.
struct Address {
    at: usize,
    host: String,
    port: Option<u16>,
    path: String,
    socket: bool,
    written: String,
}

const THIS_COMPUTER: &[&str] = &["localhost", "127.0.0.1", "0.0.0.0", "host.docker.internal"];

/// The addresses on a line that point at this computer, or at one of
/// `containers`: the names services have for each other under Docker.
fn addresses(line: &str, containers: &[String]) -> Vec<Address> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(position) = line[from..].find("://") {
        let colon = from + position;
        from = colon + 3;
        let scheme: String = line[..colon]
            .chars()
            .rev()
            .take_while(char::is_ascii_alphabetic)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let socket = match scheme.as_str() {
            "http" | "https" => false,
            "ws" | "wss" => true,
            _ => continue,
        };
        let after = &line[colon + 3..];
        let host: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            .collect();
        let local = THIS_COMPUTER.contains(&host.as_str());
        if !local && !containers.contains(&host.to_lowercase()) {
            continue;
        }
        let rest = &after[host.len()..];
        let (port, rest) = match rest.strip_prefix(':') {
            Some(numbered) => {
                let digits: String = numbered.chars().take_while(char::is_ascii_digit).collect();
                match digits.parse::<u16>() {
                    Ok(port) => (Some(port), &numbered[digits.len()..]),
                    // A port only known when the program runs: `:${port}`.
                    Err(_) => continue,
                }
            }
            None => (None, rest),
        };
        // Under Docker the port tells nothing, but a name without one is
        // more likely a word than an address.
        if !local && port.is_none() {
            continue;
        }
        let path: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
            .collect();
        let at = colon - scheme.len();
        let end = colon + 3 + host.len() + (after.len() - host.len() - rest.len()) + path.len();
        found.push(Address {
            at,
            host: if local {
                "localhost".to_string()
            } else {
                host.to_lowercase()
            },
            port,
            path: path.trim_end_matches(['/', '.']).to_string(),
            socket,
            written: line[at..end].trim_end_matches(['/', '.']).to_string(),
        });
    }
    found
}

/// The local addresses on one line of a file, each with the variable it
/// stands in for, if any.
fn references_in_line(
    line: &str,
    previous: Option<&str>,
    is_dotenv: bool,
    containers: &[String],
) -> Vec<(Option<String>, Address)> {
    addresses(line, containers)
        .into_iter()
        .map(|address| {
            let before = &line[..address.at];
            let variable = if is_dotenv {
                before
                    .trim_start()
                    .trim_start_matches("export ")
                    .split('=')
                    .next()
                    .and_then(|name| variable_name(name.trim()))
            } else {
                variable_before(before).or_else(|| {
                    // The read and its fallback on two lines:
                    //   process.env.API_URL ||
                    //     'http://localhost:3001'
                    let previous = previous?;
                    let alone = before.chars().all(|c| {
                        c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '|' | '?' | '(')
                    });
                    alone
                        .then(|| {
                            variable_before(&format!(
                                "{} {}",
                                previous.trim_end(),
                                before.trim_start()
                            ))
                        })
                        .flatten()
                })
            };
            (variable, address)
        })
        .collect()
}

fn is_comment(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("//")
        || line.starts_with('#')
        || line.starts_with('*')
        || line.starts_with("<!--")
}

/// A walk over the files of a service, leaving out what is built or
/// downloaded and the directories in `excluded`.
fn walk(dir: &Path, excluded: &[PathBuf], hidden: bool) -> impl Iterator<Item = PathBuf> {
    let excluded = excluded.to_vec();
    WalkBuilder::new(dir)
        .hidden(!hidden)
        .git_ignore(true)
        .require_git(false)
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            !SKIPPED.contains(&name.as_ref()) && !excluded.iter().any(|path| path == entry.path())
        })
        .build()
        .filter_map(|entry| entry.ok())
        .take(5000)
        .map(|entry| entry.into_path())
        .filter(|path| path.is_file())
        .filter(|path| fs::metadata(path).map(|m| m.len()).unwrap_or(u64::MAX) <= 512 * 1024)
}

fn extension(path: &Path) -> &str {
    path.extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn is_dotenv_name(name: &str) -> bool {
    name == ".env" || name.starts_with(".env.")
}

/// Every local address in the source and `.env` files of a service.
fn references(dir: &Path, excluded: &[PathBuf], containers: &[String]) -> Vec<Reference> {
    let mut files: Vec<PathBuf> = walk(dir, excluded, true)
        .filter(|path| {
            let name = file_name(path);
            let wanted = is_dotenv_name(&name)
                || SOURCE_EXTENSIONS.contains(&extension(path))
                || (DATA_EXTENSIONS.contains(&extension(path))
                    // What lists packages holds their addresses, not the app's.
                    && !name.starts_with("package")
                    && !name.starts_with("tsconfig")
                    && !name.ends_with("-lock.json"));
            wanted && !name.contains(".test.") && !name.contains(".spec.")
        })
        .collect();
    // The real .env files are skipped by .gitignore: read them all the same.
    for name in dotenv::FILES {
        let path = dir.join(name);
        if path.is_file() && !files.contains(&path) {
            files.push(path);
        }
    }

    let mut found = Vec::new();
    for path in files {
        let is_dotenv = is_dotenv_name(&file_name(&path));
        let Some(content) = dotenv::read(&path) else {
            continue;
        };
        let shown = path
            .strip_prefix(dir)
            .unwrap_or(&path)
            .display()
            .to_string()
            .replace('\\', "/");
        let mut previous: Option<&str> = None;
        for (number, line) in content.lines().enumerate() {
            if is_comment(line) {
                previous = None;
                continue;
            }
            for (variable, address) in references_in_line(line, previous, is_dotenv, containers) {
                let lower = line.to_lowercase();
                found.push(Reference {
                    place: format!("{shown}:{}", number + 1),
                    variable,
                    host: address.host,
                    port: address.port,
                    path: address.path,
                    socket: address.socket,
                    written: address.written,
                    allows_origin: lower.contains("origin") || lower.contains("cors"),
                });
            }
            previous = Some(line);
        }
    }
    found
}

/// The text of every source file of the app in `dir`, to look names up in.
pub fn source_text(dir: &Path, excluded: &[PathBuf]) -> String {
    let mut text = String::new();
    for path in walk(dir, excluded, false) {
        if !SOURCE_EXTENSIONS.contains(&extension(&path)) {
            continue;
        }
        if let Ok(content) = fs::read_to_string(&path) {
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

// ── The port each service uses during development ──────────────────────────

/// A number written right after a `PORT` fallback: `PORT) || 3001`,
/// `PORT ?? 3001`, `get("PORT", 8000)`. Only `PORT` itself counts:
/// `DB_PORT || 5432` is somebody else's port.
fn port_fallback(line: &str) -> Option<u16> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    line.match_indices("PORT").find_map(|(at, _)| {
        if line[..at].ends_with(word) || line[at + 4..].starts_with(word) {
            return None;
        }
        let rest = line[at + 4..].trim_start_matches(['"', '\'', ')', ']', ' ']);
        let rest = rest
            .strip_prefix("||")
            .or_else(|| rest.strip_prefix("??"))
            .or_else(|| rest.strip_prefix(','))?
            .trim_start_matches([' ', '"', '\'']);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok().filter(|port| *port >= 1024)
    })
}

/// The number after `flag` in a command: `next dev -p 3005`, `--port=4000`.
fn port_flag(command: &str) -> Option<u16> {
    ["--port=", "--port ", "-p ", "PORT="]
        .iter()
        .find_map(|flag| {
            let after = &command[command.find(flag)? + flag.len()..];
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok().filter(|port| *port >= 1024)
        })
}

/// The port set for the development server in a Vite, Vue or webpack
/// configuration: `server: { port: 5174 }`.
fn configured_port(dir: &Path) -> Option<u16> {
    let config = ["vite.config", "vue.config", "webpack.config"]
        .iter()
        .flat_map(|stem| ["js", "ts", "mjs", "cjs", "mts"].map(|e| format!("{stem}.{e}")))
        .find_map(|file| fs::read_to_string(dir.join(file)).ok())?;
    let at = config.find("server").or_else(|| config.find("devServer"))?;
    config[at..].lines().take(15).find_map(|line| {
        let after = line.trim_start().strip_prefix("port:")?.trim_start();
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok()
    })
}

/// The port a service listens on during development.
fn dev_port(dir: &Path, excluded: &[PathBuf], detected: &Detected) -> Option<u16> {
    // Its code has one written into it.
    if let Some(port) = detected.port.and_then(|port| u16::try_from(port).ok()) {
        return Some(port);
    }
    // The service's own .env says so.
    if let Some(port) = dotenv::load(dir)
        .0
        .get("PORT")
        .and_then(|port| port.parse::<u16>().ok())
    {
        return Some(port);
    }
    // Or the script that starts it during development.
    let package = package_json(dir);
    if let Some(port) = ["dev", "start", "serve"]
        .iter()
        .filter_map(|name| script(&package, name))
        .find_map(port_flag)
    {
        return Some(port);
    }
    if let Some(port) = configured_port(dir) {
        return Some(port);
    }

    // Or its code has a fallback for when PORT is not set.
    let sources: Vec<String> = walk(dir, excluded, false)
        .filter(|path| SOURCE_EXTENSIONS.contains(&extension(path)))
        .filter_map(|path| fs::read_to_string(path).ok())
        .collect();
    if let Some(port) = sources
        .iter()
        .find_map(|content| content.lines().find_map(port_fallback))
    {
        return Some(port);
    }
    // Or a number it listens on, when PORT is read some other way.
    if let Some(port) = sources.iter().find_map(|content| {
        content
            .lines()
            .filter(|line| !is_comment(line))
            .find_map(detect::listen_port)
    }) {
        return u16::try_from(port).ok();
    }

    // Or it is whatever the framework starts on.
    let kind = detected.kind.as_str();
    if kind.starts_with("Vite") || kind.starts_with("SvelteKit") {
        Some(5173)
    } else if kind.starts_with("Astro") {
        Some(4321)
    } else if kind.starts_with("Angular") {
        Some(4200)
    } else if kind.starts_with("Vue") || kind == "Go" {
        Some(8080)
    } else if kind == "Django" || kind == "FastAPI" || kind == "Deno" {
        Some(8000)
    } else if kind == "Flask" {
        Some(5000)
    } else if dir.join("package.json").exists() {
        Some(3000)
    } else {
        None
    }
}

// ── The proxy of a front end's development server ──────────────────────────

/// A rule of a development proxy: requests under `prefix` (all that are
/// not files, when `None`) go to the service on `port`.
#[derive(Debug, PartialEq)]
struct Proxied {
    prefix: Option<String>,
    port: Option<u16>,
    host: String,
    /// The proxy takes the prefix off before passing the request on.
    strip: bool,
    /// The proxy changes paths in a way a mount cannot.
    rewrites: bool,
    place: String,
}

/// `'/api': {` or `"/api": "http://…"`: the path a proxy rule is for.
fn proxy_key(line: &str) -> Option<String> {
    let line = line.trim_start();
    let quote = line
        .chars()
        .next()
        .filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let end = line[1..].find(quote)? + 1;
    let key = line[1..end].trim_start_matches('^');
    let after = line[end + 1..].trim_start();
    (key.starts_with('/') && after.starts_with(':')).then(|| {
        key.trim_end_matches(['*', '/', '$', ')', '(', '.'])
            .to_string()
    })
}

/// The rules in a block of JavaScript configuration that follows `proxy`.
fn proxy_rules(config: &str, file: &str, containers: &[String]) -> Vec<Proxied> {
    let Some(at) = config.find("proxy") else {
        return Vec::new();
    };
    let mut rules: Vec<Proxied> = Vec::new();
    let mut key: Option<String> = None;
    for line in config[at..].lines().take(80) {
        if is_comment(line) {
            continue;
        }
        if let Some(found) = proxy_key(line) {
            key = Some(found);
        }
        let Some(prefix) = &key else { continue };
        if let Some(address) = addresses(line, containers).into_iter().next()
            && !rules
                .iter()
                .any(|rule| rule.prefix.as_ref() == Some(prefix))
        {
            rules.push(Proxied {
                prefix: Some(prefix.clone()),
                port: address.port,
                host: address.host,
                strip: false,
                rewrites: false,
                place: file.to_string(),
            });
        }
        let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if (compact.contains("rewrite") || compact.contains("pathRewrite"))
            && let Some(rule) = rules.iter_mut().find(|r| r.prefix.as_ref() == Some(prefix))
        {
            // `path.replace(/^\/api/, '')` and `{'^/api': ''}` take the
            // prefix off; anything else maps paths somewhere new.
            if compact.contains(",'')")
                || compact.contains(",\"\")")
                || compact.contains(":''")
                || compact.contains(":\"\"")
            {
                rule.strip = true;
            } else if compact.contains("replace(")
                || compact.contains("':'")
                || compact.contains("\":\"")
            {
                rule.rewrites = true;
            }
        }
    }
    rules
}

/// The first parts of the paths a front end calls without naming a host:
/// `fetch('/api/users')`, `axios.get("/auth/me")`, `baseURL: '/api'`.
fn called_paths(source: &str) -> BTreeSet<String> {
    const CALLS: &[&str] = &[
        "fetch(", ".get(", ".post(", ".put(", ".patch(", ".delete(", "baseURL:", "baseUrl:", "url:",
    ];
    let mut found = BTreeSet::new();
    for line in source.lines().filter(|line| !is_comment(line)) {
        for call in CALLS {
            for (at, _) in line.match_indices(call) {
                let after = line[at + call.len()..].trim_start();
                let Some(path) = after.strip_prefix(['"', '\'', '`']) else {
                    continue;
                };
                let Some(path) = path.strip_prefix('/') else {
                    continue;
                };
                let first: String = path
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                    .collect();
                if !first.is_empty() {
                    found.insert(format!("/{first}"));
                }
            }
        }
    }
    found
}

/// What the development server of the front end in `dir` passes on to
/// other services.
fn proxies(dir: &Path, excluded: &[PathBuf], containers: &[String]) -> Vec<Proxied> {
    let mut rules = Vec::new();
    for stem in [
        "vite.config",
        "vue.config",
        "webpack.config",
        "rsbuild.config",
    ] {
        for extension in ["js", "ts", "mjs", "cjs", "mts"] {
            let file = format!("{stem}.{extension}");
            if let Ok(config) = fs::read_to_string(dir.join(&file)) {
                rules.extend(proxy_rules(&config, &file, containers));
            }
        }
    }

    // Create React App: one address for everything that is not a file.
    let package = package_json(dir);
    if let Some(target) = package.get("proxy").and_then(|proxy| proxy.as_str())
        && let Some(address) = addresses(target, containers).into_iter().next()
    {
        let called = called_paths(&source_text(dir, excluded));
        let rule = |prefix: Option<String>| Proxied {
            prefix,
            port: address.port,
            host: address.host.clone(),
            strip: false,
            rewrites: false,
            place: "package.json".to_string(),
        };
        if called.is_empty() {
            rules.push(rule(None));
        }
        rules.extend(called.into_iter().map(|prefix| rule(Some(prefix))));
    }

    // Angular: a JSON file of the same rules.
    for file in ["proxy.conf.json", "src/proxy.conf.json"] {
        let Some(config) = fs::read_to_string(dir.join(file))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        else {
            continue;
        };
        for (key, rule) in config.as_object().into_iter().flatten() {
            let Some(address) = rule
                .get("target")
                .and_then(|target| target.as_str())
                .and_then(|target| addresses(target, containers).into_iter().next())
            else {
                continue;
            };
            let rewrite = rule.get("pathRewrite").and_then(|r| r.as_object());
            let strip = rewrite.is_some_and(|r| r.values().all(|to| to.as_str() == Some("")));
            rules.push(Proxied {
                prefix: Some(key.trim_end_matches(['*', '/']).to_string()),
                port: address.port,
                host: address.host,
                strip,
                rewrites: rewrite.is_some() && !strip,
                place: file.to_string(),
            });
        }
    }

    // Next.js: `{ source: '/api/:path*', destination: 'http://localhost:3001/:path*' }`.
    for extension in ["js", "mjs", "ts"] {
        let file = format!("next.config.{extension}");
        let Ok(config) = fs::read_to_string(dir.join(&file)) else {
            continue;
        };
        let lines: Vec<&str> = config.lines().collect();
        for (number, line) in lines.iter().enumerate() {
            let Some(address) = line
                .contains("destination")
                .then(|| addresses(line, containers).into_iter().next())
                .flatten()
            else {
                continue;
            };
            // The source is on the same line or just above.
            let source = lines[number.saturating_sub(3)..=number]
                .iter()
                .rev()
                .find_map(|line| {
                    let after = &line[line.find("source")? + 6..];
                    let after = after.trim_start_matches([':', ' ', '"', '\'', '`']);
                    let path: String = after
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_'))
                        .collect();
                    Some(path.trim_end_matches('/').to_string())
                        .filter(|path| path.starts_with('/'))
                });
            if let Some(prefix) = source {
                let keeps = address.path.starts_with(&prefix);
                rules.push(Proxied {
                    strip: !keeps && address.path.trim_end_matches("/:path").is_empty(),
                    rewrites: !keeps && !address.path.trim_end_matches("/:path").is_empty(),
                    prefix: Some(prefix),
                    port: address.port,
                    host: address.host,
                    place: file.clone(),
                });
            }
        }
    }
    rules
}

// ── Putting it together ────────────────────────────────────────────────────

/// What to add to a service's `merkeb.toml` so it finds the others once
/// deployed.
#[derive(Debug, Default, PartialEq)]
pub struct Wiring {
    /// Environment variables, with `${url}` and `${service.url}` to be
    /// filled in at deploy time.
    pub env: BTreeMap<String, String>,
    /// Paths of this service's address served by another service.
    pub mounts: BTreeMap<String, MountTo>,
    /// Things that could not be fixed from outside the code.
    pub notes: Vec<String>,
}

/// Whether the service has pages or routes of its own under `prefix`, which a
/// mount there would hide.
fn owns_path(dir: &Path, prefix: &str) -> bool {
    let prefix = prefix.trim_start_matches('/');
    ["app", "src/app", "pages", "src/pages", "src/routes"]
        .iter()
        .any(|root| dir.join(root).join(prefix).exists())
}

/// Which service an address means.
enum Owner {
    Service(String),
    /// Several services use the port during development.
    Unclear(Vec<String>),
    Nobody,
}

/// Work out the wiring of each service from the local addresses in its files.
pub fn wire(root: &Path, services: &[(String, Detected)]) -> BTreeMap<String, Wiring> {
    // What the services are called when they run as containers.
    let containers: Vec<String> = services
        .iter()
        .filter(|(name, _)| name != ROOT)
        .filter_map(|(name, _)| name.rsplit('/').next().map(str::to_lowercase))
        .collect();
    let ports: Vec<(String, Option<u16>)> = services
        .iter()
        .map(|(name, detected)| {
            let dir = service_dir(root, name);
            let port = dev_port(&dir, &inside(root, name, services), detected);
            (name.clone(), port)
        })
        .collect();
    let owner_of = |host: &str, port: Option<u16>| -> Owner {
        if host != "localhost" {
            return services
                .iter()
                .find(|(name, _)| {
                    name.rsplit('/').next().map(str::to_lowercase).as_deref() == Some(host)
                })
                .map_or(Owner::Nobody, |(name, _)| Owner::Service(name.clone()));
        }
        let users: Vec<String> = ports
            .iter()
            .filter(|(_, used)| port.is_some() && *used == port)
            .map(|(name, _)| name.clone())
            .collect();
        match users.len() {
            0 => Owner::Nobody,
            1 => Owner::Service(users[0].clone()),
            _ => Owner::Unclear(users),
        }
    };

    let mut wiring: BTreeMap<String, Wiring> = BTreeMap::new();
    let mut direct: Vec<(String, String, Reference)> = Vec::new();
    for (name, _) in services {
        let dir = service_dir(root, name);
        let excluded = inside(root, name, services);
        let entry = wiring.entry(name.clone()).or_default();
        let mut note = |text: String| {
            if !entry.notes.contains(&text) {
                entry.notes.push(text);
            }
        };

        // What the development server passes on is served the same way.
        for rule in proxies(&dir, &excluded, &containers) {
            let shown = format!("{}/{}", if name == ROOT { "." } else { name }, rule.place);
            match (owner_of(&rule.host, rule.port), &rule.prefix) {
                (Owner::Service(target), Some(prefix)) if target != *name => {
                    if rule.rewrites {
                        note(format!(
                            "{shown} passes {prefix} on to {target} under other paths. A mount cannot do that: add it to `mounts` in merkeb.toml yourself, or make {target} answer under {prefix}."
                        ));
                    } else {
                        entry
                            .mounts
                            .insert(prefix.clone(), MountTo::new(&target, rule.strip));
                    }
                }
                (Owner::Service(target), None) if target != *name => note(format!(
                    "{shown} passes requests on to {target} during development, and no call with a path such as fetch('/api/…') was found to tell which ones. Add the paths to `mounts` in merkeb.toml, for example \"/api\" = \"{target}\"."
                )),
                (Owner::Unclear(users), _) => note(format!(
                    "{shown} passes requests on to port {}, which {} all use during development. Add the path to `mounts` in merkeb.toml with the right one.",
                    rule.port.unwrap_or_default(),
                    users.join(" and ")
                )),
                _ => {}
            }
        }

        for reference in references(&dir, &excluded, &containers) {
            let target = match owner_of(&reference.host, reference.port) {
                Owner::Service(target) => target,
                Owner::Unclear(users) => {
                    if reference.variable.as_deref() != Some(shared::PORT_ENV) {
                        note(format!(
                            "{name}/{} uses {}, and {} all use that port during development, so merkeb cannot tell which is meant.{}",
                            reference.place,
                            reference.written,
                            users.join(" and "),
                            reference.variable.as_ref().map_or(String::new(), |variable| format!(
                                " Set {variable} in [env] of merkeb.toml, to ${{{}.url}} for example.",
                                users[0]
                            ))
                        ));
                    }
                    continue;
                }
                Owner::Nobody => {
                    // An address without a port is some service behind a
                    // proxy on the developer's computer.
                    if reference.port.is_none()
                        && let Some(variable) = &reference.variable
                    {
                        note(format!(
                            "{name}/{} gives {variable} the address {}, which has no port to tell which service it is. Set {variable} in [env] of merkeb.toml, to ${{url}} or ${{<service>.url}}.",
                            reference.place, reference.written
                        ));
                    }
                    continue;
                }
            };
            let Some(variable) = reference.variable.clone() else {
                // The addresses in a proxy's own configuration are only
                // used during development, and were read above.
                let file = reference.place.rsplit('/').next().unwrap_or_default();
                let proxy_config = [
                    "vite.config.",
                    "vue.config.",
                    "webpack.config.",
                    "rsbuild.config.",
                    "next.config.",
                    "proxy.conf.",
                ]
                .iter()
                .any(|config| file.starts_with(config));
                if target != *name && !proxy_config {
                    direct.push((name.clone(), target, reference));
                }
                continue;
            };
            if variable == shared::PORT_ENV {
                continue;
            }
            let address = if reference.socket { "ws_url" } else { "url" };
            let prefix = reference
                .path
                .split('/')
                .find(|part| !part.is_empty())
                .map(|part| format!("/{part}"));
            let value = if target == *name {
                format!("${{{address}}}{}", reference.path)
            } else if let Some(prefix) = prefix.filter(|prefix| !owns_path(&dir, prefix)) {
                // Serve the other service under this one's address, so the
                // browser sees one origin and no cross-origin rules apply.
                entry
                    .mounts
                    .entry(prefix)
                    .or_insert_with(|| MountTo::new(&target, false));
                format!("${{{address}}}{}", reference.path)
            } else {
                format!("${{{target}.{address}}}{}", reference.path)
            };
            entry.env.entry(variable).or_insert(value);
        }
    }

    // An address written straight into the code cannot be changed from here.
    for (name, target, reference) in direct {
        // Which origins may call does not matter between two services that
        // share one origin.
        let same_origin = wiring[&name]
            .mounts
            .values()
            .any(|to| to.service() == target)
            || wiring
                .get(&target)
                .is_some_and(|w| w.mounts.values().any(|to| to.service() == name));
        if reference.allows_origin && same_origin {
            continue;
        }
        let text = format!(
            "{name}/{} uses {} directly. Once deployed it must be the address of {target}: read it from an environment variable.",
            reference.place, reference.written
        );
        let notes = &mut wiring.entry(name.clone()).or_default().notes;
        if !notes.contains(&text) {
            notes.push(text);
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

/// What a placeholder asks for: this app's address or another service's,
/// for pages (`url`) or for sockets (`ws_url`).
fn placeholder(key: &str) -> Option<(Option<&str>, bool)> {
    match key {
        "url" => Some((None, false)),
        "ws_url" => Some((None, true)),
        _ => key
            .strip_suffix(".url")
            .map(|name| (Some(name), false))
            .or_else(|| key.strip_suffix(".ws_url").map(|name| (Some(name), true))),
    }
}

/// The first placeholder in `value` that is filled in with an address:
/// this app's or another service's.
pub fn wanted_address(value: &str) -> Option<String> {
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let end = after.find('}')?;
        if placeholder(&after[..end]).is_some() {
            return Some(format!("${{{}}}", &after[..end]));
        }
        rest = &after[end + 1..];
    }
    None
}

/// The services other than this one that `value` refers to as `${name.url}`.
pub fn referenced_services(value: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else { break };
        if let Some((Some(name), _)) = placeholder(&after[..end]) {
            names.push(name.to_string());
        }
        rest = &after[end + 1..];
    }
    names
}

/// Replace `${url}` with this app's address and `${name.url}` with the
/// address of the service `name`; `ws_url` gives the same for sockets.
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
        match placeholder(key) {
            Some((service, socket)) => {
                let url = match service {
                    None => own_url.with_context(|| format!(
                        "This app has no address to put in ${{{key}}}. Give it one with `merkeb domain add auto`, or with `merkeb domain add <your domain>`."
                    ))?,
                    Some(name) => services.get(name).with_context(|| {
                        format!(
                            "${{{key}}} needs the address of the service '{name}', which has none. If '{name}' is not deployed yet, deploy from the project root. If it is, give it an address: run `merkeb domain add auto` in its directory."
                        )
                    })?,
                };
                if socket {
                    // https → wss, http → ws.
                    result.push_str(&url.replacen("http", "ws", 1));
                } else {
                    result.push_str(url);
                }
            }
            // Not ours: leave it for the shell or the app.
            None => result.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    const VITE: &str =
        r#"{"scripts":{"dev":"vite","build":"vite build"},"devDependencies":{"vite":"6"}}"#;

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

    fn names(services: &[(String, Detected)]) -> Vec<&str> {
        services.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// The services found in a throwaway project and how they are wired.
    fn wired(files: &[(&str, &str)]) -> (Vec<String>, BTreeMap<String, Wiring>) {
        let dir = project(files);
        let services = detect_services(&dir);
        let wiring = wire(&dir, &services);
        fs::remove_dir_all(dir).ok();
        (services.into_iter().map(|(name, _)| name).collect(), wiring)
    }

    #[test]
    fn subdirectories_with_apps_are_services() {
        let dir = shop();
        let services = detect_services(&dir);
        assert_eq!(names(&services), ["backend", "frontend"]);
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
    fn what_is_not_an_app_for_a_server_is_not_a_service() {
        let dir = project(&[
            ("package.json", WRAPPER),
            ("backend/package.json", API),
            ("frontend/package.json", WEB),
            ("docs/package.json", WEB),
            ("examples/package.json", API),
            ("e2e/package.json", API),
            // A library: nothing in it runs.
            (
                "ui-kit/package.json",
                r#"{"main":"index.js","scripts":{"build":"tsc"}}"#,
            ),
            // An app for phones.
            (
                "phone/package.json",
                r#"{"scripts":{"start":"expo start"},"dependencies":{"expo":"52","react-native":"0.76"}}"#,
            ),
        ]);
        assert_eq!(names(&detect_services(&dir)), ["backend", "frontend"]);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn services_are_found_in_apps_and_beside_an_app_in_the_root() {
        let workspace = project(&[
            (
                "package.json",
                r#"{"workspaces":["apps/*","packages/*"],"scripts":{"dev":"turbo dev"}}"#,
            ),
            ("apps/api/package.json", API),
            ("apps/web/package.json", WEB),
            ("packages/ui/package.json", r#"{"main":"index.js"}"#),
        ]);
        assert_eq!(
            names(&detect_services(&workspace)),
            ["apps/api", "apps/web"]
        );
        let (root, _, name) = find(&workspace.join("apps").join("web")).map_or_else(
            || (PathBuf::new(), None, String::new()),
            |(root, project, name)| (root, Some(project), name),
        );
        // Not a project until its merkeb.toml is written.
        assert_eq!((root, name), (PathBuf::new(), String::new()));
        fs::write(
            workspace.join(CONFIG_FILE),
            "name = \"shop\"\nservices = [\"apps/api\", \"apps/web\"]\n",
        )
        .unwrap();
        let (root, _, name) = find(&workspace.join("apps").join("web")).unwrap();
        assert_eq!((root, name.as_str()), (workspace.clone(), "apps/web"));
        fs::remove_dir_all(workspace).ok();

        // An API in the root with its front end in a directory below.
        let api_root = project(&[
            (
                "package.json",
                r#"{"scripts":{"start":"node server.js"},"dependencies":{"express":"5"}}"#,
            ),
            ("server.js", "app.listen(process.env.PORT || 5000)\n"),
            ("client/package.json", VITE),
        ]);
        assert_eq!(names(&detect_services(&api_root)), [ROOT, "client"]);
        // The same, but the API serves what the front end builds: one app.
        fs::write(
            api_root.join("server.js"),
            "app.use(express.static(path.join(__dirname, 'client', 'dist')))\n",
        )
        .unwrap();
        assert!(detect_services(&api_root).is_empty());
        fs::remove_dir_all(api_root).ok();

        // A root whose start script only starts the others is not an app.
        let wrapper = project(&[
            (
                "package.json",
                r#"{"scripts":{"start":"concurrently \"npm start --prefix api\" \"npm start --prefix web\""}}"#,
            ),
            ("api/package.json", API),
            ("web/package.json", WEB),
        ]);
        assert_eq!(names(&detect_services(&wrapper)), ["api", "web"]);
        fs::remove_dir_all(wrapper).ok();
    }

    #[test]
    fn a_root_app_is_a_service_of_its_own_project() {
        let dir = project(&[
            (
                CONFIG_FILE,
                "name = \"shop\"\ncommand = \"node server.js\"\nservices = [\"client\"]\n",
            ),
            (
                "client/merkeb.toml",
                "name = \"shop-client\"\nstatic = \"dist\"\n",
            ),
        ]);
        let project = load(&dir).unwrap().unwrap();
        assert!(project.root_app);
        assert_eq!(project.names(), [ROOT, "client"]);
        assert_eq!(project.dir(&dir, ROOT), dir);
        assert_eq!(find(&dir).unwrap().2, ROOT);
        assert_eq!(find(&dir.join("client")).unwrap().2, "client");
        // The root's file is still an app's configuration.
        let config = crate::config::load_config_in(&dir).unwrap();
        assert_eq!(
            config.services.as_deref(),
            Some(&["client".to_string()][..])
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn local_addresses_become_real_ones() {
        let dir = shop();
        let services = detect_services(&dir);
        let wiring = wire(&dir, &services);

        // The front end calls the API under /api: serve the API there.
        let frontend = &wiring["frontend"];
        assert_eq!(frontend.env["NEXT_PUBLIC_API_URL"], "${url}/api");
        assert_eq!(frontend.mounts["/api"], MountTo::new("backend", false));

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
    fn an_address_called_from_the_browser_is_reported_even_on_one_origin() {
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("backend/package.json", API),
            (
                "backend/src/index.ts",
                "const port = Number(process.env.PORT) || 3001\n",
            ),
            ("frontend/package.json", WEB),
            (
                "frontend/src/lib/api.ts",
                "const API_URL = process.env.NEXT_PUBLIC_API_URL || 'http://localhost:3001/api'\nfetch('http://localhost:3001/api/login')\n",
            ),
        ]);
        let frontend = &wiring["frontend"];
        assert_eq!(frontend.mounts["/api"].service(), "backend");
        assert_eq!(frontend.notes.len(), 1, "{:?}", frontend.notes);
        assert!(frontend.notes[0].contains("http://localhost:3001/api/login"));
    }

    fn read(line: &str) -> Vec<(Option<String>, Option<u16>, String)> {
        references_in_line(line, None, false, &[])
            .into_iter()
            .map(|(variable, address)| (variable, address.port, address.path))
            .collect()
    }

    #[test]
    fn addresses_are_read_with_their_variable_and_path() {
        assert_eq!(
            read("const u = process.env.NEXT_PUBLIC_API_URL || 'http://localhost:3001/api'"),
            [(
                Some("NEXT_PUBLIC_API_URL".to_string()),
                Some(3001),
                "/api".to_string()
            )]
        );
        assert_eq!(
            read("origin: \"http://localhost:3000\","),
            [(None, Some(3000), String::new())]
        );
        assert_eq!(
            read("API = os.environ.get(\"API_URL\", \"http://127.0.0.1:8000/v1/\")"),
            [(Some("API_URL".to_string()), Some(8000), "/v1".to_string())]
        );
        let dotenv = references_in_line("VITE_API=http://localhost:4000", None, true, &[]);
        assert_eq!(dotenv[0].0.as_deref(), Some("VITE_API"));
        assert_eq!(dotenv[0].1.port, Some(4000));
        // A port that is only known at run time is not an address.
        assert!(read("console.log(`http://localhost:${port}`)").is_empty());
        // Somebody else's address is not ours to replace.
        assert!(read("const docs = 'https://example.com:8443/x'").is_empty());
    }

    #[test]
    fn an_address_belongs_to_a_variable_only_as_its_fallback() {
        // The nearest read on the line is not the one the address backs up.
        assert_eq!(
            read(
                "const api = process.env.NODE_ENV === 'production' ? 'https://api.shop.com' : 'http://localhost:3001'"
            ),
            [(None, Some(3001), String::new())]
        );
        assert_eq!(
            read("if (process.env.DEBUG) console.log('http://localhost:3001')"),
            [(None, Some(3001), String::new())]
        );
        for line in [
            "const api = import.meta.env.VITE_API_URL ?? \"http://localhost:3001\"",
            "const api = (process.env.VITE_API_URL as string) || `http://localhost:3001`",
            "const api = process.env['VITE_API_URL'] || 'http://localhost:3001'",
            "API = os.getenv('VITE_API_URL') or 'http://localhost:3001'",
            "API = config('VITE_API_URL', default='http://localhost:3001')",
            "api := getEnv(\"VITE_API_URL\", \"http://localhost:3001\")",
            "let api = env::var(\"VITE_API_URL\").unwrap_or_else(|_| \"http://localhost:3001\".into());",
        ] {
            assert_eq!(
                read(line),
                [(Some("VITE_API_URL".to_string()), Some(3001), String::new())],
                "{line}"
            );
        }

        // The read on one line and its fallback on the next.
        let wrapped = references_in_line(
            "    'http://localhost:3001/api';",
            Some("const API = process.env.NEXT_PUBLIC_API_URL ||"),
            false,
            &[],
        );
        assert_eq!(wrapped[0].0.as_deref(), Some("NEXT_PUBLIC_API_URL"));
        let unrelated = references_in_line(
            "    'http://localhost:3001/api';",
            Some("const mode = process.env.NODE_ENV;"),
            false,
            &[],
        );
        assert_eq!(unrelated[0].0, None);
    }

    #[test]
    fn sockets_secure_addresses_and_container_names_are_addresses_too() {
        let containers = ["backend".to_string()];
        let found = |line: &str| {
            references_in_line(line, None, false, &containers)
                .into_iter()
                .map(|(_, a)| (a.host, a.port, a.socket, a.written))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found("new WebSocket(process.env.WS || 'ws://localhost:3001/live')"),
            [(
                "localhost".to_string(),
                Some(3001),
                true,
                "ws://localhost:3001/live".to_string()
            )]
        );
        assert_eq!(found("const a = 'https://localhost:3001'")[0].1, Some(3001));
        assert_eq!(
            found("API_URL: http://backend:8000/api"),
            [(
                "backend".to_string(),
                Some(8000),
                false,
                "http://backend:8000/api".to_string()
            )]
        );
        assert_eq!(found("see http://localhost/admin")[0].1, None);
        // A word that happens to be a service's name is not an address.
        assert!(found("import x from 'http://backend'").is_empty());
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
        // Other things have ports too.
        assert_eq!(port_fallback("port: process.env.DB_PORT || 5432,"), None);
        assert_eq!(
            port_fallback("const p = process.env.PORT_OFFSET || 2000"),
            None
        );
        assert_eq!(
            port_fallback("db(process.env.DB_PORT || 5432); listen(process.env.PORT || 4000)"),
            Some(4000)
        );
        assert_eq!(port_flag("next dev -p 3005"), Some(3005));
        assert_eq!(port_flag("vite --port=4000 --host"), Some(4000));
        assert_eq!(port_flag("next dev"), None);
    }

    #[test]
    fn a_port_two_services_share_is_not_guessed_at() {
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("admin/package.json", WEB),
            ("site/package.json", WEB),
            ("api/package.json", API),
            (
                "api/src/index.ts",
                "const port = process.env.PORT || 4000\nconst front = process.env.FRONT_URL || 'http://localhost:3000'\n",
            ),
        ]);
        let api = &wiring["api"];
        assert!(api.env.is_empty(), "{:?}", api.env);
        assert_eq!(api.notes.len(), 1);
        assert!(api.notes[0].contains("admin and site"), "{}", api.notes[0]);
        assert!(api.notes[0].contains("FRONT_URL"), "{}", api.notes[0]);
    }

    #[test]
    fn services_in_other_languages_are_wired() {
        let (services, wiring) = wired(&[
            ("api/go.mod", "module example.com/api\n"),
            (
                "api/main.go",
                "package main\nfunc main() {\n\tport := os.Getenv(\"PORT\")\n\tif port == \"\" { port = \"8081\" }\n\thttp.ListenAndServe(\":8081\", nil)\n}\n",
            ),
            ("web/package.json", VITE),
            ("web/.env", "VITE_API_URL=http://localhost:8081\n"),
            (
                "web/src/main.ts",
                "const socket = new WebSocket(import.meta.env.VITE_WS ?? 'ws://localhost:8081/live')\n",
            ),
        ]);
        assert_eq!(services, ["api", "web"]);
        let web = &wiring["web"];
        assert_eq!(web.env["VITE_API_URL"], "${api.url}");
        assert_eq!(web.env["VITE_WS"], "${ws_url}/live");
        assert_eq!(web.mounts["/live"].service(), "api");
    }

    #[test]
    fn what_the_development_proxy_passes_on_is_mounted() {
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("server/package.json", API),
            ("server/index.js", "app.listen(process.env.PORT || 5000)\n"),
            ("client/package.json", VITE),
            (
                "client/vite.config.ts",
                "export default defineConfig({\n  plugins: [react()],\n  server: {\n    port: 5173,\n    proxy: {\n      '/api': {\n        target: 'http://localhost:5000',\n        changeOrigin: true,\n      },\n      '/files': {\n        target: 'http://localhost:5000',\n        rewrite: (path) => path.replace(/^\\/files/, ''),\n      },\n      '/socket.io': 'http://localhost:5000',\n    },\n  },\n})\n",
            ),
            (
                "client/src/api.ts",
                "export const users = () => fetch('/api/users')\n",
            ),
        ]);
        let client = &wiring["client"];
        assert_eq!(client.mounts["/api"], MountTo::new("server", false));
        assert_eq!(client.mounts["/files"], MountTo::new("server", true));
        assert_eq!(client.mounts["/socket.io"], MountTo::new("server", false));
        assert!(client.notes.is_empty(), "{:?}", client.notes);
    }

    #[test]
    fn other_kinds_of_proxy_are_read_too() {
        // Create React App: one address, the paths come from the calls.
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("server/package.json", API),
            ("server/index.js", "app.listen(process.env.PORT || 5000)\n"),
            (
                "client/package.json",
                r#"{"proxy":"http://localhost:5000","scripts":{"start":"react-scripts start","build":"react-scripts build"},"dependencies":{"react-scripts":"5"}}"#,
            ),
            (
                "client/src/api.js",
                "axios.get('/api/users')\nfetch(`/auth/me`)\nfetch('https://example.com/x')\n",
            ),
        ]);
        let client = &wiring["client"];
        assert_eq!(
            client.mounts.keys().map(String::as_str).collect::<Vec<_>>(),
            ["/api", "/auth"]
        );

        // Next.js rewrites; this one drops the prefix.
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("api/package.json", API),
            ("api/index.js", "app.listen(process.env.PORT || 4000)\n"),
            ("web/package.json", WEB),
            (
                "web/next.config.mjs",
                "export default {\n  async rewrites() {\n    return [\n      {\n        source: '/backend/:path*',\n        destination: 'http://localhost:4000/:path*',\n      },\n    ]\n  },\n}\n",
            ),
        ]);
        assert_eq!(wiring["web"].mounts["/backend"], MountTo::new("api", true));

        // Angular.
        let (_, wiring) = wired(&[
            ("package.json", WRAPPER),
            ("api/package.json", API),
            ("api/index.js", "app.listen(process.env.PORT || 4000)\n"),
            (
                "web/package.json",
                r#"{"scripts":{"start":"ng serve","build":"ng build"},"dependencies":{"@angular/core":"19"}}"#,
            ),
            (
                "web/proxy.conf.json",
                r#"{"/api": {"target": "http://localhost:4000", "secure": false}}"#,
            ),
        ]);
        assert_eq!(wiring["web"].mounts["/api"], MountTo::new("api", false));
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
        assert_eq!(
            expand(
                "${ws_url}/live ${backend.ws_url}",
                Some("http://shop.test"),
                &services
            )
            .unwrap(),
            "ws://shop.test/live wss://api.test"
        );
        assert!(expand("${url}", None, &services).is_err());
        assert!(
            expand("${worker.url}", None, &services)
                .unwrap_err()
                .to_string()
                .contains("'worker'")
        );
        assert_eq!(
            referenced_services("${backend.url}/x ${url} ${a.ws_url}"),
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

    #[test]
    fn placeholders_that_need_an_address_are_found() {
        assert_eq!(
            wanted_address("${api.url}/v1"),
            Some("${api.url}".to_string())
        );
        assert_eq!(
            wanted_address("x ${HOME} ${ws_url}"),
            Some("${ws_url}".to_string())
        );
        assert_eq!(wanted_address("postgres://${USER}@db"), None);
        assert_eq!(wanted_address("plain"), None);
    }
}
