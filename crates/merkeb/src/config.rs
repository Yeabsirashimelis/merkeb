use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use shared::ReleaseConfig;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const CONFIG_FILE: &str = "merkeb.toml";

/// The contents of `merkeb.toml`. Scalar fields come first so the file
/// serializes with `[env]` at the end, as TOML requires.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
pub struct MerkebConfig {
    pub name: String,
    /// Language to install on the server before building: `node@22`,
    /// `python@3.12, node@22`, or `system` to use what the server has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// Command that installs dependencies, e.g. `npm ci`. It is skipped on
    /// a deploy that changed none of the files it reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<String>,
    /// Command run once on the server after each upload, e.g. `npm run build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    /// Command run after the build and before the app starts, on every
    /// deploy: database migrations and the like.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    /// Command that starts the app. It must listen on `$PORT`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// Directory of files to serve instead of running a command, for sites
    /// that are only files once built: `dist`, or `.` for the project itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#static: Option<String>,
    /// A Dockerfile in the project. The server builds it and runs the app
    /// as a container, in place of `runtime`, `install`, `build` and
    /// `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    /// Port the app listens on. Leave it out and the server picks a free
    /// one and passes it to the app as `$PORT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<i64>,
    /// Server the app was first deployed to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Other servers the app runs on as well. Requests come in at the
    /// first server, which shares them out between itself and these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_on: Vec<String>,
    /// The time zone the schedules of the jobs are read in, by its name
    /// in the tz database: `Africa/Addis_Ababa`. UTC without one. A job
    /// may name another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    /// HTTP path that answers 2xx when the app is healthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    /// Seconds to wait for a graceful stop before killing the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_timeout: Option<i64>,
    /// Seconds a new release gets to start listening. 120 when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_timeout: Option<i64>,
    /// Most memory the app may use, in megabytes. Unlimited when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<i64>,
    /// `true` for a background worker that listens on no port.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worker: bool,
    /// Files and directories the app writes that must outlive a deploy:
    /// `["uploads", "db.sqlite3"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub persist: Vec<String>,
    /// Set by the first deploy. Ties this directory to an app on the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Uuid>,
    /// The other services of the project, when this app is in the root of
    /// one: the directories below it that are apps of their own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub services: Option<Vec<String>>,
    /// `postgres`, `mysql`, `mongodb` or `redis` gives the app a database of that kind
    /// on its server, created by the first deploy, with its address in
    /// `DATABASE_URL` (`REDIS_URL` for Redis). A list gives it one of each
    /// kind named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<Wanted>,
    /// Paths of this app's address that another service of the project
    /// answers: `"/api" = "backend"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mounts: Option<BTreeMap<String, MountTo>>,
    /// Environment variables. `${url}` stands for this app's address and
    /// `${service.url}` for that of another service of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
    /// Commands the server runs on a schedule, in the app's directory and
    /// with its environment: `[jobs.cleanup]` with a `schedule` of five
    /// cron fields in UTC and a `command`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<BTreeMap<String, JobConfig>>,
}

/// One scheduled job of `merkeb.toml`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JobConfig {
    /// When it runs: `0 3 * * *` is every day at 03:00, in UTC unless
    /// a `timezone` is named here or for the app.
    pub schedule: String,
    /// The time zone this job's schedule is read in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub command: String,
    /// Seconds after which a run is stopped. An hour when left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<i64>,
}

/// What answers a path of an app's address: `"/api" = "backend"`, or
/// `"/api" = { service = "backend", strip = true }` to pass `/api/users`
/// on as `/users`.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum MountTo {
    Service(String),
    Detailed {
        service: String,
        #[serde(default)]
        strip: bool,
    },
}

impl MountTo {
    pub fn new(service: &str, strip: bool) -> Self {
        if strip {
            MountTo::Detailed {
                service: service.to_string(),
                strip,
            }
        } else {
            MountTo::Service(service.to_string())
        }
    }

    pub fn service(&self) -> &str {
        match self {
            MountTo::Service(service) | MountTo::Detailed { service, .. } => service,
        }
    }

    pub fn strip(&self) -> bool {
        matches!(self, MountTo::Detailed { strip: true, .. })
    }
}

/// The kinds of database an app asks for: one, or a list of them.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq)]
#[serde(untagged)]
pub enum Wanted {
    One(String),
    Several(Vec<String>),
}

impl Wanted {
    /// What to write for these kinds: nothing for none, a word for one.
    pub fn of(engines: &[&str]) -> Option<Self> {
        match engines {
            [] => None,
            [one] => Some(Self::One(one.to_string())),
            several => Some(Self::Several(
                several.iter().map(|engine| engine.to_string()).collect(),
            )),
        }
    }

    /// The kinds asked for, each once, the one `DATABASE_URL` speaks of
    /// first. Says what is wrong with what was written otherwise.
    pub fn engines(&self) -> Result<Vec<&'static str>, String> {
        use shared::database;
        let words: Vec<&str> = match self {
            Self::One(word) => vec![word.as_str()],
            Self::Several(words) => words.iter().map(String::as_str).collect(),
        };
        if words.is_empty() {
            return Err(
                "is an empty list. Remove it, or name a kind: \"postgres\", \"mysql\", \"mongodb\" or \"redis\""
                    .to_string(),
            );
        }
        let mut engines = Vec::new();
        for word in words {
            let engine = database::engine_named(word).ok_or_else(|| {
                format!(
                    "names '{word}', which is not a kind of database merkeb makes. It makes: {}",
                    database::ENGINES.join(", ")
                )
            })?;
            if engines.contains(&engine) {
                return Err(format!(
                    "names {} twice. An app gets one database of each kind",
                    database::engine_title(engine)
                ));
            }
            engines.push(engine);
        }
        engines.sort_by_key(|engine| database::rank(engine));
        Ok(engines)
    }
}

impl MerkebConfig {
    /// The kinds of database the app asks for.
    pub fn engines(&self) -> Vec<&'static str> {
        self.database
            .as_ref()
            .and_then(|wanted| wanted.engines().ok())
            .unwrap_or_default()
    }

    /// What the server needs to build and run this project.
    pub fn release_config(&self) -> ReleaseConfig {
        ReleaseConfig {
            command: self.command.clone(),
            build: self.build.clone().filter(|b| !b.trim().is_empty()),
            // 0 asks the server to choose.
            port: self.port.unwrap_or(0),
            env: self.env.clone().unwrap_or_default(),
            health_path: self.health_path.clone(),
            stop_timeout: self.stop_timeout,
            runtime: self.runtime.clone().filter(|r| !r.trim().is_empty()),
            release_command: self.release.clone().filter(|r| !r.trim().is_empty()),
            static_dir: self.r#static.clone().filter(|s| !s.trim().is_empty()),
            install: self.install.clone().filter(|i| !i.trim().is_empty()),
            persist: self.persist.clone(),
            memory: self.memory,
            start_timeout: self.start_timeout,
            worker: self.worker,
            // The server decides: it knows whether it chose the port.
            flexible_port: false,
            // Worked out when the files are packed.
            source: None,
            jobs: self.job_specs(),
            dockerfile: self.dockerfile.clone().filter(|d| !d.trim().is_empty()),
        }
    }

    fn job_specs(&self) -> Vec<shared::JobSpec> {
        self.jobs
            .iter()
            .flatten()
            .map(|(name, job)| shared::JobSpec {
                name: name.clone(),
                schedule: job.schedule.trim().to_string(),
                command: job.command.clone(),
                timeout: job.timeout,
                timezone: job
                    .timezone
                    .clone()
                    .or_else(|| self.timezone.clone())
                    .map(|zone| zone.trim().to_string())
                    .filter(|zone| !zone.is_empty()),
            })
            .collect()
    }

    /// The app id, or an error telling the user to deploy first.
    pub fn require_id(&self) -> Result<Uuid> {
        self.id
            .context("This project has not been deployed yet. Run `merkeb deploy` first.")
    }
}

pub fn config_exists() -> bool {
    Path::new(CONFIG_FILE).exists()
}

/// Load `merkeb.toml` from the current directory.
pub fn load_config() -> Result<MerkebConfig> {
    if !config_exists() {
        bail!("No {CONFIG_FILE} in this directory. Run `merkeb deploy` to create one and deploy.");
    }
    load_config_in(Path::new("."))
}

/// Load the `merkeb.toml` of the app in `dir`.
pub fn load_config_in(dir: &Path) -> Result<MerkebConfig> {
    let path = dir.join(CONFIG_FILE);
    let content =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    if let Ok(Some(project)) = crate::project::load(dir)
        && !project.root_app
    {
        bail!(
            "This is a project with several services ({}). Run this command inside the directory of one of them; only `merkeb deploy` works on all of them at once.",
            project.services.join(", ")
        );
    }
    as_preview(dir, parse_config(&content)?)
}

/// Every setting an app's `merkeb.toml` can hold.
const SETTINGS: &[&str] = &[
    "name",
    "runtime",
    "install",
    "build",
    "release",
    "command",
    "static",
    "dockerfile",
    "port",
    "server",
    "also_on",
    "timezone",
    "health_path",
    "stop_timeout",
    "start_timeout",
    "memory",
    "worker",
    "persist",
    "id",
    "services",
    "database",
    "mounts",
    "env",
    "jobs",
];

/// How many single-character changes turn `a` into `b`.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = (previous + usize::from(x != y))
                .min(row[j] + 1)
                .min(current + 1);
            previous = current;
        }
    }
    row[b.len()]
}

/// A setting that is not one of merkeb's is a mistake to report: accepted
/// in silence, a misspelt `comand` or `prot` would simply not apply.
fn check_settings(content: &str) -> Result<()> {
    let table: toml::Table = content
        .parse()
        .with_context(|| format!("{CONFIG_FILE} is not valid"))?;
    for key in table.keys() {
        if SETTINGS.contains(&key.as_str()) {
            continue;
        }
        let near = SETTINGS
            .iter()
            .map(|known| (distance(&key.to_lowercase(), known), *known))
            .filter(|(far, _)| *far <= 2)
            .min();
        match near {
            Some((_, known)) => bail!(
                "{CONFIG_FILE} has a setting `{key}`, which merkeb does not know. Did you mean `{known}`?"
            ),
            None => bail!(
                "{CONFIG_FILE} has a setting `{key}`, which merkeb does not know. The settings are: {}.",
                SETTINGS.join(", ")
            ),
        }
    }
    Ok(())
}

pub fn parse_config(content: &str) -> Result<MerkebConfig> {
    check_settings(content)?;
    let config: MerkebConfig =
        toml::from_str(content).with_context(|| format!("{CONFIG_FILE} is not valid"))?;
    if config.name.trim().is_empty() {
        bail!("`name` in {CONFIG_FILE} cannot be empty");
    }
    if let Err(reason) = shared::schedule::zone(config.timezone.as_deref()) {
        bail!("{CONFIG_FILE}: `timezone`: {reason}");
    }
    for (name, job) in config.jobs.iter().flatten() {
        if !shared::job_name_ok(name) {
            bail!(
                "{CONFIG_FILE}: `{name}` cannot be the name of a job. Use lowercase letters, digits, - and _, at most 40, starting with a letter or a digit."
            );
        }
        if job.command.trim().is_empty() {
            bail!("{CONFIG_FILE}: the job `{name}` has an empty `command`");
        }
        if let Err(reason) = shared::schedule::Schedule::parse(&job.schedule) {
            bail!("{CONFIG_FILE}: the `schedule` of the job `{name}` is not one: {reason}");
        }
        if let Err(reason) = shared::schedule::zone(job.timezone.as_deref()) {
            bail!("{CONFIG_FILE}: the `timezone` of the job `{name}`: {reason}");
        }
        if let Some(timeout) = job.timeout
            && !(1..=86_400).contains(&timeout)
        {
            bail!(
                "{CONFIG_FILE}: the `timeout` of the job `{name}` is in seconds, from 1 to 86400 (a day)"
            );
        }
    }
    let serves_files = config
        .r#static
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let contained = config
        .dockerfile
        .as_deref()
        .map(str::trim)
        .filter(|file| !file.is_empty());
    if let Some(dockerfile) = contained {
        if !shared::inside_project(dockerfile) {
            bail!(
                "`dockerfile` in {CONFIG_FILE} must be a file inside the project, such as \"Dockerfile\""
            );
        }
        let given = |value: &Option<String>| value.as_deref().is_some_and(|v| !v.trim().is_empty());
        for (name, value) in [
            ("static", &config.r#static),
            ("runtime", &config.runtime),
            ("install", &config.install),
            ("build", &config.build),
        ] {
            if given(value) {
                bail!(
                    "{CONFIG_FILE} has both `dockerfile` and `{name}`. Keep one of them: the Dockerfile says how the app is built."
                );
            }
        }
        if let Some(path) = config
            .persist
            .iter()
            .find(|path| !shared::container_path_ok(path))
        {
            bail!(
                "`persist` in {CONFIG_FILE} has '{path}'. With a Dockerfile it lists directories inside the container, written in full, such as \"/app/uploads\"."
            );
        }
    }
    if config.command.trim().is_empty() && !serves_files && contained.is_none() {
        bail!(
            "{CONFIG_FILE} needs `command` (how to start the app), `static` (a directory of files to serve) or `dockerfile` (a Dockerfile to build and run)"
        );
    }
    if !config.command.trim().is_empty() && serves_files {
        bail!("{CONFIG_FILE} has both `command` and `static`. Keep one of them.");
    }
    if let Some(runtime) = &config.runtime
        && let Err(reason) = shared::runtime::parse(runtime)
    {
        bail!("`runtime` in {CONFIG_FILE}: {reason}");
    }
    if let Some(wanted) = &config.database
        && let Err(reason) = wanted.engines()
    {
        bail!("`database` in {CONFIG_FILE} {reason}.");
    }
    Ok(config)
}

pub fn save_config(config: &MerkebConfig) -> Result<()> {
    save_config_in(Path::new("."), config)
}

/// What a value says, whatever way it is written.
fn plain(value: &toml_edit::Value) -> String {
    use toml_edit::Value;
    match value {
        Value::String(text) => format!("s:{}", text.value()),
        Value::Integer(number) => format!("i:{}", number.value()),
        Value::Float(number) => format!("f:{}", number.value()),
        Value::Boolean(flag) => format!("b:{}", flag.value()),
        Value::Datetime(time) => format!("d:{}", time.value()),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(plain).collect::<Vec<_>>().join(",")
        ),
        Value::InlineTable(table) => format!(
            "{{{}}}",
            table
                .iter()
                .map(|(key, value)| format!("{key}={}", plain(value)))
                .collect::<Vec<_>>()
                .join(",")
        ),
    }
}

/// Make `old` say what `new` says, touching only what differs: settings
/// that did not change keep their place, their spelling and their comments.
fn bring_up_to_date(old: &mut toml_edit::Table, new: &toml_edit::Table) {
    use toml_edit::Item;
    let gone: Vec<String> = old
        .iter()
        .map(|(key, _)| key.to_string())
        .filter(|key| !new.contains_key(key))
        .collect();
    for key in gone {
        old.remove(&key);
    }
    for (key, wanted) in new.iter() {
        match (old.get_mut(key), wanted) {
            (Some(Item::Table(existing)), Item::Table(wanted)) => {
                bring_up_to_date(existing, wanted)
            }
            (Some(Item::Value(existing)), Item::Value(wanted)) => {
                if plain(existing) != plain(wanted) {
                    // The new value, where the old one stood: a comment at
                    // the end of the line stays.
                    let mut value = wanted.clone();
                    *value.decor_mut() = existing.decor().clone();
                    *existing = value;
                }
            }
            _ => {
                old.insert(key, wanted.clone());
            }
        }
    }
}

/// The text of `merkeb.toml` for `config`. When there is a file already,
/// it is that file with only the changed settings rewritten.
fn updated_text(existing: Option<&str>, config: &MerkebConfig) -> Result<String> {
    let fresh = toml::to_string_pretty(config).context("Failed to serialize merkeb.toml")?;
    let merged = existing.and_then(|existing| {
        let mut document: toml_edit::DocumentMut = existing.parse().ok()?;
        let wanted: toml_edit::DocumentMut = fresh.parse().ok()?;
        bring_up_to_date(document.as_table_mut(), wanted.as_table());
        let text = document.to_string();
        // Never write a file that no longer says what was meant.
        (parse_config(&text).ok()? == *config).then_some(text)
    });
    Ok(merged.unwrap_or(fresh))
}

pub fn save_config_in(dir: &Path, config: &MerkebConfig) -> Result<()> {
    if keep_for_preview(dir, config) {
        return Ok(());
    }
    let path = dir.join(CONFIG_FILE);
    let existing = fs::read_to_string(&path).ok();
    let content = updated_text(existing.as_deref(), config)?;
    // Written beside the file and moved over it, so that an interruption
    // cannot leave half a file.
    let partial = dir.join(format!("{CONFIG_FILE}.part"));
    fs::write(&partial, content)
        .and_then(|()| fs::rename(&partial, &path))
        .with_context(|| format!("Failed to write {}", path.display()))
}

// ── Previews ───────────────────────────────────────────────────────────────

/// A deploy as a preview: the project's `merkeb.toml` files name the apps
/// the previews are of, and are read as if they named the previews. What
/// would be written to them is kept here instead, so the files stay as
/// they are.
struct Preview {
    label: String,
    /// The preview that exists already, by the app it is of.
    existing: BTreeMap<Uuid, Uuid>,
    /// The app each directory's file names.
    parents: BTreeMap<PathBuf, Uuid>,
    /// What was "saved" for a directory.
    saved: BTreeMap<PathBuf, MerkebConfig>,
}

static PREVIEW: std::sync::Mutex<Option<Preview>> = std::sync::Mutex::new(None);

fn place(dir: &Path) -> PathBuf {
    fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

/// From here on this run deploys the preview `label`. `existing` are the
/// previews of that name there are, by the app each is of.
pub fn start_preview(label: &str, existing: BTreeMap<Uuid, Uuid>) {
    *PREVIEW.lock().unwrap() = Some(Preview {
        label: label.to_string(),
        existing,
        parents: BTreeMap::new(),
        saved: BTreeMap::new(),
    });
}

/// The preview this run deploys, if it deploys one.
pub fn preview_label() -> Option<String> {
    PREVIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|preview| preview.label.clone())
}

/// The app that the `merkeb.toml` in `dir` names, in a run that deploys
/// a preview of it.
pub fn preview_parent(dir: &Path) -> Option<Uuid> {
    PREVIEW
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|preview| preview.parents.get(&place(dir)).copied())
}

/// The apps this run deploys previews of.
pub fn preview_parents() -> Vec<Uuid> {
    PREVIEW
        .lock()
        .unwrap()
        .as_ref()
        .map(|preview| preview.parents.values().copied().collect())
        .unwrap_or_default()
}

/// What `config`, as it is in the file in `dir`, says in a run that
/// deploys a preview.
fn as_preview(dir: &Path, mut config: MerkebConfig) -> Result<MerkebConfig> {
    let mut preview = PREVIEW.lock().unwrap();
    let Some(preview) = preview.as_mut() else {
        return Ok(config);
    };
    let place = place(dir);
    if let Some(saved) = preview.saved.get(&place) {
        return Ok(saved.clone());
    }
    let Some(parent) = config.id else {
        bail!(
            "'{}' has not been deployed yet, and a preview is of an app that is there. Run `merkeb deploy` once, and commit {CONFIG_FILE} with the `id` it was given.",
            config.name
        );
    };
    config.name = shared::preview_name(&config.name, &preview.label);
    config.id = preview.existing.get(&parent).copied();
    preview.parents.insert(place, parent);
    Ok(config)
}

/// Keep what would be written to the file in `dir`, in a run that
/// deploys a preview. Says whether it was kept.
fn keep_for_preview(dir: &Path, config: &MerkebConfig) -> bool {
    match PREVIEW.lock().unwrap().as_mut() {
        Some(preview) => {
            preview.saved.insert(place(dir), config.clone());
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minimal_file_gets_defaults() {
        let config = parse_config("name = \"web\"\ncommand = \"node server.js\"\n").unwrap();
        assert_eq!(config.release_config().port, 0);
        assert!(config.id.is_none());

        let release = config.release_config();
        assert_eq!(release.command, "node server.js");
        assert_eq!(release.build, None);
        assert!(release.env.is_empty());
    }

    #[test]
    fn full_file_round_trips_with_env_last() {
        let source = r#"
name = "web"
runtime = "node"
command = "npm start"
build = "npm install"
port = 4000
health_path = "/healthz"
id = "7f2c1e9a-4b4e-4b0e-9a55-6f0b1d2c3e4f"

[env]
B_KEY = "two"
A_KEY = "one"
"#;
        let config = parse_config(source).unwrap();
        assert_eq!(config.release_config().port, 4000);
        assert_eq!(config.release_config().env["A_KEY"], "one");

        let written = toml::to_string_pretty(&config).unwrap();
        assert_eq!(parse_config(&written).unwrap(), config);
        assert!(written.find("id =").unwrap() < written.find("[env]").unwrap());
    }

    #[test]
    fn a_misspelt_setting_is_reported() {
        let error = parse_config("name = \"web\"\ncomand = \"node server.js\"\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`comand`") && error.contains("`command`"),
            "{error}"
        );

        let error = parse_config("name = \"web\"\ncommand = \"x\"\nreplicas = 3\n")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("`replicas`") && error.contains("The settings are"),
            "{error}"
        );
    }

    #[test]
    fn jobs_run_in_the_time_zone_of_the_app_unless_they_name_their_own() {
        let config = parse_config(
            "name = \"web\"\ncommand = \"node server.js\"\ntimezone = \"Africa/Addis_Ababa\"\n\n[jobs.report]\nschedule = \"0 9 * * *\"\ncommand = \"x\"\n\n[jobs.berlin]\nschedule = \"0 9 * * *\"\ntimezone = \"Europe/Berlin\"\ncommand = \"x\"\n",
        )
        .unwrap();
        let jobs = config.release_config().jobs;
        let zone = |name: &str| {
            jobs.iter()
                .find(|job| job.name == name)
                .unwrap()
                .timezone
                .clone()
        };
        assert_eq!(zone("report").as_deref(), Some("Africa/Addis_Ababa"));
        assert_eq!(zone("berlin").as_deref(), Some("Europe/Berlin"));
        // Without either, none is sent: UTC.
        let config = parse_config(
            "name = \"web\"\ncommand = \"x\"\n\n[jobs.a]\nschedule = \"0 9 * * *\"\ncommand = \"x\"\n",
        )
        .unwrap();
        assert_eq!(config.release_config().jobs[0].timezone, None);

        let refused = |more: &str| {
            format!(
                "{:#}",
                parse_config(&format!("name = \"web\"\ncommand = \"x\"\n\n{more}\n")).unwrap_err()
            )
        };
        let said = refused("timezone = \"Addis\"");
        assert!(
            said.contains("`timezone`: `Addis` is not a time zone"),
            "{said}"
        );
        let said = refused(
            "[jobs.a]\nschedule = \"0 3 * * *\"\ntimezone = \"Mars/Base\"\ncommand = \"x\"",
        );
        assert!(
            said.contains("the `timezone` of the job `a`: `Mars/Base` is not a time zone"),
            "{said}"
        );
    }

    #[test]
    fn jobs_are_read_and_checked() {
        let config = parse_config(
            "name = \"web\"\ncommand = \"node server.js\"\n\n[jobs.cleanup]\nschedule = \" 0 3 * * * \"\ncommand = \"node cleanup.js\"\n\n[jobs.mail]\nschedule = \"@hourly\"\ncommand = \"node mail.js\"\ntimeout = 120\n",
        )
        .unwrap();
        let jobs = config.release_config().jobs;
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].name, "cleanup");
        assert_eq!(jobs[0].schedule, "0 3 * * *");
        assert_eq!(jobs[0].command, "node cleanup.js");
        assert_eq!(jobs[0].timeout, None);
        assert_eq!(jobs[1].name, "mail");
        assert_eq!(jobs[1].timeout, Some(120));
        // No jobs: none are sent.
        let plain = parse_config("name = \"web\"\ncommand = \"x\"\n").unwrap();
        assert!(plain.release_config().jobs.is_empty());

        let refused = |job: &str| {
            format!(
                "{:#}",
                parse_config(&format!("name = \"web\"\ncommand = \"x\"\n\n{job}\n")).unwrap_err()
            )
        };
        let said = refused("[jobs.cleanup]\nschedule = \"every night\"\ncommand = \"x\"");
        assert!(
            said.contains("the `schedule` of the job `cleanup` is not one")
                && said.contains("five parts"),
            "{said}"
        );
        let said = refused("[jobs.\"Clean Up\"]\nschedule = \"0 3 * * *\"\ncommand = \"x\"");
        assert!(said.contains("cannot be the name of a job"), "{said}");
        let said = refused("[jobs.a]\nschedule = \"0 3 * * *\"\ncommand = \" \"");
        assert!(said.contains("empty `command`"), "{said}");
        let said = refused("[jobs.a]\nschedule = \"0 3 * * *\"\ncommand = \"x\"\ntimeout = 0");
        assert!(said.contains("`timeout` of the job `a`"), "{said}");
        // A misspelt setting of a job is said, not ignored.
        let said = refused("[jobs.a]\nshedule = \"0 3 * * *\"\ncommand = \"x\"");
        assert!(said.contains("shedule"), "{said}");
        let said = refused("[jobs.a]\ncommand = \"x\"");
        assert!(said.contains("schedule"), "{said}");
    }

    #[test]
    fn saving_keeps_the_jobs_and_what_is_written_about_them() {
        let source = "name = \"web\"\ncommand = \"node server.js\"\n\n# Every night.\n[jobs.cleanup]\nschedule = \"0 3 * * *\"   # 03:00 UTC\ncommand = \"node cleanup.js\"\n\n[env]\nA = \"b\"\n";
        let mut config = parse_config(source).unwrap();
        config.id = Some("7f2c1e9a-4b4e-4b0e-9a55-6f0b1d2c3e4f".parse().unwrap());
        config.server = Some("main".to_string());
        let written = updated_text(Some(source), &config).unwrap();
        assert_eq!(parse_config(&written).unwrap(), config);
        for kept in [
            "# Every night.",
            "[jobs.cleanup]",
            "schedule = \"0 3 * * *\"   # 03:00 UTC",
            "[env]",
        ] {
            assert!(written.contains(kept), "lost {kept:?} in:\n{written}");
        }
        // A file written from nothing holds them too.
        let fresh = updated_text(None, &config).unwrap();
        assert_eq!(parse_config(&fresh).unwrap(), config);
    }

    #[test]
    fn a_dockerfile_stands_in_for_the_command_and_the_build() {
        let config = parse_config(
            "name = \"box\"\ndockerfile = \"docker/Dockerfile\"\npersist = [\"/data\"]\n",
        )
        .unwrap();
        let release = config.release_config();
        assert_eq!(release.dockerfile.as_deref(), Some("docker/Dockerfile"));
        assert_eq!(release.contained(), Some("docker/Dockerfile"));
        assert!(release.command.is_empty());
        // A command of one's own is run in place of what the image starts.
        assert!(
            parse_config("name = \"box\"\ndockerfile = \"Dockerfile\"\ncommand = \"run\"\n")
                .is_ok()
        );

        let refused = |text: &str| parse_config(text).unwrap_err().to_string();
        for setting in [
            "build = \"make\"",
            "runtime = \"node\"",
            "install = \"npm ci\"",
            "static = \"dist\"",
        ] {
            let said = refused(&format!(
                "name = \"box\"\ndockerfile = \"Dockerfile\"\n{setting}\n"
            ));
            assert!(said.contains("has both `dockerfile` and"), "{said}");
        }
        for file in ["/etc/passwd", "../Dockerfile", "a b$c", "-f"] {
            let said = refused(&format!("name = \"box\"\ndockerfile = \"{file}\"\n"));
            assert!(said.contains("must be a file inside the project"), "{said}");
        }
        let said =
            refused("name = \"box\"\ndockerfile = \"Dockerfile\"\npersist = [\"uploads\"]\n");
        assert!(said.contains("directories inside the container"), "{said}");
        // Without one, nothing says how to start the app.
        assert!(refused("name = \"box\"\n").contains("`dockerfile`"));
    }

    #[test]
    fn every_setting_the_file_can_hold_is_known() {
        let full = MerkebConfig {
            name: "web".to_string(),
            runtime: Some("node".to_string()),
            install: Some("npm ci".to_string()),
            build: Some("npm run build".to_string()),
            release: Some("npm run migrate".to_string()),
            command: "npm start".to_string(),
            r#static: Some("dist".to_string()),
            dockerfile: Some("Dockerfile".to_string()),
            port: Some(3000),
            server: Some("main".to_string()),
            also_on: vec!["second".to_string()],
            timezone: Some("Africa/Addis_Ababa".to_string()),
            health_path: Some("/".to_string()),
            stop_timeout: Some(10),
            start_timeout: Some(60),
            memory: Some(256),
            worker: true,
            persist: vec!["uploads".to_string()],
            id: Some(Uuid::new_v4()),
            services: Some(vec!["web".to_string()]),
            database: Some(Wanted::One("postgres".to_string())),
            mounts: Some(BTreeMap::from([
                ("/api".to_string(), MountTo::new("api", false)),
                ("/files".to_string(), MountTo::new("files", true)),
            ])),
            env: Some(BTreeMap::from([("A".to_string(), "b".to_string())])),
            jobs: Some(BTreeMap::from([(
                "cleanup".to_string(),
                JobConfig {
                    schedule: "0 3 * * *".to_string(),
                    command: "node cleanup.js".to_string(),
                    timeout: Some(60),
                    timezone: None,
                },
            )])),
        };
        let written: toml::Table = toml::to_string_pretty(&full).unwrap().parse().unwrap();
        let mut keys: Vec<&str> = written.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut known = SETTINGS.to_vec();
        known.sort_unstable();
        assert_eq!(keys, known);
    }

    #[test]
    fn saving_keeps_comments_and_what_did_not_change() {
        let source = "# My shop's API.\nname = \"web\"   # shown in `merkeb apps`\n\n# Listens on $PORT.\ncommand = 'node server.js'\nbuild = \"npm run build\"\n\n[env]\n# Where mail goes.\nSMTP_HOST = \"smtp.example.com\"\n";
        let mut config = parse_config(source).unwrap();

        // The first deploy records the app and its server.
        config.id = Some("7f2c1e9a-4b4e-4b0e-9a55-6f0b1d2c3e4f".parse().unwrap());
        config.server = Some("main".to_string());
        config.build = None;
        config
            .env
            .as_mut()
            .unwrap()
            .insert("API_URL".to_string(), "${url}/api".to_string());
        let written = updated_text(Some(source), &config).unwrap();

        assert_eq!(parse_config(&written).unwrap(), config);
        for kept in [
            "# My shop's API.",
            "# shown in `merkeb apps`",
            "# Listens on $PORT.",
            "command = 'node server.js'",
            "# Where mail goes.",
        ] {
            assert!(written.contains(kept), "lost {kept:?} in:\n{written}");
        }
        assert!(!written.contains("npm run build"));
        // Saving again changes nothing.
        assert_eq!(updated_text(Some(&written), &config).unwrap(), written);
    }

    #[test]
    fn empty_command_is_rejected() {
        assert!(parse_config("name = \"web\"\ncommand = \"\"\n").is_err());
        assert!(parse_config("name = \"\"\ncommand = \"x\"\n").is_err());
        assert!(parse_config("command = \"x\"\n").is_err());
    }

    #[test]
    fn an_app_asks_for_one_database_or_one_of_each_kind() {
        let with = |line: &str| parse_config(&format!("name = \"web\"\ncommand = \"x\"\n{line}\n"));
        assert_eq!(with("").unwrap().engines(), Vec::<&str>::new());
        assert_eq!(
            with("database = \"postgres\"").unwrap().engines(),
            ["postgres"]
        );
        assert_eq!(with("database = \"mysql\"").unwrap().engines(), ["mysql"]);
        // The names people use for them.
        assert_eq!(with("database = \"MariaDB\"").unwrap().engines(), ["mysql"]);
        assert_eq!(
            with("database = \"postgresql\"").unwrap().engines(),
            ["postgres"]
        );
        // Several: the one DATABASE_URL names first, however they are written.
        assert_eq!(
            with("database = [\"mysql\", \"postgres\"]")
                .unwrap()
                .engines(),
            ["postgres", "mysql"]
        );
        assert_eq!(with("database = [\"mysql\"]").unwrap().engines(), ["mysql"]);
        assert_eq!(with("database = \"redis\"").unwrap().engines(), ["redis"]);
        assert_eq!(
            with("database = [\"valkey\", \"postgres\"]")
                .unwrap()
                .engines(),
            ["postgres", "redis"]
        );

        let refused = |line: &str| with(line).unwrap_err().to_string();
        assert!(
            refused("database = \"oracle\"")
                .contains("'oracle', which is not a kind of database merkeb makes")
        );
        assert!(refused("database = [\"postgres\", \"pg\"]").contains("names PostgreSQL twice"));
        assert!(refused("database = []").contains("is an empty list"));
        assert!(with("database = 5").is_err());

        // What `merkeb init` writes is read back as it was meant.
        assert_eq!(Wanted::of(&[]), None);
        assert_eq!(
            Wanted::of(&["mysql"]),
            Some(Wanted::One("mysql".to_string()))
        );
        let mut config = with("").unwrap();
        config.database = Wanted::of(&["postgres", "mysql"]);
        let written = toml::to_string(&config).unwrap();
        assert!(
            written.contains("database = [\"postgres\", \"mysql\"]"),
            "{written}"
        );
        assert_eq!(
            parse_config(&written).unwrap().engines(),
            ["postgres", "mysql"]
        );
        config.database = Wanted::of(&["mysql"]);
        assert!(
            toml::to_string(&config)
                .unwrap()
                .contains("database = \"mysql\"")
        );
    }

    #[test]
    fn blank_build_is_treated_as_none() {
        let config = parse_config("name = \"web\"\ncommand = \"x\"\nbuild = \"  \"\n").unwrap();
        assert_eq!(config.release_config().build, None);
    }
}
