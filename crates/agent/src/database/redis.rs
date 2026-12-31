//! Redis databases.
//!
//! Redis has no databases with users of their own inside one server, so
//! every database is a server: its own process, port, password, system
//! user and directory, in a systemd unit that comes back by itself after a
//! crash or a restart of the machine. It listens on this machine only.
//! Where the system's packages have Valkey in the place of Redis, Valkey
//! serves: it speaks the same protocol and keeps the same files.
//!
//! What is written is kept: every write goes to a log on disk within a
//! second (`appendonly`), beside the snapshots Redis makes by itself.
//!
//! A backup is the snapshot (RDB) Redis hands a replica. A restore checks
//! the file with Redis's own checker, shut off from the server, before
//! anything is stopped; then the server is stopped, started on the file,
//! and its log is built anew. If it does not start on the file, what it
//! held is put back.

use super::{INSTALL_TIMEOUT, Loader, STATEMENT_LIMIT, TRANSFER_LIMIT, check, on_path, tail, tool};
use crate::sandbox;
use anyhow::{Context, Result, bail};
use shared::database::DatabaseSpec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use uuid::Uuid;

/// The script that installs Redis. Takes no arguments.
const INSTALLER: &str = "/usr/local/lib/merkeb/install-redis";
/// The ports the instances are given: below the ones the system hands
/// out by itself, above the ones apps get.
const PORTS: std::ops::Range<u16> = 30_000..32_000;
/// How an RDB file begins.
const MAGIC: &[u8] = b"REDIS";
/// How long an instance gets to answer after it was started.
const START_LIMIT: Duration = Duration::from_secs(60);

/// The programs of the Redis that is installed here.
struct Programs {
    server: PathBuf,
    cli: &'static str,
    check: &'static str,
}

fn programs() -> Option<Programs> {
    [
        ("redis-server", "redis-cli", "redis-check-rdb"),
        ("valkey-server", "valkey-cli", "valkey-check-rdb"),
    ]
    .into_iter()
    .find_map(|(server, cli, check)| {
        let server = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(server))
                .find(|path| path.is_file())
        })?;
        (on_path(cli) && on_path(check)).then_some(Programs { server, cli, check })
    })
}

/// Where the files of one database are, and what its unit is called.
pub(super) struct Place {
    dir: PathBuf,
    id: Uuid,
}

impl Place {
    pub(super) fn of(root: &Path, id: Uuid) -> Self {
        Self {
            dir: root.join(id.simple().to_string()),
            id,
        }
    }

    fn conf(&self) -> PathBuf {
        self.dir.join("redis.conf")
    }

    fn data(&self) -> PathBuf {
        self.dir.join("data")
    }

    fn unit(&self) -> String {
        unit_name(self.id)
    }

    fn unit_file(&self) -> PathBuf {
        Path::new("/etc/systemd/system").join(format!("{}.service", self.unit()))
    }
}

fn unit_name(id: Uuid) -> String {
    format!("merkeb-redis-{}", id.simple())
}

/// What an instance is started with. `log` says whether every write is
/// logged to disk: it is, except while a restore has the instance start
/// from a snapshot, which Redis only reads when there is no log to read.
fn conf(spec: &DatabaseSpec, port: u16, data: &Path, log: bool) -> String {
    format!(
        "# Written by merkeb for the database '{name}'. Changes made here are lost.\n\
         bind 127.0.0.1\n\
         port {port}\n\
         protected-mode yes\n\
         requirepass {password}\n\
         dir {data}\n\
         dbfilename dump.rdb\n\
         appendonly {log}\n\
         appendfsync everysec\n\
         save 900 1\n\
         save 300 10\n\
         save 60 10000\n\
         daemonize no\n\
         supervised no\n\
         logfile \"\"\n",
        name = spec.name,
        password = spec.password,
        data = data.display(),
        log = if log { "yes" } else { "no" },
    )
}

/// The unit an instance runs in: as its own user, with the system
/// read-only around it and nothing but its own directory to write to.
/// Whatever a client makes the server do, it does it in there.
fn unit(
    spec: &DatabaseSpec,
    programs: &Programs,
    user: &str,
    place: &Place,
    selinux: bool,
) -> String {
    // Where SELinux is on, a Redis started by systemd is held to the one
    // port and the one directory the system's own Redis has. These are
    // other ports and other directories, so the instance runs as any
    // service without a policy of its own does. What holds it in is the
    // rest of this unit.
    let context = if selinux {
        "SELinuxContext=system_u:system_r:unconfined_service_t:s0\n"
    } else {
        ""
    };
    format!(
        "# Written by merkeb. Changes made here are lost.\n\
         [Unit]\n\
         Description=Redis database {name} (merkeb)\n\
         After=network.target\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         ExecStart={server} {conf}\n\
         User={user}\n\
         Group={user}\n\
         {context}\
         Restart=always\n\
         RestartSec=2\n\
         TimeoutStopSec=60\n\
         LimitNOFILE=65536\n\
         NoNewPrivileges=yes\n\
         PrivateTmp=yes\n\
         PrivateDevices=yes\n\
         ProtectSystem=strict\n\
         ProtectHome=yes\n\
         ReadWritePaths={data}\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        name = spec.name,
        server = programs.server.display(),
        conf = place.conf().display(),
        data = place.data().display(),
    )
}

/// Whether SELinux is on here with the policy that has a Redis of its own
/// in it.
fn selinux() -> bool {
    Path::new("/sys/fs/selinux/enforce").exists() && Path::new("/etc/selinux/targeted").is_dir()
}

/// Whether a database that was made here has lost what runs it: its unit
/// or its user, as after merkeb was removed with the data kept and set up
/// again. Its files are what `create` then starts it on.
pub(super) fn needs_reviving(root: &Path, spec: &DatabaseSpec) -> bool {
    let place = Place::of(root, spec.id);
    place.conf().is_file()
        && (!place.unit_file().is_file() || sandbox::lookup(&sandbox::user_name(spec.id)).is_none())
}

/// The port a configuration names.
fn port_in(conf: &str) -> Option<u16> {
    conf.lines()
        .find_map(|line| line.strip_prefix("port "))
        .and_then(|port| port.trim().parse().ok())
}

/// Whether a configuration has every write logged.
fn logs_writes(conf: &str) -> bool {
    conf.lines().any(|line| line.trim() == "appendonly yes")
}

/// The ports the other instances were given, running or not.
fn taken(root: &Path) -> Vec<u16> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("redis.conf")).ok())
        .filter_map(|conf| port_in(&conf))
        .collect()
}

/// A port nothing listens on and no other instance was given.
fn free_port(root: &Path) -> Result<u16> {
    let taken = taken(root);
    let span = u128::from(PORTS.end - PORTS.start);
    for _ in 0..500 {
        let port = PORTS.start + (Uuid::new_v4().as_u128() % span) as u16;
        if !taken.contains(&port) && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    bail!(
        "No free port between {} and {} for the database",
        PORTS.start,
        PORTS.end
    )
}

async fn systemctl(args: &[&str]) -> Result<()> {
    let output = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .context("could not run systemctl")?;
    if !output.status.success() {
        bail!(
            "`systemctl {}` failed: {}",
            args.join(" "),
            tail(&output.stderr)
        );
    }
    Ok(())
}

/// Ask an instance something, the way a client does.
async fn ask(programs: &Programs, spec: &DatabaseSpec, port: u16, args: &[&str]) -> Result<String> {
    let output = Command::new(programs.cli)
        .args(["-h", "127.0.0.1", "-p", &port.to_string()])
        .args(args)
        // The password is in the environment, never on a command line.
        .env("REDISCLI_AUTH", &spec.password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(STATEMENT_LIMIT, output)
        .await
        .with_context(|| format!("`{}` did not answer", programs.cli))?
        .with_context(|| format!("`{}` could not be started", programs.cli))?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // The client ends well even when the server answered with an error.
    if !output.status.success() || said.starts_with("ERR") || said.starts_with("NOAUTH") {
        bail!(
            "Redis refused `{}`: {}",
            args.join(" "),
            if said.is_empty() {
                tail(&output.stderr)
            } else {
                said
            }
        );
    }
    Ok(said)
}

/// One line of what `INFO` says.
fn info<'a>(said: &'a str, name: &str) -> Option<&'a str> {
    said.lines()
        .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix(':'))
}

/// Wait until an instance answers and has read what is on its disk.
async fn answering(
    programs: &Programs,
    spec: &DatabaseSpec,
    place: &Place,
    port: u16,
) -> Result<()> {
    let started = std::time::Instant::now();
    let mut last: String;
    loop {
        match ask(programs, spec, port, &["info", "persistence"]).await {
            Ok(said) if info(&said, "loading") == Some("0") => return Ok(()),
            Ok(_) => last = "it is still reading its files".to_string(),
            Err(e) => last = format!("{e:#}"),
        }
        if started.elapsed() > START_LIMIT {
            let log = Command::new("journalctl")
                .args(["-u", &place.unit(), "-n", "5", "--no-pager", "-o", "cat"])
                .output()
                .await
                .map(|output| tail(&output.stdout))
                .unwrap_or_default();
            bail!(
                "The Redis of '{}' does not answer on 127.0.0.1:{port}: {last}. It said: {log}",
                spec.name
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Have every write logged again, after an instance was started from a
/// snapshot, and wait until the log holds all there is.
async fn log_writes(
    programs: &Programs,
    spec: &DatabaseSpec,
    place: &Place,
    port: u16,
) -> Result<()> {
    ask(
        programs,
        spec,
        port,
        &["config", "set", "appendonly", "yes"],
    )
    .await?;
    let started = std::time::Instant::now();
    loop {
        let said = ask(programs, spec, port, &["info", "persistence"]).await?;
        if info(&said, "aof_enabled") == Some("1")
            && info(&said, "aof_rewrite_in_progress") == Some("0")
            && info(&said, "aof_rewrite_scheduled").unwrap_or("0") == "0"
        {
            if info(&said, "aof_last_bgrewrite_status") != Some("ok") {
                bail!("The Redis of '{}' could not write its log anew", spec.name);
            }
            break;
        }
        if started.elapsed() > TRANSFER_LIMIT {
            bail!(
                "The Redis of '{}' did not finish writing its log",
                spec.name
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    // Only now: started with this before the log is whole, it would read
    // a log with nothing in it.
    write_conf(spec, place, port, true)
}

fn write_conf(spec: &DatabaseSpec, place: &Place, port: u16, log: bool) -> Result<()> {
    let user = sandbox::lookup(&sandbox::user_name(spec.id))
        .with_context(|| format!("The user of the database '{}' is gone", spec.name))?;
    let file = place.conf();
    sandbox::write_private(&file, conf(spec, port, &place.data(), log).as_bytes())?;
    // The instance reads it; nobody else does: it holds the password.
    sandbox::set(&file, 0, user.gid, 0o640)?;
    Ok(())
}

/// Redis needs what a server set up by merkeb has.
fn on_a_server(loader: &Loader) -> Result<()> {
    if !loader.launcher.isolates() {
        bail!(
            "Redis databases need a Linux server set up by merkeb: each runs as a service of its own"
        );
    }
    Ok(())
}

/// Make sure Redis is installed, installing it the first time.
async fn ensure_installed() -> Result<Programs> {
    if let Some(programs) = programs() {
        return Ok(programs);
    }
    if !Path::new(INSTALLER).exists() {
        bail!(
            "This server was set up before merkeb made Redis databases. Run `merkeb server upgrade <user@host>` once, then try again."
        );
    }
    println!("Installing Redis");
    let install = Command::new(INSTALLER)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(INSTALL_TIMEOUT, install)
        .await
        .context("Installing Redis took too long")?
        .context("The Redis installer could not be started")?;
    if !output.status.success() {
        bail!(
            "Redis could not be installed: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    println!("Redis is installed");
    programs()
        .context("Redis was installed, but its programs are not where programs are looked for")
}

/// Create the instance, or bring what is there in line. Returns its port.
pub(super) async fn create(loader: &Loader, root: &Path, spec: &DatabaseSpec) -> Result<i64> {
    check(spec)?;
    on_a_server(loader)?;
    let programs = ensure_installed().await?;
    let place = Place::of(root, spec.id);
    std::fs::create_dir_all(root)?;
    sandbox::set(root, 0, 0, 0o711)?;
    std::fs::create_dir_all(place.data())?;
    let user = sandbox::ensure_user(spec.id, &place.dir).await?;
    sandbox::set(&place.dir, 0, user.gid, 0o750)?;
    // Files kept from before the user was made anew are its own again.
    sandbox::give(&place.data(), &user)?;
    sandbox::set(&place.data(), user.uid, user.gid, 0o700)?;

    // One that is there keeps its port, and whether its writes are
    // logged: a restore that was cut short is finished by the restore.
    let existing = std::fs::read_to_string(place.conf()).ok();
    let port = match existing.as_deref().and_then(port_in) {
        Some(port) => port,
        None => free_port(root)?,
    };
    let log = existing.as_deref().is_none_or(logs_writes);
    let wanted = conf(spec, port, &place.data(), log);
    let unit_text = unit(spec, &programs, &user.name, &place, selinux());
    let changed = existing.as_deref() != Some(wanted.as_str())
        || std::fs::read_to_string(place.unit_file()).ok().as_deref() != Some(unit_text.as_str());
    if changed {
        write_conf(spec, &place, port, log)?;
        std::fs::write(place.unit_file(), unit_text)
            .with_context(|| format!("Failed to write {}", place.unit_file().display()))?;
        systemctl(&["daemon-reload"]).await?;
        systemctl(&["enable", &place.unit()]).await?;
        systemctl(&["restart", &place.unit()]).await?;
    } else {
        systemctl(&["start", &place.unit()]).await?;
    }
    answering(&programs, spec, &place, port).await?;
    Ok(i64::from(port))
}

/// The instance of a database that is there, running, with its programs
/// and its port.
async fn instance(
    loader: &Loader,
    root: &Path,
    spec: &DatabaseSpec,
) -> Result<(Programs, Place, u16)> {
    on_a_server(loader)?;
    let place = Place::of(root, spec.id);
    let port = std::fs::read_to_string(place.conf())
        .ok()
        .as_deref()
        .and_then(port_in)
        .with_context(|| {
            format!(
                "The database '{}' is not on this server any more",
                spec.name
            )
        })?;
    let programs = programs().context("Redis is not installed on this server any more")?;
    Ok((programs, place, port))
}

/// Make sure the database is there and answers.
pub(super) async fn claim(loader: &Loader, root: &Path, spec: &DatabaseSpec) -> Result<()> {
    let (programs, place, port) = instance(loader, root, spec).await?;
    systemctl(&["start", &place.unit()]).await?;
    answering(&programs, spec, &place, port).await?;
    // One left without its log by a restore that was cut short.
    let logged = std::fs::read_to_string(place.conf())
        .map(|conf| logs_writes(&conf))
        .unwrap_or(true);
    if !logged {
        log_writes(&programs, spec, &place, port).await?;
    }
    Ok(())
}

pub(super) async fn drop_database(root: &Path, spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    let place = Place::of(root, spec.id);
    if place.unit_file().exists() {
        // Stopped first: it writes what it holds on the way out.
        let _ = systemctl(&["disable", "--now", &place.unit()]).await;
        std::fs::remove_file(place.unit_file())
            .with_context(|| format!("Failed to remove {}", place.unit_file().display()))?;
        let _ = systemctl(&["daemon-reload"]).await;
        let _ = systemctl(&["reset-failed", &place.unit()]).await;
    }
    if place.dir.exists() {
        tokio::fs::remove_dir_all(&place.dir)
            .await
            .with_context(|| format!("Failed to remove {}", place.dir.display()))?;
    }
    sandbox::remove_user(spec.id).await;
    Ok(())
}

/// How much room the database takes on disk.
pub(super) fn size(root: &Path, spec: &DatabaseSpec) -> u64 {
    fn of(dir: &Path) -> u64 {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| match entry.metadata() {
                        Ok(meta) if meta.is_dir() => of(&entry.path()),
                        Ok(meta) => meta.len(),
                        Err(_) => 0,
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    of(&Place::of(root, spec.id).data())
}

/// Whether a file begins the way a snapshot does.
fn is_snapshot(file: &Path) -> bool {
    use std::io::Read;
    let mut start = [0u8; 5];
    std::fs::File::open(file)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok()
        && start == MAGIC
}

/// Have the instance hand over a snapshot of what it holds, the way it
/// hands one to a replica.
pub(super) async fn dump(
    loader: &Loader,
    root: &Path,
    spec: &DatabaseSpec,
    file: &Path,
) -> Result<()> {
    let (programs, _, port) = instance(loader, root, spec).await?;
    let output = tool(programs.cli)
        .args(["-h", "127.0.0.1", "-p", &port.to_string(), "--rdb"])
        .arg(file)
        .env("REDISCLI_AUTH", &spec.password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let output = tokio::time::timeout(TRANSFER_LIMIT, output)
        .await
        .with_context(|| format!("`{}` did not finish in time", programs.cli))?
        .with_context(|| format!("`{}` could not be started", programs.cli))?;
    if !output.status.success() {
        bail!(
            "`{} --rdb` failed: {}",
            programs.cli,
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    if !is_snapshot(file) {
        bail!(
            "Redis did not hand over a snapshot: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    Ok(())
}

/// Check that a file is a snapshot this server's Redis can read. Nothing
/// is changed. The checker reads a file somebody uploaded, so it runs
/// shut off from the server like everything that does.
pub(super) async fn inspect(loader: &Loader, spec: &DatabaseSpec, file: &Path) -> Result<()> {
    on_a_server(loader)?;
    if !is_snapshot(file) {
        bail!(
            "The file is not a Redis dump. A dump is a snapshot (an RDB file): a backup made here, or the `dump.rdb` of another Redis"
        );
    }
    let programs = programs().context("Redis is not installed on this server any more")?;
    // The checker opens what it is handed anew, as nobody in particular.
    // The directory the file is in stays closed to everybody else.
    sandbox::set(file, 0, 0, 0o644)?;
    // What it finds it prints. The line that says where it stopped is the
    // one worth passing on.
    let command = format!(
        "out=$({} /dev/stdin 2>&1)\ncode=$?\nprintf '%s\\n' \"$out\" | grep -F '[offset' | tail -n 1 >&2\nexit $code",
        programs.check
    );
    let ran = loader
        .confined(spec.id, programs.check, &command, &BTreeMap::new(), file)
        .await?;
    if !ran.clean {
        bail!(
            "The file is not a snapshot this server's Redis can read: {}",
            ran.last
        );
    }
    Ok(())
}

/// Stop the instance, give it the snapshot `file` in the place of what it
/// holds, and start it again.
pub(super) async fn fill(
    loader: &Loader,
    root: &Path,
    spec: &DatabaseSpec,
    file: &Path,
) -> Result<()> {
    let (programs, place, port) = instance(loader, root, spec).await?;
    let user = sandbox::lookup(&sandbox::user_name(spec.id))
        .with_context(|| format!("The user of the database '{}' is gone", spec.name))?;
    systemctl(&["stop", &place.unit()]).await?;
    // Until its log is whole again the instance starts from the snapshot.
    write_conf(spec, &place, port, false)?;
    let data = place.data();
    tokio::fs::remove_dir_all(&data).await?;
    tokio::fs::create_dir_all(&data).await?;
    sandbox::set(&data, user.uid, user.gid, 0o700)?;
    let snapshot = data.join("dump.rdb");
    tokio::fs::copy(file, &snapshot).await?;
    sandbox::set(&snapshot, user.uid, user.gid, 0o600)?;
    let _ = systemctl(&["reset-failed", &place.unit()]).await;
    systemctl(&["start", &place.unit()]).await?;
    answering(&programs, spec, &place, port).await?;
    log_writes(&programs, spec, &place, port).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::database;

    fn spec() -> DatabaseSpec {
        DatabaseSpec {
            id: Uuid::parse_str("12345678-1234-1234-1234-123456789abc").unwrap(),
            name: "shop_redis".to_string(),
            engine: database::REDIS.to_string(),
            password: "secret".to_string(),
            status: database::READY.to_string(),
            backups: Vec::new(),
            restores: Vec::new(),
        }
    }

    #[test]
    fn an_instance_listens_here_only_and_asks_for_its_password() {
        let text = conf(
            &spec(),
            30123,
            Path::new("/var/lib/merkeb/agent/redis/x/data"),
            true,
        );
        for line in [
            "bind 127.0.0.1",
            "port 30123",
            "protected-mode yes",
            "requirepass secret",
            "dir /var/lib/merkeb/agent/redis/x/data",
            "appendonly yes",
            "appendfsync everysec",
            "daemonize no",
        ] {
            assert!(text.lines().any(|found| found == line), "{line}");
        }
        assert_eq!(port_in(&text), Some(30123));
        assert!(logs_writes(&text));
        let restoring = conf(&spec(), 30123, Path::new("/x"), false);
        assert!(!logs_writes(&restoring));
        assert!(restoring.lines().any(|line| line == "appendonly no"));
        assert_eq!(port_in("bind 127.0.0.1\n"), None);
    }

    #[test]
    fn an_instance_runs_as_its_own_user_with_nothing_else_to_write_to() {
        let root = Path::new("/var/lib/merkeb/agent/redis");
        let place = Place::of(root, spec().id);
        let programs = Programs {
            server: PathBuf::from("/usr/bin/redis-server"),
            cli: "redis-cli",
            check: "redis-check-rdb",
        };
        let text = unit(&spec(), &programs, "mkb-1234567812341234", &place, false);
        assert!(!text.contains("SELinux"));
        let confined = unit(&spec(), &programs, "mkb-1234567812341234", &place, true);
        assert!(
            confined
                .lines()
                .any(|line| line == "SELinuxContext=system_u:system_r:unconfined_service_t:s0")
        );
        assert_eq!(
            confined.replace(
                "SELinuxContext=system_u:system_r:unconfined_service_t:s0\n",
                ""
            ),
            text
        );
        let start = format!("ExecStart=/usr/bin/redis-server {}", place.conf().display());
        let writes = format!("ReadWritePaths={}", place.data().display());
        assert!(start.ends_with("12345678123412341234123456789abc/redis.conf") || cfg!(windows));
        for line in [
            start.as_str(),
            writes.as_str(),
            "User=mkb-1234567812341234",
            "Restart=always",
            "NoNewPrivileges=yes",
            "ProtectSystem=strict",
            "ProtectHome=yes",
            "WantedBy=multi-user.target",
        ] {
            assert!(text.lines().any(|found| found == line), "{line}");
        }
        assert!(!text.contains("User=root"));
        assert_eq!(
            place.unit(),
            "merkeb-redis-12345678123412341234123456789abc"
        );
        assert_eq!(
            place.unit_file(),
            Path::new("/etc/systemd/system")
                .join("merkeb-redis-12345678123412341234123456789abc.service")
        );
    }

    #[test]
    fn a_port_is_one_no_other_instance_has() {
        let root = std::env::temp_dir().join(format!("merkeb-agent-redis-{}", Uuid::new_v4()));
        for (name, port) in [("a", 30001), ("b", 30002)] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            std::fs::write(
                root.join(name).join("redis.conf"),
                format!("bind 127.0.0.1\nport {port}\n"),
            )
            .unwrap();
        }
        let mut found = taken(&root);
        found.sort_unstable();
        assert_eq!(found, [30001, 30002]);
        for _ in 0..20 {
            let port = free_port(&root).unwrap();
            assert!(PORTS.contains(&port));
            assert!(!found.contains(&port));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_redis_says_of_itself_is_read() {
        let said = "# Persistence\r\nloading:0\r\naof_enabled:1\r\naof_rewrite_in_progress:0\r\naof_last_bgrewrite_status:ok\r\n";
        assert_eq!(info(said, "loading"), Some("0"));
        assert_eq!(info(said, "aof_enabled"), Some("1"));
        assert_eq!(info(said, "aof_last_bgrewrite_status"), Some("ok"));
        // A name that another begins with is not that other.
        assert_eq!(info(said, "aof"), None);
        assert_eq!(info(said, "missing"), None);
    }

    #[test]
    fn a_snapshot_is_known_by_how_it_begins() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-rdb-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (snapshot, other, short) = (dir.join("a.rdb"), dir.join("b.dump"), dir.join("c"));
        std::fs::write(&snapshot, b"REDIS0011\xfa\x09redis-ver").unwrap();
        std::fs::write(&other, b"PGDMP\x01\x0e").unwrap();
        std::fs::write(&short, b"RED").unwrap();
        assert!(is_snapshot(&snapshot));
        assert!(!is_snapshot(&other));
        assert!(!is_snapshot(&short));
        assert!(!is_snapshot(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
