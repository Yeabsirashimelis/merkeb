use crate::client::ServerClient;
use crate::containers::{self, Engine, Run, Variables};
use crate::launch::{Job, Launcher, Running};
use crate::logs::LogSink;
use crate::runtime::Runtimes;
use crate::sandbox::{self, Identity};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shared::{AppSpec, PORT_ENV};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use uuid::Uuid;

/// Written into a release directory once it is unpacked and built.
/// How long a release waits for the copy of its database.
const BACKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);
const READY_MARKER: &str = ".merkeb-ready";
/// Lists the installed runtimes a release needs, one folder a line, so
/// that the ones no release needs can be told and removed.
const RUNTIMES_MARKER: &str = ".merkeb-runtimes";
/// Holds the fingerprint of what the installed dependencies were made from.
const DEPS_MARKER: &str = ".merkeb-deps";
/// The file-server configuration written into a static site's release.
const STATIC_CONFIG: &str = ".merkeb-static.caddy";
/// Old release directories kept per app besides the ones in use.
const KEEP_OLD_RELEASES: usize = 2;
/// Tries at downloading a release before the deploy fails.
const DOWNLOAD_TRIES: u32 = 4;
/// Longest a single build step may take.
const STEP_LIMIT: Duration = Duration::from_secs(60 * 60);
/// Where the app finds its kept files.
const DATA_ENV: &str = "MERKEB_DATA_DIR";

/// Directories dependencies are installed into. They are reused by the next
/// release when nothing they were made from changed.
const DEPENDENCY_DIRS: &[&str] = &["node_modules", ".venv", "venv", "vendor", ".merkeb-tools"];
/// Build caches. They only make a build faster, so they always carry over.
const CACHE_DIRS: &[&str] = &[
    ".next/cache",
    "target",
    ".turbo",
    ".parcel-cache",
    ".gradle",
];
/// Files that decide which dependencies get installed.
const DEPENDENCY_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "bun.lock",
    "bun.lockb",
    "requirements.txt",
    "pyproject.toml",
    "poetry.lock",
    "uv.lock",
    "Pipfile",
    "Pipfile.lock",
    "go.mod",
    "go.sum",
    "Cargo.toml",
    "Cargo.lock",
    "Gemfile.lock",
    "composer.lock",
];

/// Manages what is stored for each app on this machine:
///
/// ```text
/// <data>/apps/<app id>/releases/<release id>/   the code, built
///                      data/                    files kept across releases
///                      home/                    the app user's home: caches
///                      run/                     what the agent starts
///                      state.json               what is running right now
/// ```
pub struct Releases {
    root: PathBuf,
    client: Option<ServerClient>,
    logs: LogSink,
    runtimes: Runtimes,
    launcher: Launcher,
}

/// What was serving an app when the agent last looked. With it the agent
/// finds a running app again after a restart, and knows which release to
/// fall back to when a new one does not come up.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Saved {
    pub spec: AppSpec,
    pub port: i64,
    pub unit: Option<String>,
}

impl Saved {
    /// As it is written to the disk: without the logins at registries,
    /// which only a build needs. What runs was built already.
    fn remembered(&self) -> serde_json::Result<Vec<u8>> {
        let mut kept = self.clone();
        kept.spec.registries.clear();
        serde_json::to_vec(&kept)
    }
}

impl Releases {
    pub fn new(
        root: PathBuf,
        client: Option<ServerClient>,
        logs: LogSink,
        launcher: Launcher,
    ) -> Self {
        let runtimes = Runtimes::new(&root, logs.clone());
        Self {
            root,
            client,
            logs,
            runtimes,
            launcher,
        }
    }

    pub fn launcher(&self) -> &Launcher {
        &self.launcher
    }

    fn app_dir(&self, app_id: Uuid) -> PathBuf {
        self.root.join("apps").join(app_id.to_string())
    }

    pub fn release_dir(&self, app_id: Uuid, release_id: Uuid) -> PathBuf {
        self.app_dir(app_id)
            .join("releases")
            .join(release_id.to_string())
    }

    fn data_dir(&self, app_id: Uuid) -> PathBuf {
        self.app_dir(app_id).join("data")
    }

    fn home_dir(&self, app_id: Uuid) -> PathBuf {
        self.app_dir(app_id).join("home")
    }

    /// Where the runs of an app's jobs are noted until they are reported.
    pub fn jobs_dir(&self, app_id: Uuid) -> PathBuf {
        self.app_dir(app_id).join("jobs")
    }

    fn run_dir(&self, app_id: Uuid) -> PathBuf {
        self.app_dir(app_id).join("run")
    }

    /// Whether a release is unpacked and built.
    pub fn is_ready(&self, app_id: Uuid, release_id: Uuid) -> bool {
        self.release_dir(app_id, release_id)
            .join(READY_MARKER)
            .exists()
    }

    /// Create the app's directories and, on a server, its user. Returns the
    /// user its commands run as.
    async fn settle(&self, app_id: Uuid) -> Result<Option<Identity>> {
        let app_dir = self.app_dir(app_id);
        for dir in [
            app_dir.join("releases"),
            self.data_dir(app_id),
            self.home_dir(app_id),
            self.run_dir(app_id),
        ] {
            tokio::fs::create_dir_all(&dir)
                .await
                .with_context(|| format!("Failed to create {}", dir.display()))?;
        }
        if !self.launcher.isolates() {
            return Ok(None);
        }
        let user = sandbox::ensure_user(app_id, &self.home_dir(app_id)).await?;
        let owner = user.clone();
        let dirs = (
            self.root.clone(),
            app_dir,
            self.data_dir(app_id),
            self.home_dir(app_id),
            self.run_dir(app_id),
        );
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let (root, app_dir, data, home, run) = dirs;
            // Anyone may pass through to their own app; nobody may look around.
            sandbox::set(&root, 0, 0, 0o711)?;
            sandbox::set(&root.join("apps"), 0, 0, 0o711)?;
            sandbox::set(&app_dir, 0, owner.gid, 0o750)?;
            sandbox::set(&app_dir.join("releases"), 0, owner.gid, 0o750)?;
            sandbox::set(&run, 0, owner.gid, 0o750)?;
            // An app set up before apps had users of their own.
            for dir in [&data, &home] {
                let owned = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        fs::metadata(dir)
                            .map(|meta| meta.uid() == owner.uid)
                            .unwrap_or(false)
                    }
                    #[cfg(not(unix))]
                    {
                        true
                    }
                };
                if !owned {
                    sandbox::give(dir, &owner)?;
                }
                sandbox::set(dir, owner.uid, owner.gid, 0o700)?;
            }
            Ok(())
        })
        .await
        .context("permission task failed")?
        .context("Failed to set the owner of the app's directories")?;
        Ok(Some(user))
    }

    /// The environment an app (and its build steps) runs with. Installs the
    /// runtimes the release asks for the first time they are needed.
    pub async fn env(&self, spec: &AppSpec, port: i64) -> Result<BTreeMap<String, String>> {
        let mut env = self
            .runtimes
            .env_for(spec.app_id, spec.config.runtime.as_deref())
            .await?;
        if self.launcher.isolates() {
            let home = self.home_dir(spec.app_id);
            env.insert("HOME".to_string(), home.display().to_string());
            // Runtimes are shared and read-only. What a tool downloads for
            // one app goes into that app's home.
            if env.contains_key("CARGO_HOME") {
                env.insert(
                    "CARGO_HOME".to_string(),
                    home.join(".cargo").display().to_string(),
                );
            }
            env.entry("PATH".to_string()).or_insert_with(|| {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()
            });
            env.entry("LANG".to_string())
                .or_insert_with(|| "C.UTF-8".to_string());
        }
        env.insert(
            DATA_ENV.to_string(),
            self.data_dir(spec.app_id).display().to_string(),
        );
        // What the app sets itself wins over what a runtime provides.
        env.extend(spec.config.env.clone());
        env.insert(PORT_ENV.to_string(), port.to_string());
        Ok(env)
    }

    /// Make sure the release in `spec` is downloaded, unpacked and built, and
    /// return its directory. A release that is already prepared is reused.
    /// `previous` is the release that ran before: what it installed and
    /// cached is carried over where it still fits.
    pub async fn prepare(&self, spec: &AppSpec, previous: Option<Uuid>) -> Result<PathBuf> {
        let dir = self.release_dir(spec.app_id, spec.release_id);
        let user = self.settle(spec.app_id).await?;
        if dir.join(READY_MARKER).exists() {
            // The image of a release is as much part of it as its files.
            let whole = match (spec.config.contained(), Engine::read()) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(_), Some(engine)) => {
                    engine
                        .has_image(&containers::image(spec.app_id, spec.release_id))
                        .await
                }
            };
            if whole {
                return Ok(dir);
            }
        }
        let built = self.build(spec, &dir, user.as_ref(), previous).await;
        if built.is_err() {
            // Nothing of a failed deploy stays on the disk.
            tokio::fs::remove_dir_all(&dir).await.ok();
            tokio::fs::remove_file(self.archive(spec)).await.ok();
        }
        built.map(|()| dir)
    }

    fn archive(&self, spec: &AppSpec) -> PathBuf {
        self.app_dir(spec.app_id)
            .join(format!("{}.tar.gz", spec.release_id))
    }

    async fn build(
        &self,
        spec: &AppSpec,
        dir: &Path,
        user: Option<&Identity>,
        previous: Option<Uuid>,
    ) -> Result<()> {
        // A directory without the marker is a build that was interrupted.
        if dir.exists() {
            tokio::fs::remove_dir_all(dir).await.ok();
        }
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("Failed to create {}", dir.display()))?;

        let size = self.download(spec).await?;
        let archive = self.archive(spec);
        let unpack_to = dir.to_path_buf();
        let archive_path = archive.clone();
        tokio::task::spawn_blocking(move || unpack(&archive_path, &unpack_to))
            .await
            .context("unpack task failed")?
            .context("Failed to unpack the release")?;
        tokio::fs::remove_file(&archive).await.ok();
        // These names mean something to the agent: an upload cannot set them.
        for marker in [READY_MARKER, DEPS_MARKER, STATIC_CONFIG, RUNTIMES_MARKER] {
            tokio::fs::remove_file(dir.join(marker)).await.ok();
        }
        self.logs.system(
            spec.app_id,
            format!("Unpacked release ({} KB)", size / 1024),
        );

        if let Some(dockerfile) = spec.config.contained() {
            return self.build_image(spec, dir, dockerfile).await;
        }

        let old = previous
            .filter(|id| *id != spec.release_id && self.is_ready(spec.app_id, *id))
            .map(|id| self.release_dir(spec.app_id, id));
        let fingerprint = fingerprint(spec, dir);
        let unchanged = old.as_ref().is_some_and(|old| {
            fs::read_to_string(old.join(DEPS_MARKER)).is_ok_and(|was| was == fingerprint)
        });

        let work = Layout {
            release: dir.to_path_buf(),
            data: self.data_dir(spec.app_id),
            old,
            kept: spec.config.persist.clone(),
            reuse_dependencies: unchanged,
            owner: user.cloned(),
        };
        let reused = tokio::task::spawn_blocking(move || work.apply())
            .await
            .context("layout task failed")??;

        let install = spec
            .config
            .install
            .as_deref()
            .filter(|command| !command.trim().is_empty());
        if let Some(install) = install {
            if reused {
                self.logs.system(
                    spec.app_id,
                    "Dependencies are unchanged: using the ones already installed",
                );
            } else {
                self.run_step(spec, "Installing", "install", install, dir, user)
                    .await?;
            }
            tokio::fs::write(dir.join(DEPS_MARKER), &fingerprint).await?;
        }
        if let Some(build) = spec
            .config
            .build
            .as_deref()
            .filter(|command| !command.trim().is_empty())
        {
            self.run_step(spec, "Building", "build", build, dir, user)
                .await?;
            self.logs.system(spec.app_id, "Build finished");
        }
        // Migrations and the like: once per release, before it first starts.
        if let Some(release) = spec
            .config
            .release_command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
        {
            if spec.released {
                // Built a second time, after a rollback to a release that
                // was cleaned up or on a server that was brought back.
                self.logs.system(
                    spec.app_id,
                    format!(
                        "Not running the release command again: v{} ran it when it was first deployed",
                        spec.release_version
                    ),
                );
            } else {
                for backup in spec.backup_first.iter().chain(&spec.more_backups_first) {
                    self.wait_for_backup(spec.app_id, *backup).await;
                }
                self.run_step(spec, "Running", "release command", release, dir, user)
                    .await?;
            }
        }
        let env = self.env(spec, spec.config.port).await?;
        self.note_runtimes(dir, &env).await;
        tokio::fs::write(dir.join(READY_MARKER), spec.release_version.to_string()).await?;
        Ok(())
    }

    /// Wait until the copy of the database that is made before a release
    /// command is stored, so that what the command does can be undone.
    async fn wait_for_backup(&self, app_id: Uuid, backup: Uuid) {
        use shared::database;
        let Some(client) = &self.client else {
            return;
        };
        self.logs.system(
            app_id,
            "Copying the database before the release command changes it",
        );
        let started = std::time::Instant::now();
        let mut unreachable = 0;
        let outcome = loop {
            match client.backup_state(backup).await {
                Ok(Some(state)) if state.status == database::READY => break Ok(()),
                Ok(Some(state)) if state.status == database::PENDING => unreachable = 0,
                Ok(Some(state)) => {
                    break Err(state
                        .message
                        .unwrap_or_else(|| "the copy failed".to_string()));
                }
                Ok(None) => break Err("the copy was deleted".to_string()),
                Err(e) => {
                    unreachable += 1;
                    if unreachable >= 10 {
                        break Err(format!("the control server cannot be asked: {e:#}"));
                    }
                }
            }
            if started.elapsed() > BACKUP_WAIT {
                break Err(format!(
                    "it was not finished after {} minutes",
                    BACKUP_WAIT.as_secs() / 60
                ));
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        };
        match outcome {
            Ok(()) => self.logs.system(
                app_id,
                "The database is copied. `merkeb db backups` lists the copy, and `merkeb db restore` puts it back",
            ),
            Err(why) => self.logs.system(
                app_id,
                format!(
                    "WARNING: there is no copy of the database from before this release command, so what it changes cannot be put back: {why}"
                ),
            ),
        }
    }

    /// Fetch the release archive. A dropped connection or a server that is
    /// restarting is tried again before the deploy is called failed.
    async fn download(&self, spec: &AppSpec) -> Result<u64> {
        let client = self
            .client
            .as_ref()
            .context("release is not available locally")?;
        self.logs.system(
            spec.app_id,
            format!("Downloading release v{}", spec.release_version),
        );
        let archive = self.archive(spec);
        let mut attempt = 1;
        loop {
            match client.download_release(spec.release_id, &archive).await {
                Ok(size) => return Ok(size),
                Err(e) if attempt < DOWNLOAD_TRIES => {
                    self.logs.system(
                        spec.app_id,
                        format!("Download did not finish ({e:#}), trying again"),
                    );
                    tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 3)).await;
                    attempt += 1;
                }
                Err(e) => return Err(e.context("Failed to download the release")),
            }
        }
    }

    /// Run one command of a deploy to completion, with its output in the
    /// app's log. `verb` introduces it there; `what` names it in errors.
    async fn run_step(
        &self,
        spec: &AppSpec,
        verb: &str,
        what: &str,
        command: &str,
        dir: &Path,
        user: Option<&Identity>,
    ) -> Result<()> {
        let env = self.env(spec, spec.config.port).await?;
        self.logs.system(spec.app_id, format!("{verb}: {command}"));
        let run_dir = self.run_dir(spec.app_id);
        let job = Job {
            app_id: spec.app_id,
            name: None,
            command,
            dir,
            env: &env,
            user,
            run_dir: &run_dir,
            // A build may use what the app may use, and no less than 1 GB.
            memory_mb: spec.config.memory.map(|megabytes| megabytes.max(1024)),
            stop_timeout: Duration::from_secs(10),
            contained: false,
        };
        let step = self
            .launcher
            .step(&job)
            .await
            .with_context(|| format!("Failed to run {what} `{command}`"))?;
        let ended = tokio::time::timeout(STEP_LIMIT, step.finish(&self.logs, spec.app_id))
            .await
            .with_context(|| {
                format!(
                    "the {what} was stopped after {} minutes without finishing",
                    STEP_LIMIT.as_secs() / 60
                )
            })?
            .with_context(|| format!("The {what} did not finish"))?;
        if !ended.clean {
            bail!("{what} failed ({})", ended.text);
        }
        Ok(())
    }

    /// Run a scheduled job of the app to its end, in the release in `dir`,
    /// as the app's user and with what the app has in its environment. Its
    /// output goes to the app's log.
    pub async fn run_job(
        &self,
        spec: &AppSpec,
        dir: &Path,
        port: i64,
        job: &shared::JobSpec,
    ) -> Result<crate::launch::Ended> {
        if spec.config.contained().is_some() {
            let engine = self.engine(spec.app_id).await?;
            let mut env = self.container_env(spec, port);
            env.insert("MERKEB_JOB".to_string(), job.name.clone());
            let limit = Duration::from_secs(job.timeout_secs().clamp(1, 86_400) as u64);
            return self
                .step_in_container(spec, &engine, dir, &env, &job.command, limit)
                .await;
        }
        let user = self.settle(spec.app_id).await?;
        let mut env = self.env(spec, port).await?;
        env.insert("MERKEB_JOB".to_string(), job.name.clone());
        let run_dir = self.run_dir(spec.app_id);
        let step = self
            .launcher
            .step(&Job {
                app_id: spec.app_id,
                name: None,
                command: &job.command,
                dir,
                env: &env,
                user: user.as_ref(),
                run_dir: &run_dir,
                memory_mb: spec.config.memory,
                stop_timeout: Duration::from_secs(10),
                contained: false,
            })
            .await
            .with_context(|| format!("Failed to run `{}`", job.command))?;
        let limit = job.timeout_secs().clamp(1, 86_400);
        // Out of time, the step is dropped, which ends what it started.
        match tokio::time::timeout(
            Duration::from_secs(limit as u64),
            step.finish(&self.logs, spec.app_id),
        )
        .await
        {
            Ok(ended) => ended,
            Err(_) => Ok(crate::launch::Ended {
                clean: false,
                text: format!(
                    "stopped after {} without finishing",
                    crate::jobs::length(limit)
                ),
            }),
        }
    }

    /// The command that runs the release in `dir`: the app's own, or for a
    /// static site a file server over the directory it was built into.
    async fn start_command(&self, spec: &AppSpec, dir: &Path) -> Result<String> {
        let Some(static_dir) = spec.config.static_dir.as_deref() else {
            return Ok(spec.config.command.clone());
        };
        let root = dir.join(static_dir);
        if !root.is_dir() {
            bail!(
                "there is no `{static_dir}` directory to serve. Check `static` in merkeb.toml and that the build writes there"
            );
        }
        let config = dir.join(STATIC_CONFIG);
        tokio::fs::write(&config, static_site_config(&root))
            .await
            .with_context(|| format!("Failed to write {}", config.display()))?;
        let caddy = self.runtimes.file_server(spec.app_id).await?;
        Ok(format!(
            "'{}' run --adapter caddyfile --config {STATIC_CONFIG}",
            caddy.display()
        ))
    }

    /// Start the prepared release in `dir`, listening on `port`.
    pub async fn start(
        &self,
        spec: &AppSpec,
        dir: &Path,
        port: i64,
        unit: Option<&str>,
    ) -> Result<Running> {
        if spec.config.contained().is_some() {
            self.settle(spec.app_id).await?;
            return self.start_container(spec, dir, port, unit).await;
        }
        let user = self.settle(spec.app_id).await?;
        // A release built before apps had users of their own.
        if let Some(owner) = user.clone()
            && !sandbox::owned_by(dir, owner.uid)
        {
            let dir = dir.to_path_buf();
            tokio::task::spawn_blocking(move || sandbox::give(&dir, &owner))
                .await
                .context("permission task failed")?
                .context("Failed to hand the release to the app's user")?;
        }
        let env = self.env(spec, port).await?;
        // A release from before runtimes were noted.
        if !dir.join(RUNTIMES_MARKER).exists() {
            self.note_runtimes(dir, &env).await;
        }
        let command = self.start_command(spec, dir).await?;
        let run_dir = self.run_dir(spec.app_id);
        let job = Job {
            app_id: spec.app_id,
            name: unit,
            command: &command,
            dir,
            env: &env,
            user: user.as_ref(),
            run_dir: &run_dir,
            memory_mb: spec.config.memory,
            stop_timeout: Duration::from_secs(
                spec.config.stop_timeout.unwrap_or(10).clamp(1, 600) as u64
            ),
            contained: false,
        };
        self.launcher.start(&job, &self.logs).await
    }

    /// The engine that builds and runs containers, installed the first
    /// time an app needs it.
    async fn engine(&self, app_id: Uuid) -> Result<Engine> {
        if !self.launcher.isolates() {
            bail!(
                "A Dockerfile needs a Linux server set up by merkeb: its container runs as a service there"
            );
        }
        let logs = self.logs.clone();
        Engine::ensure(move |line| logs.system(app_id, line)).await
    }

    /// What a container of the app is given: what the app is set to run
    /// with, and the port. Nothing of the server's own, such as its
    /// `PATH`: the image has its own.
    fn container_env(&self, spec: &AppSpec, port: i64) -> BTreeMap<String, String> {
        let mut env = spec.config.env.clone();
        env.insert(PORT_ENV.to_string(), port.to_string());
        env
    }

    /// Write the variables of a container where Podman reads them, and
    /// say which could not be given.
    async fn variables(
        &self,
        app_id: Uuid,
        env: &BTreeMap<String, String>,
        name: &str,
    ) -> Result<Variables> {
        let variables = Variables::of(env);
        for dropped in &variables.dropped {
            self.logs.system(
                app_id,
                format!(
                    "{dropped} is not given to the container: a value of several lines cannot have that name"
                ),
            );
        }
        variables
            .write(self.run_dir(app_id).join(format!("{name}.vars")))
            .await
    }

    /// Build the image of a release from its Dockerfile, and run its
    /// release command in a container of it.
    async fn build_image(&self, spec: &AppSpec, dir: &Path, dockerfile: &str) -> Result<()> {
        if !dir.join(dockerfile).is_file() {
            bail!(
                "there is no `{dockerfile}` in the project. Check `dockerfile` in merkeb.toml, and that the file is not left out by .gitignore or .merkebignore"
            );
        }
        let engine = self.engine(spec.app_id).await?;
        let image = containers::image(spec.app_id, spec.release_id);
        self.logs
            .system(spec.app_id, format!("Building the image from {dockerfile}"));
        // The images it starts from may be private: the build is logged in
        // where the app is, from a file that is there only while it runs.
        let logins = match spec.registries.is_empty() {
            true => None,
            false => Some(
                engine
                    .write_logins(spec.app_id, &spec.registries)
                    .await
                    .context("The logins of the app could not be written for its build")?,
            ),
        };
        let said = crate::logs::Kept::default();
        let built = self
            .run_contained(
                spec,
                "build of the image",
                &engine.build_script(spec.app_id, &image, dockerfile, logins.as_deref()),
                dir,
                STEP_LIMIT,
                Some(&said),
            )
            .await;
        if let Some(logins) = &logins {
            let _ = tokio::fs::remove_file(logins).await;
        }
        if let Err(failed) = built {
            let Some(host) = containers::refused_at(&said.lines()) else {
                return Err(failed);
            };
            let known = spec.registries.iter().any(|registry| registry.host == host);
            let place = match host.is_empty() {
                true => "The registry".to_string(),
                false => format!("The registry {host}"),
            };
            let at = match host.is_empty() {
                true => "<registry>".to_string(),
                false => host,
            };
            bail!(
                "{failed:#}. {place} did not let the server in. {}",
                match known {
                    true => format!(
                        "The login the app has there was not taken: log in again with `merkeb registry login {at}`"
                    ),
                    false => format!(
                        "If the image is private, log the app in with `merkeb registry login {at}`, then deploy again"
                    ),
                }
            );
        }
        self.logs.system(spec.app_id, "Build finished");
        if let Some(release) = spec
            .config
            .release_command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
        {
            if spec.released {
                self.logs.system(
                    spec.app_id,
                    format!(
                        "Not running the release command again: v{} ran it when it was first deployed",
                        spec.release_version
                    ),
                );
            } else {
                for backup in spec.backup_first.iter().chain(&spec.more_backups_first) {
                    self.wait_for_backup(spec.app_id, *backup).await;
                }
                self.logs.system(spec.app_id, format!("Running: {release}"));
                let env = self.container_env(spec, spec.config.port);
                let ended = self
                    .step_in_container(spec, &engine, dir, &env, release, STEP_LIMIT)
                    .await
                    .context("The release command did not finish")?;
                if !ended.clean {
                    bail!("release command failed ({})", ended.text);
                }
            }
        }
        tokio::fs::write(dir.join(RUNTIMES_MARKER), "").await?;
        tokio::fs::write(dir.join(READY_MARKER), spec.release_version.to_string()).await?;
        Ok(())
    }

    /// Run a script of Podman's to its end in a unit of its own, as root:
    /// what it starts is shut into a container.
    async fn run_contained(
        &self,
        spec: &AppSpec,
        what: &str,
        script: &str,
        dir: &Path,
        limit: Duration,
        kept: Option<&crate::logs::Kept>,
    ) -> Result<()> {
        let run_dir = self.run_dir(spec.app_id);
        let env = &BTreeMap::new();
        let step = self
            .launcher
            .step(&Job {
                app_id: spec.app_id,
                name: None,
                command: script,
                dir,
                env,
                user: None,
                run_dir: &run_dir,
                memory_mb: None,
                stop_timeout: Duration::from_secs(10),
                contained: true,
            })
            .await
            .with_context(|| format!("Failed to start the {what}"))?;
        let ended = tokio::time::timeout(limit, step.finish_keeping(&self.logs, spec.app_id, kept))
            .await
            .with_context(|| {
                format!(
                    "the {what} was stopped after {} minutes without finishing",
                    limit.as_secs() / 60
                )
            })?
            .with_context(|| format!("The {what} did not finish"))?;
        if !ended.clean {
            bail!("{what} failed ({})", ended.text);
        }
        Ok(())
    }

    /// Run a command to its end in a container of the release's image.
    async fn step_in_container(
        &self,
        spec: &AppSpec,
        engine: &Engine,
        dir: &Path,
        env: &BTreeMap<String, String>,
        command: &str,
        limit: Duration,
    ) -> Result<crate::launch::Ended> {
        let name = format!(
            "merkeb-step-{}-{}",
            spec.app_id.simple(),
            &Uuid::new_v4().simple().to_string()[..8]
        );
        let variables = self.variables(spec.app_id, env, &name).await?;
        let first_id = containers::first_id(&self.root.join("apps"), spec.app_id).await?;
        let image = containers::image(spec.app_id, spec.release_id);
        let script = engine.run_script(&Run {
            app_id: spec.app_id,
            name: &name,
            image: &image,
            command: Some(command),
            variables: &variables,
            persist: &spec.config.persist,
            memory_mb: spec.config.memory,
            first_id,
        });
        let run_dir = self.run_dir(spec.app_id);
        let step = self
            .launcher
            .step(&Job {
                app_id: spec.app_id,
                name: None,
                command: &script,
                dir,
                env: &variables.passed,
                user: None,
                run_dir: &run_dir,
                memory_mb: None,
                stop_timeout: Duration::from_secs(10),
                contained: true,
            })
            .await
            .with_context(|| format!("Failed to run `{command}`"))?;
        // Out of time, the step is dropped, which ends what it started.
        let ended = match tokio::time::timeout(limit, step.finish(&self.logs, spec.app_id)).await {
            Ok(ended) => ended,
            Err(_) => Ok(crate::launch::Ended {
                clean: false,
                text: format!(
                    "stopped after {} without finishing",
                    crate::jobs::length(limit.as_secs() as i64)
                ),
            }),
        };
        tokio::fs::remove_file(&variables.path).await.ok();
        ended
    }

    /// Start the container of a release.
    async fn start_container(
        &self,
        spec: &AppSpec,
        dir: &Path,
        port: i64,
        unit: Option<&str>,
    ) -> Result<Running> {
        let engine = self.engine(spec.app_id).await?;
        let image = containers::image(spec.app_id, spec.release_id);
        if !engine.has_image(&image).await {
            bail!(
                "the image of v{} is gone from this server",
                spec.release_version
            );
        }
        let unit = unit
            .map(str::to_string)
            .unwrap_or_else(|| crate::launch::unit_name(spec.app_id));
        let name = unit.trim_end_matches(".service").to_string();
        let env = self.container_env(spec, port);
        let variables = self.variables(spec.app_id, &env, &unit).await?;
        let first_id = containers::first_id(&self.root.join("apps"), spec.app_id).await?;
        let command = Some(spec.config.command.trim()).filter(|command| !command.is_empty());
        let script = engine.run_script(&Run {
            app_id: spec.app_id,
            name: &name,
            image: &image,
            command,
            variables: &variables,
            persist: &spec.config.persist,
            memory_mb: spec.config.memory,
            first_id,
        });
        let run_dir = self.run_dir(spec.app_id);
        let job = Job {
            app_id: spec.app_id,
            name: Some(&unit),
            command: &script,
            dir,
            env: &variables.passed,
            user: None,
            run_dir: &run_dir,
            memory_mb: None,
            stop_timeout: Duration::from_secs(
                spec.config.stop_timeout.unwrap_or(10).clamp(1, 600) as u64
            ),
            contained: true,
        };
        self.launcher.start(&job, &self.logs).await
    }

    fn state_file(&self, app_id: Uuid) -> PathBuf {
        self.app_dir(app_id).join("state.json")
    }

    /// Remember what is serving the app.
    pub async fn save(&self, saved: &Saved) {
        let path = self.state_file(saved.spec.app_id);
        let Ok(content) = saved.remembered() else {
            return;
        };
        let written =
            tokio::task::spawn_blocking(move || sandbox::write_private(&path, &content)).await;
        if !matches!(written, Ok(Ok(()))) {
            eprintln!("Could not save the state of app {}", saved.spec.app_id);
        }
    }

    pub async fn saved(&self, app_id: Uuid) -> Option<Saved> {
        let content = tokio::fs::read(self.state_file(app_id)).await.ok()?;
        serde_json::from_slice(&content).ok()
    }

    pub async fn forget(&self, app_id: Uuid) {
        tokio::fs::remove_file(self.state_file(app_id)).await.ok();
    }

    /// Delete what is no longer needed: releases that never finished
    /// building, old releases beyond a few kept for rollbacks, and the
    /// files of units that are gone. Releases in `keep` always stay.
    pub async fn prune(&self, app_id: Uuid, keep: Vec<Uuid>, units: Vec<String>) {
        let app_dir = self.app_dir(app_id);
        let releases = app_dir.join("releases");
        let in_use = units.clone();
        let _ = tokio::task::spawn_blocking(move || prune(&app_dir, &keep, &units)).await;
        // The images of the releases that went, on a server that has any.
        if let Some(engine) = Engine::read() {
            let left: Vec<Uuid> = fs::read_dir(&releases)
                .map(|entries| {
                    entries
                        .filter_map(|entry| entry.ok())
                        .filter_map(|entry| entry.file_name().to_string_lossy().parse().ok())
                        .collect()
                })
                .unwrap_or_default();
            engine.prune(app_id, &left, &in_use).await;
        }
    }

    /// Write down which installed runtimes the release in `dir` needs:
    /// the ones its environment leads to, and the ones a Python
    /// environment inside it was made from.
    async fn note_runtimes(&self, dir: &Path, env: &BTreeMap<String, String>) {
        let root = self.runtimes.root().to_path_buf();
        let mut used = crate::runtime::installs_in(env, &root);
        let release = dir.to_path_buf();
        let from_environments = tokio::task::spawn_blocking(move || {
            let mut homes = BTreeMap::new();
            for config in python_environments(&release) {
                if let Ok(text) = fs::read_to_string(&config) {
                    for line in text.lines() {
                        if let Some((name, value)) = line.split_once('=')
                            && name.trim() == "home"
                        {
                            homes.insert(format!("home{}", homes.len()), value.trim().to_string());
                        }
                    }
                }
            }
            crate::runtime::installs_in(&homes, &root)
        })
        .await
        .unwrap_or_default();
        used.extend(from_environments);
        let mut lines: Vec<String> = used.iter().map(|path| path.display().to_string()).collect();
        lines.sort();
        let _ = tokio::fs::write(dir.join(RUNTIMES_MARKER), lines.join("\n")).await;
    }

    /// Remove the installed runtimes that no release on this server
    /// needs. Nothing is removed while a release is being built, or while
    /// there is a release whose needs are not written down.
    pub async fn prune_runtimes(&self) {
        let apps = self.root.join("apps");
        let in_use = tokio::task::spawn_blocking(move || runtimes_in_use(&apps))
            .await
            .ok()
            .flatten();
        if let Some(in_use) = in_use {
            self.runtimes.prune(&in_use).await;
        }
    }

    /// Remove everything stored for an app that no longer exists here.
    pub async fn remove_app(&self, app_id: Uuid) {
        self.launcher.stop_others(app_id, &[]).await;
        if let Some(engine) = Engine::read() {
            engine.remove_app(app_id).await;
        }
        let _ = tokio::fs::remove_dir_all(self.app_dir(app_id)).await;
        if self.launcher.isolates() {
            sandbox::remove_user(app_id).await;
        }
    }
}

/// The `pyvenv.cfg` of every Python environment near the top of a release.
fn python_environments(release: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut look_in = vec![(release.to_path_buf(), 0)];
    while let Some((dir, depth)) = look_in.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if entry.file_name() == "pyvenv.cfg" {
                found.push(path);
            } else if depth < 2
                && entry.file_name() != "node_modules"
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                look_in.push((path, depth + 1));
            }
        }
    }
    found
}

/// The runtime folders the releases under `apps` need, or `None` when
/// that cannot be told for all of them.
fn runtimes_in_use(apps: &Path) -> Option<std::collections::HashSet<PathBuf>> {
    let mut in_use = std::collections::HashSet::new();
    let Ok(entries) = fs::read_dir(apps) else {
        return Some(in_use);
    };
    for app in entries.filter_map(|entry| entry.ok()) {
        let Ok(releases) = fs::read_dir(app.path().join("releases")) else {
            continue;
        };
        for release in releases.filter_map(|entry| entry.ok()) {
            let dir = release.path();
            if !dir.is_dir() {
                continue;
            }
            // Being built: what it installs is in no list yet.
            if !dir.join(READY_MARKER).exists() {
                return None;
            }
            let noted = fs::read_to_string(dir.join(RUNTIMES_MARKER)).ok()?;
            in_use.extend(
                noted
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(PathBuf::from),
            );
        }
    }
    Some(in_use)
}

/// A fingerprint of everything that decides what `install` produces.
fn fingerprint(spec: &AppSpec, dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(spec.config.install.as_deref().unwrap_or_default());
    hasher.update([0]);
    hasher.update(spec.config.runtime.as_deref().unwrap_or_default());
    for name in DEPENDENCY_FILES {
        if let Ok(content) = fs::read(dir.join(name)) {
            hasher.update([0]);
            hasher.update(name);
            hasher.update([0]);
            hasher.update(content);
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A Python virtual environment knows where it is: the programs in its
/// `bin` start with the full path of its interpreter, and so do the files
/// that say where an installed project lives. One copied from the release
/// before would go on running out of that release, and stop working the
/// day it is cleaned up. Point the copy at the place it is in now.
fn move_environment(environment: &Path, old_release: &Path, new_release: &Path) {
    if !environment.join("pyvenv.cfg").is_file() {
        return;
    }
    let (Some(old), Some(new)) = (old_release.to_str(), new_release.to_str()) else {
        return;
    };
    let rewrite = |path: &Path| {
        // Programs and small text files only; never what a link points at.
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            return;
        }
        let Ok(bytes) = fs::read(path) else { return };
        let Ok(text) = String::from_utf8(bytes) else {
            return;
        };
        if text.contains(old) {
            let _ = fs::write(path, text.replace(old, new));
        }
    };
    let files_in = |dir: PathBuf| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    };

    rewrite(&environment.join("pyvenv.cfg"));
    for program in files_in(environment.join("bin")) {
        rewrite(&program);
    }
    for python in files_in(environment.join("lib")) {
        for entry in files_in(python.join("site-packages")) {
            let name = entry
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.ends_with(".pth") || name.ends_with(".egg-link") {
                rewrite(&entry);
            }
        }
    }
}

/// What a fresh release directory takes over from the app's kept files and
/// from the release before it.
struct Layout {
    release: PathBuf,
    data: PathBuf,
    old: Option<PathBuf>,
    kept: Vec<String>,
    reuse_dependencies: bool,
    owner: Option<Identity>,
}

impl Layout {
    /// Returns whether the dependencies of the old release were taken over.
    fn apply(&self) -> Result<bool> {
        for entry in &self.kept {
            self.keep(entry)
                .with_context(|| format!("Could not keep `{entry}` across releases"))?;
        }
        let mut reused = false;
        if let Some(old) = &self.old {
            for cache in CACHE_DIRS {
                copy_over(&old.join(cache), &self.release.join(cache));
            }
            if self.reuse_dependencies {
                for dependencies in DEPENDENCY_DIRS {
                    let copy = self.release.join(dependencies);
                    if copy_over(&old.join(dependencies), &copy) {
                        reused = true;
                        move_environment(&copy, old, &self.release);
                    }
                }
            }
        }
        if let Some(owner) = &self.owner {
            sandbox::give(&self.release, owner)?;
            sandbox::give(&self.data, owner)?;
        }
        Ok(reused)
    }

    /// Make `entry` of the release a link to the same path among the app's
    /// kept files. The first release to bring the path fills it.
    fn keep(&self, entry: &str) -> Result<()> {
        let relative = kept_path(entry)?;
        let inside = self.release.join(&relative);
        let stored = self.data.join(&relative);
        if let Some(parent) = stored.parent() {
            fs::create_dir_all(parent)?;
        }
        let in_release = fs::symlink_metadata(&inside).ok();
        if fs::symlink_metadata(&stored).is_err() {
            match &in_release {
                Some(meta) if !meta.file_type().is_symlink() => fs::rename(&inside, &stored)?,
                _ if looks_like_directory(entry) => fs::create_dir_all(&stored)?,
                // A file that does not exist yet: the app creates it
                // through the link.
                _ => {}
            }
        }
        match fs::symlink_metadata(&inside) {
            Ok(meta) if meta.is_dir() => fs::remove_dir_all(&inside)?,
            Ok(_) => fs::remove_file(&inside)?,
            Err(_) => {}
        }
        if let Some(parent) = inside.parent() {
            fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&stored, &inside)?;
        #[cfg(not(unix))]
        bail!("kept files need a Unix server");
        #[cfg(unix)]
        Ok(())
    }
}

/// A `persist` entry as a path inside the project, or why it cannot be one.
fn kept_path(entry: &str) -> Result<PathBuf> {
    let trimmed = entry.trim().trim_end_matches('/');
    let path = Path::new(trimmed);
    let inside = !trimmed.is_empty()
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)));
    if !inside {
        bail!("`{entry}` is not a path inside the project");
    }
    Ok(path.to_path_buf())
}

/// `uploads` and `storage/files/` are directories; `db.sqlite3` is a file.
fn looks_like_directory(entry: &str) -> bool {
    entry.trim().ends_with('/')
        || !Path::new(entry.trim())
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains('.'))
}

/// Copy a directory of the old release into the new one unless the new
/// release brought its own. Returns whether anything was copied.
fn copy_over(from: &Path, to: &Path) -> bool {
    if !from.is_dir() || fs::symlink_metadata(to).is_ok() {
        return false;
    }
    if let Some(parent) = to.parent()
        && fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    #[cfg(unix)]
    {
        // `cp -a` keeps links, modes and times. A copy-on-write filesystem
        // makes it instant, and how that is asked for depends on whose `cp`
        // this is: GNU's, macOS's, or one that knows neither way.
        for flags in [&["-a", "--reflink=auto"][..], &["-a", "-c"], &["-a"]] {
            let copied = std::process::Command::new("cp")
                .args(flags)
                .arg(from)
                .arg(to)
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if copied {
                return true;
            }
            let _ = fs::remove_dir_all(to);
        }
        false
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn prune(app_dir: &Path, keep: &[Uuid], units: &[String]) {
    let keep: Vec<String> = keep.iter().map(Uuid::to_string).collect();
    if let Ok(entries) = fs::read_dir(app_dir.join("releases")) {
        let mut old: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if keep.contains(&name) {
                continue;
            }
            let path = entry.path();
            // Only a release that finished building is worth going back to.
            match fs::metadata(path.join(READY_MARKER)).and_then(|meta| meta.modified()) {
                Ok(built) => old.push((built, path)),
                Err(_) => {
                    let _ = fs::remove_dir_all(path);
                }
            }
        }
        old.sort_by_key(|(built, _)| std::cmp::Reverse(*built));
        for (_, path) in old.into_iter().skip(KEEP_OLD_RELEASES) {
            let _ = fs::remove_dir_all(path);
        }
    }
    // Archives of downloads that never finished.
    if let Ok(entries) = fs::read_dir(app_dir) {
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            let wanted = keep.iter().any(|id| name.starts_with(id.as_str()));
            if name.ends_with(".tar.gz") && !wanted {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(app_dir.join("run")) {
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            if !units.iter().any(|unit| name.starts_with(unit.as_str())) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Caddy configuration for serving the files in `root` on the app's port.
///
/// A site with a `404.html` is a set of pages: unknown paths get that page.
/// Without one it is taken for a single-page app, whose own router handles
/// every path, so unknown paths get `index.html`.
fn static_site_config(root: &Path) -> String {
    // Files that travel with a project but are not the site: a site
    // served straight from the project folder would hand out its keys,
    // its database dumps and its source. `.well-known` is part of the
    // site and stays reachable.
    const FILES: &str = "\tfile_server {\n\t\thide .git .gitignore .gitattributes .github .env .env.* .merkeb-* .htaccess .htpasswd .DS_Store .npmrc .netrc .ssh .aws .venv .vscode .idea merkeb.toml node_modules *.pem *.key *.p12 *.pfx *.jks *.keystore id_rsa id_dsa id_ecdsa id_ed25519 *.sql *.sqlite *.sqlite3 *.db *.dump *.bak *.log Dockerfile docker-compose.yml docker-compose.yaml\n\t}\n";
    let pages = if root.join("404.html").is_file() {
        format!(
            "\ttry_files {{path}} {{path}}.html {{path}}/index.html\n{FILES}\thandle_errors {{\n\t\t@missing expression {{err.status_code}} == 404\n\t\trewrite @missing /404.html\n\t{}\t}}\n",
            FILES.replace('\n', "\n\t").trim_end_matches('\t')
        )
    } else {
        format!("\ttry_files {{path}} {{path}}.html {{path}}/index.html /index.html\n{FILES}")
    };
    format!(
        "{{\n\tadmin off\n\tauto_https off\n\tlog {{\n\t\tlevel WARN\n\t}}\n}}\n\n:{{$PORT}} {{\n\troot * \"{}\"\n\tencode zstd gzip\n{pages}}}\n",
        root.display()
    )
}

/// Unpack a gzipped tar archive into `dest`. The tar crate refuses entries
/// that would land outside `dest`.
fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    let file = fs::File::open(archive)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    archive.unpack(dest)?;
    Ok(())
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    /// Create an already-prepared release directory so tests need no server.
    pub fn prepared_release(root: &Path, app_id: Uuid, release_id: Uuid) -> PathBuf {
        let dir = root
            .join("apps")
            .join(app_id.to_string())
            .join("releases")
            .join(release_id.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(READY_MARKER), "1").unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn what_is_remembered_of_a_running_app_has_no_logins() {
        let spec: AppSpec = serde_json::from_value(serde_json::json!({
            "app_id": Uuid::new_v4(),
            "name": "web",
            "desired": "RUNNING",
            "generation": 1,
            "release_id": Uuid::new_v4(),
            "release_version": 1,
            "config": { "command": "node server.js", "port": 3000 },
            "registries": [{ "host": "ghcr.io", "username": "ada", "password": "s3cret" }],
        }))
        .unwrap();
        assert_eq!(spec.registries.len(), 1);
        let saved = Saved {
            spec,
            port: 20001,
            unit: Some("merkeb-app-web".to_string()),
        };
        let written = String::from_utf8(saved.remembered().unwrap()).unwrap();
        assert!(
            !written.contains("s3cret") && !written.contains("ghcr.io"),
            "{written}"
        );
        let read: Saved = serde_json::from_str(&written).unwrap();
        assert_eq!((read.port, read.spec.name.as_str()), (20001, "web"));
        assert!(read.spec.registries.is_empty());
        // What was given is not changed by remembering it.
        assert_eq!(saved.spec.registries.len(), 1);
    }

    #[test]
    fn unpack_restores_files_and_rejects_escapes() {
        let dir = scratch("unpack");
        let archive_path = dir.join("a.tar.gz");
        let encoder = flate2::write::GzEncoder::new(
            fs::File::create(&archive_path).unwrap(),
            flate2::Compression::default(),
        );
        let mut builder = tar::Builder::new(encoder);
        let content = b"console.log('hi')";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "src/server.js", &content[..])
            .unwrap();
        builder
            .into_inner()
            .unwrap()
            .finish()
            .unwrap()
            .flush()
            .unwrap();

        let dest = dir.join("out");
        fs::create_dir_all(&dest).unwrap();
        unpack(&archive_path, &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("src").join("server.js")).unwrap(),
            "console.log('hi')"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn static_sites_fall_back_to_the_app_or_to_the_404_page() {
        let dir = scratch("static");
        let single_page = static_site_config(&dir);
        assert!(single_page.contains(":{$PORT} {"), "{single_page}");
        assert!(single_page.contains("{path}/index.html /index.html\n"));
        assert!(single_page.contains("hide .git "));
        // Keys and dumps lying in a project folder are not handed out.
        for kept in [" *.pem ", " *.sql ", " id_rsa ", " .env ", " node_modules "] {
            assert!(single_page.contains(kept), "{kept}");
        }
        // Only what matters reaches the app's log.
        assert!(single_page.contains("level WARN"));
        // `.well-known` must stay reachable: nothing hides every dotfile.
        assert!(!single_page.contains("hide .* "));
        assert!(!single_page.contains("handle_errors"));

        fs::write(dir.join("404.html"), "gone").unwrap();
        let pages = static_site_config(&dir);
        assert!(pages.contains("{path}/index.html\n"), "{pages}");
        assert!(pages.contains("rewrite @missing /404.html"));
        // Braces balance, or Caddy refuses the file.
        assert_eq!(pages.matches('{').count(), pages.matches('}').count());
        assert_eq!(
            single_page.matches('{').count(),
            single_page.matches('}').count()
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prune_keeps_what_is_in_use_and_two_built_releases() {
        let dir = scratch("prune");
        let app_id = Uuid::new_v4();
        let app_dir = dir.join("apps").join(app_id.to_string());
        let mut ids = Vec::new();
        for _ in 0..5 {
            let id = Uuid::new_v4();
            test_support::prepared_release(&dir, app_id, id);
            ids.push(id);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        // Newer than all of them, but its build never finished.
        let unfinished = app_dir.join("releases").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&unfinished).unwrap();
        fs::write(app_dir.join(format!("{}.tar.gz", Uuid::new_v4())), "x").unwrap();
        fs::create_dir_all(app_dir.join("run")).unwrap();
        fs::write(app_dir.join("run").join("unit-old.sh"), "x").unwrap();
        fs::write(app_dir.join("run").join("unit-live.sh"), "x").unwrap();

        prune(&app_dir, &[ids[0]], &["unit-live".to_string()]);

        let left: Vec<bool> = ids
            .iter()
            .map(|id| app_dir.join("releases").join(id.to_string()).exists())
            .collect();
        // The one in use (oldest) survives, plus the two newest of the rest.
        assert_eq!(left, vec![true, false, false, true, true]);
        assert!(!unfinished.exists());
        let archives = fs::read_dir(&app_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tar.gz"))
            .count();
        assert_eq!(archives, 0);
        assert!(!app_dir.join("run").join("unit-old.sh").exists());
        assert!(app_dir.join("run").join("unit-live.sh").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn kept_paths_stay_inside_the_project() {
        assert_eq!(kept_path("uploads/").unwrap(), PathBuf::from("uploads"));
        assert_eq!(
            kept_path("storage/db.sqlite3").unwrap(),
            PathBuf::from("storage/db.sqlite3")
        );
        for bad in ["", "/etc/passwd", "../other", "a/../../b", "."] {
            assert!(kept_path(bad).is_err(), "{bad} was accepted");
        }
        assert!(looks_like_directory("uploads"));
        assert!(looks_like_directory("var/files/"));
        assert!(!looks_like_directory("db.sqlite3"));
    }

    #[cfg(unix)]
    #[test]
    fn kept_files_survive_from_one_release_to_the_next() {
        let dir = scratch("keep");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        let layout = |release: &Path, old: Option<PathBuf>, reuse: bool| Layout {
            release: release.to_path_buf(),
            data: data.clone(),
            old,
            kept: vec!["uploads".to_string(), "db.sqlite3".to_string()],
            reuse_dependencies: reuse,
            owner: None,
        };

        // The first release brings an uploads directory with a file in it.
        let first = dir.join("first");
        fs::create_dir_all(first.join("uploads")).unwrap();
        fs::write(first.join("uploads").join("seed.txt"), "seed").unwrap();
        fs::create_dir_all(first.join("node_modules").join("left-pad")).unwrap();
        fs::write(
            first.join("node_modules").join("left-pad").join("index.js"),
            "x",
        )
        .unwrap();
        assert!(!layout(&first, None, false).apply().unwrap());
        // The app writes while it runs.
        fs::write(first.join("uploads").join("photo.jpg"), "photo").unwrap();
        fs::write(first.join("db.sqlite3"), "rows").unwrap();

        // The second release brings neither.
        let second = dir.join("second");
        fs::create_dir_all(&second).unwrap();
        assert!(layout(&second, Some(first.clone()), true).apply().unwrap());

        assert_eq!(
            fs::read_to_string(second.join("uploads").join("photo.jpg")).unwrap(),
            "photo"
        );
        assert_eq!(
            fs::read_to_string(second.join("uploads").join("seed.txt")).unwrap(),
            "seed"
        );
        assert_eq!(
            fs::read_to_string(second.join("db.sqlite3")).unwrap(),
            "rows"
        );
        assert!(
            second
                .join("node_modules")
                .join("left-pad")
                .join("index.js")
                .exists()
        );

        // Changed dependencies are not taken over.
        let third = dir.join("third");
        fs::create_dir_all(&third).unwrap();
        assert!(!layout(&third, Some(second), false).apply().unwrap());
        assert!(!third.join("node_modules").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_copied_python_environment_runs_from_its_new_place() {
        let root = std::env::temp_dir().join(format!("merkeb-venv-{}", Uuid::new_v4()));
        let old = root.join("releases").join("one");
        let new = root.join("releases").join("two");
        let venv = new.join(".venv");
        let site = venv.join("lib").join("python3.13").join("site-packages");
        fs::create_dir_all(venv.join("bin")).unwrap();
        fs::create_dir_all(&site).unwrap();
        let was = old.to_str().unwrap();
        fs::write(
            venv.join("pyvenv.cfg"),
            format!("home = /usr/bin\ncommand = python -m venv {was}/.venv\n"),
        )
        .unwrap();
        fs::write(
            venv.join("bin").join("gunicorn"),
            format!("#!{was}/.venv/bin/python\nimport sys\n"),
        )
        .unwrap();
        fs::write(venv.join("bin").join("binary"), [0xff, 0xfe, 0x00]).unwrap();
        fs::write(site.join("shop.pth"), format!("{was}/src\n")).unwrap();
        fs::write(site.join("module.py"), format!("# {was}\n")).unwrap();

        move_environment(&venv, &old, &new);

        let now = new.to_str().unwrap();
        assert_eq!(
            fs::read_to_string(venv.join("bin").join("gunicorn")).unwrap(),
            format!("#!{now}/.venv/bin/python\nimport sys\n")
        );
        assert!(
            fs::read_to_string(venv.join("pyvenv.cfg"))
                .unwrap()
                .contains(now)
        );
        assert_eq!(
            fs::read_to_string(site.join("shop.pth")).unwrap(),
            format!("{now}/src\n")
        );
        // What is not a program's first line or a path file is left alone.
        assert_eq!(
            fs::read(venv.join("bin").join("binary")).unwrap(),
            [0xff, 0xfe, 0x00]
        );
        assert!(
            fs::read_to_string(site.join("module.py"))
                .unwrap()
                .contains(was)
        );

        // node_modules and the like are not environments: nothing is touched.
        let modules = new.join("node_modules");
        fs::create_dir_all(modules.join("bin")).unwrap();
        fs::write(modules.join("bin").join("tool"), format!("#!{was}/x\n")).unwrap();
        move_environment(&modules, &old, &new);
        assert!(
            fs::read_to_string(modules.join("bin").join("tool"))
                .unwrap()
                .contains(was)
        );
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn the_fingerprint_follows_the_lockfile_and_the_install_command() {
        let dir = scratch("fingerprint");
        let mut spec = crate::supervisor::test_support::spec("echo", 0);
        spec.config.install = Some("npm ci".to_string());
        fs::write(dir.join("package-lock.json"), "one").unwrap();
        fs::write(dir.join("server.js"), "code").unwrap();
        let before = fingerprint(&spec, &dir);

        fs::write(dir.join("server.js"), "changed code").unwrap();
        assert_eq!(fingerprint(&spec, &dir), before);

        fs::write(dir.join("package-lock.json"), "two").unwrap();
        let changed_lock = fingerprint(&spec, &dir);
        assert_ne!(changed_lock, before);

        spec.config.install = Some("npm install".to_string());
        assert_ne!(fingerprint(&spec, &dir), changed_lock);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_runtimes_releases_need_are_gathered() {
        let apps = std::env::temp_dir().join(format!("merkeb-inuse-{}", Uuid::new_v4()));
        let release = |app: &str, name: &str| {
            let dir = apps.join(app).join("releases").join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        };
        let one = release("a", "one");
        fs::write(one.join(READY_MARKER), "1").unwrap();
        fs::write(one.join(RUNTIMES_MARKER), "/r/installs/node/24.1.0\n").unwrap();
        let two = release("b", "two");
        fs::write(two.join(READY_MARKER), "1").unwrap();
        fs::write(
            two.join(RUNTIMES_MARKER),
            "/r/installs/node/24.1.0\n/r/installs/python/3.12.16\n",
        )
        .unwrap();
        let mut found: Vec<PathBuf> = runtimes_in_use(&apps).unwrap().into_iter().collect();
        found.sort();
        assert_eq!(
            found,
            [
                PathBuf::from("/r/installs/node/24.1.0"),
                PathBuf::from("/r/installs/python/3.12.16")
            ]
        );

        // A release from before this was written down: nothing can be told.
        let old = release("b", "old");
        fs::write(old.join(READY_MARKER), "1").unwrap();
        assert!(runtimes_in_use(&apps).is_none());
        fs::write(old.join(RUNTIMES_MARKER), "").unwrap();
        assert!(runtimes_in_use(&apps).is_some());
        // One being built: what it installs is not listed yet.
        release("a", "building");
        assert!(runtimes_in_use(&apps).is_none());

        // A Python environment says which Python it was made from.
        let env_dir = two.join(".venv");
        fs::create_dir_all(&env_dir).unwrap();
        fs::write(
            env_dir.join("pyvenv.cfg"),
            "home = /r/installs/python/3.12.16/bin\n",
        )
        .unwrap();
        assert_eq!(python_environments(&two), [env_dir.join("pyvenv.cfg")]);
        fs::remove_dir_all(apps).ok();
    }
}
