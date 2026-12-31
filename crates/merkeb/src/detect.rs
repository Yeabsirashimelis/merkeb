//! Working out how to build and run a project from the files in it, so that
//! `merkeb deploy` needs no configuration for common kinds of apps.

use shared::runtime;
use std::collections::{BTreeMap, BTreeSet};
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
    /// Command that installs dependencies. Kept apart from the build so
    /// that a deploy which changed none of them can skip it.
    pub install: Option<String>,
    /// Command that builds, once per release.
    pub build: Option<String>,
    /// Command run after the build and before the start of every release,
    /// such as database migrations.
    pub release: Option<String>,
    /// Directory of ready-made files to serve instead of running a command.
    pub static_dir: Option<String>,
    /// The port the app listens on whatever `PORT` says, when its code
    /// has one written into it.
    pub port: Option<i64>,
    /// Files and directories the app writes that must outlive a deploy.
    pub persist: Vec<String>,
    /// Variables the app should run with.
    pub env: BTreeMap<String, String>,
    /// What the person deploying should know or do.
    pub notes: Vec<String>,
    /// Why this is not something that can be run as it is. Such a project
    /// is not deployed on a guess.
    pub problem: Option<String>,
    /// The Dockerfile to build and run, for a project that is run as a
    /// container.
    pub dockerfile: Option<String>,
}

/// Languages merkeb installs nothing for, by the file that gives them away.
const UNSUPPORTED: &[(&str, &str)] = &[
    ("composer.json", "PHP"),
    ("artisan", "PHP (Laravel)"),
    ("Gemfile", "Ruby"),
    ("pom.xml", "Java"),
    ("build.gradle", "Java or Kotlin"),
    ("build.gradle.kts", "Kotlin or Java"),
    ("mix.exs", "Elixir"),
    ("Package.swift", "Swift"),
    ("pubspec.yaml", "Dart or Flutter"),
];

/// The language of a project merkeb cannot build by itself, if it is one.
/// Such a project often has a `package.json` too, for its front-end assets;
/// it must not be taken for a Node.js app because of it.
pub fn unsupported(dir: &Path) -> Option<&'static str> {
    if let Some((_, language)) = UNSUPPORTED.iter().find(|(file, _)| dir.join(file).exists()) {
        return Some(language);
    }
    let has = |extension: &str| {
        fs::read_dir(dir).ok().is_some_and(|entries| {
            entries.filter_map(|entry| entry.ok()).any(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|found| found == extension)
            })
        })
    };
    (has("csproj") || has("sln") || has("fsproj")).then_some(".NET")
}

const PYTHON_FILES: &[&str] = &[
    "requirements.txt",
    "pyproject.toml",
    "Pipfile",
    "manage.py",
    "main.py",
    "app.py",
];

/// Guess how to build and run the project in `dir`.
///
/// A project merkeb can build itself is built that way, without Docker.
/// One it cannot, in a language it installs nothing for or with nothing
/// it could start, is run from its Dockerfile when it has one.
pub fn detect(dir: &Path) -> Option<Detected> {
    let dockerfile = dockerfile_in(dir);
    match (detect_without_docker(dir), dockerfile) {
        (Some(detected), Some(name)) if detected.problem.is_some() => {
            let _ = detected;
            Some(detect_dockerfile(dir, name))
        }
        (Some(mut detected), Some(name)) => {
            detected.notes.push(format!(
                "This project has a {name}, which is not used: merkeb builds the project itself. To build and run the {name} instead, replace runtime, install, build and command in merkeb.toml with `dockerfile = \"{name}\"`."
            ));
            Some(detected)
        }
        (Some(detected), None) => Some(detected),
        (None, Some(name)) => Some(detect_dockerfile(dir, name)),
        (None, None) => None,
    }
}

fn detect_without_docker(dir: &Path) -> Option<Detected> {
    if unsupported(dir).is_some() {
        return None;
    }
    let has_package = dir.join("package.json").exists();
    let has_python = PYTHON_FILES.iter().any(|file| dir.join(file).exists());
    let mut detected = if has_python && (!has_package || python_runs_the_site(dir)) {
        detect_python(dir)
    } else if has_package {
        detect_node(dir)
    } else if dir.join("deno.json").exists() || dir.join("deno.jsonc").exists() {
        detect_deno(dir)
    } else if dir.join("Cargo.toml").exists() {
        detect_rust(dir)
    } else if dir.join("go.mod").exists() {
        detect_go(dir)
    } else if dir.join("index.html").exists() {
        Detected {
            kind: "static site".to_string(),
            static_dir: Some(".".to_string()),
            ..Detected::default()
        }
    } else {
        return None;
    };
    if detected.command.is_some() {
        fixed_port(dir, &mut detected);
    }
    Some(detected)
}

fn join(steps: &[String]) -> Option<String> {
    (!steps.is_empty()).then(|| steps.join(" && "))
}

fn read(dir: &Path, file: &str) -> Option<String> {
    fs::read_to_string(dir.join(file)).ok()
}

// ── Node.js ────────────────────────────────────────────────────────────────

/// A parsed `package.json`.
struct Package(serde_json::Value);

impl Package {
    fn read(dir: &Path) -> Self {
        let json = read(dir, "package.json")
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

    /// Whether this is the top of a workspace: a place that holds apps,
    /// not one itself.
    fn is_workspace_root(&self, dir: &Path) -> bool {
        self.0.get("workspaces").is_some()
            || self.has("turbo")
            || self.has("lerna")
            || self.has("nx")
            || dir.join("pnpm-workspace.yaml").exists()
            || dir.join("turbo.json").exists()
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

    /// Run a file of the project.
    fn file(&self, path: &str) -> String {
        match self {
            Manager::Bun => format!("bun {path}"),
            _ => format!("node {path}"),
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

    let yarn_lock = read(dir, "yarn.lock");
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
    ("@react-router/node", "React Router"),
    ("@sveltejs/kit", "SvelteKit"),
    ("@nestjs/core", "NestJS"),
    ("hono", "Hono"),
    ("express", "Express"),
    ("fastify", "Fastify"),
    ("koa", "Koa"),
];

/// Scripts that run a development server: they watch files, rebuild on
/// every request and often show their source. Never something to deploy.
const DEV_SERVERS: &[&str] = &[
    "vite",
    "vite dev",
    "react-scripts start",
    "vue-cli-service serve",
    "astro dev",
    "parcel",
    "gatsby develop",
    "docusaurus start",
    "next dev",
    "nuxt dev",
    "nuxi dev",
    "ng serve",
    "remix dev",
    "remix vite:dev",
    "react-router dev",
    "svelte-kit dev",
    "nest start --watch",
    "nest start --debug",
    "nodemon",
    "ts-node-dev",
    "tsx watch",
    "node --watch",
    "bun --watch",
    "bun --hot",
    "webpack serve",
    "webpack-dev-server",
];

fn is_dev_server(script: &str) -> bool {
    let script = script.trim();
    DEV_SERVERS
        .iter()
        .any(|dev| script == *dev || script.starts_with(&format!("{dev} ")))
}

/// Whether `next.config.*` asks Next.js to write a plain static site.
fn next_exports_static(dir: &Path) -> bool {
    ["next.config.js", "next.config.mjs", "next.config.ts"]
        .iter()
        .filter_map(|file| read(dir, file))
        .any(|config| {
            let config: String = config.chars().filter(|c| !c.is_whitespace()).collect();
            config.contains("output:\"export\"") || config.contains("output:'export'")
        })
}

/// The text of the first config file of a tool that exists.
fn config_text(dir: &Path, stem: &str) -> Option<String> {
    ["js", "mjs", "cjs", "ts", "mts"]
        .iter()
        .find_map(|extension| read(dir, &format!("{stem}.{extension}")))
}

/// Where an Angular build puts the files to serve, from `angular.json`.
fn angular_output(dir: &Path) -> Option<String> {
    let config: serde_json::Value = serde_json::from_str(&read(dir, "angular.json")?).ok()?;
    let projects = config.get("projects")?.as_object()?;
    let name = config
        .get("defaultProject")
        .and_then(|name| name.as_str())
        .map(str::to_string)
        .or_else(|| projects.keys().next().cloned())?;
    let build = projects.get(&name)?.get("architect")?.get("build")?;
    let builder = build
        .get("builder")
        .and_then(|b| b.as_str())
        .unwrap_or_default();
    let output = build
        .get("options")
        .and_then(|options| options.get("outputPath"));
    let base = match output {
        Some(serde_json::Value::String(path)) => path.clone(),
        Some(serde_json::Value::Object(parts)) => parts
            .get("base")
            .and_then(|base| base.as_str())
            .map(str::to_string)?,
        _ => format!("dist/{name}"),
    };
    // The newer builder writes what the browser gets into `browser/`.
    let nested = builder.ends_with(":application") || builder.ends_with(":browser-esbuild");
    Some(if nested && builder.ends_with(":application") {
        format!("{}/browser", base.trim_end_matches('/'))
    } else {
        base
    })
}

/// The command that brings a project's database up to date, when the
/// project has a way to do it that is safe to run at every release.
fn node_migrations(dir: &Path, package: &Package, manager: &Manager) -> Option<String> {
    // The project's own script, when it is one meant for a server.
    const SCRIPTS: &[&str] = &[
        "migrate:deploy",
        "migrate:prod",
        "db:migrate:deploy",
        "db:migrate:prod",
        "db:deploy",
        "db:migrate",
        "migrate",
        "migration:run",
        "migrations:run",
        "typeorm:migrate",
    ];
    for name in SCRIPTS {
        if let Some(script) = package.script(name) {
            // `prisma migrate dev` asks questions and can reset the data.
            let for_development = script.contains("migrate dev")
                || script.contains("migrate reset")
                || script.contains("--force-reset")
                || script.contains("db:reset");
            if !for_development {
                return Some(manager.run(name));
            }
        }
    }

    if package.has_any(&["prisma", "@prisma/client"]) {
        if dir.join("prisma").join("migrations").is_dir() {
            return Some(manager.exec("prisma migrate deploy"));
        }
        // No migrations kept: the schema itself is what the database must
        // match. This refuses, rather than loses, when data stands in the way.
        if dir.join("prisma").join("schema.prisma").exists() || dir.join("schema.prisma").exists() {
            return Some(manager.exec("prisma db push --skip-generate"));
        }
    }
    if package.has("drizzle-kit") {
        let kept = [
            "drizzle",
            "migrations",
            "src/db/migrations",
            "db/migrations",
        ]
        .iter()
        .any(|folder| dir.join(folder).join("meta").join("_journal.json").exists());
        if kept {
            return Some(manager.exec("drizzle-kit migrate"));
        }
    }
    if package.has("knex")
        && ["knexfile.js", "knexfile.ts", "knexfile.cjs", "knexfile.mjs"]
            .iter()
            .any(|file| dir.join(file).exists())
    {
        return Some(manager.exec("knex migrate:latest"));
    }
    if package.has("sequelize-cli") && dir.join("migrations").is_dir() {
        return Some(manager.exec("sequelize-cli db:migrate"));
    }
    None
}

/// Files and directories the project writes while it runs. A release is a
/// fresh copy of the project, so without this they are gone at each deploy.
fn written_at_run_time(
    dir: &Path,
    sqlite: bool,
    takes_uploads: bool,
    notes: &mut Vec<String>,
) -> Vec<String> {
    let mut kept = BTreeSet::new();
    for folder in ["uploads", "public/uploads", "media", "storage"] {
        if dir.join(folder).is_dir() {
            kept.insert(folder.to_string());
        }
    }
    if takes_uploads && kept.is_empty() {
        notes.push(
            "This app takes file uploads. Files it saves inside the project are lost at the next deploy unless their directory is listed in `persist` in merkeb.toml, e.g. persist = [\"uploads\"].".to_string(),
        );
    }

    if sqlite {
        let mut found = Vec::new();
        for folder in [
            "", "data", "db", "database", "prisma", "storage", "var", "instance",
        ] {
            let Ok(entries) = fs::read_dir(dir.join(folder)) else {
                continue;
            };
            for entry in entries.filter_map(|entry| entry.ok()) {
                let name = entry.file_name().to_string_lossy().to_string();
                let is_database = [".db", ".sqlite", ".sqlite3"]
                    .iter()
                    .any(|ending| name.ends_with(ending));
                if is_database && entry.path().is_file() {
                    found.push(if folder.is_empty() {
                        name
                    } else {
                        format!("{folder}/{name}")
                    });
                }
            }
        }
        if found.is_empty() {
            notes.push(
                "This app keeps its data in an SQLite file. List that file in `persist` in merkeb.toml, e.g. persist = [\"data.db\"], or the data is lost at the next deploy.".to_string(),
            );
        }
        // A file inside a kept directory is kept with it.
        kept.extend(found.into_iter().filter(|file| {
            !["uploads", "media", "storage"]
                .iter()
                .any(|k| file.starts_with(&format!("{k}/")))
        }));
    }
    kept.into_iter().collect()
}

/// Where a Prisma schema keeps an SQLite database, relative to the project.
fn prisma_sqlite_file(dir: &Path) -> Option<String> {
    let schema = read(dir, "prisma/schema.prisma")?;
    let compact: String = schema.chars().filter(|c| !c.is_whitespace()).collect();
    if !compact.contains("provider=\"sqlite\"") {
        return None;
    }
    // `url = "file:./dev.db"` is relative to the schema's directory.
    let at = compact.find("url=\"file:")?;
    let path = compact[at + "url=\"file:".len()..].split('"').next()?;
    let path = path.trim_start_matches("./");
    (!path.is_empty() && !path.starts_with('/') && !path.contains(".."))
        .then(|| format!("prisma/{path}"))
}

fn detect_node(dir: &Path) -> Detected {
    let package = Package::read(dir);
    let (manager, manager_runtime) = node_manager(dir, &package);

    let runtime = match (&manager, manager_runtime) {
        (Manager::Bun, Some(bun)) => bun,
        (_, Some(tool)) => format!("node@{}, {tool}", node_version(dir)),
        (_, None) => format!("node@{}", node_version(dir)),
    };

    // Generate what must be generated, then build.
    let uses_prisma = package.has_any(&["prisma", "@prisma/client"]);
    let mut steps = Vec::new();
    let generates_on_install = package
        .script("postinstall")
        .is_some_and(|script| script.contains("prisma generate"));
    if uses_prisma && !generates_on_install {
        steps.push(manager.exec("prisma generate"));
    }
    let builds = package.script("build").is_some();
    if builds {
        steps.push(manager.run("build"));
    } else if package.script("heroku-postbuild").is_some() {
        // What the project builds with on another host: often the front
        // end in a directory below, which the server then serves.
        steps.push(manager.run("heroku-postbuild"));
    }
    let install = Some(manager.install().to_string());

    let server = SERVERS.iter().find(|(name, _)| package.has(name));
    let start = package
        .script("start")
        .filter(|script| !is_dev_server(script));
    let label = |fallback: &str| {
        server
            .map(|(_, label)| label.to_string())
            .unwrap_or_else(|| fallback.to_string())
    };
    let mut notes = Vec::new();
    let mut env = BTreeMap::new();

    // A site that is only files once built: serve the files.
    let astro_serves = package.has("astro")
        && (package.has("@astrojs/node")
            || config_text(dir, "astro.config").is_some_and(|config| {
                let config: String = config.chars().filter(|c| !c.is_whitespace()).collect();
                config.contains("output:\"server\"") || config.contains("output:'server'")
            }));
    let static_site: Option<(String, &str)> = if package.has("next") && next_exports_static(dir) {
        Some(("out".to_string(), "Next.js"))
    } else if package.has("@sveltejs/adapter-static") {
        Some(("build".to_string(), "SvelteKit"))
    } else if package.has("@angular/core") && server.is_none() {
        Some((
            angular_output(dir).unwrap_or_else(|| "dist".to_string()),
            "Angular",
        ))
    } else if server.is_none() && start.is_none() && !astro_serves {
        STATIC_BUILDERS
            .iter()
            .find(|(name, _, _)| package.has(name))
            .map(|(_, output, label)| (output.to_string(), *label))
    } else {
        None
    };
    if let Some((output, label)) = static_site {
        return Detected {
            kind: format!("{label} static site"),
            runtime: Some(runtime),
            install,
            build: join(&steps),
            static_dir: Some(output),
            problem: (!builds).then(|| {
                format!(
                    "package.json has no `build` script, so there is nothing to make the {label} site with."
                )
            }),
            ..Detected::default()
        };
    }

    let mut problem = None;
    let command = if let Some(script) = package.script("start:prod") {
        // What NestJS and others call the one for a server.
        let _ = script;
        manager.run("start:prod")
    } else if package.has("@nestjs/core")
        && package
            .script("start")
            .is_some_and(|s| s.trim() == "nest start")
    {
        // `nest start` compiles again at every start. Run what was built.
        manager.file("dist/main")
    } else if start.is_some() {
        manager.run("start")
    } else if package.has("next") {
        manager.exec("next start")
    } else if package.has("nuxt") {
        manager.file(".output/server/index.mjs")
    } else if package.has("@sveltejs/kit") {
        if !package.has("@sveltejs/adapter-node") {
            notes.push(
                "SvelteKit runs on a server through @sveltejs/adapter-node. Install it and set it as the adapter in svelte.config.js, or the build has nothing to start.".to_string(),
            );
        }
        manager.file("build")
    } else if package.has("@remix-run/serve") {
        manager.exec("remix-serve ./build/server/index.js")
    } else if package.has("@react-router/serve") {
        manager.exec("react-router-serve ./build/server/index.js")
    } else if astro_serves {
        env.insert("HOST".to_string(), "0.0.0.0".to_string());
        manager.file("./dist/server/entry.mjs")
    } else if let Some(file) = package
        .script("start")
        .and_then(|script| script.trim().strip_prefix("nodemon "))
        .and_then(|rest| rest.split_whitespace().find(|word| !word.starts_with('-')))
    {
        // `nodemon server.js` is `node server.js` that restarts on edits.
        manager.file(file)
    } else if let Some(main) = package
        .text("main")
        .filter(|main| dir.join(main).exists() || builds)
    {
        manager.file(main)
    } else if let Some(entry) = [
        "server.js",
        "index.js",
        "app.js",
        "main.js",
        "server.mjs",
        "index.mjs",
        "server.ts",
        "index.ts",
    ]
    .iter()
    .filter(|file| !file.ends_with(".ts") || manager == Manager::Bun)
    .find(|file| dir.join(file).exists())
    {
        manager.file(entry)
    } else {
        // A `dev` script is for development: it is never used to deploy.
        problem = Some(if package.is_workspace_root(dir) {
            "This is the top of a workspace, not an app: it has nothing to start.".to_string()
        } else if package.script("dev").is_some() || package.script("start").is_some() {
            "package.json only has a script that starts a development server. Add a `start` script that runs the app for real (for example \"start\": \"node dist/index.js\"), or write `command` in merkeb.toml.".to_string()
        } else {
            "package.json has no `start` script and no server file was found. Add a `start` script, or write `command` in merkeb.toml.".to_string()
        });
        manager.run("start")
    };

    // Apps and their libraries take this as "run for real".
    env.insert("NODE_ENV".to_string(), "production".to_string());

    let sqlite = package.has_any(&["better-sqlite3", "sqlite3", "sqlite", "@libsql/client"])
        || prisma_sqlite_file(dir).is_some();
    let takes_uploads = package.has_any(&["multer", "formidable", "busboy", "express-fileupload"]);
    let mut persist = written_at_run_time(dir, sqlite, takes_uploads, &mut notes);
    if let Some(file) = prisma_sqlite_file(dir)
        && !persist.contains(&file)
    {
        persist.push(file);
        notes.retain(|note| !note.contains("SQLite file"));
    }

    Detected {
        kind: label(if manager == Manager::Bun {
            "Bun"
        } else {
            "Node.js"
        }),
        runtime: Some(runtime),
        command: Some(command),
        install,
        build: join(&steps),
        release: node_migrations(dir, &package, &manager),
        static_dir: None,
        port: None,
        persist,
        env,
        notes,
        problem,
        dockerfile: None,
    }
}

// ── Deno ───────────────────────────────────────────────────────────────────

fn detect_deno(dir: &Path) -> Detected {
    let config: serde_json::Value = read(dir, "deno.json")
        .or_else(|| read(dir, "deno.jsonc"))
        .and_then(|text| {
            // `.jsonc` allows comments on their own lines.
            let plain: String = text
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            serde_json::from_str(&plain).ok()
        })
        .unwrap_or_default();
    let task = |name: &str| config.get("tasks").and_then(|tasks| tasks.get(name));
    let entry = ["main.ts", "server.ts", "mod.ts", "main.js", "src/main.ts"]
        .iter()
        .find(|file| dir.join(file).exists());

    let mut problem = None;
    let command = if task("start").is_some() {
        "deno task start".to_string()
    } else if let Some(entry) = entry {
        format!("deno run --allow-net --allow-env --allow-read {entry}")
    } else {
        problem = Some(
            "deno.json has no `start` task and no main.ts was found. Add a `start` task, or write `command` in merkeb.toml.".to_string(),
        );
        "deno task start".to_string()
    };
    Detected {
        kind: "Deno".to_string(),
        runtime: Some(format!("deno@{}", default_version("deno"))),
        command: Some(command),
        build: task("build").map(|_| "deno task build".to_string()),
        problem,
        ..Detected::default()
    }
}

// ── Python ─────────────────────────────────────────────────────────────────

/// The name a requirement line asks for: `Flask>=3 ; python_version…` →
/// `flask`.
fn requirement_name(line: &str) -> Option<String> {
    let line = line.trim().trim_matches(['"', '\'', ',']).trim();
    if line.is_empty() || line.starts_with(['#', '-']) {
        return None;
    }
    let name: String = line
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    (!name.is_empty()).then(|| name.to_lowercase().replace('_', "-"))
}

/// Every package the project asks for, by its lower-case name: from
/// `requirements*.txt`, `pyproject.toml` (the standard table and Poetry's)
/// and `Pipfile`.
fn python_packages(dir: &Path) -> BTreeSet<String> {
    let mut packages = BTreeSet::new();
    for file in [
        "requirements.txt",
        "requirements/base.txt",
        "requirements/production.txt",
        "requirements/prod.txt",
    ] {
        if let Some(content) = read(dir, file) {
            packages.extend(content.lines().filter_map(requirement_name));
        }
    }
    let table = |file: &str| read(dir, file).and_then(|text| text.parse::<toml::Table>().ok());
    if let Some(project) = table("pyproject.toml") {
        let listed = |value: Option<&toml::Value>| -> Vec<String> {
            value
                .and_then(|value| value.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .filter_map(requirement_name)
                        .collect()
                })
                .unwrap_or_default()
        };
        packages.extend(listed(
            project.get("project").and_then(|p| p.get("dependencies")),
        ));
        if let Some(poetry) = project
            .get("tool")
            .and_then(|tool| tool.get("poetry"))
            .and_then(|poetry| poetry.get("dependencies"))
            .and_then(|deps| deps.as_table())
        {
            packages.extend(
                poetry
                    .keys()
                    .map(|name| name.to_lowercase().replace('_', "-")),
            );
        }
    }
    if let Some(pipfile) = table("Pipfile")
        && let Some(listed) = pipfile.get("packages").and_then(|p| p.as_table())
    {
        packages.extend(
            listed
                .keys()
                .map(|name| name.to_lowercase().replace('_', "-")),
        );
    }
    packages
}

const PYTHON_SERVERS: &[&str] = &[
    "django",
    "flask",
    "fastapi",
    "starlette",
    "sanic",
    "aiohttp",
    "tornado",
    "bottle",
    "falcon",
    "quart",
    "litestar",
];

/// Whether, in a project with both Python files and a `package.json`,
/// Python is what answers requests and Node only builds its assets.
fn python_runs_the_site(dir: &Path) -> bool {
    if dir.join("manage.py").exists() {
        return true;
    }
    let package = Package::read(dir);
    let node_serves = SERVERS.iter().any(|(name, _)| package.has(name));
    let python_serves = python_packages(dir)
        .iter()
        .any(|name| PYTHON_SERVERS.contains(&name.as_str()));
    python_serves && !node_serves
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
        "app/__init__.py",
        "src/main.py",
        "src/app.py",
    ];
    CANDIDATES.iter().find_map(|file| {
        let content = read(dir, file)?;
        let variable = content.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            let name = name.trim();
            let is_name =
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            (is_name && value.trim_start().starts_with(constructor)).then(|| name.to_string())
        })?;
        let module = file
            .trim_end_matches(".py")
            .trim_end_matches("/__init__")
            .replace('/', ".");
        Some(format!("{module}:{variable}"))
    })
}

/// The package holding a Django project's settings, with the text of them.
fn django_project(dir: &Path) -> Option<(String, String)> {
    fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .find(|entry| {
            entry.path().join("wsgi.py").exists() || entry.path().join("asgi.py").exists()
        })
        .map(|entry| {
            let settings = fs::read_to_string(entry.path().join("settings.py"))
                .or_else(|_| fs::read_to_string(entry.path().join("settings").join("base.py")))
                .or_else(|_| fs::read_to_string(entry.path().join("settings").join("__init__.py")))
                .unwrap_or_default();
            (entry.file_name().to_string_lossy().to_string(), settings)
        })
}

/// How a Python project's packages get installed into `.venv`.
struct PythonInstall {
    command: String,
    /// The program that adds one more package to `.venv`.
    add: &'static str,
}

/// Programs that install from their own lock files are put in a directory
/// of their own, so that they never mix with what the app itself imports.
const TOOLS: &str = ".merkeb-tools";

fn python_install(dir: &Path) -> Option<PythonInstall> {
    let pyproject = read(dir, "pyproject.toml").and_then(|text| text.parse::<toml::Table>().ok());
    let tool = |name: &str| {
        pyproject
            .as_ref()
            .and_then(|table| table.get("tool"))
            .and_then(|tool| tool.get(name))
            .is_some()
    };
    let with_tool = |package: &str, run: &str| {
        format!("python3 -m venv {TOOLS} && {TOOLS}/bin/pip install --quiet {package} && {run}")
    };
    let pip = ".venv/bin/pip install";

    if dir.join("poetry.lock").exists() || tool("poetry") {
        // Poetry installs into the environment it is told is active.
        Some(PythonInstall {
            command: with_tool(
                "poetry",
                &format!(
                    "python3 -m venv .venv && VIRTUAL_ENV=\"$PWD/.venv\" {TOOLS}/bin/poetry install --only main --no-root --no-interaction"
                ),
            ),
            add: pip,
        })
    } else if dir.join("uv.lock").exists()
        || tool("uv")
        || (pyproject
            .as_ref()
            .is_some_and(|table| table.contains_key("project"))
            && !dir.join("requirements.txt").exists()
            && !dir.join("Pipfile").exists())
    {
        // uv reads the standard project table, with or without a lock file.
        let frozen = if dir.join("uv.lock").exists() {
            " --frozen"
        } else {
            ""
        };
        Some(PythonInstall {
            command: with_tool(
                "uv",
                &format!("{TOOLS}/bin/uv sync --no-dev --no-install-project{frozen}"),
            ),
            add: ".merkeb-tools/bin/uv pip install --python .venv/bin/python",
        })
    } else if dir.join("Pipfile").exists() {
        // The list of what to install comes from the lock file: one is
        // made first when the project keeps none.
        let lock = if dir.join("Pipfile.lock").exists() {
            String::new()
        } else {
            format!("{TOOLS}/bin/pipenv lock && ")
        };
        Some(PythonInstall {
            command: with_tool(
                "pipenv",
                &format!(
                    "python3 -m venv .venv && {lock}{TOOLS}/bin/pipenv requirements > .merkeb-requirements.txt && {pip} -r .merkeb-requirements.txt"
                ),
            ),
            add: pip,
        })
    } else if dir.join("requirements.txt").exists() {
        Some(PythonInstall {
            command: format!("python3 -m venv .venv && {pip} -r requirements.txt"),
            add: pip,
        })
    } else {
        None
    }
}

fn detect_python(dir: &Path) -> Detected {
    // Packages go into a virtual environment inside the release, so two apps
    // on one server never share or overwrite each other's packages.
    let packages = python_packages(dir);
    let has = |name: &str| packages.contains(name);
    let mut installing = python_install(dir);
    let (bin, python) = if installing.is_some() {
        (".venv/bin/", ".venv/bin/python")
    } else {
        ("", "python3")
    };
    // A server made for production, added when the project brings none:
    // the ones frameworks start by themselves are for development.
    let mut ensure = |package: &str, present: bool| {
        if !present && let Some(install) = installing.as_mut() {
            install.command = format!("{} && {} {package}", install.command, install.add);
        }
    };

    let mut detected = Detected::default();
    let mut build = Vec::new();
    let mut runtime = format!("python@{}", python_version(dir));

    // A package.json beside it builds the front-end assets.
    let assets = dir.join("package.json").exists().then(|| {
        let package = Package::read(dir);
        let (manager, tool) = node_manager(dir, &package);
        (package, manager, tool)
    });
    let mut asset_install = None;
    if let Some((package, manager, tool)) = &assets {
        runtime.push_str(&format!(", node@{}", node_version(dir)));
        if let Some(tool) = tool.as_ref().filter(|_| *manager != Manager::Bun) {
            runtime.push_str(&format!(", {tool}"));
        }
        asset_install = Some(manager.install().to_string());
        if package.script("build").is_some() {
            build.push(manager.run("build"));
        }
    }

    let (kind, command) = if dir.join("manage.py").exists() {
        let project = django_project(dir);
        let settings = project
            .as_ref()
            .map(|(_, text)| text.as_str())
            .unwrap_or_default();
        detected.release = Some(format!("{python} manage.py migrate --noinput"));
        if settings.contains("STATIC_ROOT") {
            build.push(format!("{python} manage.py collectstatic --noinput"));
        }
        let compact: String = settings.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("ALLOWED_HOSTS=[]") {
            detected.notes.push(
                "settings.py has ALLOWED_HOSTS = [], so Django will answer every request on the server with \"Bad Request\". Read the allowed hosts from an environment variable, or list the app's address.".to_string(),
            );
        }
        if compact.contains("DEBUG=True") {
            detected.notes.push(
                "settings.py has DEBUG = True written into it. On a server that shows source code and settings to anyone who causes an error: read it from an environment variable.".to_string(),
            );
        }
        let reads_environment = ["environ", "getenv", "dj_database_url", "config("]
            .iter()
            .any(|read| settings.contains(read));
        if compact.contains("django.db.backends.sqlite3") {
            if dir.join("db.sqlite3").exists()
                || compact.contains("'db.sqlite3'")
                || compact.contains("\"db.sqlite3\"")
            {
                detected.persist.push("db.sqlite3".to_string());
            }
        } else if compact.contains("DATABASES=") && !reads_environment {
            detected.notes.push(
                "settings.py has the database written into it and reads nothing from the environment, so the app will not find a database merkeb creates. Read DATABASE_URL (for example with dj-database-url), or DB_HOST, DB_NAME, DB_USER and DB_PASSWORD.".to_string(),
            );
        }
        if compact.contains("MEDIA_ROOT") && !detected.persist.contains(&"media".to_string()) {
            detected.persist.push("media".to_string());
        }
        let command = match &project {
            Some((name, _)) => {
                ensure("gunicorn", has("gunicorn"));
                format!("{bin}gunicorn {name}.wsgi --bind 0.0.0.0:$PORT")
            }
            None => {
                detected.problem = Some(
                    "manage.py is here, but no package with a wsgi.py was found beside it, so there is no telling what to serve. Write `command` in merkeb.toml.".to_string(),
                );
                format!("{python} manage.py runserver 0.0.0.0:$PORT")
            }
        };
        ("Django", command)
    } else if let Some(app) = python_app_object(dir, "FastAPI(").filter(|_| has("fastapi")) {
        ensure("uvicorn", has("uvicorn"));
        (
            "FastAPI",
            format!("{bin}uvicorn {app} --host 0.0.0.0 --port $PORT"),
        )
    } else if let Some(app) = python_app_object(dir, "Flask(").filter(|_| has("flask")) {
        ensure("gunicorn", has("gunicorn"));
        if has("flask-migrate") && dir.join("migrations").is_dir() {
            let module = app.split(':').next().unwrap_or("app");
            detected.release = Some(format!("{bin}flask --app {module} db upgrade"));
        }
        ("Flask", format!("{bin}gunicorn {app} --bind 0.0.0.0:$PORT"))
    } else {
        let entry = ["main.py", "app.py", "server.py"]
            .iter()
            .find(|file| dir.join(file).exists())
            .copied();
        if entry.is_none() {
            detected.problem = Some(
                "No main.py, app.py or server.py was found, and no Django, FastAPI or Flask app. Write `command` in merkeb.toml.".to_string(),
            );
        }
        ("Python", format!("{python} {}", entry.unwrap_or("main.py")))
    };

    // Kept migrations are applied before each start.
    if detected.release.is_none() && dir.join("alembic.ini").exists() {
        detected.release = Some(format!("{bin}alembic upgrade head"));
    }

    let sqlite = kind != "Django"
        && fs::read_dir(dir).ok().is_some_and(|entries| {
            entries.filter_map(|entry| entry.ok()).any(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                [".db", ".sqlite", ".sqlite3"]
                    .iter()
                    .any(|e| name.ends_with(e))
            })
        });
    let mut notes = Vec::new();
    for path in written_at_run_time(dir, sqlite, false, &mut notes) {
        if !detected.persist.contains(&path) {
            detected.persist.push(path);
        }
    }
    detected.notes.extend(notes);

    let install = match (installing.map(|i| i.command), asset_install) {
        (Some(python), Some(node)) => Some(format!("{python} && {node}")),
        (Some(python), None) => Some(python),
        (None, node) => node,
    };
    Detected {
        kind: kind.to_string(),
        runtime: Some(runtime),
        command: Some(command),
        install,
        build: join(&build),
        static_dir: None,
        ..detected
    }
}

// ── Go and Rust ────────────────────────────────────────────────────────────

fn detect_go(dir: &Path) -> Detected {
    let mut notes = Vec::new();
    let package = if dir.join("main.go").exists() {
        ".".to_string()
    } else {
        let mut commands: Vec<String> = fs::read_dir(dir.join("cmd"))
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().join("main.go").exists())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        commands.sort();
        // The module is usually named after the program that serves.
        let module = read(dir, "go.mod")
            .and_then(|file| {
                file.lines()
                    .find_map(|line| line.trim().strip_prefix("module ").map(str::to_string))
            })
            .and_then(|path| path.rsplit('/').next().map(str::to_string));
        let chosen = commands
            .iter()
            .find(|name| Some(*name) == module.as_ref())
            .or_else(|| {
                ["server", "api", "web", "app", "http"]
                    .iter()
                    .find_map(|usual| commands.iter().find(|name| name == usual))
            })
            .or(commands.first());
        if commands.len() > 1
            && let Some(chosen) = chosen
        {
            notes.push(format!(
                "cmd/ holds several programs ({}). cmd/{chosen} is the one built and started; change `build` in merkeb.toml for another.",
                commands.join(", ")
            ));
        }
        chosen
            .map(|name| format!("./cmd/{name}"))
            .unwrap_or_else(|| ".".to_string())
    };

    Detected {
        kind: "Go".to_string(),
        runtime: Some(format!("go@{}", go_version(dir))),
        command: Some("./app".to_string()),
        build: Some(format!("go build -o app {package}")),
        notes,
        ..Detected::default()
    }
}

/// The name of the program a Cargo package builds.
fn rust_binary(manifest: &toml::Table) -> Option<String> {
    let package = manifest.get("package")?;
    package
        .get("default-run")
        .and_then(|name| name.as_str())
        .or_else(|| {
            manifest
                .get("bin")?
                .as_array()?
                .first()?
                .get("name")?
                .as_str()
        })
        .or_else(|| package.get("name")?.as_str())
        .map(str::to_string)
}

fn detect_rust(dir: &Path) -> Detected {
    let manifest = read(dir, "Cargo.toml")
        .and_then(|content| content.parse::<toml::Table>().ok())
        .unwrap_or_default();
    let mut notes = Vec::new();
    let mut problem = None;

    let (binary, build) = if manifest.contains_key("package") {
        (
            rust_binary(&manifest).unwrap_or_else(|| "app".to_string()),
            "cargo build --release".to_string(),
        )
    } else {
        // A workspace: the program is one of its members.
        let members: Vec<String> = manifest
            .get("workspace")
            .and_then(|workspace| workspace.get("members"))
            .and_then(|members| members.as_array())
            .map(|members| {
                members
                    .iter()
                    .filter_map(|member| member.as_str())
                    .flat_map(|member| match member.strip_suffix("/*") {
                        Some(parent) => fs::read_dir(dir.join(parent))
                            .map(|entries| {
                                entries
                                    .filter_map(|entry| entry.ok())
                                    .map(|entry| {
                                        format!("{parent}/{}", entry.file_name().to_string_lossy())
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default(),
                        None => vec![member.to_string()],
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut programs: Vec<String> = members
            .iter()
            .filter(|member| dir.join(member).join("src").join("main.rs").exists())
            .filter_map(|member| {
                read(&dir.join(member), "Cargo.toml")?
                    .parse::<toml::Table>()
                    .ok()
                    .and_then(|manifest| rust_binary(&manifest))
            })
            .collect();
        programs.sort();
        let chosen = ["server", "api", "web", "app"]
            .iter()
            .find_map(|usual| programs.iter().find(|name| name == usual))
            .or(programs.first())
            .cloned();
        match chosen {
            Some(name) => {
                if programs.len() > 1 {
                    notes.push(format!(
                        "The workspace builds several programs ({}). {name} is the one built and started; change `build` and `command` in merkeb.toml for another.",
                        programs.join(", ")
                    ));
                }
                (name.clone(), format!("cargo build --release --bin {name}"))
            }
            None => {
                problem = Some(
                    "This Cargo workspace has no member with a src/main.rs, so there is no program to start. Write `build` and `command` in merkeb.toml.".to_string(),
                );
                ("app".to_string(), "cargo build --release".to_string())
            }
        }
    };

    Detected {
        kind: "Rust".to_string(),
        runtime: Some(format!("rust@{}", rust_version(dir))),
        command: Some(format!("./target/release/{binary}")),
        build: Some(build),
        notes,
        problem,
        ..Detected::default()
    }
}

// ── The port written into the code ─────────────────────────────────────────

/// The names a project's Dockerfile goes by.
const DOCKERFILES: &[&str] = &["Dockerfile", "dockerfile", "Containerfile"];

/// The Dockerfile in `dir`, by the name it has there.
pub fn dockerfile_in(dir: &Path) -> Option<&'static str> {
    // Looked up among the names that are there: on a disk that does not
    // tell capitals apart, `Dockerfile` would be found under any spelling.
    let names: Vec<String> = fs::read_dir(dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_file())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    DOCKERFILES
        .iter()
        .find(|name| names.iter().any(|found| found == *name))
        .copied()
}

/// The instructions of a Dockerfile, each on one line: the word, and
/// what follows it. Lines that go on after a `\` are joined.
fn instructions(text: &str) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut whole = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some(more) = line.strip_suffix('\\') {
            whole.push_str(more);
            whole.push(' ');
            continue;
        }
        whole.push_str(line);
        let instruction = std::mem::take(&mut whole);
        let instruction = instruction.trim();
        if instruction.is_empty() {
            continue;
        }
        let (word, rest) = instruction
            .split_once(char::is_whitespace)
            .unwrap_or((instruction, ""));
        found.push((word.to_ascii_uppercase(), rest.trim().to_string()));
    }
    found
}

/// How to run a project from its Dockerfile: the port it says it listens
/// on, and the directories it says hold what must be kept.
fn detect_dockerfile(dir: &Path, name: &str) -> Detected {
    let text = read(dir, name).unwrap_or_default();
    let all = instructions(&text);
    // What is run is the last stage; the ones before it only build.
    let last = all
        .iter()
        .rposition(|(word, _)| word == "FROM")
        .unwrap_or(0);
    let stage = &all[last..];
    let port = stage
        .iter()
        .filter(|(word, _)| word == "EXPOSE")
        .flat_map(|(_, rest)| rest.split_whitespace())
        .filter(|port| !port.ends_with("/udp"))
        .find_map(|port| {
            port.trim_end_matches("/tcp")
                .parse::<i64>()
                .ok()
                .filter(|port| (1..=65535).contains(port))
        });
    let mut persist: Vec<String> = Vec::new();
    for (_, rest) in stage.iter().filter(|(word, _)| word == "VOLUME") {
        let paths: Vec<String> = match serde_json::from_str::<Vec<String>>(rest) {
            Ok(paths) => paths,
            Err(_) => rest.split_whitespace().map(str::to_string).collect(),
        };
        for path in paths {
            let path = path.trim_end_matches('/').to_string();
            if shared::container_path_ok(&path) && !persist.contains(&path) {
                persist.push(path);
            }
        }
    }
    let mut notes = Vec::new();
    match port {
        Some(port) => notes.push(format!(
            "The Dockerfile says the app listens on port {port} (EXPOSE), so that is its port. If it listens on $PORT instead, take `port` out of merkeb.toml: the server then picks one, and a deploy switches over without a gap."
        )),
        None => notes.push(
            "The Dockerfile names no port (EXPOSE). The app must listen on $PORT, which the server picks. If it listens on a port of its own, add `port = <that port>` to merkeb.toml, or `worker = true` if it listens on none.".to_string(),
        ),
    }
    Detected {
        kind: "Dockerfile".to_string(),
        dockerfile: Some(name.to_string()),
        port,
        persist,
        notes,
        ..Detected::default()
    }
}

const CODE: &[&str] = &["js", "mjs", "cjs", "ts", "py", "go", "rs"];

/// The text of the project's own code, a file at a time.
fn code_files(dir: &Path) -> Vec<String> {
    let walker = ignore::WalkBuilder::new(dir)
        .git_ignore(true)
        .require_git(false)
        .max_depth(Some(4))
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            ![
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
                "test",
                "tests",
                "__tests__",
            ]
            .contains(&name.as_ref())
        })
        .build();
    walker
        .filter_map(|entry| entry.ok())
        .take(2000)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy();
            entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| CODE.contains(&e))
                && !name.contains(".test.")
                && !name.contains(".spec.")
                && !name.contains(".config.")
                && !name.ends_with("_test.go")
        })
        .filter(|entry| {
            fs::metadata(entry.path())
                .map(|m| m.len())
                .unwrap_or(u64::MAX)
                < 512 * 1024
        })
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .collect()
}

/// A port number that follows `marker` on a line: `.listen(3000`,
/// `ListenAndServe(":8080"`.
fn port_after(line: &str, marker: &str) -> Option<i64> {
    let after = &line[line.find(marker)? + marker.len()..];
    let after = after.trim_start_matches(['"', '\'', '`', ' ', ':']);
    let after = ["0.0.0.0:", "127.0.0.1:", "localhost:", "[::]:"]
        .iter()
        .find_map(|host| after.strip_prefix(host))
        .unwrap_or(after);
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    // What follows must end the number: `listen(3000 + offset` is not one.
    let rest = after[digits.len()..].trim_start();
    let ends = rest.is_empty() || rest.starts_with([')', ',', '"', '\'', '`', ';']);
    digits
        .parse::<i64>()
        .ok()
        .filter(|port| ends && (1024..=65535).contains(port))
}

const LISTENS: &[&str] = &[
    ".listen(",
    "ListenAndServe(",
    ".Run(",
    ".bind(",
    "TcpListener::bind(",
    "port=",
    "port = ",
    "port: ",
];

/// The port a line of code listens on, when it names one.
pub fn listen_port(line: &str) -> Option<i64> {
    LISTENS.iter().find_map(|marker| port_after(line, marker))
}

/// When the code never reads `PORT` and listens on a number written into
/// it, that number is the port: merkeb cannot move such an app.
fn fixed_port(dir: &Path, detected: &mut Detected) {
    // These are told their port on the command line or read PORT themselves.
    let command = detected.command.as_deref().unwrap_or_default();
    if command.contains("$PORT")
        || [
            "Next.js",
            "Nuxt",
            "Remix",
            "React Router",
            "SvelteKit",
            "Astro",
            "NestJS",
        ]
        .contains(&detected.kind.as_str())
    {
        return;
    }
    let files = code_files(dir);
    if files.iter().any(|file| file.contains("PORT")) {
        return;
    }
    let found = files.iter().find_map(|file| {
        file.lines()
            .filter(|line| {
                let line = line.trim_start();
                !(line.starts_with("//") || line.starts_with(['#', '*']))
            })
            .find_map(listen_port)
    });
    if let Some(port) = found {
        detected.port = Some(port);
        detected.notes.push(format!(
            "The code listens on port {port} and never reads PORT, so merkeb runs it on {port}. An app that reads PORT can be given any free port, and can be deployed without the site going down."
        ));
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

/// The databases the project in `dir` needs merkeb to create: the kinds
/// it uses, unless it is already set up with one hosted elsewhere.
pub fn databases(dir: &Path) -> Vec<&'static str> {
    let variables = development_variables(dir);
    let mut found = table_databases(dir, &variables);
    if uses_mongodb(dir, &variables) {
        found.push(shared::database::MONGODB);
    }
    if uses_redis(dir, &variables) {
        found.push(shared::database::REDIS);
    }
    found.sort_by_key(|engine| shared::database::rank(engine));
    found
}

/// Whether the project keeps its data in a MongoDB that merkeb should
/// make: one on the developer's machine, or none named at all.
fn uses_mongodb(dir: &Path, variables: &BTreeMap<String, String>) -> bool {
    // Where it is in development says more than the packages do. One at
    // MongoDB's own hosting (`mongodb+srv://…`) is used as it is.
    for name in [
        "MONGODB_URI",
        "MONGO_URI",
        "MONGO_URL",
        "MONGODB_URL",
        shared::database::URL_ENV,
    ] {
        if let Some(address) = variables.get(name).filter(|a| a.starts_with("mongodb")) {
            return is_local_database(address);
        }
    }
    // Another kind of database is what DATABASE_URL names: the packages
    // still say whether there is a MongoDB beside it.
    let prisma = ["prisma/schema.prisma", "schema.prisma"]
        .iter()
        .filter_map(|file| read(dir, file))
        .any(|schema| {
            schema.lines().any(|line| {
                line.chars()
                    .filter(|c| !c.is_whitespace())
                    .collect::<String>()
                    == "provider=\"mongodb\""
            })
        });
    let packages = python_packages(dir);
    let go_mod = read(dir, "go.mod").unwrap_or_default();
    let cargo = read(dir, "Cargo.toml").unwrap_or_default();
    let composer = read(dir, "composer.json").unwrap_or_default();
    let gemfile = read(dir, "Gemfile").unwrap_or_default();
    prisma
        || Package::read(dir).has_any(&["mongoose", "mongodb", "@typegoose/typegoose", "mongoist"])
        || ["pymongo", "motor", "mongoengine", "beanie", "flask-pymongo"]
            .iter()
            .any(|name| packages.contains(*name))
        || go_mod.contains("go.mongodb.org/mongo-driver")
        || cargo.lines().any(|line| {
            line.contains('=') && line.split('=').next().unwrap_or_default().trim() == "mongodb"
        })
        || composer.contains("\"mongodb/mongodb\"")
        || composer.contains("\"ext-mongodb\"")
        || gemfile.lines().any(|line| {
            let line = line.trim().replace('\'', "\"");
            line.starts_with("gem \"mongoid\"") || line.starts_with("gem \"mongo\"")
        })
}

/// What the project's example and development settings set.
fn development_variables(dir: &Path) -> BTreeMap<String, String> {
    [".env", ".env.example", ".env.sample"]
        .iter()
        .filter_map(|file| crate::dotenv::read(&dir.join(file)))
        .map(|content| crate::dotenv::parse(&content))
        .fold(BTreeMap::new(), |mut all, file| {
            // The first file that sets a name is the one that counts.
            for (name, value) in file {
                all.entry(name).or_insert(value);
            }
            all
        })
}

/// Whether the project keeps things in a Redis that merkeb should make:
/// one on the developer's machine, or none named at all.
fn uses_redis(dir: &Path, variables: &BTreeMap<String, String>) -> bool {
    // Where it is in development says more than the packages do.
    if let Some(address) = variables.get("REDIS_URL").filter(|a| !a.is_empty()) {
        return is_local_database(address);
    }
    if let Some(host) = variables.get("REDIS_HOST").filter(|h| !h.is_empty()) {
        return is_local_database(&format!("x://{host}/"));
    }
    let packages = python_packages(dir);
    let go_mod = read(dir, "go.mod").unwrap_or_default();
    let cargo = read(dir, "Cargo.toml").unwrap_or_default();
    let composer = read(dir, "composer.json").unwrap_or_default();
    let gemfile = read(dir, "Gemfile").unwrap_or_default();
    Package::read(dir).has_any(&[
        "redis",
        "ioredis",
        "iovalkey",
        "bullmq",
        "bull",
        "connect-redis",
        "@socket.io/redis-adapter",
    ]) || [
        "redis",
        "django-redis",
        "flask-redis",
        "rq",
        "hiredis",
        "valkey",
    ]
    .iter()
    .any(|name| packages.contains(*name))
        || [
            "github.com/redis/go-redis",
            "github.com/go-redis/redis",
            "github.com/gomodule/redigo",
        ]
        .iter()
        .any(|module| go_mod.contains(module))
        || cargo.lines().any(|line| {
            let name = line.split('=').next().unwrap_or_default().trim();
            line.contains('=') && ["redis", "deadpool-redis", "bb8-redis", "fred"].contains(&name)
        })
        || composer.contains("\"predis/predis\"")
        || composer.contains("\"ext-redis\"")
        || gemfile.lines().any(|line| {
            let line = line.trim().replace('\'', "\"");
            line.starts_with("gem \"redis\"") || line.starts_with("gem \"sidekiq\"")
        })
}

/// The kinds of database with tables the project uses.
fn table_databases(dir: &Path, variables: &BTreeMap<String, String>) -> Vec<&'static str> {
    use shared::database::{MYSQL, POSTGRES};
    // The address used in development says more than the packages do.
    if let Some(address) = variables
        .get(shared::database::URL_ENV)
        .filter(|address| !address.is_empty())
    {
        let engine = if address.starts_with("postgres") {
            Some(POSTGRES)
        } else if address.starts_with("mysql") || address.starts_with("mariadb") {
            Some(MYSQL)
        } else {
            None
        };
        return engine
            .filter(|_| is_local_database(address))
            .into_iter()
            .collect();
    }
    // Frameworks that name the kind and the host apart, Laravel first.
    if let Some(kind) = variables.get("DB_CONNECTION") {
        let engine = match kind.trim().to_ascii_lowercase().as_str() {
            "pgsql" | "postgres" | "postgresql" => Some(POSTGRES),
            "mysql" | "mariadb" => Some(MYSQL),
            _ => None,
        };
        let local = variables
            .get("DB_HOST")
            .is_none_or(|host| host.is_empty() || is_local_database(&format!("x://{host}/")));
        return engine.filter(|_| local).into_iter().collect();
    }

    let mut schemas: Vec<String> = ["prisma/schema.prisma", "schema.prisma"]
        .iter()
        .filter_map(|file| read(dir, file))
        .collect();
    if let Ok(entries) = fs::read_dir(dir.join("prisma/schema")) {
        schemas.extend(
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| fs::read_to_string(entry.path()).ok()),
        );
    }
    let provider = |names: &[&str]| {
        schemas
            .iter()
            .flat_map(|schema| schema.lines())
            .any(|line| {
                let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
                names
                    .iter()
                    .any(|name| line == format!("provider=\"{name}\""))
            })
    };
    let package = Package::read(dir);
    let packages = python_packages(dir);
    let python = |names: &[&str]| names.iter().any(|name| packages.contains(*name));
    let go_mod = read(dir, "go.mod").unwrap_or_default();
    let cargo = read(dir, "Cargo.toml").unwrap_or_default();
    let composer = read(dir, "composer.json").unwrap_or_default();

    let postgres = provider(&["postgresql", "postgres"])
        || package.has_any(&["pg", "postgres", "pg-promise", "@prisma/adapter-pg"])
        || python(&["psycopg2", "psycopg2-binary", "psycopg", "asyncpg"])
        || go_mod.contains("github.com/lib/pq")
        || go_mod.contains("github.com/jackc/pgx")
        || cargo.contains("tokio-postgres")
        || cargo.contains("\"postgres\"")
        || cargo.contains("postgres =")
        || composer.contains("\"ext-pdo_pgsql\"")
        || composer.contains("\"ext-pgsql\"");
    let mysql = provider(&["mysql"])
        || package.has_any(&["mysql", "mysql2", "mariadb", "@prisma/adapter-mariadb"])
        || python(&[
            "pymysql",
            "mysqlclient",
            "mysql-connector-python",
            "aiomysql",
            "asyncmy",
        ])
        || go_mod.contains("github.com/go-sql-driver/mysql")
        || cargo.contains("mysql_async")
        || cargo.contains("mysql =")
        || composer.contains("\"ext-pdo_mysql\"")
        || composer.contains("\"ext-mysqli\"");

    let mut found = Vec::new();
    if postgres {
        found.push(POSTGRES);
    }
    if mysql {
        found.push(MYSQL);
    }
    found
}

fn default_version(tool: &str) -> String {
    runtime::default_version(tool)
        .unwrap_or("latest")
        .to_string()
}

/// The first line of a small version file, without a leading `v`.
fn version_file(dir: &Path, name: &str) -> Option<String> {
    let content = read(dir, name)?;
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
/// `>=20.9`, `^20`, `18.x`, `>=18 <21` or `>= 18 < 21`. The default is used
/// when it fits.
pub fn node_from_engines(range: &str, default: u32) -> Option<u32> {
    // Only the first alternative of `18 || 20` is considered.
    let range = range.split("||").next()?.trim();
    // `>= 18` is `>=18`: an operator belongs to the number after it.
    let mut joined = String::new();
    for c in range.chars() {
        if c.is_whitespace() && joined.ends_with(['>', '<', '=', '^', '~']) {
            continue;
        }
        joined.push(c);
    }
    let mut lowest: Option<u32> = None;
    let mut highest: Option<u32> = None;
    let mut exact: Option<u32> = None;

    for part in joined.split_whitespace() {
        let number = leading_number(part.trim_start_matches(['>', '<', '=', '^', '~', 'v']));
        let Some(number) = number else { continue };
        if part.starts_with(">=") {
            lowest = Some(number);
        } else if part.starts_with('>') {
            lowest = Some(number + 1);
        } else if part.starts_with("<=") {
            highest = Some(number);
        } else if part.starts_with('<') {
            // `<21` leaves 20 as the highest; `<21.5` leaves 21.
            let whole = part
                .trim_start_matches('<')
                .split('.')
                .skip(1)
                .all(|piece| piece.chars().all(|c| c == '0' || c == 'x' || c == '*'));
            highest = Some(if whole {
                number.saturating_sub(1)
            } else {
                number
            });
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
    read(dir, "package.json")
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
    read(dir, "go.mod")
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
    let from_toml = read(dir, "rust-toolchain.toml")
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
        // Installing is its own step, so a deploy that changed no
        // dependency can skip it.
        assert_eq!(d.install.as_deref(), Some("npm install --include=dev"));
        assert_eq!(d.build.as_deref(), Some("npm run build"));
        assert_eq!(d.env["NODE_ENV"], "production");
        assert_eq!(d.problem, None);
    }

    #[test]
    fn node_without_scripts_runs_the_entry_file() {
        let d = detected(&[("package.json", "{}"), ("index.js", "")]);
        assert_eq!(d.command.as_deref(), Some("node index.js"));
        assert_eq!(d.install.as_deref(), Some("npm install --include=dev"));
        assert_eq!(d.build, None);
    }

    #[test]
    fn a_development_server_is_never_the_command() {
        // Only `dev`: nothing to run for real.
        let dev_only = detected(&[(
            "package.json",
            r#"{"scripts":{"dev":"nodemon src/index.js"},"dependencies":{"express":"5"}}"#,
        )]);
        assert!(dev_only.problem.unwrap().contains("development server"));

        // `start` that is nodemon: run the file with node.
        let nodemon = detected(&[
            (
                "package.json",
                r#"{"scripts":{"start":"nodemon --inspect server.js"},"dependencies":{"express":"5"}}"#,
            ),
            ("server.js", ""),
        ]);
        assert_eq!(nodemon.command.as_deref(), Some("node server.js"));
        assert_eq!(nodemon.problem, None);

        // The top of a workspace is not an app.
        let workspace = detected(&[(
            "package.json",
            r#"{"workspaces":["apps/*"],"scripts":{"dev":"turbo dev"}}"#,
        )]);
        assert!(workspace.problem.unwrap().contains("workspace"));

        // NestJS: `nest start` compiles at every start.
        let nest = detected(&[(
            "package.json",
            r#"{"scripts":{"build":"nest build","start":"nest start","start:prod":"node dist/main"},
                "dependencies":{"@nestjs/core":"11"}}"#,
        )]);
        assert_eq!(nest.kind, "NestJS");
        assert_eq!(nest.command.as_deref(), Some("npm run start:prod"));
        let nest_plain = detected(&[(
            "package.json",
            r#"{"scripts":{"build":"nest build","start":"nest start"},"dependencies":{"@nestjs/core":"11"}}"#,
        )]);
        assert_eq!(nest_plain.command.as_deref(), Some("node dist/main"));
    }

    #[test]
    fn a_lockfile_selects_the_package_manager() {
        let npm = detected(&[("package.json", "{}"), ("package-lock.json", "{}")]);
        assert_eq!(npm.install.as_deref(), Some("npm ci --include=dev"));

        let pnpm = detected(&[
            (
                "package.json",
                r#"{"packageManager":"pnpm@9.1.0+sha512.abc","scripts":{"start":"node x","build":"tsc"}}"#,
            ),
            ("pnpm-lock.yaml", ""),
        ]);
        assert_eq!(pnpm.runtime.as_deref(), Some("node@24, pnpm@9.1.0"));
        assert_eq!(
            pnpm.install.as_deref(),
            Some("pnpm install --frozen-lockfile --prod=false")
        );
        assert_eq!(pnpm.build.as_deref(), Some("pnpm run build"));
        assert_eq!(pnpm.command.as_deref(), Some("pnpm run start"));

        let old_yarn = detected(&[
            ("package.json", r#"{"scripts":{"start":"node x"}}"#),
            ("yarn.lock", "# yarn lockfile v1\n"),
        ]);
        assert_eq!(old_yarn.runtime.as_deref(), Some("node@24, yarn@1"));
        assert_eq!(
            old_yarn.install.as_deref(),
            Some("yarn install --frozen-lockfile --production=false")
        );

        let new_yarn = detected(&[("package.json", "{}"), ("yarn.lock", "__metadata:\n")]);
        assert_eq!(new_yarn.runtime.as_deref(), Some("node@24, yarn@latest"));
        assert_eq!(
            new_yarn.install.as_deref(),
            Some("yarn install --immutable")
        );

        let bun = detected(&[
            ("package.json", r#"{"scripts":{"start":"bun x.ts"}}"#),
            ("bun.lock", ""),
        ]);
        assert_eq!(bun.runtime.as_deref(), Some("bun@latest"));
        assert_eq!(
            bun.install.as_deref(),
            Some("bun install --frozen-lockfile")
        );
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
        assert_eq!(api.install.as_deref(), Some("npm ci --include=dev"));
        assert_eq!(
            api.build.as_deref(),
            Some("npx prisma generate && npm run build")
        );
        assert_eq!(api.release.as_deref(), Some("npx prisma migrate deploy"));

        // Neither a schema nor migrations: nothing to run before the start.
        let nothing = detected(&[(
            "package.json",
            r#"{"dependencies":{"@prisma/client":"7"},"scripts":{"postinstall":"prisma generate"}}"#,
        )]);
        assert_eq!(nothing.release, None);
        assert_eq!(nothing.build, None);
    }

    #[test]
    fn the_database_is_brought_up_to_date_the_projects_own_way() {
        let release = |files: &[(&str, &str)]| detected(files).release;

        // A schema without kept migrations is pushed.
        assert_eq!(
            release(&[
                ("package.json", r#"{"dependencies":{"@prisma/client":"7"}}"#),
                (
                    "prisma/schema.prisma",
                    "datasource db { provider = \"postgresql\" }"
                ),
            ])
            .as_deref(),
            Some("npx prisma db push --skip-generate")
        );
        // The project's own script wins.
        assert_eq!(
            release(&[(
                "package.json",
                r#"{"scripts":{"db:migrate":"node scripts/migrate.js"},"dependencies":{"pg":"8"}}"#,
            )])
            .as_deref(),
            Some("npm run db:migrate")
        );
        // Unless it is the kind that asks questions and resets data.
        assert_eq!(
            release(&[
                (
                    "package.json",
                    r#"{"scripts":{"migrate":"prisma migrate dev"},"dependencies":{"@prisma/client":"7"}}"#,
                ),
                ("prisma/migrations/1/migration.sql", ""),
            ])
            .as_deref(),
            Some("npx prisma migrate deploy")
        );
        assert_eq!(
            release(&[
                ("package.json", r#"{"devDependencies":{"drizzle-kit":"1"}}"#),
                ("drizzle/meta/_journal.json", "{}"),
            ])
            .as_deref(),
            Some("npx drizzle-kit migrate")
        );
        assert_eq!(
            release(&[
                ("package.json", r#"{"dependencies":{"knex":"3"}}"#),
                ("knexfile.js", ""),
            ])
            .as_deref(),
            Some("npx knex migrate:latest")
        );
        assert_eq!(
            release(&[
                ("requirements.txt", "fastapi\nalembic\n"),
                ("alembic.ini", ""),
                ("main.py", "app = FastAPI()\n"),
            ])
            .as_deref(),
            Some(".venv/bin/alembic upgrade head")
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
        assert_eq!(vite.install.as_deref(), Some("npm install --include=dev"));
        assert_eq!(vite.build.as_deref(), Some("npm run build"));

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
    fn angular_sveltekit_and_astro_are_told_apart() {
        let angular = detected(&[
            (
                "package.json",
                r#"{"scripts":{"start":"ng serve","build":"ng build"},"dependencies":{"@angular/core":"19"}}"#,
            ),
            (
                "angular.json",
                r#"{"projects":{"shop":{"architect":{"build":{"builder":"@angular-devkit/build-angular:application","options":{"outputPath":"dist/shop"}}}}}}"#,
            ),
        ]);
        assert_eq!(angular.kind, "Angular static site");
        assert_eq!(angular.static_dir.as_deref(), Some("dist/shop/browser"));
        assert_eq!(angular.command, None);

        let old_angular = detected(&[
            (
                "package.json",
                r#"{"scripts":{"build":"ng build"},"dependencies":{"@angular/core":"15"}}"#,
            ),
            (
                "angular.json",
                r#"{"projects":{"shop":{"architect":{"build":{"builder":"@angular-devkit/build-angular:browser","options":{"outputPath":"dist/shop"}}}}}}"#,
            ),
        ]);
        assert_eq!(old_angular.static_dir.as_deref(), Some("dist/shop"));

        let kit = detected(&[(
            "package.json",
            r#"{"scripts":{"dev":"vite dev","build":"vite build"},
                "devDependencies":{"@sveltejs/kit":"2","@sveltejs/adapter-node":"5","vite":"6"}}"#,
        )]);
        assert_eq!(kit.kind, "SvelteKit");
        assert_eq!(kit.command.as_deref(), Some("node build"));
        assert_eq!(kit.problem, None);

        let kit_static = detected(&[(
            "package.json",
            r#"{"scripts":{"build":"vite build"},
                "devDependencies":{"@sveltejs/kit":"2","@sveltejs/adapter-static":"3","vite":"6"}}"#,
        )]);
        assert_eq!(kit_static.static_dir.as_deref(), Some("build"));

        let astro = detected(&[(
            "package.json",
            r#"{"scripts":{"dev":"astro dev","build":"astro build"},"dependencies":{"astro":"5"}}"#,
        )]);
        assert_eq!(astro.static_dir.as_deref(), Some("dist"));
        let astro_server = detected(&[(
            "package.json",
            r#"{"scripts":{"dev":"astro dev","build":"astro build"},
                "dependencies":{"astro":"5","@astrojs/node":"9"}}"#,
        )]);
        assert_eq!(astro_server.static_dir, None);
        assert_eq!(
            astro_server.command.as_deref(),
            Some("node ./dist/server/entry.mjs")
        );
        assert_eq!(astro_server.env["HOST"], "0.0.0.0");
    }

    #[test]
    fn what_the_app_writes_is_kept_over_deploys() {
        let d = detected(&[
            (
                "package.json",
                r#"{"scripts":{"start":"node server.js"},"dependencies":{"better-sqlite3":"11","multer":"2"}}"#,
            ),
            ("data/app.db", ""),
            ("uploads/.gitkeep", ""),
        ]);
        assert_eq!(d.persist, ["data/app.db", "uploads"]);
        assert!(d.notes.is_empty(), "{:?}", d.notes);

        // Nothing to point at yet: say so instead of losing data quietly.
        let unknown = detected(&[(
            "package.json",
            r#"{"scripts":{"start":"node server.js"},"dependencies":{"sqlite3":"5","multer":"2"}}"#,
        )]);
        assert!(unknown.persist.is_empty());
        assert_eq!(unknown.notes.len(), 2);

        let prisma = detected(&[
            (
                "package.json",
                r#"{"scripts":{"start":"node x"},"dependencies":{"@prisma/client":"6"}}"#,
            ),
            (
                "prisma/schema.prisma",
                "datasource db {\n  provider = \"sqlite\"\n  url = \"file:./dev.db\"\n}\n",
            ),
        ]);
        assert_eq!(prisma.persist, ["prisma/dev.db"]);

        let django = detected(&[
            ("requirements.txt", "django\n"),
            ("manage.py", ""),
            (
                "shop/settings.py",
                "DATABASES = {'default': {'ENGINE': 'django.db.backends.sqlite3', 'NAME': BASE_DIR / 'db.sqlite3'}}\nMEDIA_ROOT = BASE_DIR / 'media'\n",
            ),
            ("shop/wsgi.py", ""),
        ]);
        assert_eq!(django.persist, ["db.sqlite3", "media"]);
    }

    #[test]
    fn a_port_written_into_the_code_is_the_port() {
        let fixed = detected(&[
            ("package.json", r#"{"scripts":{"start":"node server.js"}}"#),
            (
                "server.js",
                "const app = require('express')();\napp.listen(4000, () => {});\n",
            ),
        ]);
        assert_eq!(fixed.port, Some(4000));
        assert_eq!(fixed.notes.len(), 1);

        let reads = detected(&[
            ("package.json", r#"{"scripts":{"start":"node server.js"}}"#),
            ("server.js", "app.listen(process.env.PORT || 4000);\n"),
        ]);
        assert_eq!(reads.port, None);

        let go = detected(&[
            ("go.mod", "module x"),
            (
                "main.go",
                "package main\nfunc main() { http.ListenAndServe(\":8080\", nil) }\n",
            ),
        ]);
        assert_eq!(go.port, Some(8080));

        assert_eq!(port_after("app.listen(3000 + offset)", ".listen("), None);
        assert_eq!(
            port_after("  .bind(\"0.0.0.0:9000\")", ".bind("),
            Some(9000)
        );
        assert_eq!(port_after("app.listen(port)", ".listen("), None);
    }

    #[test]
    fn python_installs_into_a_virtual_environment() {
        let d = detected(&[("requirements.txt", "requests"), ("app.py", "")]);
        assert_eq!(d.kind, "Python");
        assert_eq!(d.runtime.as_deref(), Some("python@3.13"));
        assert_eq!(d.command.as_deref(), Some(".venv/bin/python app.py"));
        assert_eq!(
            d.install.as_deref(),
            Some("python3 -m venv .venv && .venv/bin/pip install -r requirements.txt")
        );
        assert_eq!(d.build, None);

        let bare = detected(&[("main.py", "print('hi')")]);
        assert_eq!(bare.command.as_deref(), Some("python3 main.py"));
        assert_eq!(bare.install, None);
    }

    #[test]
    fn poetry_uv_and_pipenv_projects_are_installed_their_way() {
        let poetry = detected(&[
            (
                "pyproject.toml",
                "[tool.poetry]\nname = \"shop\"\n[tool.poetry.dependencies]\npython = \"^3.12\"\nFastAPI = \"^0.115\"\nuvicorn = \"*\"\n",
            ),
            ("poetry.lock", ""),
            ("main.py", "app = FastAPI()\n"),
        ]);
        assert_eq!(poetry.kind, "FastAPI");
        let install = poetry.install.unwrap();
        assert!(install.contains("poetry install --only main"), "{install}");
        assert!(install.contains(".merkeb-tools"), "{install}");

        let uv = detected(&[
            (
                "pyproject.toml",
                "[project]\nname = \"shop\"\ndependencies = [\n  \"flask>=3\",\n]\n",
            ),
            ("uv.lock", ""),
            ("app.py", "app = Flask(__name__)\n"),
        ]);
        assert_eq!(uv.kind, "Flask");
        let install = uv.install.unwrap();
        assert!(
            install.contains("uv sync --no-dev --no-install-project --frozen"),
            "{install}"
        );
        // No production server in the project: one is added.
        assert!(install.ends_with("gunicorn"), "{install}");
        assert_eq!(
            uv.command.as_deref(),
            Some(".venv/bin/gunicorn app:app --bind 0.0.0.0:$PORT")
        );

        let pipenv = detected(&[
            ("Pipfile", "[packages]\ndjango = \"*\"\ngunicorn = \"*\"\n"),
            ("Pipfile.lock", "{}"),
            ("manage.py", ""),
            ("shop/wsgi.py", ""),
        ]);
        assert_eq!(pipenv.kind, "Django");
        assert!(pipenv.install.unwrap().contains("pipenv requirements"));

        // A pyproject.toml that only configures tools installs nothing.
        let tools_only = detected(&[
            ("pyproject.toml", "[tool.black]\nline-length = 100\n"),
            ("main.py", ""),
        ]);
        assert_eq!(tools_only.install, None);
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
        assert_eq!(
            flask.install.as_deref(),
            Some("python3 -m venv .venv && .venv/bin/pip install -r requirements.txt")
        );

        // Flask's own server is for development: gunicorn is added.
        let flask_alone = detected(&[
            ("requirements.txt", "flask==3.1.0\n"),
            ("app.py", "from flask import Flask\napp = Flask(__name__)\n"),
        ]);
        assert_eq!(
            flask_alone.command.as_deref(),
            Some(".venv/bin/gunicorn app:app --bind 0.0.0.0:$PORT")
        );
        assert_eq!(
            flask_alone.install.as_deref(),
            Some(
                "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt && .venv/bin/pip install gunicorn"
            )
        );

        let django = detected(&[
            ("requirements.txt", "django\ngunicorn\n"),
            ("manage.py", ""),
            ("shop/wsgi.py", ""),
            (
                "shop/settings.py",
                "DEBUG = True\nALLOWED_HOSTS = []\nSTATIC_ROOT = BASE_DIR / 'static'\nDATABASES = {'default': {'ENGINE': 'django.db.backends.postgresql', 'NAME': 'shop'}}\n",
            ),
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
        assert_eq!(
            django.build.as_deref(),
            Some(".venv/bin/python manage.py collectstatic --noinput")
        );
        // DEBUG, ALLOWED_HOSTS and the database written into the settings.
        assert_eq!(django.notes.len(), 3, "{:?}", django.notes);
    }

    #[test]
    fn python_with_a_package_json_for_its_assets_is_python() {
        let django = detected(&[
            ("requirements.txt", "django\ngunicorn\n"),
            ("manage.py", ""),
            ("shop/wsgi.py", ""),
            (
                "package.json",
                r#"{"scripts":{"build":"tailwindcss -o static/site.css"},"devDependencies":{"tailwindcss":"4"}}"#,
            ),
            ("package-lock.json", "{}"),
        ]);
        assert_eq!(django.kind, "Django");
        assert_eq!(django.runtime.as_deref(), Some("python@3.13, node@24"));
        assert_eq!(
            django.install.as_deref(),
            Some(
                "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt && npm ci --include=dev"
            )
        );
        assert_eq!(django.build.as_deref(), Some("npm run build"));

        // A Node server with a Python script beside it stays Node.
        let node = detected(&[
            (
                "package.json",
                r#"{"scripts":{"start":"node server.js"},"dependencies":{"express":"5"}}"#,
            ),
            ("requirements.txt", "requests\n"),
            ("main.py", ""),
        ]);
        assert_eq!(node.kind, "Express");
    }

    #[test]
    fn other_languages_are_named_and_not_taken_for_node() {
        for (files, language) in [
            (vec![("composer.json", "{}"), ("package.json", "{}")], "PHP"),
            (vec![("Gemfile", ""), ("package.json", "{}")], "Ruby"),
            (vec![("pom.xml", "")], "Java"),
            (vec![("Shop.csproj", "")], ".NET"),
            (vec![("mix.exs", "")], "Elixir"),
        ] {
            let dir = project(&files);
            assert_eq!(unsupported(&dir), Some(language));
            assert_eq!(detect(&dir), None);
            fs::remove_dir_all(dir).ok();
        }
    }

    #[test]
    fn deno_projects_run_their_start_task_or_main_file() {
        let task = detected(&[("deno.json", r#"{"tasks":{"start":"deno run -A main.ts"}}"#)]);
        assert_eq!(task.kind, "Deno");
        assert_eq!(task.command.as_deref(), Some("deno task start"));
        let file = detected(&[("deno.json", "{}"), ("main.ts", "")]);
        assert_eq!(
            file.command.as_deref(),
            Some("deno run --allow-net --allow-env --allow-read main.ts")
        );
    }

    #[test]
    fn the_serving_program_of_several_is_chosen_and_named() {
        let go = detected(&[
            ("go.mod", "module example.com/shop\n"),
            ("cmd/migrate/main.go", "package main"),
            ("cmd/server/main.go", "package main"),
        ]);
        assert_eq!(go.build.as_deref(), Some("go build -o app ./cmd/server"));
        assert_eq!(go.notes.len(), 1);

        let rust = detected(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/cli/Cargo.toml", "[package]\nname = \"cli\"\n"),
            ("crates/cli/src/main.rs", ""),
            ("crates/server/Cargo.toml", "[package]\nname = \"server\"\n"),
            ("crates/server/src/main.rs", ""),
            ("crates/shared/Cargo.toml", "[package]\nname = \"shared\"\n"),
            ("crates/shared/src/lib.rs", ""),
        ]);
        assert_eq!(
            rust.build.as_deref(),
            Some("cargo build --release --bin server")
        );
        assert_eq!(rust.command.as_deref(), Some("./target/release/server"));
        assert_eq!(rust.notes.len(), 1);
    }

    #[test]
    fn engine_ranges_with_spaces_are_understood() {
        assert_eq!(node_from_engines(">= 18", 24), Some(24));
        assert_eq!(node_from_engines(">= 18 < 21", 24), Some(20));
        assert_eq!(node_from_engines("<21.5", 24), Some(21));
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
            let found = databases(&dir);
            fs::remove_dir_all(dir).ok();
            match found.as_slice() {
                [] => None,
                [one] => Some(*one),
                _ => Some("several"),
            }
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
        // An address of another kind of database is that kind's.
        assert_eq!(
            found(&[(".env", "DATABASE_URL=mongodb://localhost/shop\n")]),
            Some("mongodb")
        );
        assert_eq!(
            found(&[(".env", "DATABASE_URL=sqlserver://localhost/shop\n")]),
            None
        );
    }

    #[test]
    fn projects_that_use_mongodb_get_a_mongodb() {
        let found = |files: &[(&str, &str)]| {
            let dir = project(files);
            let found = databases(&dir);
            fs::remove_dir_all(dir).ok();
            found
        };
        assert_eq!(
            found(&[("package.json", r#"{"dependencies":{"mongoose":"8"}}"#)]),
            ["mongodb"]
        );
        assert_eq!(
            found(&[("requirements.txt", "fastapi\nmotor==3.4\n")]),
            ["mongodb"]
        );
        assert_eq!(
            found(&[(
                "go.mod",
                "module shop\nrequire go.mongodb.org/mongo-driver v1.15.0\n"
            )]),
            ["mongodb"]
        );
        assert_eq!(
            found(&[(
                "prisma/schema.prisma",
                "datasource db {\n  provider = \"mongodb\"\n}\n"
            )]),
            ["mongodb"]
        );
        assert_eq!(
            found(&[(".env", "MONGODB_URI=mongodb://localhost:27017/shop\n")]),
            ["mongodb"]
        );
        assert_eq!(
            found(&[(".env", "DATABASE_URL=mongodb://127.0.0.1/shop\n")]),
            ["mongodb"]
        );
        // Beside a PostgreSQL database and a Redis, in the order
        // DATABASE_URL goes by.
        assert_eq!(
            found(&[(
                "package.json",
                r#"{"dependencies":{"ioredis":"5","mongoose":"8","pg":"8"}}"#
            )]),
            ["postgres", "mongodb", "redis"]
        );
        // One hosted elsewhere is used as it is.
        let hosted = "MONGODB_URI=mongodb+srv://u:p@cluster0.abcde.mongodb.net/shop\n";
        assert!(
            found(&[
                (".env", hosted),
                ("package.json", r#"{"dependencies":{"mongoose":"8"}}"#)
            ])
            .is_empty()
        );
        assert!(
            found(&[(
                ".env",
                "DATABASE_URL=mongodb+srv://u:p@cluster0.abcde.mongodb.net/shop\n"
            )])
            .is_empty()
        );
    }

    #[test]
    fn a_project_merkeb_cannot_build_is_run_from_its_dockerfile() {
        let dockerfile = "FROM maven AS build\nEXPOSE 9999\nVOLUME /cache\n\
            # the stage that runs\nfrom eclipse-temurin:21\n\
            RUN mkdir /data \\\n    && echo expose 1 > /dev/null\n\
            VOLUME [\"/data/files\", \"/var/log/app/\"]\nVOLUME /tmp/x ../up\n\
            EXPOSE 53/udp $PORT 8080/tcp 9090\nCMD [\"java\", \"-jar\", \"app.jar\"]\n";
        let dir = project(&[("pom.xml", "<project/>"), ("Dockerfile", dockerfile)]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.kind, "Dockerfile");
        assert_eq!(detected.dockerfile.as_deref(), Some("Dockerfile"));
        // Of the stage that runs: the first port that is one, and what it keeps.
        assert_eq!(detected.port, Some(8080));
        assert_eq!(detected.persist, ["/data/files", "/var/log/app", "/tmp/x"]);
        assert!(detected.command.is_none() && detected.runtime.is_none());
        fs::remove_dir_all(dir).ok();

        // No port named: the server picks one, and the note says so.
        let dir = project(&[("Containerfile", "FROM scratch\n")]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.dockerfile.as_deref(), Some("Containerfile"));
        assert_eq!(detected.port, None);
        assert!(
            detected.notes[0].contains("names no port"),
            "{:?}",
            detected.notes
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_project_merkeb_builds_itself_is_not_put_into_a_container() {
        let dir = project(&[
            ("package.json", r#"{"scripts":{"start":"node server.js"}}"#),
            (
                "server.js",
                "require('http').createServer().listen(process.env.PORT)",
            ),
            ("Dockerfile", "FROM node:22\nEXPOSE 3000\n"),
        ]);
        let detected = detect(&dir).unwrap();
        assert_eq!(detected.dockerfile, None);
        assert!(detected.command.is_some());
        assert!(
            detected
                .notes
                .iter()
                .any(|note| note.contains("dockerfile = \"Dockerfile\"")),
            "{:?}",
            detected.notes
        );
        fs::remove_dir_all(dir).ok();
        // Nothing to go by at all is still nothing.
        let dir = project(&[("notes.txt", "hello")]);
        assert_eq!(detect(&dir), None);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn projects_that_use_redis_get_a_redis() {
        let found = |files: &[(&str, &str)]| {
            let dir = project(files);
            let found = databases(&dir);
            fs::remove_dir_all(dir).ok();
            found
        };
        assert_eq!(
            found(&[("package.json", r#"{"dependencies":{"ioredis":"5"}}"#)]),
            ["redis"]
        );
        assert_eq!(
            found(&[(
                "package.json",
                r#"{"dependencies":{"bullmq":"5","pg":"8"}}"#
            )]),
            ["postgres", "redis"]
        );
        assert_eq!(
            found(&[("requirements.txt", "flask\nredis==5.0\n")]),
            ["redis"]
        );
        assert_eq!(
            found(&[(
                "go.mod",
                "module shop\nrequire github.com/redis/go-redis/v9 v9.5.1\n"
            )]),
            ["redis"]
        );
        assert_eq!(
            found(&[("Cargo.toml", "[dependencies]\nredis = \"0.25\"\n")]),
            ["redis"]
        );
        assert_eq!(
            found(&[("Gemfile", "source 'https://rubygems.org'\ngem 'sidekiq'\n")]),
            ["redis"]
        );
        // One on the developer's machine is one to make here.
        assert_eq!(
            found(&[(".env", "REDIS_URL=redis://localhost:6379\n")]),
            ["redis"]
        );
        assert_eq!(found(&[(".env.example", "REDIS_HOST=redis\n")]), ["redis"]);
        // One hosted elsewhere is used as it is.
        let hosted = "REDIS_URL=rediss://default:pw@eu1-big-cat.upstash.io:6379\n";
        assert!(
            found(&[
                (".env", hosted),
                ("package.json", r#"{"dependencies":{"ioredis":"5"}}"#)
            ])
            .is_empty()
        );
        // A package that only has the word in its name is no Redis.
        assert!(found(&[("Cargo.toml", "[dependencies]\nredis-macros-x = \"1\"\n")]).is_empty());
        assert!(found(&[("package.json", r#"{"dependencies":{"express":"4"}}"#)]).is_empty());
    }

    #[test]
    fn projects_that_use_mysql_get_a_mysql_database() {
        let found = |files: &[(&str, &str)]| {
            let dir = project(files);
            let found = databases(&dir);
            fs::remove_dir_all(dir).ok();
            found
        };
        assert_eq!(
            found(&[(".env", "DATABASE_URL=mysql://root@localhost/shop\n")]),
            ["mysql"]
        );
        assert_eq!(
            found(&[(".env", "DATABASE_URL=mysql://u:p@db.example.com/shop\n")]),
            Vec::<&str>::new()
        );
        assert_eq!(
            found(&[("package.json", r#"{"dependencies":{"mysql2":"3"}}"#)]),
            ["mysql"]
        );
        assert_eq!(
            found(&[("requirements.txt", "django\nmysqlclient==2.2\n")]),
            ["mysql"]
        );
        assert_eq!(
            found(&[(
                "prisma/schema.prisma",
                "datasource db {\n  provider = \"mysql\"\n}\n"
            )]),
            ["mysql"]
        );
        assert_eq!(
            found(&[(
                "go.mod",
                "module shop\nrequire github.com/go-sql-driver/mysql v1.8.1\n"
            )]),
            ["mysql"]
        );
        // The way Laravel names its database.
        let laravel = "DB_CONNECTION=mysql\nDB_HOST=127.0.0.1\nDB_DATABASE=shop\n";
        assert_eq!(found(&[(".env.example", laravel)]), ["mysql"]);
        assert_eq!(
            found(&[(".env", "DB_CONNECTION=pgsql\nDB_HOST=127.0.0.1\n")]),
            ["postgres"]
        );
        assert_eq!(
            found(&[(".env", "DB_CONNECTION=mysql\nDB_HOST=db.example.com\n")]),
            Vec::<&str>::new()
        );
        assert_eq!(
            found(&[(".env", "DB_CONNECTION=sqlite\n")]),
            Vec::<&str>::new()
        );
        // An app that talks to both gets both, PostgreSQL first.
        assert_eq!(
            found(&[(
                "package.json",
                r#"{"dependencies":{"mysql2":"3","pg":"8"}}"#
            )]),
            ["postgres", "mysql"]
        );
    }

    #[test]
    fn unknown_projects_are_not_guessed() {
        let dir = project(&[("README.md", "hi")]);
        assert_eq!(detect(&dir), None);
        fs::remove_dir_all(dir).ok();
    }
}
