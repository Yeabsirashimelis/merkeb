//! PostgreSQL databases on this server: creating and dropping them, backing
//! them up and restoring them.
//!
//! The agent runs without privileges. It talks to PostgreSQL over the local
//! socket as a role of its own name that may create roles and databases,
//! and nothing more. PostgreSQL itself is installed the first time a
//! database is asked for, by a fixed script the server's setup placed for
//! this and allowed the agent to run as root.

use crate::client::ServerClient;
use anyhow::{Context, Result, anyhow, bail};
use shared::database::{self, DatabaseSpec, RestoreJob};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

/// Written by the server setup; installs PostgreSQL and creates the agent's
/// role in it. Takes no arguments.
const INSTALLER: &str = "/usr/local/lib/merkeb/install-postgres";
/// Installing packages on a small server over a slow link takes a while.
const INSTALL_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// First bytes of a dump in PostgreSQL's own archive format.
const ARCHIVE_MAGIC: &[u8] = b"PGDMP";
const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];

pub struct Databases {
    client: ServerClient,
    /// Where dumps are kept while they are made or loaded.
    work_dir: PathBuf,
    /// Databases being created or dropped right now.
    busy: Mutex<HashSet<Uuid>>,
    /// Backups and restores started since the agent did. A job is never run
    /// twice: the spec may still list it for a moment after it finished.
    started: Mutex<HashSet<Uuid>>,
    /// One piece of database work at a time: the servers are small.
    turn: tokio::sync::Mutex<()>,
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

/// The statements that create a database with a user of the same name that
/// owns it. `role_exists` and `database_exists` say what is already there.
fn create_statements(
    name: &str,
    password: &str,
    role_exists: bool,
    database_exists: bool,
) -> Vec<String> {
    let mut statements = vec![if role_exists {
        format!("ALTER ROLE {name} LOGIN PASSWORD '{password}'")
    } else {
        format!("CREATE ROLE {name} LOGIN PASSWORD '{password}'")
    }];
    // Being a member of the role is what lets the agent make it an owner.
    statements.push(format!("GRANT {name} TO CURRENT_USER"));
    if !database_exists {
        statements.push(format!("CREATE DATABASE {name} OWNER {name}"));
    }
    // Other databases' users have no business connecting to this one.
    statements.push(format!("REVOKE ALL ON DATABASE {name} FROM PUBLIC"));
    statements
}

/// Names and passwords go into SQL as they are, so both are checked here as
/// well as on the server that made them.
fn check(spec: &DatabaseSpec) -> Result<()> {
    if spec.engine != database::POSTGRES {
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

/// Run a PostgreSQL tool and return what it printed.
async fn run(
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
    role: Option<&str>,
) -> Result<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(role) = role {
        // Act as the database's own user from the first statement on.
        command.env("PGOPTIONS", format!("-c role={role}"));
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("`{program}` could not be started"))?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    let output = child.wait_with_output().await?;
    if !output.status.success() {
        bail!("`{program}` failed: {}", tail(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run SQL as the agent's own role. It is sent on standard input, so that
/// passwords never show in the list of processes.
async fn sql(statement: &str) -> Result<String> {
    run(
        "psql",
        &["-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-d", "postgres"],
        Some(statement),
        None,
    )
    .await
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
    let install = Command::new("sudo")
        .args(["-n", INSTALLER])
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

async fn exists(query: String) -> Result<bool> {
    Ok(sql(&query).await? == "1")
}

/// Create the database and its user, or bring what is there in line.
/// Returns the port PostgreSQL listens on.
async fn create(spec: &DatabaseSpec) -> Result<i64> {
    check(spec)?;
    ensure_server().await?;
    let name = &spec.name;
    let role_exists = exists(format!("SELECT 1 FROM pg_roles WHERE rolname = '{name}'")).await?;
    let database_exists = exists(format!(
        "SELECT 1 FROM pg_database WHERE datname = '{name}'"
    ))
    .await?;
    for statement in create_statements(name, &spec.password, role_exists, database_exists) {
        sql(&statement).await?;
    }
    sql("SHOW port")
        .await?
        .parse()
        .context("PostgreSQL did not say which port it uses")
}

async fn drop_database(spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    if sql("SELECT 1").await.is_err() {
        // No PostgreSQL here, so no database either.
        return Ok(());
    }
    let name = &spec.name;
    sql(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await?;
    sql(&format!("DROP ROLE IF EXISTS {name}")).await?;
    Ok(())
}

async fn dump(name: &str, file: &Path) -> Result<()> {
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
        Some(name),
    )
    .await?;
    Ok(())
}

/// Empty the database and load a dump into it. Returns a note when parts of
/// the dump could not be applied. `touched` is set once the database is no
/// longer what it was.
async fn load(name: &str, file: &Path, touched: &mut bool) -> Result<Option<String>> {
    let mut start = [0u8; 5];
    let read = {
        use tokio::io::AsyncReadExt;
        let mut handle = tokio::fs::File::open(file).await?;
        handle.read(&mut start).await?
    };
    let format = format_of(&start[..read]);
    let path = file.to_string_lossy().to_string();

    // Find out that the file is no dump before anything is dropped.
    let sql_file = match format {
        Format::Archive => {
            run("pg_restore", &["--list", &path], None, None)
                .await
                .context("The backup is not a readable PostgreSQL dump")?;
            None
        }
        Format::GzipSql => {
            let unpacked = file.with_extension("sql");
            let (from, to) = (file.to_path_buf(), unpacked.clone());
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut reader = flate2::read::GzDecoder::new(std::fs::File::open(from)?);
                let mut writer = std::fs::File::create(to)?;
                std::io::copy(&mut reader, &mut writer)?;
                Ok(())
            })
            .await?
            .context("The backup could not be unpacked")?;
            Some(unpacked)
        }
        Format::Sql => Some(file.to_path_buf()),
    };

    *touched = true;
    sql(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await?;
    sql(&format!("CREATE DATABASE {name} OWNER {name}")).await?;
    sql(&format!("REVOKE ALL ON DATABASE {name} FROM PUBLIC")).await?;

    // Dumps made elsewhere mention owners and extensions this server does
    // not have. Those statements are skipped and counted, not fatal.
    let (program, args): (&str, Vec<String>) = match &sql_file {
        None => (
            "pg_restore",
            vec![
                "--no-owner".into(),
                "--no-acl".into(),
                "--dbname".into(),
                name.into(),
                path.clone(),
            ],
        ),
        Some(sql_file) => (
            "psql",
            vec![
                "-X".into(),
                "-q".into(),
                "-d".into(),
                name.into(),
                "-f".into(),
                sql_file.to_string_lossy().to_string(),
            ],
        ),
    };
    let output = Command::new(program)
        .args(&args)
        .env("PGOPTIONS", format!("-c role={name}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("`{program}` could not be started"))?;
    if let Some(sql_file) = &sql_file
        && sql_file != file
    {
        let _ = tokio::fs::remove_file(sql_file).await;
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let errors: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("ERROR:") || line.contains("error:"))
        .collect();
    // pg_restore ends with an error status when it skipped statements; any
    // other failure means the dump was not loaded.
    let skipped_only = stderr.contains("errors ignored on restore");
    if !output.status.success() && !skipped_only {
        bail!("`{program}` failed: {}", tail(&output.stderr));
    }
    if errors.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "{} statement(s) of the backup could not be applied. The first: {}",
        errors.len(),
        errors[0].trim()
    )))
}

impl Databases {
    pub fn new(client: ServerClient, data_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            client,
            work_dir: data_dir.join("databases"),
            busy: Mutex::new(HashSet::new()),
            started: Mutex::new(HashSet::new()),
            turn: tokio::sync::Mutex::new(()),
        })
    }

    fn scratch(&self, id: Uuid) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.work_dir)
            .with_context(|| format!("Failed to create {}", self.work_dir.display()))?;
        Ok(self.work_dir.join(format!("{id}.dump")))
    }

    /// Start whatever the spec asks for that is not under way already.
    pub fn apply(self: &Arc<Self>, specs: Vec<DatabaseSpec>) {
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
        let _turn = self.turn.lock().await;
        let deleting = spec.status == database::DELETING;
        let result = if deleting {
            drop_database(spec).await.map(|()| None)
        } else {
            create(spec).await.map(Some)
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
        let file = self.scratch(id)?;
        let result = async {
            dump(&spec.name, &file).await?;
            self.client.upload_backup(id, &file).await
        }
        .await;
        let _ = tokio::fs::remove_file(&file).await;
        result
    }

    async fn backup(&self, spec: &DatabaseSpec, id: Uuid) {
        let _turn = self.turn.lock().await;
        match self.save(spec, id).await {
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
        let _turn = self.turn.lock().await;
        let result = self.run_restore(spec, &job).await;
        let (ok, message) = match result {
            Ok(note) => {
                println!("Database '{}': restored", spec.name);
                (true, note)
            }
            Err(e) => {
                eprintln!("Database '{}': restore failed: {e:#}", spec.name);
                (false, Some(format!("{e:#}")))
            }
        };
        self.deliver("restore result", || {
            self.client.restore_done(job.id, ok, message.clone())
        })
        .await;
    }

    async fn run_restore(&self, spec: &DatabaseSpec, job: &RestoreJob) -> Result<Option<String>> {
        check(spec)?;
        // What the database holds now is kept, here and on the server, so a
        // restore of the wrong backup can be undone.
        let before = self.scratch(job.safety_backup)?;
        let saved = async {
            dump(&spec.name, &before).await?;
            self.client.upload_backup(job.safety_backup, &before).await
        }
        .await;
        if let Err(e) = saved {
            let _ = tokio::fs::remove_file(&before).await;
            let message = format!("{e:#}");
            self.deliver("backup result", || {
                self.client
                    .backup_failed(job.safety_backup, message.clone())
            })
            .await;
            return Err(
                e.context("The current contents could not be saved first, so nothing was changed")
            );
        }

        let file = self.scratch(job.backup)?;
        let mut touched = false;
        let result = async {
            self.client.download_backup(job.backup, &file).await?;
            load(&spec.name, &file, &mut touched).await
        }
        .await;
        let _ = tokio::fs::remove_file(&file).await;

        let result = match result {
            Ok(note) => Ok(note),
            Err(e) if !touched => Err(anyhow!("{e:#}. Nothing was changed.")),
            Err(e) => match load(&spec.name, &before, &mut touched).await {
                Ok(_) => Err(anyhow!("{e:#}. The database was put back as it was.")),
                Err(undo) => Err(anyhow!(
                    "{e:#}. Putting the database back as it was failed too ({undo:#}). Its contents from before are in the newest 'before-restore' backup."
                )),
            },
        };
        let _ = tokio::fs::remove_file(&before).await;
        result
    }

    /// Send a result to the server, trying again while it cannot be reached.
    async fn deliver<F, Fut>(&self, what: &str, send: F)
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        for attempt in 1..=20u64 {
            match send().await {
                Ok(()) => return,
                Err(e) => {
                    eprintln!("Could not send the {what}: {e:#}");
                    tokio::time::sleep(Duration::from_secs(attempt.min(10) * 3)).await;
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
            id: Uuid::new_v4(),
            name: name.to_string(),
            engine: database::POSTGRES.to_string(),
            password: password.to_string(),
            status: database::CREATING.to_string(),
            backups: Vec::new(),
            restores: Vec::new(),
        }
    }

    #[test]
    fn a_new_database_gets_a_user_that_owns_it() {
        assert_eq!(
            create_statements("shop", "s3cret", false, false),
            [
                "CREATE ROLE shop LOGIN PASSWORD 's3cret'",
                "GRANT shop TO CURRENT_USER",
                "CREATE DATABASE shop OWNER shop",
                "REVOKE ALL ON DATABASE shop FROM PUBLIC",
            ]
        );
    }

    #[test]
    fn creating_again_only_resets_the_password() {
        assert_eq!(
            create_statements("shop", "new", true, true),
            [
                "ALTER ROLE shop LOGIN PASSWORD 'new'",
                "GRANT shop TO CURRENT_USER",
                "REVOKE ALL ON DATABASE shop FROM PUBLIC",
            ]
        );
    }

    #[test]
    fn nothing_unsafe_reaches_sql() {
        assert!(check(&spec("shop", "abc123")).is_ok());
        assert!(check(&spec("shop; DROP ROLE x", "abc123")).is_err());
        assert!(check(&spec("shop", "a'b")).is_err());
        assert!(check(&spec("shop", "")).is_err());
        let mut other = spec("shop", "abc123");
        other.engine = "mysql".to_string();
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
    fn errors_keep_their_last_lines() {
        assert_eq!(tail(b"a\n\nb\nc\nd\ne\n"), "b | c | d | e");
        assert_eq!(tail(b""), "");
    }
}
