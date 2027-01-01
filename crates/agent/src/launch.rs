//! Starts the commands of an app: its build steps and the app itself.
//!
//! On a server (root, with systemd) every command runs in a systemd unit of
//! its own, as the app's own user. That gives each app a memory limit that is
//! enforced, a clean stop of everything it started, and a life independent
//! of the agent: upgrading or restarting the agent leaves apps running, and
//! the agent picks them up again when it is back.
//!
//! Anywhere else the command is a child process of the agent.

use crate::logs::LogSink;
use crate::process::{ProcessTree, describe_exit};
use crate::sandbox::{self, Identity};
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

/// The systemd slice all app units live in. The log follower matches on it.
pub const APPS_SLICE: &str = "merkeb-apps.slice";
const BUILDS_SLICE: &str = "merkeb-builds.slice";

/// Open files an app may hold. The default of 1024 is too low for servers.
const OPEN_FILES: &str = "65536";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Launcher {
    /// The systemd version when commands run in units; `None` for children.
    systemd: Option<u32>,
}

/// One command to run for an app.
pub struct Job<'a> {
    pub app_id: Uuid,
    /// The unit to run the app in. A name is made up when there is none.
    pub name: Option<&'a str>,
    pub command: &'a str,
    pub dir: &'a Path,
    pub env: &'a BTreeMap<String, String>,
    /// The user to run as. `None` runs as the agent's own user.
    pub user: Option<&'a Identity>,
    /// Where the files that describe the unit are written.
    pub run_dir: &'a Path,
    pub memory_mb: Option<i64>,
    pub stop_timeout: Duration,
    /// The command is Podman running a container. It is root, and what
    /// shuts the app in is the container, not the unit.
    pub contained: bool,
}

/// A command that is handed a file from outside merkeb, such as a dump
/// somebody uploaded: what is in the file must not be able to do anything
/// on this server.
pub struct Guarded<'a> {
    /// What the work is for. It is part of the unit's name.
    pub id: Uuid,
    pub command: &'a str,
    pub env: &'a BTreeMap<String, String>,
    /// Where the files that describe the unit are written.
    pub run_dir: &'a Path,
    /// The file the command reads on its standard input.
    pub input: &'a Path,
    /// How long the command may run.
    pub limit: Duration,
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq)]
pub struct Ended {
    pub clean: bool,
    pub text: String,
}

/// Runs a command (`systemd-run …`) and passes on what the unit it starts
/// writes into two named pipes, given first. The pipes are held open for
/// writing until the command ends, so that reading them neither waits for
/// a unit that never started nor ends before the unit has.
const RELAY: &str = r#"out="$1"; err="$2"; shift 2
rm -f "$out" "$err"
mkfifo -m 622 "$out" "$err" || exit 125
exec 3<>"$out" 4<>"$err"
cat "$out" 3>&- 4>&- &
cat "$err" >&2 3>&- 4>&- &
"$@" 3>&- 4>&-
code=$?
exec 3>&- 4>&-
wait
rm -f "$out" "$err"
exit "$code""#;

/// A path as one word of a shell script.
fn quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

impl Launcher {
    /// Units when the agent may create them, children otherwise.
    pub async fn detect() -> Self {
        if !sandbox::privileged() || !Path::new("/run/systemd/system").exists() {
            return Self { systemd: None };
        }
        let version = Command::new("systemctl")
            .arg("--version")
            .output()
            .await
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .nth(1)
                    .and_then(|number| number.parse().ok())
            });
        Self { systemd: version }
    }

    /// Children of the agent, whatever the machine offers.
    #[cfg(test)]
    pub fn children() -> Self {
        Self { systemd: None }
    }

    pub fn isolates(&self) -> bool {
        self.systemd.is_some()
    }

    /// The `-p` settings shared by builds and apps.
    fn properties(&self, job: &Job<'_>, env_file: &Path, unit: &str) -> Vec<String> {
        let mut properties = vec![
            format!("WorkingDirectory={}", job.dir.display()),
            format!("EnvironmentFile={}", env_file.display()),
            // What it uses is counted, whatever this machine counts by
            // default: `merkeb metrics` reads it.
            "MemoryAccounting=yes".to_string(),
            format!("LimitNOFILE={OPEN_FILES}"),
            // Each app's own output must not be dropped for being chatty;
            // the agent limits what it forwards.
            "LogRateLimitIntervalSec=0".to_string(),
        ];
        // From 258 on the processor is always counted, and asking for it
        // is answered with a warning in what the command prints.
        if self.systemd.is_some_and(|version| version < 258) {
            properties.push("CPUAccounting=yes".to_string());
        }
        let grace = job.stop_timeout.as_secs().max(1);
        if job.contained {
            // Podman puts the container into a part of the unit's own
            // group, which the unit has to be let divide. Podman sees the
            // server as it is: what it mounts must be there for the
            // agent too.
            properties.push("Delegate=yes".to_string());
            // A stop is put to the container by a command of the unit's
            // own, once, and waited for there. Left to Podman to pass on,
            // it did not reach the app on every system: on Ubuntu a stop
            // took all the time it was given.
            properties.push(format!(
                "Environment={PIDFILE_ENV}={}",
                Self::pidfile(job, unit).display()
            ));
            properties.push(format!(
                "ExecStop=/bin/sh {}",
                Self::stop_file(job, unit).display()
            ));
            properties.push("KillMode=mixed".to_string());
            properties.push(format!("TimeoutStopSec={}", grace + 10));
            return properties;
        }
        properties.push(format!("TimeoutStopSec={grace}"));
        properties.push("NoNewPrivileges=yes".to_string());
        properties.push("PrivateTmp=yes".to_string());
        if let Some(user) = job.user {
            properties.push(format!("User={}", user.name));
            properties.push(format!("Group={}", user.name));
        }
        if let Some(megabytes) = job.memory_mb.filter(|megabytes| *megabytes > 0) {
            properties.push(format!("MemoryMax={megabytes}M"));
        }
        // Other users' processes, and so their command lines, stay hidden.
        if self.systemd.is_some_and(|version| version >= 247) {
            properties.push("ProtectProc=invisible".to_string());
        }
        properties
    }

    /// Where Podman writes which process on the server is the first of
    /// the container.
    fn pidfile(job: &Job<'_>, unit: &str) -> PathBuf {
        job.run_dir.join(format!("{unit}.pid"))
    }

    fn stop_file(job: &Job<'_>, unit: &str) -> PathBuf {
        job.run_dir.join(format!("{unit}.stop"))
    }

    /// Write what a unit runs and the environment it runs with.
    async fn describe(job: &Job<'_>, unit: &str) -> Result<(PathBuf, PathBuf)> {
        tokio::fs::create_dir_all(job.run_dir).await?;
        if job.contained {
            // What an earlier container of this name left names a process
            // that is somebody else's by now.
            let pidfile = Self::pidfile(job, unit);
            tokio::fs::remove_file(&pidfile).await.ok();
            tokio::fs::write(
                Self::stop_file(job, unit),
                stop_script(&pidfile, unit, job.stop_timeout),
            )
            .await?;
        }
        let script = job.run_dir.join(format!("{unit}.sh"));
        let env_file = job.run_dir.join(format!("{unit}.env"));
        tokio::fs::write(&script, format!("{}\n", job.command)).await?;
        let env = env_file_content(job.env);
        let target = env_file.clone();
        tokio::task::spawn_blocking(move || sandbox::write_private(&target, env.as_bytes()))
            .await
            .context("write task failed")??;
        Ok((script, env_file))
    }

    /// Run a build step to its end. Its output arrives on the pipes of the
    /// returned step.
    pub async fn step(&self, job: &Job<'_>) -> Result<Step> {
        if self.systemd.is_none() {
            let tree = ProcessTree::spawn(job.command, job.dir, job.env)?;
            return Ok(Step { tree, unit: None });
        }
        let unit = format!(
            "merkeb-build-{}-{}",
            job.app_id.simple(),
            &Uuid::new_v4().simple().to_string()[..8]
        );
        let (script, env_file) = Self::describe(job, &unit).await?;
        let properties = self.properties(job, &env_file, &unit);
        Self::relayed(&unit, job.run_dir, &script, properties).await
    }

    /// The `-p` settings of a command that is handed a file from outside:
    /// it runs as a user that exists for this one run and owns nothing,
    /// sees the system read-only, and reaches this machine's own
    /// addresses and no other.
    fn guard(&self, job: &Guarded<'_>, env_file: &Path) -> Vec<String> {
        let mut properties = vec![
            "WorkingDirectory=/".to_string(),
            format!("EnvironmentFile={}", env_file.display()),
            // Opened for the command: it could not open the file itself.
            format!("StandardInput=file:{}", job.input.display()),
            "DynamicUser=yes".to_string(),
            "NoNewPrivileges=yes".to_string(),
            "PrivateTmp=yes".to_string(),
            "PrivateDevices=yes".to_string(),
            "ProtectSystem=strict".to_string(),
            "ProtectHome=yes".to_string(),
            "ProtectKernelTunables=yes".to_string(),
            "ProtectKernelModules=yes".to_string(),
            "ProtectControlGroups=yes".to_string(),
            // Shared memory outlives a process, and is everybody's.
            "InaccessiblePaths=-/dev/shm".to_string(),
            "InaccessiblePaths=-/dev/mqueue".to_string(),
            "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6".to_string(),
            "IPAddressDeny=any".to_string(),
            "IPAddressAllow=localhost".to_string(),
            "TasksMax=64".to_string(),
            format!("RuntimeMaxSec={}", job.limit.as_secs().max(1)),
            "TimeoutStopSec=5".to_string(),
        ];
        if self.systemd.is_some_and(|version| version >= 242) {
            properties.push("RestrictSUIDSGID=yes".to_string());
        }
        if self.systemd.is_some_and(|version| version >= 247) {
            properties.push("ProtectProc=invisible".to_string());
        }
        properties
    }

    /// Run a command that reads a file from outside merkeb, shut off from
    /// everything on this server. Only where commands run in units.
    pub async fn guarded(&self, job: &Guarded<'_>) -> Result<Step> {
        if self.systemd.is_none() {
            bail!("This server has no systemd to shut the command off with");
        }
        let unit = format!(
            "merkeb-build-{}-{}",
            job.id.simple(),
            &Uuid::new_v4().simple().to_string()[..8]
        );
        tokio::fs::create_dir_all(job.run_dir).await?;
        // The command's user is nobody in particular: it finds its script
        // and its pipes by being let through, not by owning anything.
        sandbox::set(job.run_dir, 0, 0, 0o711)?;
        let script = job.run_dir.join(format!("{unit}.sh"));
        let env_file = job.run_dir.join(format!("{unit}.env"));
        tokio::fs::write(&script, format!("{}\n", job.command)).await?;
        let env = env_file_content(job.env);
        let target = env_file.clone();
        tokio::task::spawn_blocking(move || sandbox::write_private(&target, env.as_bytes()))
            .await
            .context("write task failed")??;
        let properties = self.guard(job, &env_file);
        let step = Self::relayed(&unit, job.run_dir, &script, properties).await;
        // systemd has read it by the time the command runs or was refused.
        if step.is_err() {
            let _ = tokio::fs::remove_file(&env_file).await;
        }
        step
    }

    /// Start a unit whose output arrives on the pipes of the returned step.
    async fn relayed(
        unit: &str,
        run_dir: &Path,
        script: &Path,
        properties: Vec<String>,
    ) -> Result<Step> {
        // The step writes into two named pipes that it opens itself, and
        // the agent reads them. Handing systemd the agent's own pipes
        // (`systemd-run --pipe`) is refused where SELinux enforces.
        let out = run_dir.join(format!("{unit}.out"));
        let err = run_dir.join(format!("{unit}.err"));
        let launcher = run_dir.join(format!("{unit}.run"));
        tokio::fs::write(
            &launcher,
            format!(
                "exec >{} 2>{}\nexec /bin/sh {}\n",
                quoted(&out),
                quoted(&err),
                quoted(script)
            ),
        )
        .await?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", RELAY, "sh"]).arg(&out).arg(&err);
        cmd.arg("systemd-run")
            .args(["--wait", "--quiet", "--collect", "--unit", unit])
            .args(["--slice", BUILDS_SLICE]);
        for property in properties {
            cmd.arg("-p").arg(property);
        }
        cmd.arg("--").arg("/bin/sh").arg(&launcher);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);
        let tree = ProcessTree::run(cmd).context("could not run systemd-run")?;
        Ok(Step {
            tree,
            unit: Some(unit.to_string()),
        })
    }

    /// Start the app itself.
    pub async fn start(&self, job: &Job<'_>, logs: &LogSink) -> Result<Running> {
        if self.systemd.is_none() {
            let mut tree = ProcessTree::spawn(job.command, job.dir, job.env)?;
            if let Some(out) = tree.take_stdout() {
                logs.pipe(job.app_id, "stdout", out);
            }
            if let Some(err) = tree.take_stderr() {
                logs.pipe(job.app_id, "stderr", err);
            }
            return Ok(Running::Child(Box::new(tree)));
        }
        let unit = job
            .name
            .map(str::to_string)
            .unwrap_or_else(|| unit_name(job.app_id));
        // What is left of an earlier run under this name must be gone.
        let _ = Command::new("systemctl")
            .args(["reset-failed", &unit])
            .output()
            .await;
        let (script, env_file) = Self::describe(job, &unit).await?;
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--quiet", "--unit", &unit, "--slice", APPS_SLICE]);
        for property in self.properties(job, &env_file, &unit) {
            cmd.arg("-p").arg(property);
        }
        if job.memory_mb.is_some_and(|megabytes| megabytes > 0) {
            // The limit is on memory, not on memory and then the disk: an
            // app over it is stopped at once instead of first filling the
            // swap space every other app and every build shares.
            cmd.arg("-p").arg("MemorySwapMax=0");
        }
        cmd.arg("--").arg("/bin/sh").arg(&script);
        let output = cmd
            .stdin(Stdio::null())
            .output()
            .await
            .context("could not run systemd-run")?;
        if !output.status.success() {
            bail!(
                "systemd refused to start the app: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Running::Unit(Unit::load(unit).await))
    }

    /// The unit of an app that kept running while the agent was away.
    pub async fn adopt(&self, unit: &str) -> Option<Running> {
        self.systemd?;
        let state = show(unit, &["ActiveState"]).await;
        match state.get("ActiveState").map(String::as_str) {
            Some("active" | "activating") => {
                Some(Running::Unit(Unit::load(unit.to_string()).await))
            }
            _ => None,
        }
    }

    /// Stop every unit of an app except `keep`: instances left behind by a
    /// crash of the agent, or all of them when the app is removed.
    pub async fn stop_others(&self, app_id: Uuid, keep: &[&str]) {
        if self.systemd.is_none() {
            return;
        }
        let pattern = format!("{}*", unit_prefix(app_id));
        let Ok(output) = Command::new("systemctl")
            .args(["list-units", "--plain", "--no-legend", "--all", &pattern])
            .output()
            .await
        else {
            return;
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some(name) = line.split_whitespace().next() else {
                continue;
            };
            let name = name.trim_end_matches(".service");
            if !keep.contains(&name) {
                stop_unit(name, Duration::from_secs(30)).await;
            }
        }
    }

    /// Stop builds that were running when an earlier agent went away.
    pub async fn stop_stale_builds(&self) {
        if self.systemd.is_some() {
            let _ = Command::new("systemctl")
                .args(["stop", "merkeb-build-*"])
                .output()
                .await;
        }
    }
}

/// The start of the unit names of one app. The log follower reads the app
/// back out of it.
pub fn unit_prefix(app_id: Uuid) -> String {
    format!("merkeb-app-{}-", app_id.simple())
}

/// A fresh unit name for an app.
pub fn unit_name(app_id: Uuid) -> String {
    format!(
        "{}{}",
        unit_prefix(app_id),
        &Uuid::new_v4().simple().to_string()[..8]
    )
}

/// The app a unit name belongs to.
pub fn app_of_unit(unit: &str) -> Option<Uuid> {
    let rest = unit.strip_prefix("merkeb-app-")?;
    Uuid::parse_str(rest.get(..32)?).ok()
}

/// The name Podman's script finds the place for its pidfile under.
pub const PIDFILE_ENV: &str = "MERKEB_PIDFILE";

/// What stops the container of a unit: its first process is asked to end,
/// once, and given `grace` to do so. Then it is killed, which ends every
/// process of the container. Podman is waited for after that, so that
/// nothing is left for systemd to signal.
fn stop_script(pidfile: &Path, unit: &str, grace: Duration) -> String {
    let unit = unit.trim_end_matches(".service");
    let tries = grace.as_secs().max(1) * 5;
    format!(
        "pid=\"$(cat {pidfile} 2>/dev/null || true)\"\n\
case \"$pid\" in '' | *[!0-9]*) exit 0 ;; esac\n\
# Only a process of this unit is this container.\n\
grep -qF {unit} \"/proc/$pid/cgroup\" 2>/dev/null || exit 0\n\
# A first process that does not handle the request would never see it:\n\
# the kernel keeps it from the first process of a container. What the\n\
# request does to any other process that does not handle it is done.\n\
caught=\"$(sed -n 's/^SigCgt:[[:space:]]*//p' \"/proc/$pid/status\" 2>/dev/null)\"\n\
case \"$caught\" in\n\
    *[4567cdefCDEF]???) kill -TERM \"$pid\" 2>/dev/null || exit 0 ;;\n\
    ?*) kill -KILL \"$pid\" 2>/dev/null || exit 0 ;;\n\
    *) kill -TERM \"$pid\" 2>/dev/null || exit 0 ;;\n\
esac\n\
n=0\n\
while kill -0 \"$pid\" 2>/dev/null; do\n\
    n=$((n + 1))\n\
    if [ \"$n\" -gt {tries} ]; then\n\
        kill -KILL \"$pid\" 2>/dev/null\n\
        break\n\
    fi\n\
    sleep 0.2\n\
done\n\
n=0\n\
while [ -n \"${{MAINPID:-}}\" ] && kill -0 \"$MAINPID\" 2>/dev/null && [ \"$n\" -lt 40 ]; do\n\
    n=$((n + 1))\n\
    sleep 0.2\n\
done\n\
exit 0\n",
        pidfile = quoted(pidfile),
        unit = quoted(Path::new(unit)),
    )
}

/// The environment in the form systemd reads from a file: one `NAME="value"`
/// per variable. Inside the quotes a value may span lines.
fn env_file_content(env: &BTreeMap<String, String>) -> String {
    let mut content = String::new();
    for (name, value) in env {
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid || value.contains('\0') {
            continue;
        }
        content.push_str(name);
        content.push_str("=\"");
        for c in value.chars() {
            if matches!(c, '\\' | '"' | '$' | '`') {
                content.push('\\');
            }
            content.push(c);
        }
        content.push_str("\"\n");
    }
    content
}

async fn show(unit: &str, properties: &[&str]) -> BTreeMap<String, String> {
    let mut cmd = Command::new("systemctl");
    cmd.arg("show").arg(unit);
    for property in properties {
        cmd.arg("-p").arg(property);
    }
    let Ok(output) = cmd.output().await else {
        return BTreeMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

async fn stop_unit(unit: &str, grace: Duration) {
    let stop = Command::new("systemctl").args(["stop", unit]).output();
    if tokio::time::timeout(grace + Duration::from_secs(15), stop)
        .await
        .is_err()
    {
        let _ = Command::new("systemctl")
            .args(["kill", "--signal=KILL", unit])
            .output()
            .await;
    }
    let _ = Command::new("systemctl")
        .args(["reset-failed", unit])
        .output()
        .await;
}

/// A build step under way. Dropping it ends the step.
pub struct Step {
    tree: ProcessTree,
    unit: Option<String>,
}

impl Step {
    /// What the step writes as errors, for the caller to read itself.
    pub fn errors(&mut self) -> Option<tokio::process::ChildStderr> {
        self.tree.take_stderr()
    }

    /// Wait for the step to end. What it prints is dropped.
    pub async fn ended(mut self) -> Result<std::process::ExitStatus> {
        let printed = self.tree.take_stdout().map(|mut out| {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut out, &mut tokio::io::sink()).await;
            })
        });
        let status = self.tree.wait().await?;
        if let Some(task) = printed {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
        self.unit = None;
        Ok(status)
    }

    /// Send the step's output to the app's log, wait for it to finish and
    /// say how it ended.
    pub async fn finish(self, logs: &LogSink, app_id: Uuid) -> Result<Ended> {
        self.finish_keeping(logs, app_id, None).await
    }

    /// As `finish`, and the last lines the step wrote are kept in `kept`.
    pub async fn finish_keeping(
        mut self,
        logs: &LogSink,
        app_id: Uuid,
        kept: Option<&crate::logs::Kept>,
    ) -> Result<Ended> {
        let stdout = self
            .tree
            .take_stdout()
            .map(|out| logs.pipe_keeping(app_id, "stdout", out, kept.cloned()));
        let stderr = self
            .tree
            .take_stderr()
            .map(|err| logs.pipe_keeping(app_id, "stderr", err, kept.cloned()));
        let status = self.tree.wait().await?;
        // A background process the step left behind may still hold the
        // pipes open; the step itself is over.
        for task in [stdout, stderr].into_iter().flatten() {
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
        self.unit = None;
        Ok(Ended {
            clean: status.success(),
            text: describe_exit(&status),
        })
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        // Ending `systemd-run` does not end the unit it started.
        if let Some(unit) = self.unit.take() {
            let _ = std::process::Command::new("systemctl")
                .args(["stop", "--no-block", &unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

/// A started app.
pub enum Running {
    Child(Box<ProcessTree>),
    Unit(Unit),
}

pub struct Unit {
    name: String,
    /// Where the kernel lists the unit's processes. `None` when the unit
    /// was already gone by the time it was looked at.
    cgroup: Option<PathBuf>,
    pid: u32,
}

impl Unit {
    async fn load(name: String) -> Self {
        let state = show(&name, &["ControlGroup", "MainPID"]).await;
        let cgroup = state
            .get("ControlGroup")
            .filter(|path| !path.is_empty())
            .map(|path| Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/')));
        let pid = state
            .get("MainPID")
            .and_then(|pid| pid.parse().ok())
            .unwrap_or(0);
        Self { name, cgroup, pid }
    }

    async fn alive(&self) -> bool {
        let Some(cgroup) = &self.cgroup else {
            return false;
        };
        match tokio::fs::read_to_string(cgroup.join("cgroup.events")).await {
            Ok(events) => !events.lines().any(|line| line.trim() == "populated 0"),
            Err(_) => false,
        }
    }

    async fn ended(&self) -> Ended {
        let state = show(&self.name, &["Result", "ExecMainStatus", "ExecMainCode"]).await;
        let result = state.get("Result").map(String::as_str).unwrap_or("success");
        let code = state
            .get("ExecMainStatus")
            .map(String::as_str)
            .unwrap_or("0");
        let ended = match result {
            // A unit that ended well is forgotten by systemd at once.
            "success" | "" => Ended {
                clean: true,
                text: "exit code 0".to_string(),
            },
            "oom-kill" => Ended {
                clean: false,
                text: "it used more memory than it is allowed and was stopped".to_string(),
            },
            "exit-code" => Ended {
                clean: false,
                text: match code {
                    "127" => "exit code 127: a command was not found. Check `command` and `runtime` in merkeb.toml".to_string(),
                    code => format!("exit code {code}"),
                },
            },
            "signal" | "core-dump" => Ended {
                clean: false,
                text: "killed by a signal".to_string(),
            },
            other => Ended {
                clean: false,
                text: format!("stopped by the system ({other})"),
            },
        };
        let _ = Command::new("systemctl")
            .args(["reset-failed", &self.name])
            .output()
            .await;
        ended
    }
}

impl Running {
    pub fn pid(&self) -> u32 {
        match self {
            Running::Child(tree) => tree.pid(),
            Running::Unit(unit) => unit.pid,
        }
    }

    /// The unit name, for finding the app again after an agent restart.
    pub fn unit(&self) -> Option<&str> {
        match self {
            Running::Child(_) => None,
            Running::Unit(unit) => Some(&unit.name),
        }
    }

    /// Resolves when the app is no longer running.
    pub async fn exited(&mut self) -> Ended {
        match self {
            Running::Child(tree) => match tree.wait().await {
                Ok(status) => Ended {
                    clean: status.success(),
                    text: describe_exit(&status),
                },
                Err(e) => Ended {
                    clean: false,
                    text: format!("wait failed: {e}"),
                },
            },
            Running::Unit(unit) => {
                while unit.alive().await {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                unit.ended().await
            }
        }
    }

    /// Ask the app to stop and end whatever is left after `grace`.
    pub async fn stop(self, grace: Duration) {
        match self {
            Running::Child(tree) => tree.stop(grace).await,
            Running::Unit(unit) => stop_unit(&unit.name, grace).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_container_is_stopped_by_its_first_process_and_only_in_its_unit() {
        let script = stop_script(
            Path::new("/run/x/merkeb-app-1.pid"),
            "merkeb-app-1.service",
            Duration::from_secs(10),
        );
        assert!(
            script.starts_with("pid=\"$(cat '/run/x/merkeb-app-1.pid' 2>/dev/null || true)\"\n")
        );
        assert!(script.contains("grep -qF 'merkeb-app-1' \"/proc/$pid/cgroup\""));
        assert!(script.contains("kill -TERM \"$pid\""));
        // SIGTERM is the fifteenth: the 4 in the fourth digit from the end.
        assert!(script.contains("*[4567cdefCDEF]???) kill -TERM"));
        assert!(script.contains("?*) kill -KILL \"$pid\""));
        // Ten seconds, looked at five times a second.
        assert!(script.contains("if [ \"$n\" -gt 50 ]; then\nkill -KILL \"$pid\""));
        assert!(script.contains("${MAINPID:-}"));
    }

    #[test]
    fn unit_names_carry_the_app() {
        let id = Uuid::new_v4();
        let unit = format!("{}1a2b3c4d", unit_prefix(id));
        assert_eq!(app_of_unit(&unit), Some(id));
        assert_eq!(app_of_unit(&format!("{unit}.service")), Some(id));
        assert_eq!(app_of_unit("merkeb-agent"), None);
        assert_eq!(app_of_unit("merkeb-app-short"), None);
    }

    #[test]
    fn environment_files_keep_awkward_values_whole() {
        let env = BTreeMap::from([
            ("PLAIN".to_string(), "value".to_string()),
            (
                "QUOTED".to_string(),
                "say \"hi\" for $5 `now` \\ done".to_string(),
            ),
            ("LINES".to_string(), "one\ntwo".to_string()),
            ("bad name".to_string(), "x".to_string()),
            ("1BAD".to_string(), "x".to_string()),
        ]);
        let content = env_file_content(&env);
        assert!(content.contains("PLAIN=\"value\"\n"));
        assert!(content.contains(r#"QUOTED="say \"hi\" for \$5 \`now\` \\ done""#));
        assert!(content.contains("LINES=\"one\ntwo\"\n"));
        assert!(!content.contains("bad name"));
        assert!(!content.contains("1BAD"));
    }

    #[tokio::test]
    async fn a_file_from_outside_is_read_by_nobody_with_nothing() {
        let env = BTreeMap::new();
        let job = Guarded {
            id: Uuid::new_v4(),
            command: "exec psql -f -",
            env: &env,
            run_dir: Path::new("/var/lib/merkeb/agent/database-run"),
            input: Path::new("/var/lib/merkeb/agent/databases/x.dump"),
            limit: Duration::from_secs(90),
        };
        let old = Launcher { systemd: Some(239) };
        let properties = old.guard(&job, Path::new("/run/x.env"));
        for needed in [
            "DynamicUser=yes",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "PrivateTmp=yes",
            "PrivateDevices=yes",
            "InaccessiblePaths=-/dev/shm",
            "IPAddressDeny=any",
            "IPAddressAllow=localhost",
            "RuntimeMaxSec=90",
            "EnvironmentFile=/run/x.env",
            "StandardInput=file:/var/lib/merkeb/agent/databases/x.dump",
        ] {
            assert!(properties.iter().any(|p| p == needed), "{needed}");
        }
        // It is never given a user of this server to run as.
        assert!(!properties.iter().any(|p| p.starts_with("User=")));
        // Settings an old systemd does not know would stop the unit.
        assert!(!properties.iter().any(|p| p.starts_with("ProtectProc")));
        assert!(!properties.iter().any(|p| p.starts_with("RestrictSUIDSGID")));
        let new = Launcher { systemd: Some(252) };
        let properties = new.guard(&job, Path::new("/run/x.env"));
        assert!(properties.iter().any(|p| p == "ProtectProc=invisible"));
        assert!(properties.iter().any(|p| p == "RestrictSUIDSGID=yes"));

        // Without units there is nothing to shut the command off with.
        assert!(Launcher::children().guarded(&job).await.is_err());
    }

    #[tokio::test]
    async fn a_child_reports_how_it_ended() {
        let (logs, _lines) = LogSink::capture();
        let dir = std::env::temp_dir();
        let env = BTreeMap::new();
        let job = Job {
            app_id: Uuid::new_v4(),
            name: None,
            command: "exit 4",
            dir: &dir,
            env: &env,
            user: None,
            run_dir: &dir,
            memory_mb: None,
            stop_timeout: Duration::from_secs(1),
            contained: false,
        };
        let mut running = Launcher::children().start(&job, &logs).await.unwrap();
        let ended = running.exited().await;
        assert!(!ended.clean);
        assert_eq!(ended.text, "exit code 4");

        let step = Launcher::children().step(&job).await.unwrap();
        let ended = step.finish(&logs, job.app_id).await.unwrap();
        assert_eq!(ended.text, "exit code 4");
    }
}
