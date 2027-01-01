//! Apps that are built from a Dockerfile and run as a container.
//!
//! This is for projects merkeb cannot build itself, and for people who
//! want their own image; every other app runs without it. The work is
//! done by Podman, which every system merkeb installs on has in its
//! packages and which needs no service of its own: a container is a
//! process in the app's systemd unit, so an app in a container is started,
//! stopped, limited and measured like any other.
//!
//! What merkeb builds and runs is kept apart from containers anybody else
//! runs on the server: images, containers and volumes are in a store of
//! merkeb's own, under its data directory.
//!
//! A container shares the server's network, so the app reaches its
//! databases at `127.0.0.1` and listens on `$PORT` as every app does. It
//! does not share the server's users: root inside a container is a user
//! without rights outside it, from a range of ids that is the app's own.

use anyhow::{Context, Result, bail};
use shared::Registry;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

/// Installs Podman and chooses how images are stored. Written by the
/// merkeb installer.
pub const INSTALLER: &str = "/usr/local/lib/merkeb/install-containers";
/// What the installer found out: where the store is and how it is kept.
const SETTINGS: &str = "/etc/merkeb/containers";
/// Names without a registry are looked up where Docker looks them up.
const REGISTRIES: &str = "/etc/merkeb/registries.conf";
const INSTALL_TIMEOUT: Duration = Duration::from_secs(900);
const QUICK: Duration = Duration::from_secs(120);

/// The first user id given to containers. From here to 2^31 nothing else
/// on a Linux system hands out ids.
const FIRST_ID: u32 = 0x7000_0000;
/// How many ids a container has: what an image may use.
const IDS: u32 = 65_536;
/// How many apps can have a range of their own.
const RANGES: u32 = 4096;
/// The file in an app's directory that holds which range is its own.
const RANGE_FILE: &str = "idrange";

/// A value longer than this, or one of several lines, cannot go into the
/// file Podman reads variables from.
const LINE_LIMIT: usize = 16_000;

/// Variables that would change what Podman itself does. Their values
/// reach the container through a file only, never through the environment
/// Podman runs with.
const OWN_PREFIXES: &[&str] = &[
    "CONTAINER",
    "_CONTAINER",
    "PODMAN",
    "BUILDAH",
    "STORAGE_",
    "REGISTRY_",
    "DOCKER_",
    "XDG_",
    "NOTIFY_",
    "LISTEN_",
    "DBUS_",
    "LD_",
    "GO",
    "SSL_CERT",
    "CRUN",
    "RUNC",
    "CONMON",
    "SYSTEMD",
];
const OWN_NAMES: &[&str] = &[
    "HOME",
    "PATH",
    "TMPDIR",
    "http_proxy",
    "HTTP_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "no_proxy",
    "NO_PROXY",
    "ALL_PROXY",
    "all_proxy",
    "JOURNAL_STREAM",
    "INVOCATION_ID",
];

/// Quote `text` for a shell.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Podman, set to use merkeb's own store.
#[derive(Debug, Clone, PartialEq)]
pub struct Engine {
    root: String,
    run: String,
    driver: String,
    /// The program that is the first process of every container. It
    /// passes a stop on to the app, which as the first process itself
    /// would not be stopped by one it does not handle.
    init: Option<String>,
}

/// One container to run.
pub struct Run<'a> {
    pub app_id: Uuid,
    /// What the container is called. One of the same name is replaced.
    pub name: &'a str,
    pub image: &'a str,
    /// A shell command to run in place of what the image starts.
    pub command: Option<&'a str>,
    /// The file the variables are read from, and the names of those that
    /// are taken from the environment instead.
    pub variables: &'a Variables,
    /// Directories in the container that are kept.
    pub persist: &'a [String],
    pub memory_mb: Option<i64>,
    /// The first of the ids the container's users are.
    pub first_id: u32,
}

/// How an app's variables reach its container.
#[derive(Debug, Default, PartialEq)]
pub struct Variables {
    /// The content of the file Podman reads: a `NAME=value` on each line.
    pub file: String,
    /// Those that cannot be written on a line. Podman is started with
    /// them in its environment and passes them on by name.
    pub passed: BTreeMap<String, String>,
    /// Those that can be given neither way, with the reason.
    pub dropped: Vec<String>,
    /// Where the file is, once written.
    pub path: PathBuf,
}

fn valid_name(name: &str) -> bool {
    name.chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn podmans_own(name: &str) -> bool {
    OWN_NAMES.contains(&name) || OWN_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

impl Variables {
    /// Sort `env` into what goes into the file and what is passed on.
    pub fn of(env: &BTreeMap<String, String>) -> Self {
        let mut variables = Self::default();
        for (name, value) in env {
            if !valid_name(name) || value.contains('\0') {
                continue;
            }
            let one_line = !value.contains(['\n', '\r']) && value.len() <= LINE_LIMIT;
            if one_line {
                variables.file.push_str(name);
                variables.file.push('=');
                variables.file.push_str(value);
                variables.file.push('\n');
            } else if podmans_own(name) {
                variables.dropped.push(name.clone());
            } else {
                variables.passed.insert(name.clone(), value.clone());
            }
        }
        variables
    }

    /// Write the file, for root alone to read.
    pub async fn write(mut self, path: PathBuf) -> Result<Self> {
        let content = std::mem::take(&mut self.file);
        let target = path.clone();
        tokio::task::spawn_blocking(move || {
            crate::sandbox::write_private(&target, content.as_bytes())
        })
        .await
        .context("write task failed")?
        .with_context(|| format!("Failed to write {}", path.display()))?;
        self.path = path;
        Ok(self)
    }
}

/// The image of a release.
pub fn image(app_id: Uuid, release_id: Uuid) -> String {
    format!(
        "localhost/merkeb/{}:{}",
        app_id.simple(),
        release_id.simple()
    )
}

/// The name of the volume that keeps `path` of an app's containers.
pub fn volume(app_id: Uuid, path: &str) -> String {
    let mut name = format!("merkeb-{}-", app_id.simple());
    for c in path.trim_matches('/').chars() {
        name.push(if c.is_ascii_alphanumeric() { c } else { '_' });
    }
    // Two paths that differ only in such a character are two volumes.
    let mut sum: u32 = 2_166_136_261;
    for byte in path.bytes() {
        sum = (sum ^ u32::from(byte)).wrapping_mul(16_777_619);
    }
    format!("{name}-{sum:08x}")
}

/// Whether this server has what installs containers.
pub fn offered() -> bool {
    Path::new(INSTALLER).exists()
}

fn parse(text: &str) -> Option<Engine> {
    let setting = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    Some(Engine {
        root: setting("root")?,
        run: setting("run")?,
        driver: setting("driver")?,
        init: setting("init"),
    })
}

/// Base64 as registries read it in a login.
fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = u32::from(chunk[0]) << 16
            | u32::from(*chunk.get(1).unwrap_or(&0)) << 8
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(LETTERS[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// What the server asked for as it is remembered on the disk: without
/// the logins at registries, which only a build needs, and a build is
/// asked for by a server that is there to give them again.
pub fn without_logins(apps: &[shared::AppSpec]) -> Vec<shared::AppSpec> {
    apps.iter()
        .cloned()
        .map(|mut app| {
            app.registries.clear();
            app
        })
        .collect()
}

/// The logins of an app as Podman reads them from a file.
pub fn logins(registries: &[Registry]) -> String {
    let auths: serde_json::Map<String, serde_json::Value> = registries
        .iter()
        .map(|registry| {
            let both = format!("{}:{}", registry.username, registry.password);
            (
                registry.host.clone(),
                serde_json::json!({ "auth": base64(both.as_bytes()) }),
            )
        })
        .collect();
    serde_json::json!({ "auths": auths }).to_string()
}

/// The registry that did not let a build in, by what Podman said: the
/// image is private and the app is not logged in there, or its login is
/// not taken. `None` when the build failed over something else.
pub fn refused_at(said: &[String]) -> Option<String> {
    let refused = said.iter().rev().find(|line| {
        let line = line.to_ascii_lowercase();
        [
            "unauthorized",
            "authentication required",
            "access to the resource is denied",
            "invalid username/password",
            "denied:",
        ]
        .iter()
        .any(|sign| line.contains(sign))
    })?;
    // "… initializing source docker://ghcr.io/team/base:1: reading manifest …"
    let image = said
        .iter()
        .rev()
        .filter(|line| *line == refused || line.contains("docker://"))
        .find_map(|line| line.split("docker://").nth(1))
        .unwrap_or_default();
    let host = image.split(['/', ' ', ':']).next().unwrap_or_default();
    // With a port, the part after the colon is digits up to the slash.
    let host = match image.split('/').next() {
        Some(first) if first.starts_with(host) && first.len() > host.len() => {
            let port = &first[host.len() + 1..];
            match !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) {
                true => first,
                false => host,
            }
        }
        _ => host,
    };
    Some(shared::registry_host(host).unwrap_or_default())
}

fn tail(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let from = lines.len().saturating_sub(4);
    lines[from..].join(" | ")
}

impl Engine {
    /// The engine as it was set up here, if it was.
    pub fn read() -> Option<Self> {
        parse(&std::fs::read_to_string(SETTINGS).ok()?)
    }

    /// The engine, set up the first time it is needed.
    pub async fn ensure(say: impl Fn(&str)) -> Result<Self> {
        if let Some(engine) = Self::read() {
            return Ok(engine);
        }
        if !offered() {
            bail!(
                "This server was set up before merkeb built Dockerfiles. Run `merkeb server upgrade <user@host>` once, then deploy again."
            );
        }
        say("Installing Podman, which builds the Dockerfile and runs the container");
        let install = Command::new(INSTALLER)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(INSTALL_TIMEOUT, install)
            .await
            .context("Installing Podman took too long")?
            .context("The installer of Podman could not be started")?;
        if !output.status.success() {
            bail!(
                "Podman could not be installed: {}",
                tail(&[output.stdout, output.stderr].concat())
            );
        }
        Self::read().context("Podman was installed, but its settings were not written")
    }

    /// The options every call of Podman starts with.
    fn options(&self) -> Vec<String> {
        vec![
            "--root".to_string(),
            self.root.clone(),
            "--runroot".to_string(),
            self.run.clone(),
            "--tmpdir".to_string(),
            format!("{}/libpod", self.run),
            "--storage-driver".to_string(),
            self.driver.clone(),
            // What Podman notes of its own doings would be read as lines
            // the app wrote.
            "--events-backend".to_string(),
            "none".to_string(),
        ]
    }

    /// Podman as a line of a shell script, up to its command.
    fn line(&self) -> String {
        let mut line = format!("env HOME=/root CONTAINERS_REGISTRIES_CONF={REGISTRIES} podman");
        for option in self.options() {
            line.push(' ');
            line.push_str(&quoted(&option));
        }
        line
    }

    fn command(&self) -> Command {
        let mut command = Command::new("podman");
        command
            .args(self.options())
            .env("HOME", "/root")
            .env("CONTAINERS_REGISTRIES_CONF", REGISTRIES)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        command
    }

    /// Run Podman to its end and return what it printed.
    async fn ask(&self, arguments: &[&str]) -> Result<String> {
        let output = tokio::time::timeout(QUICK, self.command().args(arguments).output())
            .await
            .context("Podman did not answer")?
            .context("Podman could not be started")?;
        if !output.status.success() {
            bail!("{}", tail(&[output.stdout, output.stderr].concat()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    /// Whether the image of a release is there.
    pub async fn has_image(&self, image: &str) -> bool {
        self.ask(&["image", "exists", image]).await.is_ok()
    }

    /// Where the logins of an app are written for the time of its build:
    /// in memory, and for root alone.
    pub fn logins_path(&self, app_id: Uuid) -> PathBuf {
        PathBuf::from(format!("{}/logins/{app_id}.json", self.run))
    }

    /// Write the logins of an app where its build reads them.
    pub async fn write_logins(&self, app_id: Uuid, registries: &[Registry]) -> Result<PathBuf> {
        let path = self.logins_path(app_id);
        let dir = path.parent().context("the logins have no directory")?;
        tokio::fs::create_dir_all(dir).await?;
        let _ = tokio::fs::remove_file(&path).await;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path).await?;
        tokio::io::AsyncWriteExt::write_all(&mut file, logins(registries).as_bytes()).await?;
        tokio::io::AsyncWriteExt::flush(&mut file).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await?;
        }
        Ok(path)
    }

    /// The script that builds `dockerfile` in the directory it is run in,
    /// logged in from `logins` where the app has any.
    pub fn build_script(
        &self,
        app_id: Uuid,
        image: &str,
        dockerfile: &str,
        logins: Option<&Path>,
    ) -> String {
        let authfile = logins
            .map(|path| format!(" --authfile {}", quoted(&path.to_string_lossy())))
            .unwrap_or_default();
        format!(
            "exec {} build{authfile} --format docker --network host --layers --label merkeb.app={} -t {} -f {} .",
            self.line(),
            app_id.simple(),
            quoted(image),
            quoted(dockerfile),
        )
    }

    /// The script that runs a container until it ends.
    pub fn run_script(&self, run: &Run<'_>) -> String {
        let mut script = format!(
            "exec {} run --rm --replace --name {} --label merkeb.app={}",
            self.line(),
            quoted(run.name),
            run.app_id.simple(),
        );
        // In the unit it is started from, so that what the unit is limited
        // to and what is measured of it are the container's.
        script.push_str(" --cgroups=split --network host --pull=never --log-driver none");
        // Which process on the server it is, for the unit's stop.
        script.push_str(&format!(" --pidfile \"${}\"", crate::launch::PIDFILE_ENV));
        script.push_str(&format!(
            " --uidmap 0:{first}:{IDS} --gidmap 0:{first}:{IDS}",
            first = run.first_id
        ));
        script.push_str(" --security-opt no-new-privileges --cap-drop NET_RAW");
        if let Some(init) = &self.init {
            script.push_str(&format!(" --init --init-path {}", quoted(init)));
        }
        if let Some(megabytes) = run.memory_mb.filter(|megabytes| *megabytes > 0) {
            // Memory, not memory and then the disk.
            script.push_str(&format!(
                " --memory {megabytes}m --memory-swap {megabytes}m"
            ));
        }
        script.push_str(&format!(
            " --env-file {}",
            quoted(&run.variables.path.display().to_string())
        ));
        for name in run.variables.passed.keys() {
            script.push_str(&format!(" --env {name}"));
        }
        for path in run.persist {
            script.push_str(&format!(
                " -v {}:{}",
                quoted(&volume(run.app_id, path)),
                quoted(path)
            ));
        }
        match run.command {
            Some(command) => script.push_str(&format!(
                " --entrypoint /bin/sh {} -c {}",
                quoted(run.image),
                quoted(command)
            )),
            None => {
                script.push(' ');
                script.push_str(&quoted(run.image));
            }
        }
        script
    }

    /// The names of what is listed for an app.
    async fn listed(&self, arguments: &[&str], app_id: Uuid) -> Vec<String> {
        let filter = format!("label=merkeb.app={}", app_id.simple());
        let mut all = arguments.to_vec();
        all.extend(["--filter", &filter]);
        self.ask(&all)
            .await
            .map(|out| {
                out.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Remove the images of releases that are gone, and the containers of
    /// units that are. `releases` are the ones still on the disk, `units`
    /// the ones still running.
    pub async fn prune(&self, app_id: Uuid, releases: &[Uuid], units: &[String]) {
        let containers = self
            .listed(
                &["ps", "--all", "--sync", "--format", "{{.Names}} {{.State}}"],
                app_id,
            )
            .await;
        for line in containers {
            let Some((name, state)) = line.split_once(' ') else {
                continue;
            };
            let in_use = units
                .iter()
                .any(|unit| unit.trim_end_matches(".service") == name);
            if in_use || state.trim().eq_ignore_ascii_case("running") {
                continue;
            }
            let _ = self
                .ask(&["rm", "--force", "--volumes", "--ignore", name])
                .await;
        }
        let kept: Vec<String> = releases.iter().map(|id| image(app_id, *id)).collect();
        for image in self
            .listed(&["images", "--format", "{{.Repository}}:{{.Tag}}"], app_id)
            .await
        {
            if image.starts_with("localhost/merkeb/") && !kept.contains(&image) {
                let _ = self.ask(&["rmi", "--force", &image]).await;
            }
        }
        // What only an image that is gone was built on.
        let _ = self.ask(&["image", "prune", "--force"]).await;
    }

    /// Remove everything of an app that no longer exists here: its
    /// containers, its images and what its containers kept.
    pub async fn remove_app(&self, app_id: Uuid) {
        for name in self
            .listed(&["ps", "--all", "--format", "{{.Names}}"], app_id)
            .await
        {
            let _ = self
                .ask(&["rm", "--force", "--volumes", "--ignore", &name])
                .await;
        }
        self.prune(app_id, &[], &[]).await;
        let prefix = format!("merkeb-{}-", app_id.simple());
        if let Ok(volumes) = self.ask(&["volume", "ls", "--format", "{{.Name}}"]).await {
            for volume in volumes.lines().map(str::trim) {
                if volume.starts_with(&prefix) {
                    let _ = self.ask(&["volume", "rm", "--force", volume]).await;
                }
            }
        }
    }
}

/// The first of the ids the containers of an app run as. Every app has a
/// range of its own, which it keeps: what its containers wrote into a
/// volume stays theirs.
pub async fn first_id(apps: &Path, app_id: Uuid) -> Result<u32> {
    static CHOOSING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one_at_a_time = CHOOSING.lock().await;
    let apps = apps.to_path_buf();
    tokio::task::spawn_blocking(move || choose_range(&apps, app_id))
        .await
        .context("range task failed")?
}

fn range_of(app_dir: &Path) -> Option<u32> {
    std::fs::read_to_string(app_dir.join(RANGE_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()
        .filter(|range| *range < RANGES)
}

fn choose_range(apps: &Path, app_id: Uuid) -> Result<u32> {
    let own = apps.join(app_id.to_string());
    if let Some(range) = range_of(&own) {
        return Ok(FIRST_ID + range * IDS);
    }
    let taken: Vec<u32> = std::fs::read_dir(apps)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| range_of(&entry.path()))
                .collect()
        })
        .unwrap_or_default();
    let range = (0..RANGES)
        .find(|range| !taken.contains(range))
        .context("Every range of user ids for containers is taken on this server")?;
    std::fs::create_dir_all(&own)?;
    std::fs::write(own.join(RANGE_FILE), range.to_string())?;
    Ok(FIRST_ID + range * IDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> Engine {
        parse(
            "root=/var/lib/merkeb/containers/storage\nrun=/run/merkeb/containers\ndriver=overlay\ninit=/usr/libexec/podman/catatonit\n",
        )
        .unwrap()
    }

    #[test]
    fn settings_are_read_whole_or_not_at_all() {
        assert_eq!(engine().driver, "overlay");
        assert_eq!(
            engine().init.as_deref(),
            Some("/usr/libexec/podman/catatonit")
        );
        assert_eq!(parse("root=/a\nrun=/b\n"), None);
        // Without a first process to give them, containers still run.
        assert_eq!(
            parse("root=/a\nrun=/b\ndriver=vfs\ninit=\n").unwrap().init,
            None
        );
        assert_eq!(parse("root=/a\nrun=/b\ndriver=\n"), None);
    }

    #[test]
    fn variables_go_where_they_arrive_whole() {
        let env = BTreeMap::from([
            ("PLAIN".to_string(), "a b=c # \"d\" $e".to_string()),
            ("EMPTY".to_string(), String::new()),
            ("KEY".to_string(), "line one\nline two".to_string()),
            ("LONG".to_string(), "x".repeat(LINE_LIMIT + 1)),
            ("PATH".to_string(), "/a\n/b".to_string()),
            ("HOME".to_string(), "/srv/app".to_string()),
            ("bad name".to_string(), "x".to_string()),
        ]);
        let variables = Variables::of(&env);
        // On a line of its own, exactly as it is: nothing is quoted.
        assert_eq!(
            variables.file,
            "EMPTY=\nHOME=/srv/app\nPLAIN=a b=c # \"d\" $e\n"
        );
        assert_eq!(variables.passed.keys().collect::<Vec<_>>(), ["KEY", "LONG"]);
        // Podman would read this one itself.
        assert_eq!(variables.dropped, ["PATH"]);
    }

    #[test]
    fn a_container_is_run_in_its_unit_as_users_of_its_own() {
        let variables = Variables {
            path: PathBuf::from("/run/x/it's.vars"),
            passed: BTreeMap::from([("KEY".to_string(), "a\nb".to_string())]),
            ..Variables::default()
        };
        let app_id = Uuid::nil();
        let persist = vec!["/app/uploads".to_string()];
        let script = engine().run_script(&Run {
            app_id,
            name: "merkeb-app-x",
            image: "localhost/merkeb/a:b",
            command: Some("echo 'hi'"),
            variables: &variables,
            persist: &persist,
            memory_mb: Some(256),
            first_id: FIRST_ID + IDS,
        });
        assert!(script.starts_with(
            "exec env HOME=/root CONTAINERS_REGISTRIES_CONF=/etc/merkeb/registries.conf podman '--root' '/var/lib/merkeb/containers/storage' '--runroot' '/run/merkeb/containers' '--tmpdir' '/run/merkeb/containers/libpod' '--storage-driver' 'overlay' '--events-backend' 'none' run --rm --replace --name 'merkeb-app-x' "
        ), "{script}");
        for part in [
            " --cgroups=split --network host --pull=never --log-driver none --pidfile \"$MERKEB_PIDFILE\" ",
            " --uidmap 0:1879113728:65536 --gidmap 0:1879113728:65536 ",
            " --memory 256m --memory-swap 256m ",
            " --init --init-path '/usr/libexec/podman/catatonit' ",
            " --env-file '/run/x/it'\\''s.vars' --env KEY ",
            " -v 'merkeb-00000000000000000000000000000000-app_uploads-",
            ":'/app/uploads' ",
        ] {
            assert!(script.contains(part), "{part} is not in {script}");
        }
        assert!(
            script.ends_with(" --entrypoint /bin/sh 'localhost/merkeb/a:b' -c 'echo '\\''hi'\\'''"),
            "{script}"
        );
    }

    #[test]
    fn what_the_image_starts_is_run_when_no_command_is_given() {
        let variables = Variables::default();
        let script = engine().run_script(&Run {
            app_id: Uuid::nil(),
            name: "n",
            image: "localhost/merkeb/a:b",
            command: None,
            variables: &variables,
            persist: &[],
            memory_mb: None,
            first_id: FIRST_ID,
        });
        assert!(
            script.ends_with(" --env-file '' 'localhost/merkeb/a:b'"),
            "{script}"
        );
        assert!(!script.contains("--memory"));
    }

    #[test]
    fn volumes_of_different_paths_differ() {
        let app_id = Uuid::nil();
        assert_ne!(volume(app_id, "/a/b"), volume(app_id, "/a_b"));
        assert_eq!(volume(app_id, "/a/b"), volume(app_id, "/a/b"));
        assert!(
            volume(app_id, "/a/b")
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
    }

    #[test]
    fn every_app_gets_a_range_of_its_own_and_keeps_it() {
        let apps = std::env::temp_dir().join(format!("merkeb-ranges-{}", Uuid::new_v4()));
        let (one, two) = (Uuid::new_v4(), Uuid::new_v4());
        let first = choose_range(&apps, one).unwrap();
        let second = choose_range(&apps, two).unwrap();
        assert_eq!(first, FIRST_ID);
        assert_eq!(second, FIRST_ID + IDS);
        assert_eq!(choose_range(&apps, one).unwrap(), first);
        // The range of an app that is gone is given out again.
        std::fs::remove_dir_all(apps.join(one.to_string())).unwrap();
        assert_eq!(choose_range(&apps, Uuid::new_v4()).unwrap(), FIRST_ID);
        // The last id handed out is below 2^31.
        assert!(u64::from(FIRST_ID) + u64::from(RANGES) * u64::from(IDS) <= 1 << 31);
        std::fs::remove_dir_all(&apps).unwrap();
    }
    #[test]
    fn logins_are_written_as_podman_reads_them() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"ada:s3cret?>"), "YWRhOnMzY3JldD8+");
        let written = logins(&[
            Registry {
                host: "ghcr.io".to_string(),
                username: "ada".to_string(),
                password: "s3cret?>".to_string(),
            },
            Registry {
                host: "registry.example.com:5000".to_string(),
                username: "bot".to_string(),
                password: "a \"quoted\" one".to_string(),
            },
        ]);
        let read: serde_json::Value = serde_json::from_str(&written).unwrap();
        assert_eq!(read["auths"]["ghcr.io"]["auth"], "YWRhOnMzY3JldD8+");
        assert_eq!(
            read["auths"]["registry.example.com:5000"]["auth"],
            base64(b"bot:a \"quoted\" one")
        );
        assert_eq!(read["auths"].as_object().unwrap().len(), 2);
    }

    #[test]
    fn a_registry_that_refused_is_told_from_a_build_that_failed() {
        let said = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        assert_eq!(
            refused_at(&said(&[
                "STEP 1/4: FROM localhost:18500/st/base:latest",
                "Trying to pull localhost:18500/st/base:latest...",
                "Error: creating build container: initializing source docker://localhost:18500/st/base:latest: reading manifest latest in localhost:18500/st/base: unauthorized: authentication required",
            ])),
            Some("localhost:18500".to_string())
        );
        assert_eq!(
            refused_at(&said(&[
                "Error: creating build container: initializing source docker://ghcr.io/team/base:1: reading manifest 1 in ghcr.io/team/base: denied: denied",
            ])),
            Some("ghcr.io".to_string())
        );
        assert_eq!(
            refused_at(&said(&[
                "Error: creating build container: initializing source docker://team/private:latest: reading manifest latest in docker.io/team/private: requested access to the resource is denied",
            ])),
            Some("team".to_string())
        );
        // Said without the image: refused, at a registry not named.
        assert_eq!(
            refused_at(&said(&["Error: unauthorized: authentication required"])),
            Some(String::new())
        );
        assert_eq!(
            refused_at(&said(&[
                "STEP 3/4: RUN make",
                "make: *** No targets specified and no makefile found.  Stop.",
                "Error: building at STEP \"RUN make\": while running runtime: exit status 2",
            ])),
            None
        );
    }

    #[test]
    fn a_build_is_given_the_logins_of_its_app() {
        let engine = parse(
            "root=/var/lib/merkeb/containers/storage\nrun=/run/merkeb/containers\ndriver=overlay\n",
        )
        .unwrap();
        let app = Uuid::nil();
        let without = engine.build_script(app, "merkeb/x:1", "Dockerfile", None);
        assert!(!without.contains("authfile"), "{without}");
        let with = engine.build_script(
            app,
            "merkeb/x:1",
            "Dockerfile",
            Some(&engine.logins_path(app)),
        );
        assert!(
            with.contains(" build --authfile '/run/merkeb/containers/logins/00000000-0000-0000-0000-000000000000.json' --format docker "),
            "{with}"
        );
    }

    #[test]
    fn an_app_without_logins_is_told_to_servers_as_before() {
        let spec: shared::AppSpec = serde_json::from_str(
            r#"{"app_id":"00000000-0000-0000-0000-000000000000","name":"web","generation":1,"desired":"RUNNING","release_id":"00000000-0000-0000-0000-000000000000","release_version":1,"config":{"command":"x","port":3000},"domains":[],"peers":[]}"#,
        )
        .unwrap();
        assert!(spec.registries.is_empty());
        // And one with logins is remembered on the disk without them.
        let mut with = spec.clone();
        with.registries.push(Registry {
            host: "ghcr.io".to_string(),
            username: "ada".to_string(),
            password: "s3cret".to_string(),
        });
        let kept = serde_json::to_string(&without_logins(&[with])).unwrap();
        assert!(
            !kept.contains("s3cret") && !kept.contains("ghcr.io"),
            "{kept}"
        );
        assert!(kept.contains("\"name\":\"web\""), "{kept}");
        assert!(!serde_json::to_string(&spec).unwrap().contains("registries"));
    }
}
