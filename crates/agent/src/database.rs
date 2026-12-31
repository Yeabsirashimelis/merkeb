//! Databases on this server: creating and dropping them, backing them up
//! and restoring them. What follows is PostgreSQL; MySQL is in `mysql`,
//! Redis in `redis`, MongoDB in `mongodb`.
//!
//! The agent talks to PostgreSQL over the local socket as the role `merkeb`,
//! which may create roles and databases and nothing more. On a server, where
//! the agent is root, the PostgreSQL tools run as the system user of that
//! name; apps run as other users and cannot use that role. PostgreSQL itself
//! is installed the first time a database is asked for, by a fixed script
//! the server's setup placed for this.
//!
//! Two rules keep data safe. The agent only ever touches a database it
//! created: each one is stamped, and a database of the same name that was
//! already on the server is refused, not adopted. And a restore never works
//! on the live database: the backup is loaded into a new database beside it,
//! which takes its place in one step only when the load worked.

use crate::client::{Rejected, ServerClient};
use crate::launch::{Guarded, Launcher};
use crate::sandbox;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use shared::database::{self, DatabaseSpec, RestoreJob};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use uuid::Uuid;

mod mongodb;
mod mysql;
mod redis;

/// Written by the server setup; installs PostgreSQL and creates the agent's
/// role in it. Takes no arguments.
const INSTALLER: &str = "/usr/local/lib/merkeb/install-postgres";
/// The system user, and PostgreSQL role, the tools run as on a server.
#[cfg(unix)]
const TOOL_USER: &str = "merkeb";
/// Installing packages on a small server over a slow link takes a while.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Longest a single statement may take.
const STATEMENT_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Longest a dump or a load may take.
const TRANSFER_LIMIT: Duration = Duration::from_secs(6 * 60 * 60);
/// First bytes of a dump in PostgreSQL's own archive format.
const ARCHIVE_MAGIC: &[u8] = b"PGDMP";
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
/// A restore that could not be started for this long after it was asked
/// for is not run any more.
const RESTORE_EXPIRES: i64 = 60 * 60;
/// Free space kept beyond what a backup is expected to need.
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;

pub struct Databases {
    client: ServerClient,
    /// Where dumps are kept while they are made or loaded.
    work_dir: PathBuf,
    /// Where the progress of restores is written down.
    jobs_dir: PathBuf,
    /// Databases being created or dropped right now.
    busy: Mutex<HashSet<Uuid>>,
    /// Backups and restores started since the agent did.
    started: Mutex<HashSet<Uuid>>,
    /// One piece of database work at a time: the servers are small.
    turn: tokio::sync::Mutex<()>,
    loader: Loader,
    /// Where the Redis instances have their files.
    redis_dir: PathBuf,
}

/// How far a restore got. It is written to disk, so that an agent that was
/// restarted in the middle neither runs a finished restore a second time
/// nor replaces the copy of what the database held before.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
struct Journal {
    /// The contents from before the restore are stored on the server.
    #[serde(default)]
    saved: bool,
    /// The database itself is being emptied and filled again: from here
    /// on the restore is carried through, not started over.
    #[serde(default)]
    switching: bool,
    /// The restore is over, with this result.
    #[serde(default)]
    done: Option<Outcome>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
struct Outcome {
    ok: bool,
    message: Option<String>,
}

/// How a dump is stored.
#[derive(Debug, PartialEq)]
enum Format {
    /// `pg_dump --format=custom`.
    Archive,
    /// SQL text, compressed with gzip.
    GzipSql,
    /// SQL text.
    Sql,
}

fn format_of(start: &[u8]) -> Format {
    if start.starts_with(ARCHIVE_MAGIC) {
        Format::Archive
    } else if start.starts_with(GZIP_MAGIC) {
        Format::GzipSql
    } else {
        Format::Sql
    }
}

/// Whose a database or role of a given name is.
#[derive(Debug, PartialEq, Clone, Copy)]
enum Owner {
    /// Nothing of that name exists.
    Nobody,
    /// Created by merkeb for this very database.
    Ours,
    /// Created by a merkeb from before databases were stamped: unstamped,
    /// but owned by a role the agent was made a member of.
    Unstamped,
    /// Something else on this server. Never touched.
    SomeoneElse,
}

/// The role every user of a merkeb database is a member of. PostgreSQL's
/// login rule for apps names it, so the rule covers them and nobody else.
const APPS_ROLE: &str = "merkeb_apps";

/// A name as it goes into SQL. Names are checked to be plain before; the
/// quotes keep one that is also an SQL word, like `user`, usable.
fn ident(name: &str) -> String {
    format!("\"{name}\"")
}

fn stamp(id: Uuid) -> String {
    format!("merkeb:{id}")
}

/// The database a backup is loaded into before it takes the place of the
/// real one, and the name the real one has while it is being replaced.
fn incoming(name: &str) -> String {
    format!("{name}_mkb_new")
}

fn outgoing(name: &str) -> String {
    format!("{name}_mkb_old")
}

/// The statements that create a database with a user of the same name that
/// owns it. `role` and `database` say what is already there, `grouped`
/// whether this server has the role apps log in through.
fn create_statements(
    spec: &DatabaseSpec,
    role: Owner,
    database: Owner,
    grouped: bool,
) -> Vec<String> {
    let name = ident(&spec.name);
    let password = &spec.password;
    let stamp = stamp(spec.id);
    let mut statements = vec![if role == Owner::Nobody {
        format!("CREATE ROLE {name} LOGIN PASSWORD '{password}'")
    } else {
        format!("ALTER ROLE {name} LOGIN PASSWORD '{password}'")
    }];
    // Being a member of the role is what lets the agent make it an owner.
    statements.push(format!("GRANT {name} TO CURRENT_USER"));
    if grouped {
        statements.push(format!("GRANT {APPS_ROLE} TO {name}"));
    }
    statements.push(format!("COMMENT ON ROLE {name} IS '{stamp}'"));
    if database == Owner::Nobody {
        statements.push(format!("CREATE DATABASE {name} OWNER {name}"));
    }
    statements.push(format!("COMMENT ON DATABASE {name} IS '{stamp}'"));
    // Other databases' users have no business connecting to this one.
    statements.push(format!("REVOKE ALL ON DATABASE {name} FROM PUBLIC"));
    statements
}

/// Names and passwords go into SQL as they are, so both are checked here as
/// well as on the server that made them.
fn check(spec: &DatabaseSpec) -> Result<()> {
    if !database::ENGINES.contains(&spec.engine.as_str()) {
        bail!(
            "This agent cannot create '{}' databases. Upgrade the server with `merkeb server upgrade`.",
            spec.engine
        );
    }
    database::validate_name(&spec.name).map_err(anyhow::Error::msg)?;
    if spec.password.is_empty() || !spec.password.chars().all(|c| c.is_ascii_alphanumeric()) {
        bail!("The password of '{}' is not usable", spec.name);
    }
    Ok(())
}

/// The last lines of a command's output, for an error message.
fn tail(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(4)..].join(" | ")
}

/// The system user the PostgreSQL tools run as, when the agent is root.
#[cfg(unix)]
fn tool_user() -> Option<&'static sandbox::Identity> {
    static USER: std::sync::OnceLock<Option<sandbox::Identity>> = std::sync::OnceLock::new();
    USER.get_or_init(|| {
        sandbox::privileged()
            .then(|| sandbox::lookup(TOOL_USER))
            .flatten()
    })
    .as_ref()
}

/// A PostgreSQL tool, set up to run as the right user.
fn tool(program: &str) -> Command {
    let mut command = Command::new(program);
    #[cfg(unix)]
    if let Some(user) = tool_user() {
        command.uid(user.uid).gid(user.gid);
        command.env("USER", &user.name).env("LOGNAME", &user.name);
        command.env("HOME", "/");
        command.current_dir("/");
    }
    command.kill_on_drop(true);
    command
}

/// Whether the PostgreSQL client tools are on this machine at all.
async fn tools_present() -> bool {
    tool("psql")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok()
}

/// The port PostgreSQL listens on.
async fn port() -> Result<u16> {
    sql("SHOW port")
        .await?
        .parse()
        .context("PostgreSQL did not say which port it uses")
}

/// What logs a PostgreSQL tool in as the database's own user, the way its
/// app is: over this machine's own address, with the password.
fn login(spec: &DatabaseSpec, port: u16) -> BTreeMap<String, String> {
    [
        ("PGHOST", "127.0.0.1".to_string()),
        ("PGPORT", port.to_string()),
        ("PGUSER", spec.name.clone()),
        ("PGPASSWORD", spec.password.clone()),
        // Nothing of the user the tool runs as is to be looked for.
        ("PGPASSFILE", "/dev/null".to_string()),
        ("HOME", "/".to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect()
}

/// The environment that makes a tool work as the user of a database.
/// Whatever the database holds, and a database holds what its user put
/// there, the tool can then do no more with it than that user can.
async fn as_owner(spec: &DatabaseSpec) -> Result<BTreeMap<String, String>> {
    if sandbox::privileged() {
        return Ok(login(spec, port().await?));
    }
    // On somebody's own machine PostgreSQL is theirs to set up, and may
    // not take passwords: the agent's login, as the database's user.
    Ok(BTreeMap::from([(
        "PGOPTIONS".to_string(),
        format!("-c role={}", spec.name),
    )]))
}

/// The agent's own role.
fn as_agent() -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// Run a PostgreSQL tool and return what it printed.
async fn run(
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
    env: &BTreeMap<String, String>,
    limit: Duration,
) -> Result<String> {
    let mut command = tool(program);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command.envs(env);
    let mut child = command
        .spawn()
        .with_context(|| format!("`{program}` could not be started"))?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    let output = tokio::time::timeout(limit, child.wait_with_output())
        .await
        .with_context(|| {
            format!(
                "`{program}` did not finish within {} minutes",
                limit.as_secs() / 60
            )
        })??;
    if !output.status.success() {
        bail!("`{program}` failed: {}", tail(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run SQL in `db` as the agent's own role. It is sent on standard input,
/// so that passwords never show in the list of processes.
async fn sql_in(db: &str, statement: &str) -> Result<String> {
    run(
        "psql",
        &["-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-d", db],
        Some(statement),
        &as_agent(),
        STATEMENT_LIMIT,
    )
    .await
}

/// Run SQL inside a database, as its own user. What a database holds can
/// change what a statement means, so the agent's role never runs one there.
async fn sql_as_owner(spec: &DatabaseSpec, db: &str, statement: &str) -> Result<String> {
    run(
        "psql",
        &["-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-d", db],
        Some(statement),
        &as_owner(spec).await?,
        STATEMENT_LIMIT,
    )
    .await
}

async fn sql(statement: &str) -> Result<String> {
    sql_in("postgres", statement).await
}

/// Make sure PostgreSQL runs here and lets the agent in, installing it the
/// first time.
async fn ensure_server() -> Result<()> {
    if sql("SELECT 1").await.is_ok() {
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        bail!(
            "Databases need a Linux server, or PostgreSQL set up by hand with a role for the agent"
        );
    }
    if !Path::new(INSTALLER).exists() {
        bail!(
            "This server was set up before merkeb had databases. Run `merkeb server upgrade <user@host>` once, then try again."
        );
    }
    println!("Installing PostgreSQL");
    let mut install = if sandbox::privileged() {
        Command::new(INSTALLER)
    } else {
        let mut sudo = Command::new("sudo");
        sudo.args(["-n", INSTALLER]);
        sudo
    };
    let install = install
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(INSTALL_TIMEOUT, install)
        .await
        .context("Installing PostgreSQL took too long")?
        .context("The PostgreSQL installer could not be started")?;
    if !output.status.success() {
        bail!(
            "PostgreSQL could not be installed: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    sql("SELECT 1")
        .await
        .context("PostgreSQL was installed, but the agent cannot use it")?;
    println!("PostgreSQL is installed");
    Ok(())
}

async fn database_exists(name: &str) -> Result<bool> {
    Ok(sql(&format!(
        "SELECT 1 FROM pg_database WHERE datname = '{name}'"
    ))
    .await?
        == "1")
}

/// Whether this server's PostgreSQL has the role apps log in through. One
/// set up by an earlier version lets every local user log in instead.
async fn grouped() -> Result<bool> {
    Ok(sql(&format!(
        "SELECT 1 FROM pg_roles WHERE rolname = '{APPS_ROLE}'"
    ))
    .await?
        == "1")
}

/// Whose the role `name` is.
async fn role_owner(name: &str, id: Uuid) -> Result<Owner> {
    let found = sql(&format!(
        "SELECT 'is:' || COALESCE(shobj_description(oid, 'pg_authid'), '') FROM pg_roles WHERE rolname = '{name}'"
    ))
    .await?;
    classify(name, id, found).await
}

/// Whose the database `name` is.
async fn database_owner(name: &str, id: Uuid) -> Result<Owner> {
    let found = sql(&format!(
        "SELECT 'is:' || COALESCE(shobj_description(oid, 'pg_database'), '') FROM pg_database WHERE datname = '{name}'"
    ))
    .await?;
    classify(name, id, found).await
}

async fn classify(name: &str, id: Uuid, found: String) -> Result<Owner> {
    let Some(comment) = found.strip_prefix("is:") else {
        return Ok(Owner::Nobody);
    };
    if comment == stamp(id) {
        return Ok(Owner::Ours);
    }
    if !comment.is_empty() {
        return Ok(Owner::SomeoneElse);
    }
    // No stamp. A role the agent was made a member of is one an earlier
    // merkeb created; any other is not ours.
    let member = sql(&format!(
        "SELECT COALESCE((SELECT pg_has_role(current_user, oid, 'MEMBER') FROM pg_roles WHERE rolname = '{name}'), false)"
    ))
    .await?;
    Ok(if member == "t" {
        Owner::Unstamped
    } else {
        Owner::SomeoneElse
    })
}

fn not_ours(name: &str) -> anyhow::Error {
    anyhow!(
        "A database or user named '{name}' already exists on this server and was not created by merkeb, so it is left alone. Choose another name."
    )
}

/// Bring a database back from a replacement that was cut short: put the
/// real one back under its name and open it again.
async fn repair(name: &str) -> Result<()> {
    let old = outgoing(name);
    if !database_exists(name).await? && database_exists(&old).await? {
        sql(&format!(
            "ALTER DATABASE {} RENAME TO {}",
            ident(&old),
            ident(name)
        ))
        .await?;
    }
    if database_exists(name).await? {
        sql(&format!(
            "ALTER DATABASE {} ALLOW_CONNECTIONS true",
            ident(name)
        ))
        .await?;
    }
    for leftover in [old, incoming(name)] {
        if database_exists(&leftover).await? {
            remove_database(&leftover).await?;
        }
    }
    Ok(())
}

/// Close a database to new connections, end the ones it has and drop it.
async fn remove_database(name: &str) -> Result<()> {
    let quoted = ident(name);
    sql(&format!("ALTER DATABASE {quoted} ALLOW_CONNECTIONS false")).await?;
    sql(&format!(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{name}' AND pid <> pg_backend_pid()"
    ))
    .await?;
    // The connections end a moment after they are told to.
    let mut attempt = 0;
    loop {
        match sql(&format!("DROP DATABASE IF EXISTS {quoted}")).await {
            Ok(_) => return Ok(()),
            Err(e) if attempt >= 10 => return Err(e),
            Err(_) => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Create the database and its user, or bring what is there in line.
/// Returns the port PostgreSQL listens on.
async fn create(spec: &DatabaseSpec) -> Result<i64> {
    check(spec)?;
    ensure_server().await?;
    let name = &spec.name;
    let role = role_owner(name, spec.id).await?;
    let database = database_owner(name, spec.id).await?;
    // A database that is being created cannot be there yet, stamped or not:
    // one that is belongs to something else, or is left from a database of
    // this name that was deleted while PostgreSQL could not be reached.
    if matches!(role, Owner::SomeoneElse | Owner::Unstamped)
        || matches!(database, Owner::SomeoneElse | Owner::Unstamped)
    {
        return Err(not_ours(name));
    }
    let grouped = grouped().await?;
    for statement in create_statements(spec, role, database, grouped) {
        sql(&statement).await?;
    }
    Ok(i64::from(port().await?))
}

/// Make sure the database is one merkeb created, stamping one that was
/// created before stamps existed.
async fn claim(spec: &DatabaseSpec) -> Result<()> {
    let name = &spec.name;
    repair(name).await?;
    match database_owner(name, spec.id).await? {
        Owner::Ours => Ok(()),
        Owner::Unstamped => {
            let stamp = stamp(spec.id);
            sql(&format!("COMMENT ON DATABASE {} IS '{stamp}'", ident(name))).await?;
            sql(&format!("COMMENT ON ROLE {} IS '{stamp}'", ident(name))).await?;
            // And closed to the users of other databases, as new ones are.
            sql(&format!(
                "REVOKE ALL ON DATABASE {} FROM PUBLIC",
                ident(name)
            ))
            .await?;
            Ok(())
        }
        Owner::Nobody => bail!("The database '{name}' is not on this server any more"),
        Owner::SomeoneElse => Err(not_ours(name)),
    }
}

async fn drop_database(spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    if !tools_present().await {
        // PostgreSQL was never installed here, so there is no database.
        return Ok(());
    }
    // PostgreSQL that does not answer is not PostgreSQL that is gone: the
    // database is still there and is dropped when it is back.
    sql("SELECT 1")
        .await
        .context("PostgreSQL is not answering, so the database could not be deleted yet")?;
    let name = &spec.name;
    repair(name).await?;
    match database_owner(name, spec.id).await? {
        Owner::Ours | Owner::Unstamped => remove_database(name).await?,
        Owner::Nobody => {}
        Owner::SomeoneElse => {
            println!("Database '{name}' on this server is not merkeb's: left alone");
            return Ok(());
        }
    }
    if matches!(
        role_owner(name, spec.id).await?,
        Owner::Ours | Owner::Unstamped
    ) {
        sql(&format!("DROP ROLE IF EXISTS {}", ident(name))).await?;
    }
    Ok(())
}

async fn dump(spec: &DatabaseSpec, file: &Path) -> Result<()> {
    let name = &spec.name;
    let file = file.to_string_lossy();
    run(
        "pg_dump",
        &[
            "--format=custom",
            "--no-owner",
            "--no-acl",
            "--dbname",
            name,
            "--file",
            &file,
        ],
        None,
        &as_owner(spec).await?,
        TRANSFER_LIMIT,
    )
    .await?;
    Ok(())
}

/// Whether a program is on the `PATH`.
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// What to say when the real database could not be filled, after trying
/// to put back what it held.
fn not_filled(failure: anyhow::Error, put_back: Result<()>, safety_backup: Uuid) -> anyhow::Error {
    match put_back {
        Ok(()) => anyhow!("{failure:#}. The database was put back as it was."),
        Err(e) => {
            let id = &safety_backup.simple().to_string()[..8];
            anyhow!(
                "{failure:#}. Putting back what the database held failed as well: {e:#}. What it held is backup {id}: bring it back with `merkeb db restore --backup {id}`."
            )
        }
    }
}

/// Free space on the filesystem that holds `path`.
fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } != 0 {
            return None;
        }
        Some(stats.f_bavail as u64 * stats.f_frsize as u64)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1024 * 1024)
}

/// The first bytes of a file, enough to tell what it is.
async fn read_start(file: &Path) -> Result<Vec<u8>> {
    let mut start = vec![0u8; 64 * 1024];
    let mut handle = tokio::fs::File::open(file).await?;
    let mut filled = 0;
    loop {
        let read = handle.read(&mut start[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
        if filled == start.len() {
            break;
        }
    }
    start.truncate(filled);
    Ok(start)
}

/// Unpack gzipped SQL beside the file and return where. `engine` is whose
/// dump it has to be, for the message when it is not SQL.
async fn unpack(file: &Path, engine: &str) -> Result<PathBuf> {
    let unpacked = file.with_extension("sql");
    let (from, to) = (file.to_path_buf(), unpacked.clone());
    let text = tokio::task::spawn_blocking(move || -> Result<bool> {
        let mut reader = flate2::read::GzDecoder::new(std::fs::File::open(from)?);
        let mut writer = std::fs::File::create(&to)?;
        std::io::copy(&mut reader, &mut writer)?;
        let mut head = vec![0u8; 64 * 1024];
        let read = std::io::Read::read(&mut std::fs::File::open(&to)?, &mut head)?;
        Ok(looks_like_sql(&head[..read]))
    })
    .await?
    .context("The file could not be unpacked");
    match text {
        Ok(true) => Ok(unpacked),
        Ok(false) => {
            let _ = tokio::fs::remove_file(&unpacked).await;
            bail!("The file is not a {engine} dump: what it unpacks to is not SQL text")
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&unpacked).await;
            Err(e)
        }
    }
}

/// Check that a file is a dump PostgreSQL can read, and return the SQL file
/// to load when it is not in the archive format. Nothing is changed.
async fn inspect(file: &Path) -> Result<Option<PathBuf>> {
    let start = read_start(file).await?;
    let path = file.to_string_lossy().to_string();
    match format_of(&start) {
        Format::Archive => {
            run(
                "pg_restore",
                &["--list", &path],
                None,
                &as_agent(),
                STATEMENT_LIMIT,
            )
            .await
            .context("The file is not a readable PostgreSQL dump")?;
            Ok(None)
        }
        Format::GzipSql => Ok(Some(unpack(file, "PostgreSQL").await?)),
        Format::Sql => {
            if !looks_like_sql(&start) {
                bail!(
                    "The file is not a PostgreSQL dump. A dump is made with `pg_dump`, as an archive (`-Fc`) or as SQL text, plain or gzipped"
                );
            }
            Ok(Some(file.to_path_buf()))
        }
    }
}

/// SQL is text. Anything with NUL bytes or mostly unprintable bytes is a
/// zip, an image, a dump of another kind: not something to feed to psql.
fn looks_like_sql(start: &[u8]) -> bool {
    if start.is_empty() {
        return true;
    }
    if start.contains(&0) {
        return false;
    }
    let odd = start
        .iter()
        .filter(|byte| **byte < 0x20 && !matches!(**byte, b'\n' | b'\r' | b'\t'))
        .count();
    odd * 100 < start.len()
}

/// An error line of psql without the name of the file it was reading,
/// which is a temporary one on the server: `psql:/path/x.dump:12: ERROR: …`
/// becomes `line 12: ERROR: …`.
fn without_path(line: &str) -> String {
    let Some(rest) = line.strip_prefix("psql:") else {
        return line.to_string();
    };
    let Some(at) = rest.find(": ") else {
        return line.to_string();
    };
    let (location, message) = rest.split_at(at);
    match location.rsplit_once(':') {
        Some((_, number)) if number.chars().all(|c| c.is_ascii_digit()) && !number.is_empty() => {
            format!("line {number}{message}")
        }
        _ => line.to_string(),
    }
}

/// What loading a dump came to.
struct Loaded {
    /// Statements that could not be applied.
    errors: u64,
    first: Option<String>,
}

/// Read what a tool that loads a dump writes as errors. It may print one
/// for every statement of a huge file: they are counted as they pass,
/// never collected. Returns the count, whether the tool said that errors
/// were only skipped statements, and the last line.
async fn count_errors(stderr: impl tokio::io::AsyncRead + Unpin) -> (Loaded, bool, String) {
    let mut reader = BufReader::new(stderr);
    let mut loaded = Loaded {
        errors: 0,
        first: None,
    };
    let mut ignored_only = false;
    let mut last = String::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        // Lines are cut at a fixed length on the way in.
        let mut limited = (&mut reader).take(16 * 1024);
        match limited.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        // PostgreSQL's tools write `ERROR:`, MariaDB's `ERROR 1064 (42000) at line 5:`.
        if text.contains("ERROR:") || text.contains("error:") || text.starts_with("ERROR ") {
            loaded.errors += 1;
            if loaded.first.is_none() {
                loaded.first = Some(without_path(text).chars().take(300).collect());
            }
        }
        if text.contains("errors ignored on restore") {
            ignored_only = true;
        }
        last = text.chars().take(300).collect();
    }
    (loaded, ignored_only, last)
}

/// Where a dump is loaded: what is in the file is somebody's, and is run.
#[derive(Clone)]
pub struct Loader {
    launcher: Launcher,
    /// Where the units that load dumps are described.
    run_dir: PathBuf,
}

/// How a tool that loaded a dump ended.
struct Ran {
    loaded: Loaded,
    /// The tool said that its errors were statements it skipped.
    ignored_only: bool,
    /// The last line it wrote.
    last: String,
    /// It ended without an error status.
    clean: bool,
}

impl Loader {
    /// Run the command that loads the dump `input`, which it reads on its
    /// standard input.
    ///
    /// A dump is a program: SQL text may hold lines that the tool runs as
    /// commands of the server it is on, and any dump may hold statements
    /// that try to become another database user. So on a server it is
    /// loaded by a process that is nobody there, and `env` logs that
    /// process in as the database's own user and nothing more: all it can
    /// reach is what the app of that database reaches anyway.
    async fn confined(
        &self,
        id: Uuid,
        program: &str,
        command: &str,
        env: &BTreeMap<String, String>,
        input: &Path,
    ) -> Result<Ran> {
        if !self.launcher.isolates() {
            if sandbox::privileged() {
                bail!(
                    "This server has no systemd, so a backup cannot be loaded without what is in it having the run of the server"
                );
            }
            // The agent of somebody's own machine: everything on it runs
            // as the one user already.
            let file = std::fs::File::open(input)
                .with_context(|| format!("Failed to open {}", input.display()))?;
            let mut child = crate::process::shell_command(command)
                .envs(env)
                .stdin(Stdio::from(file))
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("`{program}` could not be started"))?;
            let stderr = child.stderr.take().context("no error output")?;
            let counting = tokio::spawn(count_errors(stderr));
            let status = tokio::time::timeout(TRANSFER_LIMIT, child.wait())
                .await
                .with_context(|| format!("`{program}` did not finish in time"))??;
            let (loaded, ignored_only, last) = counting.await.context("reading errors failed")?;
            return Ok(Ran {
                loaded,
                ignored_only,
                last,
                clean: status.success(),
            });
        }
        let step = self
            .launcher
            .guarded(&Guarded {
                id,
                command,
                env,
                run_dir: &self.run_dir,
                input,
                limit: TRANSFER_LIMIT,
            })
            .await;
        let result = async {
            let mut step = step.with_context(|| format!("`{program}` could not be started"))?;
            let stderr = step.errors().context("no error output")?;
            let counting = tokio::spawn(count_errors(stderr));
            let status = tokio::time::timeout(TRANSFER_LIMIT, step.ended())
                .await
                .with_context(|| format!("`{program}` did not finish in time"))??;
            let (loaded, ignored_only, last) = counting.await.context("reading errors failed")?;
            Ok(Ran {
                loaded,
                ignored_only,
                last,
                clean: status.success(),
            })
        }
        .await;
        // The unit's description holds the database's password.
        let _ = tokio::fs::remove_dir_all(&self.run_dir).await;
        result
    }

    /// Load a PostgreSQL dump into the empty database `into`, as the user
    /// of `spec`.
    async fn load(
        &self,
        spec: &DatabaseSpec,
        into: &str,
        archive: &Path,
        sql_file: Option<&Path>,
    ) -> Result<Loaded> {
        if !self.launcher.isolates() && !sandbox::privileged() {
            return load_directly(into, &spec.name, archive, sql_file).await;
        }
        // Dumps made elsewhere mention owners and extensions this server
        // does not have. Those statements are skipped and counted, not
        // fatal.
        let (program, command) = match sql_file {
            None => (
                "pg_restore",
                "exec pg_restore --no-owner --no-acl --dbname \"$PGDATABASE\" >/dev/null",
            ),
            Some(_) => ("psql", "exec psql -X -q -f - >/dev/null"),
        };
        let mut env = login(spec, port().await?);
        env.insert("PGDATABASE".to_string(), into.to_string());
        let ran = self
            .confined(spec.id, program, command, &env, sql_file.unwrap_or(archive))
            .await?;
        // pg_restore ends with an error status when it skipped statements;
        // any other failure means the dump was not loaded.
        if !ran.clean && !ran.ignored_only {
            bail!("`{program}` failed: {}", ran.last);
        }
        Ok(ran.loaded)
    }
}

/// Load a dump as a child of the agent, through the agent's own login.
async fn load_directly(
    into: &str,
    role: &str,
    archive: &Path,
    sql_file: Option<&Path>,
) -> Result<Loaded> {
    let (program, args): (&str, Vec<String>) = match sql_file {
        None => (
            "pg_restore",
            vec![
                "--no-owner".into(),
                "--no-acl".into(),
                "--dbname".into(),
                into.into(),
                archive.to_string_lossy().to_string(),
            ],
        ),
        Some(sql_file) => (
            "psql",
            vec![
                "-X".into(),
                "-q".into(),
                "-d".into(),
                into.into(),
                "-f".into(),
                sql_file.to_string_lossy().to_string(),
            ],
        ),
    };
    let mut child = tool(program)
        .args(&args)
        .env("PGOPTIONS", format!("-c role={role}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("`{program}` could not be started"))?;
    let stderr = child.stderr.take().context("no error output")?;
    let counting = tokio::spawn(count_errors(stderr));
    let status = tokio::time::timeout(TRANSFER_LIMIT, child.wait())
        .await
        .with_context(|| format!("`{program}` did not finish in time"))??;
    let (loaded, ignored_only, last) = counting.await.context("reading errors failed")?;
    if !status.success() && !ignored_only {
        bail!("`{program}` failed: {last}");
    }
    Ok(loaded)
}

/// Load the dump in `file` into a new database and put it in the place of
/// `spec`'s. Until the very last step the database is untouched and in use;
/// when anything fails before, it stays exactly as it was.
async fn replace_with<F, Fut>(
    loader: &Loader,
    spec: &DatabaseSpec,
    file: &Path,
    sql_file: Option<&Path>,
    go_ahead: F,
) -> Result<Option<String>>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let name = &spec.name;
    let new = incoming(name);
    let old = outgoing(name);
    let (quoted, quoted_new, quoted_old) = (ident(name), ident(&new), ident(&old));

    sql(&format!("CREATE DATABASE {quoted_new} OWNER {quoted}")).await?;
    let prepared = async {
        sql(&format!("COMMENT ON DATABASE {quoted_new} IS '{}'", stamp(spec.id))).await?;
        sql(&format!("REVOKE ALL ON DATABASE {quoted_new} FROM PUBLIC")).await?;
        let loaded = loader.load(spec, &new, file, sql_file).await?;
        if loaded.errors > 0 {
            // Statements that did not apply are normal for a dump from
            // elsewhere. A file of which nothing applied is not a dump.
            let objects = sql_as_owner(
                spec,
                &new,
                "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%'",
            )
            .await?;
            if objects == "0" {
                bail!(
                    "The file is not a PostgreSQL dump: nothing in it could be loaded. The first error: {}",
                    loaded.first.as_deref().unwrap_or("none")
                );
            }
        }
        Ok(loaded)
    }
    .await;
    let loaded = match prepared {
        Ok(loaded) => loaded,
        Err(e) => {
            let _ = remove_database(&new).await;
            return Err(e);
        }
    };

    // Everything up to here can be thrown away. Ask before going on: the
    // restore may have been cancelled while the file was loading.
    if let Err(e) = go_ahead().await {
        let _ = remove_database(&new).await;
        return Err(e);
    }

    // The switch. Apps lose their connections for an instant and find the
    // restored data when they connect again.
    let switched = async {
        sql(&format!("ALTER DATABASE {quoted} ALLOW_CONNECTIONS false")).await?;
        sql(&format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '{name}' AND pid <> pg_backend_pid()"
        ))
        .await?;
        let mut attempt = 0;
        loop {
            match sql(&format!("ALTER DATABASE {quoted} RENAME TO {quoted_old}")).await {
                Ok(_) => break,
                Err(e) if attempt >= 10 => return Err(e),
                Err(_) => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        sql(&format!("ALTER DATABASE {quoted_new} RENAME TO {quoted}")).await?;
        Ok(())
    }
    .await;
    if let Err(e) = switched {
        // Puts the real database back under its name and opens it again.
        let repaired = repair(name).await;
        return Err(match repaired {
            Ok(()) => e,
            Err(repair) => anyhow!("{e:#}. Opening the database again failed too: {repair:#}"),
        });
    }
    if let Err(e) = remove_database(&old).await {
        eprintln!(
            "Database '{name}': its contents from before the restore could not be removed: {e:#}"
        );
    }

    Ok(loaded.first.filter(|_| loaded.errors > 0).map(|first| {
        format!(
            "{} statement(s) of the backup could not be applied. The first: {first}",
            loaded.errors
        )
    }))
}

impl Databases {
    pub fn new(client: ServerClient, data_dir: &Path, launcher: Launcher) -> Arc<Self> {
        let work_dir = data_dir.join("databases");
        let jobs_dir = data_dir.join("database-jobs");
        // Dumps left by an agent that was stopped in the middle.
        if let Ok(entries) = std::fs::read_dir(&work_dir) {
            for entry in entries.filter_map(|entry| entry.ok()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Arc::new(Self {
            client,
            work_dir,
            jobs_dir,
            busy: Mutex::new(HashSet::new()),
            started: Mutex::new(HashSet::new()),
            turn: tokio::sync::Mutex::new(()),
            loader: Loader {
                launcher,
                run_dir: data_dir.join("database-run"),
            },
            redis_dir: data_dir.join("redis"),
        })
    }

    /// A place for one dump. The directory holds whole databases, so only
    /// the agent and the tools' user may look into it.
    fn scratch(&self, id: Uuid) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.work_dir)
            .with_context(|| format!("Failed to create {}", self.work_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.work_dir, std::fs::Permissions::from_mode(0o700));
            if let Some(user) = tool_user() {
                let _ = sandbox::set(&self.work_dir, user.uid, user.gid, 0o700);
            }
        }
        Ok(self.work_dir.join(format!("{id}.dump")))
    }

    fn journal_file(&self, id: Uuid) -> PathBuf {
        self.jobs_dir.join(format!("{id}.json"))
    }

    fn journal(&self, id: Uuid) -> Journal {
        std::fs::read(self.journal_file(id))
            .ok()
            .and_then(|content| serde_json::from_slice(&content).ok())
            .unwrap_or_default()
    }

    fn write_journal(&self, id: Uuid, journal: &Journal) -> Result<()> {
        std::fs::create_dir_all(&self.jobs_dir)?;
        let content = serde_json::to_vec(journal)?;
        sandbox::write_private(&self.journal_file(id), &content)?;
        Ok(())
    }

    /// Forget the restores the server no longer asks about.
    fn forget_finished(&self, listed: &HashSet<Uuid>) {
        let Ok(entries) = std::fs::read_dir(&self.jobs_dir) else {
            return;
        };
        for entry in entries.filter_map(|entry| entry.ok()) {
            let name = entry.file_name().to_string_lossy().to_string();
            let known = name
                .strip_suffix(".json")
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|id| listed.contains(&id));
            if !known {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }

    /// Start whatever the spec asks for that is not under way already.
    pub fn apply(self: &Arc<Self>, specs: Vec<DatabaseSpec>) {
        let listed: HashSet<Uuid> = specs
            .iter()
            .flat_map(|spec| spec.restores.iter().map(|restore| restore.id))
            .collect();
        self.forget_finished(&listed);
        for spec in specs {
            match spec.status.as_str() {
                database::CREATING | database::DELETING => {
                    if self.busy.lock().unwrap().insert(spec.id) {
                        let this = self.clone();
                        tokio::spawn(async move {
                            this.converge(&spec).await;
                            this.busy.lock().unwrap().remove(&spec.id);
                        });
                    }
                }
                database::READY => {
                    // A Redis is a service of its own, and so is merkeb's
                    // MongoDB: one whose service is gone is given it back.
                    if (spec.engine == database::REDIS
                        && redis::needs_reviving(&self.redis_dir, &spec))
                        || (spec.engine == database::MONGODB && mongodb::needs_reviving())
                    {
                        if self.busy.lock().unwrap().insert(spec.id) {
                            let this = self.clone();
                            tokio::spawn(async move {
                                this.converge(&spec).await;
                                this.busy.lock().unwrap().remove(&spec.id);
                            });
                        }
                        continue;
                    }
                    for backup in spec.backups.clone() {
                        if self.started.lock().unwrap().insert(backup) {
                            let (this, spec) = (self.clone(), spec.clone());
                            tokio::spawn(async move { this.backup(&spec, backup).await });
                        }
                    }
                    for restore in spec.restores.clone() {
                        if self.started.lock().unwrap().insert(restore.id) {
                            let (this, spec) = (self.clone(), spec.clone());
                            tokio::spawn(async move { this.restore(&spec, restore).await });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Create or drop a database and tell the server how it went.
    async fn converge(&self, spec: &DatabaseSpec) {
        let deleting = spec.status == database::DELETING;
        let result = {
            let _turn = self.turn.lock().await;
            match (deleting, spec.engine.as_str()) {
                (true, database::MYSQL) => mysql::drop_database(spec).await.map(|()| None),
                (true, database::MONGODB) => mongodb::drop_database(spec).await.map(|()| None),
                (false, database::MONGODB) => mongodb::create(spec).await.map(Some),
                (true, database::REDIS) => redis::drop_database(&self.redis_dir, spec)
                    .await
                    .map(|()| None),
                (true, _) => drop_database(spec).await.map(|()| None),
                (false, database::MYSQL) => mysql::create(spec).await.map(Some),
                (false, database::REDIS) => redis::create(&self.loader, &self.redis_dir, spec)
                    .await
                    .map(Some),
                (false, _) => create(spec).await.map(Some),
            }
        };
        let (status, message, port) = match result {
            Ok(port) => {
                let status = if deleting {
                    database::DELETED
                } else {
                    database::READY
                };
                println!("Database '{}': {}", spec.name, status.to_lowercase());
                (status, None, port)
            }
            Err(e) => {
                eprintln!("Database '{}': {e:#}", spec.name);
                (database::FAILED, Some(format!("{e:#}")), None)
            }
        };
        self.deliver("database status", || {
            self.client
                .database_status(spec.id, status, message.clone(), port)
        })
        .await;
    }

    /// Dump the database and upload the dump as backup `id`.
    async fn save(&self, spec: &DatabaseSpec, id: Uuid) -> Result<()> {
        check(spec)?;
        let engine = spec.engine.as_str();
        match engine {
            database::MYSQL => mysql::claim(spec, false).await?,
            database::REDIS => redis::claim(&self.loader, &self.redis_dir, spec).await?,
            database::MONGODB => mongodb::claim(spec).await?,
            _ => claim(spec).await?,
        }
        let file = self.scratch(id)?;
        // A dump is smaller than the database, but by how much is not
        // known before it is made: there must be room for all of it.
        let size: u64 = match engine {
            database::MYSQL => mysql::size(spec).await?,
            database::REDIS => redis::size(&self.redis_dir, spec),
            database::MONGODB => mongodb::size(spec).await?,
            _ => sql(&format!("SELECT pg_database_size('{}')", spec.name))
                .await?
                .parse()
                .unwrap_or(0),
        };
        if let Some(free) = free_space(&self.work_dir)
            && free < size + SPACE_MARGIN
        {
            bail!(
                "There is not enough free disk space on the server for a backup: the database holds {} MB and {} MB are free",
                megabytes(size),
                megabytes(free)
            );
        }
        let result = async {
            self.dump_of(spec, &file).await?;
            self.client.upload_backup(id, &file).await
        }
        .await;
        let _ = tokio::fs::remove_file(&file).await;
        result
    }

    async fn backup(&self, spec: &DatabaseSpec, id: Uuid) {
        let result = {
            let _turn = self.turn.lock().await;
            self.save(spec, id).await
        };
        match result {
            Ok(()) => println!("Database '{}': backup stored", spec.name),
            Err(e) => {
                eprintln!("Database '{}': backup failed: {e:#}", spec.name);
                let message = format!("{e:#}");
                self.deliver("backup result", || {
                    self.client.backup_failed(id, message.clone())
                })
                .await;
            }
        }
    }

    async fn restore(&self, spec: &DatabaseSpec, job: RestoreJob) {
        let mut journal = self.journal(job.id);
        // A restore that ran to its end is never run again: only its
        // result still has to reach the server.
        if journal.done.is_none() {
            let age = job
                .requested_at
                .map(|at| (chrono::Utc::now() - at).num_seconds())
                .unwrap_or(0);
            let result = if journal == Journal::default() && age > RESTORE_EXPIRES {
                // The server was out of reach when it was asked for. By now
                // the database may hold newer data nobody means to lose.
                Err(anyhow!(
                    "The restore was asked for {} minutes ago, while this server could not be reached, and was not run. Nothing was changed. Ask for it again if it is still wanted.",
                    age / 60
                ))
            } else {
                let _turn = self.turn.lock().await;
                self.run_restore(spec, &job, &mut journal).await
            };
            journal.done = Some(match result {
                Ok(note) => {
                    println!("Database '{}': restored", spec.name);
                    Outcome {
                        ok: true,
                        message: note,
                    }
                }
                Err(e) => {
                    eprintln!("Database '{}': restore failed: {e:#}", spec.name);
                    Outcome {
                        ok: false,
                        message: Some(format!("{e:#}")),
                    }
                }
            });
            if let Err(e) = self.write_journal(job.id, &journal) {
                eprintln!("Could not record the restore of '{}': {e:#}", spec.name);
            }
        }
        let outcome = journal.done.expect("just set");
        self.deliver("restore result", || {
            self.client
                .restore_done(job.id, outcome.ok, outcome.message.clone())
        })
        .await;
    }

    async fn run_restore(
        &self,
        spec: &DatabaseSpec,
        job: &RestoreJob,
        journal: &mut Journal,
    ) -> Result<Option<String>> {
        check(spec)?;
        let unchanged = |e: anyhow::Error| anyhow!("{e:#}. Nothing was changed.");
        let mysql = spec.engine == database::MYSQL;
        let redis = spec.engine == database::REDIS;
        let mongo = spec.engine == database::MONGODB;
        if mongo {
            mongodb::claim(spec).await.map_err(unchanged)?;
        } else if mysql {
            mysql::claim(spec, journal.switching)
                .await
                .map_err(unchanged)?;
        } else if redis {
            // One whose restore was cut short is not asked to answer: it
            // may be stopped, or started on a file it cannot read.
            if !journal.switching {
                redis::claim(&self.loader, &self.redis_dir, spec)
                    .await
                    .map_err(unchanged)?;
            }
        } else {
            claim(spec).await.map_err(unchanged)?;
        }

        // First find out that the backup is one that can be loaded.
        let file = self.scratch(job.backup)?;
        let inspected = async {
            self.client.download_backup(job.backup, &file).await?;
            if mysql {
                mysql::inspect(&file).await.map(Some)
            } else if redis {
                redis::inspect(&self.loader, spec, &file)
                    .await
                    .map(|()| None)
            } else if mongo {
                mongodb::inspect(&file).await.map(|_| None)
            } else {
                inspect(&file).await
            }
        }
        .await;
        let sql_file = match inspected {
            Ok(sql_file) => sql_file,
            Err(e) => {
                let _ = tokio::fs::remove_file(&file).await;
                return Err(unchanged(e));
            }
        };
        let cleanup = || async {
            let _ = tokio::fs::remove_file(&file).await;
            if let Some(sql_file) = &sql_file {
                let _ = tokio::fs::remove_file(sql_file).await;
            }
        };

        // What the database holds now is kept on the server, so a restore
        // of the wrong backup can be undone. Once it is stored it is never
        // made again: a second run would store what the first one loaded.
        let before = self.scratch(job.safety_backup)?;
        if !journal.saved {
            let saved = async {
                self.dump_of(spec, &before).await?;
                self.client.upload_backup(job.safety_backup, &before).await
            }
            .await;
            // Kept at hand until the restore is over, where the database
            // itself is emptied and filled: it is what goes back in when
            // that cannot be done.
            if !(mysql || redis || mongo) || saved.is_err() {
                let _ = tokio::fs::remove_file(&before).await;
            }
            if let Err(e) = saved {
                cleanup().await;
                let message = format!("{e:#}");
                self.deliver("backup result", || {
                    self.client
                        .backup_failed(job.safety_backup, message.clone())
                })
                .await;
                return Err(unchanged(
                    e.context("The current contents could not be saved first"),
                ));
            }
            journal.saved = true;
            self.write_journal(job.id, journal)?;
        }

        if mysql {
            let sql = sql_file.clone().unwrap_or_else(|| file.clone());
            let result = self.replace_mysql(spec, job, journal, &sql, &before).await;
            cleanup().await;
            let _ = tokio::fs::remove_file(&before).await;
            let _ = tokio::fs::remove_file(before.with_extension("sql")).await;
            return result;
        }
        if mongo {
            let result = self
                .replace_mongodb(spec, job, journal, &file, &before)
                .await;
            cleanup().await;
            let _ = tokio::fs::remove_file(&before).await;
            return result;
        }
        if redis {
            let result = self.replace_redis(spec, job, journal, &file, &before).await;
            cleanup().await;
            let _ = tokio::fs::remove_file(&before).await;
            return result;
        }
        let result = replace_with(&self.loader, spec, &file, sql_file.as_deref(), || {
            self.may_switch(job.id)
        })
        .await;
        cleanup().await;
        result.map_err(unchanged)
    }

    /// Put a snapshot in the place of what a Redis database holds. The
    /// file was checked before anything was stopped; from the moment the
    /// instance is stopped the restore is carried through, and when the
    /// instance does not start on the file, what it held is put back.
    async fn replace_redis(
        &self,
        spec: &DatabaseSpec,
        job: &RestoreJob,
        journal: &mut Journal,
        file: &Path,
        before: &Path,
    ) -> Result<Option<String>> {
        let unchanged = |e: anyhow::Error| anyhow!("{e:#}. Nothing was changed.");
        if !journal.switching {
            self.may_switch(job.id).await.map_err(unchanged)?;
            journal.switching = true;
            self.write_journal(job.id, journal).map_err(unchanged)?;
        }
        match redis::fill(&self.loader, &self.redis_dir, spec, file).await {
            Ok(()) => Ok(None),
            Err(failure) => {
                let put_back = async {
                    if !before.exists() {
                        self.client
                            .download_backup(job.safety_backup, before)
                            .await?;
                    }
                    redis::fill(&self.loader, &self.redis_dir, spec, before).await
                }
                .await;
                Err(not_filled(failure, put_back, job.safety_backup))
            }
        }
    }

    /// Dump a database of any engine, as its own user.
    async fn dump_of(&self, spec: &DatabaseSpec, file: &Path) -> Result<()> {
        match spec.engine.as_str() {
            database::MYSQL => mysql::dump(spec, file).await,
            database::REDIS => redis::dump(&self.loader, &self.redis_dir, spec, file).await,
            database::MONGODB => mongodb::dump(spec, file).await,
            _ => dump(spec, file).await,
        }
    }

    /// Put an archive in the place of what a MongoDB database holds. As
    /// for MySQL: tried out beside the database first, and from the moment
    /// the database itself is emptied the restore is carried through, or
    /// what the database held is loaded back.
    async fn replace_mongodb(
        &self,
        spec: &DatabaseSpec,
        job: &RestoreJob,
        journal: &mut Journal,
        file: &Path,
        before: &Path,
    ) -> Result<Option<String>> {
        let unchanged = |e: anyhow::Error| anyhow!("{e:#}. Nothing was changed.");
        let gzipped = mongodb::inspect(file).await.map_err(unchanged)?;
        if !journal.switching {
            mongodb::try_out(&self.loader, spec, file, gzipped)
                .await
                .map_err(unchanged)?;
            self.may_switch(job.id).await.map_err(unchanged)?;
            journal.switching = true;
            self.write_journal(job.id, journal).map_err(unchanged)?;
        }
        match mongodb::fill(&self.loader, spec, file, gzipped).await {
            Ok(()) => Ok(None),
            Err(failure) => {
                let put_back = async {
                    if !before.exists() {
                        self.client
                            .download_backup(job.safety_backup, before)
                            .await?;
                    }
                    let gzipped = mongodb::inspect(before).await?;
                    mongodb::fill(&self.loader, spec, before, gzipped).await
                }
                .await;
                Err(not_filled(failure, put_back, job.safety_backup))
            }
        }
    }

    /// Put a dump in the place of what a MySQL database holds. The dump is
    /// tried out beside the database first; from the moment the database
    /// itself is emptied the restore is carried through, and when it
    /// cannot be, what the database held is loaded back.
    async fn replace_mysql(
        &self,
        spec: &DatabaseSpec,
        job: &RestoreJob,
        journal: &mut Journal,
        sql_file: &Path,
        before: &Path,
    ) -> Result<Option<String>> {
        let unchanged = |e: anyhow::Error| anyhow!("{e:#}. Nothing was changed.");
        if !journal.switching {
            mysql::try_out(&self.loader, spec, sql_file)
                .await
                .map_err(unchanged)?;
            // Everything up to here can be thrown away. Ask before going
            // on: the restore may have been cancelled meanwhile.
            self.may_switch(job.id).await.map_err(unchanged)?;
            journal.switching = true;
            self.write_journal(job.id, journal).map_err(unchanged)?;
        }
        match mysql::fill(&self.loader, spec, sql_file).await {
            Ok(note) => Ok(note),
            Err(failure) => {
                let put_back = async {
                    if !before.exists() {
                        self.client
                            .download_backup(job.safety_backup, before)
                            .await?;
                    }
                    let held = mysql::inspect(before).await?;
                    mysql::fill(&self.loader, spec, &held).await.map(|_| ())
                }
                .await;
                Err(not_filled(failure, put_back, job.safety_backup))
            }
        }
    }

    /// Ask the server whether the restore is still wanted, for up to a
    /// minute. Without an answer it is not run: its owner may have
    /// cancelled it.
    async fn may_switch(&self, restore: uuid::Uuid) -> Result<()> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            match self.client.restore_begin(restore).await {
                Ok(true) => return Ok(()),
                Ok(false) => bail!("The restore was cancelled"),
                Err(e) if attempt >= 12 => {
                    return Err(e.context(
                        "The control server could not be asked whether the restore is still wanted",
                    ));
                }
                Err(_) => tokio::time::sleep(Duration::from_secs(5)).await,
            }
        }
    }

    /// Send a result to the server, for as long as it takes: a result that
    /// is given up on leaves the server waiting for it forever.
    async fn deliver<F, Fut>(&self, what: &str, send: F)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let mut attempt: u64 = 0;
        loop {
            attempt += 1;
            match send().await {
                Ok(()) => return,
                // The server knows nothing of it any more: deleted meanwhile.
                Err(e) if e.downcast_ref::<Rejected>().is_some_and(Rejected::is_final) => {
                    eprintln!("The server did not take the {what}: {e:#}");
                    return;
                }
                Err(e) => {
                    if attempt <= 3 || attempt.is_multiple_of(20) {
                        eprintln!("Could not send the {what}: {e:#}");
                    }
                    tokio::time::sleep(Duration::from_secs(attempt.min(20) * 3)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, password: &str) -> DatabaseSpec {
        DatabaseSpec {
            id: Uuid::nil(),
            name: name.to_string(),
            engine: database::POSTGRES.to_string(),
            password: password.to_string(),
            status: database::CREATING.to_string(),
            backups: Vec::new(),
            restores: Vec::new(),
        }
    }

    const STAMP: &str = "merkeb:00000000-0000-0000-0000-000000000000";

    #[test]
    fn a_new_database_gets_a_user_that_owns_it_and_is_stamped() {
        assert_eq!(
            create_statements(&spec("shop", "s3cret"), Owner::Nobody, Owner::Nobody, true),
            [
                "CREATE ROLE \"shop\" LOGIN PASSWORD 's3cret'".to_string(),
                "GRANT \"shop\" TO CURRENT_USER".to_string(),
                "GRANT merkeb_apps TO \"shop\"".to_string(),
                format!("COMMENT ON ROLE \"shop\" IS '{STAMP}'"),
                "CREATE DATABASE \"shop\" OWNER \"shop\"".to_string(),
                format!("COMMENT ON DATABASE \"shop\" IS '{STAMP}'"),
                "REVOKE ALL ON DATABASE \"shop\" FROM PUBLIC".to_string(),
            ]
        );
    }

    #[test]
    fn creating_again_only_resets_the_password() {
        let statements = create_statements(&spec("shop", "new"), Owner::Ours, Owner::Ours, false);
        assert_eq!(statements[0], "ALTER ROLE \"shop\" LOGIN PASSWORD 'new'");
        assert!(!statements.iter().any(|s| s.starts_with("CREATE")));
    }

    #[test]
    fn names_that_are_sql_words_are_quoted() {
        let statements =
            create_statements(&spec("user", "abc"), Owner::Nobody, Owner::Nobody, false);
        assert!(statements.contains(&"CREATE DATABASE \"user\" OWNER \"user\"".to_string()));
        assert_eq!(incoming("user"), "user_mkb_new");
        assert_eq!(outgoing("user"), "user_mkb_old");
        // The longest name still fits PostgreSQL's 63 characters.
        assert!(incoming(&"a".repeat(database::MAX_NAME)).len() <= 63);
    }

    #[test]
    fn nothing_unsafe_reaches_sql() {
        assert!(check(&spec("shop", "abc123")).is_ok());
        assert!(check(&spec("shop; DROP ROLE x", "abc123")).is_err());
        assert!(check(&spec("shop\"x", "abc123")).is_err());
        assert!(check(&spec("shop", "a'b")).is_err());
        assert!(check(&spec("shop", "")).is_err());
        let mut other = spec("shop", "abc123");
        other.engine = "mysql".to_string();
        assert!(check(&other).is_ok());
        // A kind this agent has never heard of: a newer server asks.
        other.engine = "oracle".to_string();
        assert!(check(&other).is_err());
    }

    #[test]
    fn dump_formats_are_told_apart() {
        assert_eq!(format_of(b"PGDMP\x01\x0e"), Format::Archive);
        assert_eq!(format_of(&[0x1f, 0x8b, 0x08]), Format::GzipSql);
        assert_eq!(format_of(b"--\n-- PostgreSQL database dump"), Format::Sql);
        assert_eq!(format_of(b""), Format::Sql);
    }

    #[test]
    fn only_text_is_taken_for_sql() {
        assert!(looks_like_sql(
            b"--\n-- PostgreSQL database dump\nCREATE TABLE t (id int);\n"
        ));
        assert!(looks_like_sql(
            "CREATE TABLE caf\u{e9} (id int);".as_bytes()
        ));
        assert!(looks_like_sql(b""));
        // A zip archive, and bytes from nowhere.
        assert!(!looks_like_sql(b"PK\x03\x04\x14\x00\x00\x00\x08\x00"));
        let noise: Vec<u8> = (0..4096u32).map(|n| (n * 37 % 251) as u8).collect();
        assert!(!looks_like_sql(&noise));
    }

    #[tokio::test]
    async fn a_file_that_is_no_dump_is_refused_before_anything_changes() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-db-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("upload.dump");
        std::fs::write(&file, b"PK\x03\x04 not a dump \x00\x01\x02").unwrap();
        let error = inspect(&file).await.unwrap_err();
        assert!(format!("{error:#}").contains("not a PostgreSQL dump"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_tool_logs_in_as_the_database_it_works_on() {
        let spec = DatabaseSpec {
            id: Uuid::new_v4(),
            name: "shop".to_string(),
            engine: database::POSTGRES.to_string(),
            password: "secret".to_string(),
            status: database::READY.to_string(),
            backups: Vec::new(),
            restores: Vec::new(),
        };
        let env = login(&spec, 5433);
        assert_eq!(env["PGUSER"], "shop");
        assert_eq!(env["PGPASSWORD"], "secret");
        assert_eq!(env["PGHOST"], "127.0.0.1");
        assert_eq!(env["PGPORT"], "5433");
        // Never the agent's login with another role put on: a statement
        // could take that off again.
        assert!(!env.contains_key("PGOPTIONS"));
    }

    #[tokio::test]
    async fn errors_of_a_load_are_counted_not_kept() {
        let output = b"psql:<stdin>:3: ERROR:  must be superuser\n\nNOTICE: fine\npsql:<stdin>:9: ERROR:  no such role\npg_restore: warning: errors ignored on restore: 2\n";
        let (loaded, ignored_only, last) = count_errors(&output[..]).await;
        assert_eq!(loaded.errors, 2);
        assert_eq!(
            loaded.first.as_deref(),
            Some("line 3: ERROR:  must be superuser")
        );
        assert!(ignored_only);
        assert!(last.contains("errors ignored"));
    }

    #[test]
    fn a_failed_restore_says_where_the_database_stands() {
        let id = Uuid::parse_str("12345678-0000-0000-0000-000000000000").unwrap();
        let back = not_filled(anyhow!("disk full"), Ok(()), id).to_string();
        assert_eq!(back, "disk full. The database was put back as it was.");
        let lost = not_filled(anyhow!("disk full"), Err(anyhow!("still full")), id).to_string();
        assert!(lost.contains("still full"));
        assert!(lost.contains("merkeb db restore --backup 12345678"));
    }

    #[test]
    fn a_restore_remembers_how_far_it_got() {
        let journal = Journal {
            saved: true,
            switching: true,
            done: Some(Outcome {
                ok: false,
                message: Some("why".to_string()),
            }),
        };
        let text = serde_json::to_string(&journal).unwrap();
        assert_eq!(serde_json::from_str::<Journal>(&text).unwrap(), journal);
        // Nothing written yet reads as a restore that has not begun.
        assert_eq!(
            serde_json::from_str::<Journal>("{}").unwrap(),
            Journal::default()
        );
    }

    #[test]
    fn errors_name_the_line_and_not_a_file_on_the_server() {
        assert_eq!(
            without_path("psql:/var/lib/merkeb/agent/databases/2daf.dump:12: ERROR:  syntax error"),
            "line 12: ERROR:  syntax error"
        );
        assert_eq!(
            without_path("pg_restore: error: could not execute query"),
            "pg_restore: error: could not execute query"
        );
    }

    #[test]
    fn errors_keep_their_last_lines() {
        assert_eq!(tail(b"a\n\nb\nc\nd\ne\n"), "b | c | d | e");
        assert_eq!(tail(b""), "");
    }
}
