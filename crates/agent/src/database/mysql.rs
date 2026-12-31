//! MySQL databases, served by MariaDB.
//!
//! One MariaDB serves every database, each with a user of its own name that
//! may use that database and nothing else. The agent administers it over
//! the local socket as the system's own administrator; apps, backups and
//! restores log in over this machine's address with the database's
//! password.
//!
//! What merkeb made is written down in a table of its own, `merkeb.owned`:
//! a database or user that is not in it was on the server before, and is
//! never touched.
//!
//! MariaDB cannot put one database in the place of another, so a restore
//! is tried out first: the dump is loaded into a database beside the real
//! one, by a user that can reach nothing else. Only a dump that loads is
//! then loaded into the real database, and if that fails all the same,
//! what the database held is put back.

use super::{
    INSTALL_TIMEOUT, Loaded, Loader, Owner, STATEMENT_LIMIT, TRANSFER_LIMIT, check, not_ours, tail,
    tool,
};
use crate::sandbox;
use anyhow::{Context, Result, anyhow, bail};
use shared::database::DatabaseSpec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use uuid::Uuid;

/// The script that installs MariaDB. Takes no arguments.
const INSTALLER: &str = "/usr/local/lib/merkeb/install-mysql";
/// The addresses a connection from this machine is seen as coming from:
/// which one depends on how MariaDB is set up to look names up.
const HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
/// Where merkeb writes down what it made.
const OWNED: &str = "`merkeb`.`owned`";

/// The database a dump is tried out in.
fn trial(name: &str) -> String {
    format!("{name}_mkb_new")
}

/// The user a dump is tried out as.
fn trial_user(name: &str) -> String {
    format!("{name}_mkb_load")
}

/// A database name in a `GRANT`, where `_` and `%` stand for any
/// character unless they are escaped.
fn pattern(name: &str) -> String {
    format!("`{}`", name.replace('_', "\\_").replace('%', "\\%"))
}

/// Whether a program is on the `PATH`.
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

/// The command line client: `mariadb`, or `mysql` where it still has the
/// old name.
fn client() -> Option<&'static str> {
    ["mariadb", "mysql"]
        .into_iter()
        .find(|program| on_path(program))
}

fn dumper() -> Option<&'static str> {
    ["mariadb-dump", "mysqldump"]
        .into_iter()
        .find(|program| on_path(program))
}

/// Whether the MySQL server installed on this machine is MariaDB: `None`
/// when there is none at all.
async fn server_is_mariadb() -> Option<bool> {
    let found = ["mariadbd", "mysqld"]
        .into_iter()
        .flat_map(|program| {
            let on_path = std::env::var_os("PATH")
                .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
                .unwrap_or_default();
            on_path
                .into_iter()
                .chain(["/usr/sbin", "/usr/libexec", "/usr/bin"].map(PathBuf::from))
                .map(move |dir| dir.join(program))
        })
        .find(|path| path.is_file())?;
    let output = Command::new(&found)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    Some(says_mariadb(&String::from_utf8_lossy(&output.stdout)))
}

/// Whether what a server says of itself names MariaDB.
fn says_mariadb(version: &str) -> bool {
    version.to_lowercase().contains("mariadb")
}

/// Run SQL as the administrator. It is sent on standard input, so that
/// passwords never show in the list of processes. Stops at the first
/// statement that fails.
async fn admin(statements: &str) -> Result<String> {
    let program = client().context("MariaDB's command line client is not installed")?;
    let mut child = Command::new(program)
        .args(["--batch", "--skip-column-names", "--raw"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("`{program}` could not be started"))?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(statements.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    let output = tokio::time::timeout(STATEMENT_LIMIT, child.wait_with_output())
        .await
        .with_context(|| {
            format!(
                "`{program}` did not finish within {} minutes",
                STATEMENT_LIMIT.as_secs() / 60
            )
        })??;
    if !output.status.success() {
        bail!("`{program}` failed: {}", tail(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// What logs a tool in as the database's own user, the way its app is.
fn login(user: &str, password: &str, port: u16, database: &str) -> BTreeMap<String, String> {
    [
        ("MYSQL_PWD", password.to_string()),
        ("DB_USER", user.to_string()),
        ("DB_PORT", port.to_string()),
        ("DB_NAME", database.to_string()),
        ("HOME", "/".to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value))
    .collect()
}

/// The options that make a tool use that login and nothing it finds in a
/// configuration file.
const LOGIN_OPTIONS: &str = "--no-defaults --protocol=tcp --host=127.0.0.1 --port=\"$DB_PORT\" --user=\"$DB_USER\" --default-character-set=utf8mb4";

/// The port MariaDB listens on.
async fn port() -> Result<u16> {
    if admin("SELECT @@skip_networking").await? != "0" {
        bail!(
            "MariaDB on this server is set up not to listen on any port (`skip-networking`), so apps could not reach a database in it"
        );
    }
    admin("SELECT @@port")
        .await?
        .parse()
        .context("MariaDB did not say which port it uses")
}

/// Make sure MariaDB runs here and lets the agent in, installing it the
/// first time.
async fn ensure_server() -> Result<()> {
    if client().is_none() || admin("SELECT 1").await.is_err() {
        if !cfg!(target_os = "linux") {
            bail!(
                "MySQL databases need a Linux server, or MariaDB set up by hand so that the agent's user administers it"
            );
        }
        if !Path::new(INSTALLER).exists() {
            bail!(
                "This server was set up before merkeb made MySQL databases. Run `merkeb server upgrade <user@host>` once, then try again."
            );
        }
        println!("Installing MariaDB");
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
            .context("Installing MariaDB took too long")?
            .context("The MariaDB installer could not be started")?;
        if !output.status.success() {
            bail!(
                "MariaDB could not be installed: {}",
                tail(&[output.stdout, output.stderr].concat())
            );
        }
        admin("SELECT 1")
            .await
            .context("MariaDB was installed, but the agent cannot administer it")?;
        println!("MariaDB is installed");
    }
    let version = admin("SELECT VERSION()").await?;
    if !says_mariadb(&version) {
        bail!(
            "This server already runs another MySQL ({version}). merkeb makes its MySQL databases with MariaDB, and the two cannot run side by side."
        );
    }
    admin(&format!(
        "CREATE DATABASE IF NOT EXISTS `merkeb`;
         CREATE TABLE IF NOT EXISTS {OWNED} (
             name VARCHAR(64) NOT NULL PRIMARY KEY,
             id CHAR(36) NOT NULL
         ) ENGINE=InnoDB"
    ))
    .await
    .context("merkeb's own table in MariaDB could not be made")?;
    Ok(())
}

async fn database_exists(name: &str) -> Result<bool> {
    Ok(admin(&format!(
        "SELECT COUNT(*) FROM information_schema.SCHEMATA WHERE schema_name = '{name}'"
    ))
    .await?
        != "0")
}

async fn user_exists(name: &str) -> Result<bool> {
    Ok(admin(&format!(
        "SELECT COUNT(*) FROM mysql.user WHERE user = '{name}'"
    ))
    .await?
        != "0")
}

/// Whose the database and the user called `name` are.
async fn owner(name: &str, id: Uuid) -> Result<Owner> {
    let written = admin(&format!("SELECT id FROM {OWNED} WHERE name = '{name}'")).await?;
    if written == id.to_string() {
        return Ok(Owner::Ours);
    }
    if !written.is_empty() || database_exists(name).await? || user_exists(name).await? {
        return Ok(Owner::SomeoneElse);
    }
    Ok(Owner::Nobody)
}

/// End the connections of a database's user: they hold what is about to
/// be dropped.
async fn disconnect(name: &str) -> Result<()> {
    let ids = admin(&format!(
        "SELECT id FROM information_schema.PROCESSLIST WHERE user = '{name}'"
    ))
    .await?;
    for id in ids.lines().filter(|id| !id.trim().is_empty()) {
        // One that ended by itself in the meantime is no failure.
        let _ = admin(&format!("KILL {}", id.trim())).await;
    }
    Ok(())
}

/// Remove what a trial that was cut short left behind.
async fn clear_trial(name: &str) -> Result<()> {
    let mut statements = format!("DROP DATABASE IF EXISTS `{}`;\n", trial(name));
    for host in HOSTS {
        statements.push_str(&format!(
            "DROP USER IF EXISTS '{}'@'{host}';\n",
            trial_user(name)
        ));
    }
    admin(&statements).await?;
    Ok(())
}

/// The statements that make the user of a database and let it use it.
fn account_statements(user: &str, password: &str, database: &str) -> String {
    let mut statements = String::new();
    for host in HOSTS {
        statements.push_str(&format!(
            "CREATE USER IF NOT EXISTS '{user}'@'{host}' IDENTIFIED BY '{password}';\n\
             ALTER USER '{user}'@'{host}' IDENTIFIED BY '{password}';\n\
             GRANT ALL PRIVILEGES ON {}.* TO '{user}'@'{host}';\n",
            pattern(database)
        ));
    }
    statements
}

/// Run a statement as a database's user, the way its app would.
async fn as_user(env: &BTreeMap<String, String>, statement: &str) -> Result<String> {
    let program = client().context("MariaDB's command line client is not installed")?;
    let command =
        format!("exec {program} {LOGIN_OPTIONS} --batch --skip-column-names --raw \"$DB_NAME\"");
    let mut child = crate::process::shell_command(&command)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("`{program}` could not be started"))?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(statement.as_bytes()).await?;
        pipe.shutdown().await?;
    }
    let output = tokio::time::timeout(STATEMENT_LIMIT, child.wait_with_output())
        .await
        .with_context(|| format!("`{program}` did not finish in time"))??;
    if !output.status.success() {
        bail!("`{program}` failed: {}", tail(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Create the database and its user, or bring what is there in line.
/// Returns the port MariaDB listens on.
pub(super) async fn create(spec: &DatabaseSpec) -> Result<i64> {
    check(spec)?;
    ensure_server().await?;
    let name = &spec.name;
    match owner(name, spec.id).await? {
        Owner::Ours => {}
        Owner::Nobody => {
            // Written down first: a database that is there without it is
            // never taken for merkeb's.
            admin(&format!(
                "INSERT INTO {OWNED} (name, id) VALUES ('{name}', '{}')",
                spec.id
            ))
            .await?;
        }
        Owner::Unstamped | Owner::SomeoneElse => return Err(not_ours(name)),
    }
    admin(&format!(
        "CREATE DATABASE IF NOT EXISTS `{name}` CHARACTER SET utf8mb4;\n{}",
        account_statements(name, &spec.password, name)
    ))
    .await?;
    let port = port().await?;
    // Ready means that an app can log in, not that the statements ran.
    as_user(&login(name, &spec.password, port, name), "SELECT 1")
        .await
        .with_context(|| {
            format!(
                "The database '{name}' was made, but its user cannot log in over 127.0.0.1:{port}"
            )
        })?;
    Ok(i64::from(port))
}

/// Make sure the database is one merkeb created and is there. `replacing`
/// says that a restore was cut short while it filled the database again:
/// then a database that is missing is made anew, empty.
pub(super) async fn claim(spec: &DatabaseSpec, replacing: bool) -> Result<()> {
    let name = &spec.name;
    ensure_server().await?;
    match owner(name, spec.id).await? {
        Owner::Ours => {}
        Owner::Nobody => bail!("The database '{name}' is not on this server any more"),
        Owner::Unstamped | Owner::SomeoneElse => return Err(not_ours(name)),
    }
    clear_trial(name).await?;
    if !database_exists(name).await? {
        if !replacing {
            bail!("The database '{name}' is not on this server any more");
        }
        admin(&format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4")).await?;
    }
    Ok(())
}

pub(super) async fn drop_database(spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    if client().is_none() || server_is_mariadb().await != Some(true) {
        // No MariaDB was ever installed here, so there is no database:
        // merkeb makes none in another MySQL.
        return Ok(());
    }
    // MariaDB that does not answer is not MariaDB that is gone: the
    // database is still there and is dropped when it is back.
    admin("SELECT 1")
        .await
        .context("MariaDB is not answering, so the database could not be deleted yet")?;
    ensure_server().await?;
    let name = &spec.name;
    match owner(name, spec.id).await? {
        Owner::Ours => {}
        Owner::Nobody => return Ok(()),
        Owner::Unstamped | Owner::SomeoneElse => {
            println!("Database '{name}' on this server is not merkeb's: left alone");
            return Ok(());
        }
    }
    clear_trial(name).await?;
    disconnect(name).await?;
    let mut statements = format!("DROP DATABASE IF EXISTS `{name}`;\n");
    for host in HOSTS {
        statements.push_str(&format!("DROP USER IF EXISTS '{name}'@'{host}';\n"));
    }
    // Last: until everything is gone, it is still known as merkeb's.
    statements.push_str(&format!("DELETE FROM {OWNED} WHERE name = '{name}';\n"));
    admin(&statements).await?;
    Ok(())
}

/// How much room the database takes.
pub(super) async fn size(spec: &DatabaseSpec) -> Result<u64> {
    Ok(admin(&format!(
        "SELECT COALESCE(SUM(data_length + index_length), 0) FROM information_schema.TABLES WHERE table_schema = '{}'",
        spec.name
    ))
    .await?
    .parse::<f64>()
    .map(|bytes| bytes.max(0.0) as u64)
    .unwrap_or(0))
}

/// Dump the database as gzipped SQL, logged in as its own user.
pub(super) async fn dump(spec: &DatabaseSpec, file: &Path) -> Result<()> {
    let program = dumper().context("MariaDB's dump tool is not installed")?;
    let raw = file.with_extension("raw");
    let port = port().await?;
    let output = tool(program)
        .arg("--no-defaults")
        .args(["--protocol=tcp", "--host=127.0.0.1"])
        .arg(format!("--port={port}"))
        .arg(format!("--user={}", spec.name))
        .args([
            "--single-transaction",
            "--routines",
            "--triggers",
            "--events",
            "--hex-blob",
            "--no-tablespaces",
            "--default-character-set=utf8mb4",
        ])
        .arg(format!("--result-file={}", raw.display()))
        .arg(&spec.name)
        .env("MYSQL_PWD", &spec.password)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    let result = async {
        let output = tokio::time::timeout(TRANSFER_LIMIT, output)
            .await
            .with_context(|| format!("`{program}` did not finish in time"))?
            .with_context(|| format!("`{program}` could not be started"))?;
        if !output.status.success() {
            bail!("`{program}` failed: {}", tail(&output.stderr));
        }
        let (from, to) = (raw.clone(), file.to_path_buf());
        tokio::task::spawn_blocking(move || pack(&from, &to))
            .await
            .context("packing the dump failed")?
    }
    .await;
    let _ = tokio::fs::remove_file(&raw).await;
    result
}

/// Gzip a dump, after making sure all of it is there: the tool ends every
/// dump it finished with a line that says so.
fn pack(from: &Path, to: &Path) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut source = std::fs::File::open(from)?;
    let length = source.metadata()?.len();
    source.seek(SeekFrom::Start(length.saturating_sub(256)))?;
    let mut end = Vec::new();
    source.read_to_end(&mut end)?;
    if !String::from_utf8_lossy(&end).contains("Dump completed") {
        bail!("The dump is not whole: it does not end the way a finished one does");
    }
    source.seek(SeekFrom::Start(0))?;
    let mut writer =
        flate2::write::GzEncoder::new(std::fs::File::create(to)?, flate2::Compression::default());
    std::io::copy(&mut source, &mut writer)?;
    writer.finish()?;
    Ok(())
}

/// The command that loads SQL from standard input into `$DB_NAME`, going
/// on after a statement that fails so that all of them are counted.
fn load_command() -> String {
    format!(
        "if command -v mariadb >/dev/null 2>&1; then client=mariadb; else client=mysql; fi\n\
         exec \"$client\" {LOGIN_OPTIONS} --force --batch \"$DB_NAME\" >/dev/null"
    )
}

async fn tables(database: &str) -> Result<u64> {
    admin(&format!(
        "SELECT COUNT(*) FROM information_schema.TABLES WHERE table_schema = '{database}'"
    ))
    .await?
    .parse()
    .context("MariaDB did not say how many tables there are")
}

/// Load SQL into a database and say what came of it.
async fn load(
    loader: &Loader,
    id: Uuid,
    env: &BTreeMap<String, String>,
    database: &str,
    sql_file: &Path,
) -> Result<Loaded> {
    let ran = loader
        .confined(id, "mariadb", &load_command(), env, sql_file)
        .await?;
    if ran.loaded.errors == 0 {
        if !ran.clean {
            bail!("`mariadb` failed: {}", ran.last);
        }
        return Ok(ran.loaded);
    }
    // Statements that did not apply are normal for a dump from elsewhere.
    // A file of which nothing applied is not a dump.
    if tables(database).await? == 0 {
        bail!(
            "The file is not a MySQL dump: nothing in it could be loaded. The first error: {}",
            ran.loaded.first.as_deref().unwrap_or("none")
        );
    }
    Ok(ran.loaded)
}

/// Load a dump into a database beside the real one, as a user that can
/// reach that database only. Nothing of the real one is touched, whatever
/// the dump says: one made with the database's name in it would otherwise
/// write into the real database before it is known to load.
pub(super) async fn try_out(loader: &Loader, spec: &DatabaseSpec, sql_file: &Path) -> Result<()> {
    let name = &spec.name;
    let (database, user) = (trial(name), trial_user(name));
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    clear_trial(name).await?;
    let result = async {
        admin(&format!(
            "CREATE DATABASE `{database}` CHARACTER SET utf8mb4;\n{}",
            account_statements(&user, &password, &database)
        ))
        .await?;
        let env = login(&user, &password, port().await?, &database);
        load(loader, spec.id, &env, &database, sql_file).await
    }
    .await;
    let cleared = clear_trial(name).await;
    result?;
    cleared
}

/// Empty the real database and load a dump into it, as its own user.
/// Returns what to tell about statements that did not apply.
pub(super) async fn fill(
    loader: &Loader,
    spec: &DatabaseSpec,
    sql_file: &Path,
) -> Result<Option<String>> {
    let name = &spec.name;
    disconnect(name).await?;
    admin(&format!(
        "DROP DATABASE IF EXISTS `{name}`;\nCREATE DATABASE `{name}` CHARACTER SET utf8mb4"
    ))
    .await?;
    let env = login(name, &spec.password, port().await?, name);
    let loaded = load(loader, spec.id, &env, name, sql_file).await?;
    Ok(loaded.first.filter(|_| loaded.errors > 0).map(|first| {
        format!(
            "{} statement(s) of the backup could not be applied. The first: {first}",
            loaded.errors
        )
    }))
}

/// Check that a file can be a MySQL dump and return the SQL file to load.
pub(super) async fn inspect(file: &Path) -> Result<PathBuf> {
    use super::{Format, format_of, looks_like_sql, read_start, unpack};
    let start = read_start(file).await?;
    match format_of(&start) {
        Format::Archive => bail!(
            "The file is a PostgreSQL dump, and this is a MySQL database. A MySQL dump is SQL text made with `mysqldump` or `mariadb-dump`, plain or gzipped"
        ),
        Format::GzipSql => unpack(file, "MySQL").await,
        Format::Sql => {
            if !looks_like_sql(&start) {
                bail!(
                    "The file is not a MySQL dump. A dump is SQL text made with `mysqldump` or `mariadb-dump`, plain or gzipped"
                );
            }
            Ok(file.to_path_buf())
        }
    }
}

/// What to say when the real database could not be filled, after trying
/// to put back what it held.
pub(super) fn not_filled(
    failure: anyhow::Error,
    put_back: Result<()>,
    safety_backup: Uuid,
) -> anyhow::Error {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_grant_names_one_database_and_no_other() {
        // `_` in a GRANT stands for any character: unescaped,
        // `shop_api` would also open `shopXapi`.
        assert_eq!(pattern("shop_api"), "`shop\\_api`");
        assert_eq!(pattern("shop"), "`shop`");
        let statements = account_statements("shop_api", "pw", "shop_api");
        for host in HOSTS {
            assert!(statements.contains(&format!(
                "GRANT ALL PRIVILEGES ON `shop\\_api`.* TO 'shop_api'@'{host}';"
            )));
            assert!(statements.contains(&format!(
                "CREATE USER IF NOT EXISTS 'shop_api'@'{host}' IDENTIFIED BY 'pw';"
            )));
        }
        // Nothing on every database, and no right to hand rights on.
        assert!(!statements.contains("*.*"));
        assert!(!statements.contains("GRANT OPTION"));
    }

    #[test]
    fn mariadb_is_told_from_another_mysql() {
        assert!(says_mariadb(
            "mariadbd  Ver 10.11.6-MariaDB-0+deb12u1 for debian-linux-gnu on x86_64"
        ));
        assert!(says_mariadb("11.4.5-MariaDB"));
        assert!(!says_mariadb(
            "/usr/sbin/mysqld  Ver 8.0.41-0ubuntu0.24.04.1 for Linux on x86_64 ((Ubuntu))"
        ));
        assert!(!says_mariadb(""));
    }

    #[test]
    fn a_trial_has_names_no_database_can_be_given() {
        assert_eq!(trial("shop"), "shop_mkb_new");
        assert_eq!(trial_user("shop"), "shop_mkb_load");
        assert!(shared::database::validate_name(&trial("shop")).is_err());
        assert!(shared::database::validate_name(&trial_user("shop")).is_err());
        // The longest name still fits what MariaDB allows: 64 for a
        // database, 80 for a user.
        let longest = "a".repeat(shared::database::MAX_NAME);
        assert!(trial(&longest).len() <= 64);
        assert!(trial_user(&longest).len() <= 80);
    }

    #[test]
    fn a_tool_logs_in_with_the_password_out_of_sight() {
        let env = login("shop", "secret", 3306, "shop");
        assert_eq!(env["MYSQL_PWD"], "secret");
        assert_eq!(env["DB_USER"], "shop");
        assert_eq!(env["DB_PORT"], "3306");
        // The password is in the environment, never on a command line.
        assert!(!load_command().contains("secret"));
        assert!(!LOGIN_OPTIONS.contains("password"));
        assert!(load_command().contains("--no-defaults"));
        assert!(load_command().contains("--force"));
    }

    #[test]
    fn a_dump_that_was_cut_short_is_not_kept() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-mysql-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (whole, cut, packed) = (
            dir.join("whole.raw"),
            dir.join("cut.raw"),
            dir.join("packed.dump"),
        );
        std::fs::write(
            &whole,
            "CREATE TABLE t (a int);\n-- Dump completed on 2026-01-01\n",
        )
        .unwrap();
        std::fs::write(&cut, "CREATE TABLE t (a int);\nINSERT INTO t VALUES (1").unwrap();
        assert!(pack(&cut, &packed).is_err());
        pack(&whole, &packed).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(
            &mut flate2::read::GzDecoder::new(std::fs::File::open(&packed).unwrap()),
            &mut text,
        )
        .unwrap();
        assert!(text.starts_with("CREATE TABLE t"));
        assert!(text.contains("Dump completed"));
        let _ = std::fs::remove_dir_all(&dir);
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
}
