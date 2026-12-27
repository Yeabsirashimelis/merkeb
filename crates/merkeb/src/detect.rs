//! Working out how to build and run a project from the files in it, so that
//! `merkeb deploy` needs no configuration for common kinds of apps.

use shared::runtime;
use std::fs;
use std::path::Path;

/// How to build and run a project, as far as its files tell.
#[derive(Debug, PartialEq, Default, Clone)]
pub struct Detected {
    /// What the project is, for people: "Next.js", "Django", "Vite static site".
    pub kind: String,
    /// Runtimes to install on the server, e.g. `node@22, pnpm@9`.
    pub runtime: Option<String>,
    /// Command that starts the app. `None` for static sites.
    pub command: Option<String>,
    /// Command that installs dependencies and builds, once per release.
    pub build: Option<String>,
    /// Command run after the build and before the start of every release,
    /// such as database migrations.
    pub release: Option<String>,
    /// Directory of ready-made files to serve instead of running a command.
    pub static_dir: Option<String>,
}

/// Guess how to build and run the project in `dir`.
pub fn detect(dir: &Path) -> Option<Detected> {
    if dir.join("package.json").exists() {
        Some(detect_node(dir))
    } else if dir.join("Cargo.toml").exists() {
        Some(detect_rust(dir))
    } else if dir.join("go.mod").exists() {
        Some(detect_go(dir))
    } else if [
        "requirements.txt",
        "pyproject.toml",
        "manage.py",
        "main.py",
        "app.py",
    ]
    .iter()
    .any(|file| dir.join(file).exists())
    {
        Some(detect_python(dir))
    } else if dir.join("index.html").exists() {
        Some(Detected {
            kind: "static site".to_string(),
            static_dir: Some(".".to_string()),
            ..Detected::default()
        })
    } else {
        None
    }
}

fn join(steps: &[String]) -> Option<String> {
    (!steps.is_empty()).then(|| steps.join(" && "))
}

// ── Node.js ────────────────────────────────────────────────────────────────

/// A parsed `package.json`.
struct Package(serde_json::Value);

impl Package {
    fn read(dir: &Path) -> Self {
        let json = fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|content| serde_json::from_str(&content).ok())
            .unwrap_or_default();
        Self(json)
    }

    fn script(&self, name: &str) -> Option<&str> {
        self.0.get("scripts")?.get(name)?.as_str()
    }

    fn has(&self, dependency: &str) -> bool {
        ["dependencies", "devDependencies"].iter().any(|section| {
            self.0
                .get(section)
                .and_then(|deps| deps.get(dependency))
                .is_some()
        })
    }

    fn has_any(&self, dependencies: &[&str]) -> bool {
        dependencies.iter().any(|d| self.has(d))
    }

    fn text(&self, field: &str) -> Option<&str> {
        self.0.get(field)?.as_str()
    }
}

/// The program that installs a Node project's packages.
#[derive(Debug, PartialEq)]
enum Manager {
    Npm {
        locked: bool,
    },
    Pnpm,
    /// Yarn 1 ("classic") takes different flags from later versions.
    Yarn {
        classic: bool,
    },
    Bun,
}

impl Manager {
    fn install(&self) -> &'static str {
        // Development packages are needed to build, whatever NODE_ENV says.
        match self {
            Manager::Npm { locked: true } => "npm ci --include=dev",
            Manager::Npm { locked: false } => "npm install --include=dev",
            Manager::Pnpm => "pnpm install --frozen-lockfile --prod=false",
            Manager::Yarn { classic: true } => "yarn install --frozen-lockfile --production=false",
            Manager::Yarn { classic: false } => "yarn install --immutable",
            Manager::Bun => "bun install --frozen-lockfile",
        }
    }

    fn run(&self, script: &str) -> String {
        match (self, script) {
            (Manager::Npm { .. }, "start") => "npm start".to_string(),
            (Manager::Npm { .. }, _) => format!("npm run {script}"),
            (Manager::Pnpm, _) => format!("pnpm run {script}"),
            (Manager::Yarn { .. }, _) => format!("yarn run {script}"),
            (Manager::Bun, _) => format!("bun run {script}"),
        }
    }

    /// Run a program that one of the project's packages provides.
    fn exec(&self, program: &str) -> String {
        match self {
            Manager::Npm { .. } => format!("npx {program}"),
            Manager::Pnpm => format!("pnpm exec {program}"),
            Manager::Yarn { .. } => format!("yarn run {program}"),
            Manager::Bun => format!("bunx {program}"),
        }
    }
}

/// Which package manager the project uses, and the version to install of it
/// (`None` for npm, which comes with Node).
fn node_manager(dir: &Path, package: &Package) -> (Manager, Option<String>) {
    // `"packageManager": "pnpm@9.1.0+sha512..."` is the project's own word.
    let declared = package.text("packageManager").and_then(|value| {
        let (name, version) = value.split_once('@')?;
        let version = version.split('+').next()?.to_string();
        Some((name.to_string(), version))
    });
    let declared_version = |name: &str| {
        declared
            .as_ref()
            .filter(|(n, v)| n == name && is_plain_version(v))
            .map(|(_, v)| v.clone())
    };
    let declared_name = declared.as_ref().map(|(name, _)| name.as_str());

    let yarn_lock = fs::read_to_string(dir.join("yarn.lock")).ok();
    if declared_name == Some("pnpm") || dir.join("pnpm-lock.yaml").exists() {
        let version = declared_version("pnpm").unwrap_or_else(|| "latest".to_string());
        (Manager::Pnpm, Some(format!("pnpm@{version}")))
    } else if declared_name == Some("yarn") || yarn_lock.is_some() {
        let old_lock = yarn_lock.is_some_and(|lock| lock.contains("# yarn lockfile v1"));
        let version = declared_version("yarn")
            .unwrap_or_else(|| if old_lock { "1" } else { "latest" }.to_string());
        let classic = version.starts_with("1");
        (Manager::Yarn { classic }, Some(format!("yarn@{version}")))
    } else if declared_name == Some("bun")
        || dir.join("bun.lock").exists()
        || dir.join("bun.lockb").exists()
    {
        (Manager::Bun, Some("bun@latest".to_string()))
    } else {
        let locked =
            dir.join("package-lock.json").exists() || dir.join("npm-shrinkwrap.json").exists();
        (Manager::Npm { locked }, None)
    }
}

/// Tools whose build output is a directory of files with no server of its
/// own, and the directory each writes to.
const STATIC_BUILDERS: &[(&str, &str, &str)] = &[
    ("vite", "dist", "Vite"),
    ("react-scripts", "build", "Create React App"),
    ("@vue/cli-service", "dist", "Vue"),
    ("astro", "dist", "Astro"),
    ("parcel", "dist", "Parcel"),
    ("gatsby", "public", "Gatsby"),
    ("@11ty/eleventy", "_site", "Eleventy"),
    ("@docusaurus/core", "build", "Docusaurus"),
];

/// Packages that mean the project runs its own server.
const SERVERS: &[(&str, &str)] = &[
    ("next", "Next.js"),
    ("nuxt", "Nuxt"),
    ("@remix-run/node", "Remix"),
    ("@sveltejs/kit", "SvelteKit"),
    ("@nestjs/core", "NestJS"),
    ("hono", "Hono"),
    ("express", "Express"),
    ("fastify", "Fastify"),
    ("koa", "Koa"),
];

/// `start` scripts that run a development server, not something to deploy.
const DEV_SERVERS: &[&str] = &[
    "vite",
    "react-scripts start",
    "vue-cli-service serve",
    "astro dev",
    "parcel",
    "gatsby develop",
    "docusaurus start",
];

/// Whether `next.config.*` asks Next.js to write a plain static site.
fn next_exports_static(dir: &Path) -> bool {
    ["next.config.js", "next.config.mjs", "next.config.ts"]
        .iter()
        .filter_map(|file| fs::read_to_string(dir.join(file)).ok())
        .any(|config| {
            let config: String = config.chars().filter(|c| !c.is_whitespace()).collect();
            config.contains("output:\"export\"") || config.contains("output:'export'")
        })
}

fn detect_node(dir: &Path) -> Detected {
    let package = Package::read(dir);
    let (manager, manager_runtime) = node_manager(dir, &package);

    let runtime = match (&manager, manager_runtime) {
        (Manager::Bun, Some(bun)) => bun,
        (_, Some(tool)) => format!("node@{}, {tool}", node_version(dir)),
        (_, None) => format!("node@{}", node_version(dir)),
    };

    // Install, generate what must be generated, then build.
    let uses_prisma = package.has_any(&["prisma", "@prisma/client"]);
    let mut steps = vec![manager.install().to_string()];
    let generates_on_install = package
        .script("postinstall")
        .is_some_and(|script| script.contains("prisma generate"));
    if uses_prisma && !generates_on_install {
        steps.push(manager.exec("prisma generate"));
    }
    if package.script("build").is_some() {
        steps.push(manager.run("build"));
    }

    let release = (uses_prisma && dir.join("prisma").join("migrations").is_dir())
        .then(|| manager.exec("prisma migrate deploy"));

    let server = SERVERS.iter().find(|(name, _)| package.has(name));
    let start = package.script("start");
    let start_is_dev_server = start.is_some_and(|script| {
        DEV_SERVERS
            .iter()
            .any(|dev| script == *dev || script.starts_with(&format!("{dev} ")))
    });

    // A site that is only files once built: serve the files.
    let static_site = if package.has("next") && next_exports_static(dir) {
        Some(("out", "Next.js"))
    } else if server.is_none() && (start.is_none() || start_is_dev_server) {
        STATIC_BUILDERS
            .iter()
            .find(|(name, _, _)| package.has(name))
            .filter(|_| package.script("build").is_some())
            .map(|(_, output, label)| (*output, *label))
    } else {
        None
    };
    if let Some((output, label)) = static_site {
        return Detected {
            kind: format!("{label} static site"),
            runtime: Some(runtime),
            command: None,
            build: join(&steps),
            release: None,
            static_dir: Some(output.to_string()),
        };
    }

    let command = if start.is_some() {
        manager.run("start")
    } else if package.has("next") {
        manager.exec("next start")
    } else if package.has("nuxt") {
        "node .output/server/index.mjs".to_string()
    } else if let Some(main) = package
        .text("main")
        .filter(|main| dir.join(main).exists() || package.script("build").is_some())
    {
        format!("node {main}")
    } else if let Some(entry) = ["server.js", "index.js", "app.js", "main.js"]
        .iter()
        .find(|file| dir.join(file).exists())
    {
        format!("node {entry}")
    } else if package.script("dev").is_some() {
        manager.run("dev")
    } else {
        manager.run("start")
    };

    Detected {
        kind: server
            .map(|(_, label)| label.to_string())
            .unwrap_or_else(|| "Node.js".to_string()),
        runtime: Some(runtime),
        command: Some(command),
        build: join(&steps),
        release,
        static_dir: None,
    }
}

// ── Python ─────────────────────────────────────────────────────────────────

/// Whether the project depends on `package`, going by `requirements.txt`
/// and `pyproject.toml`.
fn python_requires(dir: &Path, package: &str) -> bool {
    let named = |line: &str| {
        let line = line.trim().trim_matches(['"', '\'', ',']).to_lowercase();
        line.strip_prefix(package).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(['=', '<', '>', '~', '!', '[', ' ', ';'])
        })
    };
    ["requirements.txt", "pyproject.toml"]
        .iter()
        .filter_map(|file| fs::read_to_string(dir.join(file)).ok())
        .any(|content| content.lines().any(named))
}

/// Find the file that creates the app object, e.g. `app = FastAPI()`, and
/// return it as `module:variable`.
fn python_app_object(dir: &Path, constructor: &str) -> Option<String> {
    const CANDIDATES: &[&str] = &[
        "main.py",
        "app.py",
        "api.py",
        "server.py",
        "wsgi.py",
        "asgi.py",
        "app/main.py",
        "src/main.py",
    ];
    CANDIDATES.iter().find_map(|file| {
        let content = fs::read_to_string(dir.join(file)).ok()?;
        let variable = content.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            let name = name.trim();
            let is_name =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            (is_name && value.trim_start().starts_with(constructor)).then(|| name.to_string())
        })?;
        let module = file.trim_end_matches(".py").replace('/', ".");
        Some(format!("{module}:{variable}"))
    })
}

/// The package holding a Django project's `wsgi.py`.
fn django_project(dir: &Path) -> Option<String> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .find(|entry| entry.path().join("wsgi.py").exists())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
}

fn detect_python(dir: &Path) -> Detected {
    // Packages go into a virtual environment inside the release, so two apps
    // on one server never share or overwrite each other's packages.
    let build = if dir.join("requirements.txt").exists() {
        Some("python3 -m venv .venv && .venv/bin/pip install -r requirements.txt".to_string())
    } else if dir.join("pyproject.toml").exists() {
        Some("python3 -m venv .venv && .venv/bin/pip install .".to_string())
    } else {
        None
    };
    let bin = if build.is_some() { ".venv/bin/" } else { "" };
    let python = if build.is_some() {
        ".venv/bin/python"
    } else {
        "python3"
    };
    let has_gunicorn = python_requires(dir, "gunicorn");

    let mut release = None;
    let (kind, command) = if dir.join("manage.py").exists() {
        release = Some(format!("{python} manage.py migrate --noinput"));
        let command = match django_project(dir).filter(|_| has_gunicorn) {
            Some(project) => format!("{bin}gunicorn {project}.wsgi --bind 0.0.0.0:$PORT"),
            None => format!("{python} manage.py runserver 0.0.0.0:$PORT"),
        };
        ("Django", command)
    } else if let Some(app) =
        python_app_object(dir, "FastAPI(").filter(|_| python_requires(dir, "fastapi"))
    {
        let command = if python_requires(dir, "uvicorn") {
            format!("{bin}uvicorn {app} --host 0.0.0.0 --port $PORT")
        } else {
            // `fastapi[standard]` brings its own runner.
            let file = app.split(':').next().unwrap_or("main").replace('.', "/");
            format!("{bin}fastapi run {file}.py --host 0.0.0.0 --port $PORT")
        };
        ("FastAPI", command)
    } else if let Some(app) =
        python_app_object(dir, "Flask(").filter(|_| python_requires(dir, "flask"))
    {
        let command = if has_gunicorn {
            format!("{bin}gunicorn {app} --bind 0.0.0.0:$PORT")
        } else {
            let module = app.split(':').next().unwrap_or("app");
            format!("{bin}flask --app {module} run --host 0.0.0.0 --port $PORT")
        };
        ("Flask", command)
    } else {
        let entry = ["main.py", "app.py", "server.py"]
            .iter()
            .find(|file| dir.join(file).exists())
            .copied()
            .unwrap_or("main.py");
        ("Python", format!("{python} {entry}"))
    };

    Detected {
        kind: kind.to_string(),
        runtime: Some(format!("python@{}", python_version(dir))),
        command: Some(command),
        build,
        release,
        static_dir: None,
    }
}

// ── Go and Rust ────────────────────────────────────────────────────────────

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
        kind: "Go".to_string(),
        runtime: Some(format!("go@{}", go_version(dir))),
        command: Some("./app".to_string()),
        build: Some(format!("go build -o app {package}")),
        ..Detected::default()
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
        kind: "Rust".to_string(),
        runtime: Some(format!("rust@{}", rust_version(dir))),
        command: Some(format!("./target/release/{binary}")),
        build: Some("cargo build --release".to_string()),
        ..Detected::default()
    }
}

// ── Which version of the language the project wants ────────────────────────

/// Whether a database address points at this computer or at a container
/// next to the app, as opposed to a database hosted somewhere.
fn is_local_database(url: &str) -> bool {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = after_scheme.split(['/', '?']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host.rsplit_once(':').map_or(host, |(host, _)| host);
    // A name without a dot is a container or this machine.
    !host.contains('.') || host.starts_with("127.")
}

/// The database the project in `dir` needs merkeb to create: `postgres`
/// when it uses PostgreSQL and is not already set up with one hosted
/// elsewhere.
pub fn database(dir: &Path) -> Option<&'static str> {
    let read = |file: &str| fs::read_to_string(dir.join(file)).ok();
    let address = [".env", ".env.example", ".env.sample"]
        .iter()
        .filter_map(|file| read(file))
        .find_map(|content| {
            crate::commands::init::parse_dotenv(&content).remove(shared::database::URL_ENV)
        })
        .filter(|address| !address.is_empty());
    if let Some(address) = &address {
        let postgres = address.starts_with("postgres");
        return (postgres && is_local_database(address)).then_some(shared::database::POSTGRES);
    }

    let mut schemas: Vec<String> = ["prisma/schema.prisma", "schema.prisma"]
        .iter()
        .filter_map(|file| read(file))
        .collect();
    if let Ok(entries) = fs::read_dir(dir.join("prisma/schema")) {
        schemas.extend(
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| fs::read_to_string(entry.path()).ok()),
        );
    }
    let prisma = schemas
        .iter()
        .flat_map(|schema| schema.lines())
        .any(|line| {
            let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            line == "provider=\"postgresql\"" || line == "provider=\"postgres\""
        });

    let node = Package::read(dir).has_any(&["pg", "postgres", "pg-promise", "@prisma/adapter-pg"]);
    let python = ["psycopg2", "psycopg2-binary", "psycopg", "asyncpg"]
        .iter()
        .any(|package| python_requires(dir, package));
    let go = read("go.mod").is_some_and(|file| {
        file.contains("github.com/lib/pq") || file.contains("github.com/jackc/pgx")
    });
    let rust = read("Cargo.toml").is_some_and(|file| {
        file.contains("tokio-postgres")
            || file.contains("\"postgres\"")
            || file.contains("postgres =")
    });

    (prisma || node || python || go || rust).then_some(shared::database::POSTGRES)
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn project(files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-detect-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        for (name, content) in files {
            let path = dir.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    /// Detect a throwaway project made of `files`.
    fn detected(files: &[(&str, &str)]) -> Detected {
        let dir = project(files);
        let detected = detect(&dir).unwrap();
        fs::remove_dir_all(dir).ok();
        detected
    }

    #[test]
    fn node_prefers_the_start_script_and_adds_a_build() {
        let d = detected(&[(
            "package.json",
            r#"{"scripts":{"start":"node server.js","build":"tsc"}}"#,
        )]);
        assert_eq!(d.kind, "Node.js");
        assert_eq!(d.runtime.as_deref(), Some("node@24"));
        assert_eq!(d.command.as_deref(), Some("npm start"));
        assert_eq!(
            d.build.as_deref(),
            Some("npm install --include=dev && npm run build")
        );
    }

    #[test]
    fn node_without_scripts_runs_the_entry_file() {
        let d = detected(&[("package.json", "{}"), ("index.js", "")]);
        assert_eq!(d.command.as_deref(), Some("node index.js"));
        assert_eq!(d.build.as_deref(), Some("npm install --include=dev"));
    }

    #[test]
    fn a_lockfile_selects_the_package_manager() {
        let npm = detected(&[("package.json", "{}"), ("package-lock.json", "{}")]);
        assert_eq!(npm.build.as_deref(), Some("npm ci --include=dev"));

        let pnpm = detected(&[
            (
                "package.json",
                r#"{"packageManager":"pnpm@9.1.0+sha512.abc","scripts":{"start":"node x","build":"tsc"}}"#,
            ),
            ("pnpm-lock.yaml", ""),
        ]);
        assert_eq!(pnpm.runtime.as_deref(), Some("node@24, pnpm@9.1.0"));
        assert_eq!(
            pnpm.build.as_deref(),
            Some("pnpm install --frozen-lockfile --prod=false && pnpm run build")
        );
        assert_eq!(pnpm.command.as_deref(), Some("pnpm run start"));

        let old_yarn = detected(&[
            ("package.json", r#"{"scripts":{"start":"node x"}}"#),
            ("yarn.lock", "# yarn lockfile v1\n"),
        ]);
        assert_eq!(old_yarn.runtime.as_deref(), Some("node@24, yarn@1"));
        assert_eq!(
            old_yarn.build.as_deref(),
            Some("yarn install --frozen-lockfile --production=false")
        );

        let new_yarn = detected(&[("package.json", "{}"), ("yarn.lock", "__metadata:\n")]);
        assert_eq!(new_yarn.runtime.as_deref(), Some("node@24, yarn@latest"));
        assert_eq!(new_yarn.build.as_deref(), Some("yarn install --immutable"));

        let bun = detected(&[
            ("package.json", r#"{"scripts":{"start":"bun x.ts"}}"#),
            ("bun.lock", ""),
        ]);
        assert_eq!(bun.runtime.as_deref(), Some("bun@latest"));
        assert_eq!(bun.build.as_deref(), Some("bun install --frozen-lockfile"));
        assert_eq!(bun.command.as_deref(), Some("bun run start"));
    }

    #[test]
    fn next_and_prisma_get_their_extra_steps() {
        let next = detected(&[(
            "package.json",
            r#"{"scripts":{"build":"next build","start":"next start"},"dependencies":{"next":"16"}}"#,
        )]);
        assert_eq!(next.kind, "Next.js");
        assert_eq!(next.command.as_deref(), Some("npm start"));
        assert_eq!(next.static_dir, None);

        let api = detected(&[
            (
                "package.json",
                r#"{"scripts":{"build":"tsc","start":"node dist/index.js"},
                    "dependencies":{"hono":"4","@prisma/client":"7"},"devDependencies":{"prisma":"7"}}"#,
            ),
            ("package-lock.json", "{}"),
            ("prisma/migrations/1_init/migration.sql", ""),
        ]);
        assert_eq!(api.kind, "Hono");
        assert_eq!(
            api.build.as_deref(),
            Some("npm ci --include=dev && npx prisma generate && npm run build")
        );
        assert_eq!(api.release.as_deref(), Some("npx prisma migrate deploy"));

        // No migrations directory: nothing to run before the start.
        let no_migrations = detected(&[(
            "package.json",
            r#"{"dependencies":{"@prisma/client":"7"},"scripts":{"postinstall":"prisma generate"}}"#,
        )]);
        assert_eq!(no_migrations.release, None);
        assert_eq!(
            no_migrations.build.as_deref(),
            Some("npm install --include=dev")
        );
    }

    #[test]
    fn sites_that_build_to_files_are_served_as_files() {
        let vite = detected(&[(
            "package.json",
            r#"{"scripts":{"dev":"vite","build":"vite build"},"devDependencies":{"vite":"6"}}"#,
        )]);
        assert_eq!(vite.kind, "Vite static site");
        assert_eq!(vite.static_dir.as_deref(), Some("dist"));
        assert_eq!(vite.command, None);
        assert_eq!(
            vite.build.as_deref(),
            Some("npm install --include=dev && npm run build")
        );

        // `npm start` of Create React App is a development server.
        let cra = detected(&[(
            "package.json",
            r#"{"scripts":{"start":"react-scripts start","build":"react-scripts build"},
                "dependencies":{"react-scripts":"5"}}"#,
        )]);
        assert_eq!(cra.static_dir.as_deref(), Some("build"));

        // Vite used to build the front of an Express app is not a static site.
        let full_stack = detected(&[(
            "package.json",
            r#"{"scripts":{"start":"node server.js","build":"vite build"},
                "dependencies":{"express":"5"},"devDependencies":{"vite":"6"}}"#,
        )]);
        assert_eq!(full_stack.static_dir, None);
        assert_eq!(full_stack.kind, "Express");

        let exported = detected(&[
            (
                "package.json",
                r#"{"scripts":{"build":"next build"},"dependencies":{"next":"16"}}"#,
            ),
            ("next.config.ts", "export default { output: 'export' };"),
        ]);
        assert_eq!(exported.static_dir.as_deref(), Some("out"));

        let plain = detected(&[("index.html", "<h1>hi</h1>")]);
        assert_eq!(plain.static_dir.as_deref(), Some("."));
        assert_eq!(plain.runtime, None);
        assert_eq!(plain.build, None);
    }

    #[test]
    fn python_installs_into_a_virtual_environment() {
        let d = detected(&[("requirements.txt", "requests"), ("app.py", "")]);
        assert_eq!(d.kind, "Python");
        assert_eq!(d.runtime.as_deref(), Some("python@3.13"));
        assert_eq!(d.command.as_deref(), Some(".venv/bin/python app.py"));
        assert_eq!(
            d.build.as_deref(),
            Some("python3 -m venv .venv && .venv/bin/pip install -r requirements.txt")
        );

        let bare = detected(&[("main.py", "print('hi')")]);
        assert_eq!(bare.command.as_deref(), Some("python3 main.py"));
        assert_eq!(bare.build, None);
    }

    #[test]
    fn python_frameworks_get_a_production_server() {
        let fastapi = detected(&[
            ("requirements.txt", "fastapi==0.115\nuvicorn[standard]\n"),
            ("main.py", "from fastapi import FastAPI\napi = FastAPI()\n"),
        ]);
        assert_eq!(fastapi.kind, "FastAPI");
        assert_eq!(
            fastapi.command.as_deref(),
            Some(".venv/bin/uvicorn main:api --host 0.0.0.0 --port $PORT")
        );

        let flask = detected(&[
            ("requirements.txt", "Flask>=3\ngunicorn\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ]);
        assert_eq!(flask.kind, "Flask");
        assert_eq!(
            flask.command.as_deref(),
            Some(".venv/bin/gunicorn app:app --bind 0.0.0.0:$PORT")
        );

        let flask_alone = detected(&[
            ("requirements.txt", "flask==3.1.0\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ]);
        assert_eq!(
            flask_alone.command.as_deref(),
            Some(".venv/bin/flask --app app run --host 0.0.0.0 --port $PORT")
        );

        let django = detected(&[
            ("requirements.txt", "django\ngunicorn\n"),
            ("manage.py", ""),
            ("shop/wsgi.py", ""),
        ]);
        assert_eq!(django.kind, "Django");
        assert_eq!(
            django.command.as_deref(),
            Some(".venv/bin/gunicorn shop.wsgi --bind 0.0.0.0:$PORT")
        );
        assert_eq!(
            django.release.as_deref(),
            Some(".venv/bin/python manage.py migrate --noinput")
        );
    }

    #[test]
    fn go_builds_the_cmd_package() {
        let d = detected(&[("go.mod", "module x"), ("cmd/api/main.go", "package main")]);
        assert_eq!(d.command.as_deref(), Some("./app"));
        assert_eq!(d.build.as_deref(), Some("go build -o app ./cmd/api"));
    }

    #[test]
    fn rust_runs_the_release_binary() {
        let d = detected(&[("Cargo.toml", "[package]\nname = \"my-api\"\n")]);
        assert_eq!(d.command.as_deref(), Some("./target/release/my-api"));
        assert_eq!(d.build.as_deref(), Some("cargo build --release"));
    }

    #[test]
    fn versions_come_from_the_project_files() {
        let node = detected(&[("package.json", "{}"), (".nvmrc", "v20.11.0\n")]);
        assert_eq!(node.runtime.as_deref(), Some("node@20.11.0"));

        let engines = detected(&[("package.json", r#"{"engines":{"node":"^22"}}"#)]);
        assert_eq!(engines.runtime.as_deref(), Some("node@22"));

        // A name such as `lts/*` is not a version: fall back to the default.
        let lts = detected(&[("package.json", "{}"), (".nvmrc", "lts/*")]);
        assert_eq!(lts.runtime.as_deref(), Some("node@24"));

        let python = detected(&[("app.py", ""), ("runtime.txt", "python-3.11.9")]);
        assert_eq!(python.runtime.as_deref(), Some("python@3.11.9"));

        let go = detected(&[("go.mod", "module x\n\ngo 1.22.3\n"), ("main.go", "")]);
        assert_eq!(go.runtime.as_deref(), Some("go@1.22.3"));

        let rust = detected(&[
            ("Cargo.toml", "[package]\nname = \"api\"\n"),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85\"\n"),
        ]);
        assert_eq!(rust.runtime.as_deref(), Some("rust@1.85"));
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
    fn projects_that_use_postgres_get_a_database() {
        let found = |files: &[(&str, &str)]| {
            let dir = project(files);
            let found = database(&dir);
            fs::remove_dir_all(dir).ok();
            found
        };
        let prisma = "datasource db {\n  provider = \"postgresql\"\n}\n";
        assert_eq!(found(&[("prisma/schema.prisma", prisma)]), Some("postgres"));
        assert_eq!(
            found(&[("package.json", r#"{"dependencies":{"pg":"8"}}"#)]),
            Some("postgres")
        );
        assert_eq!(
            found(&[("requirements.txt", "flask\npsycopg2-binary==2.9\n")]),
            Some("postgres")
        );
        assert_eq!(
            found(&[("package.json", r#"{"dependencies":{"express":"5"}}"#)]),
            None
        );
        assert_eq!(
            found(&[(
                "prisma/schema.prisma",
                "datasource db {\n  provider = \"sqlite\"\n}\n"
            )]),
            None
        );

        // The address used in development says more than the packages do.
        let local = "DATABASE_URL=\"postgresql://dev:dev@localhost:5432/shop?schema=public\"\n";
        assert_eq!(found(&[(".env", local)]), Some("postgres"));
        assert_eq!(
            found(&[(".env", "DATABASE_URL=postgres://u:p@db:5432/shop\n")]),
            Some("postgres")
        );
        // A database hosted elsewhere is kept.
        let hosted = "DATABASE_URL=postgresql://u:p@ep-cool.eu-central-1.aws.example.tech/shop\n";
        assert_eq!(
            found(&[(".env", hosted), ("prisma/schema.prisma", prisma)]),
            None
        );
        assert_eq!(
            found(&[(".env", "DATABASE_URL=mysql://root@localhost/shop\n")]),
            None
        );
    }

    #[test]
    fn unknown_projects_are_not_guessed() {
        let dir = project(&[("README.md", "hi")]);
        assert_eq!(detect(&dir), None);
        fs::remove_dir_all(dir).ok();
    }
}
