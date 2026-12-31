//! MongoDB databases.
//!
//! One MongoDB serves them all: merkeb's own, from MongoDB's downloads,
//! kept apart from anything else on the machine under
//! `/usr/local/lib/merkeb/mongodb` and run as a service and a user of its
//! own. It listens on this machine only and lets nobody in without a
//! password. Each database has a user that may read and write that
//! database and nothing else; which databases are merkeb's is written
//! down in a collection of its own, as for MySQL.
//!
//! A backup is an archive from `mongodump`, gzipped. MongoDB cannot put
//! one database in the place of another, so a restore works as MySQL's
//! does: the archive is first loaded into a database beside the real one,
//! by a user that reaches nothing else, and only when all of it arrived is
//! the real one emptied and filled.

use super::{
    GZIP_MAGIC, INSTALL_TIMEOUT, Loader, STATEMENT_LIMIT, TRANSFER_LIMIT, check, incoming,
    not_ours, read_start, tail, tool,
};
use crate::sandbox;
use anyhow::{Context, Result, bail};
use shared::database::DatabaseSpec;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use uuid::Uuid;

/// The script that installs MongoDB. Takes no arguments.
const INSTALLER: &str = "/usr/local/lib/merkeb/install-mongodb";
/// Where its programs are.
const PROGRAMS: &str = "/usr/local/lib/merkeb/mongodb/bin";
/// The port it listens on and the password of merkeb's own user in it.
const SETTINGS: &str = "/etc/merkeb/mongodb";
const UNIT: &str = "/etc/systemd/system/merkeb-mongodb.service";
/// How an archive of `mongodump` begins.
const ARCHIVE_MAGIC: [u8; 4] = [0x6d, 0xe2, 0x99, 0x81];
/// What every script run as merkeb's own user starts with.
const PRELUDE: &str = "const server = new Mongo(process.env.MERKEB_URI);\n\
                       const name = process.env.MERKEB_NAME;\n\
                       const owned = server.getDB('merkeb').getCollection('owned');\n\
                       const roles = (db) => [{ role: 'readWrite', db }, { role: 'dbAdmin', db }];\n\
                       const exists = (db) => server.getDB('admin').runCommand({ listDatabases: 1, nameOnly: true }).databases.some((d) => d.name === db);\n\
                       const clear = (db, user) => { server.getDB(db).dropDatabase(); if (server.getDB(db).getUser(user)) server.getDB(db).dropUser(user); };\n";

fn program(name: &str) -> PathBuf {
    Path::new(PROGRAMS).join(name)
}

/// The user that loads a dump into the database beside the real one.
fn trial_user(name: &str) -> String {
    format!("{name}_mkb_load")
}

struct Settings {
    port: u16,
    password: String,
}

fn parse(text: &str) -> Option<Settings> {
    let value = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    Some(Settings {
        port: value("port")?.parse().ok()?,
        password: value("password")?.to_string(),
    })
}

fn settings() -> Option<Settings> {
    parse(&std::fs::read_to_string(SETTINGS).ok()?)
}

/// The address a user logs in at: one kept in the database it is for.
fn address(user: &str, password: &str, port: u16, database: &str) -> String {
    format!("mongodb://{user}:{password}@127.0.0.1:{port}/{database}")
}

/// The address `mongorestore` logs in at. It names no database to work
/// on, only the one the user is kept in: given one, the tool would load
/// nothing but what the archive holds under that very name.
fn loading_address(user: &str, password: &str, port: u16, database: &str) -> String {
    format!("mongodb://{user}:{password}@127.0.0.1:{port}/?authSource={database}")
}

/// Whether the MongoDB that was set up here has lost what runs it: its
/// service, as after merkeb was removed with the data kept and set up
/// again. The installer brings it back on the files that are there.
pub(super) fn needs_reviving() -> bool {
    settings().is_some() && (!Path::new(UNIT).is_file() || !program("mongod").is_file())
}

/// Make sure MongoDB is installed and running, installing it the first
/// time.
async fn ensure_server() -> Result<Settings> {
    if !sandbox::privileged() {
        bail!(
            "MongoDB databases need a Linux server set up by merkeb: it runs as a service of its own"
        );
    }
    let ready = || {
        Path::new(UNIT).is_file()
            && ["mongod", "mongosh", "mongodump", "mongorestore"]
                .iter()
                .all(|name| program(name).is_file())
    };
    if let Some(found) = settings().filter(|_| ready()) {
        return Ok(found);
    }
    if !Path::new(INSTALLER).exists() {
        bail!(
            "This server was set up before merkeb made MongoDB databases. Run `merkeb server upgrade <user@host>` once, then try again."
        );
    }
    println!("Installing MongoDB");
    let install = Command::new(INSTALLER)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(INSTALL_TIMEOUT, install)
        .await
        .context("Installing MongoDB took too long")?
        .context("The MongoDB installer could not be started")?;
    if !output.status.success() {
        bail!(
            "MongoDB could not be installed: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    println!("MongoDB is installed");
    settings().context("MongoDB was installed, but its settings cannot be read")
}

/// Run a script in MongoDB's shell with what it needs in its environment:
/// a password is never on a command line. Returns what it printed.
async fn shell(script: &str, env: &BTreeMap<&str, String>) -> Result<String> {
    let run = Command::new(program("mongosh"))
        .args(["--nodb", "--quiet", "--norc", "--eval", script])
        .envs(env)
        .env("HOME", "/")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(STATEMENT_LIMIT, run)
        .await
        .context("MongoDB's shell did not answer")?
        .context("MongoDB's shell could not be started")?;
    if !output.status.success() {
        bail!(
            "MongoDB refused: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Run a script as merkeb's own user, for the database of `spec`.
async fn admin(settings: &Settings, spec: &DatabaseSpec, script: &str) -> Result<String> {
    let env = BTreeMap::from([
        (
            "MERKEB_URI",
            address("merkeb", &settings.password, settings.port, "admin"),
        ),
        ("MERKEB_NAME", spec.name.clone()),
        ("MERKEB_ID", spec.id.to_string()),
        ("MERKEB_PASSWORD", spec.password.clone()),
    ]);
    shell(&format!("{PRELUDE}{script}"), &env).await
}

/// Whose the database of this name is: prints `ours`, `nobody` or `else`.
const WHOSE: &str = "const written = owned.findOne({ _id: name });\n\
                     const whose = written ? (written.id === process.env.MERKEB_ID ? 'ours' : 'else')\n\
                       : (exists(name) || server.getDB(name).getUser(name) ? 'else' : 'nobody');\n";

/// Make sure the database of `spec` is merkeb's, and drop what a restore
/// that was cut short left beside it.
async fn claimed(settings: &Settings, spec: &DatabaseSpec) -> Result<()> {
    let name = &spec.name;
    let said = admin(
        settings,
        spec,
        &format!(
            "{WHOSE}if (whose === 'ours') clear('{}', '{}');\n\
             print(whose === 'ours' && !server.getDB(name).getUser(name) ? 'nobody' : whose);",
            incoming(name),
            trial_user(name)
        ),
    )
    .await?;
    match said.lines().last().unwrap_or_default() {
        "ours" => Ok(()),
        "nobody" => bail!("The database '{name}' is not on this server any more"),
        _ => Err(not_ours(name)),
    }
}

pub(super) async fn create(spec: &DatabaseSpec) -> Result<i64> {
    check(spec)?;
    let settings = ensure_server().await?;
    let name = &spec.name;
    // Written down first: a database that is there without it is never
    // taken for merkeb's.
    let said = admin(
        &settings,
        spec,
        &format!(
            "{WHOSE}if (whose !== 'else') {{\n\
               if (whose === 'nobody') owned.insertOne({{ _id: name, id: process.env.MERKEB_ID }});\n\
               const db = server.getDB(name);\n\
               if (db.getUser(name)) db.updateUser(name, {{ pwd: process.env.MERKEB_PASSWORD, roles: roles(name) }});\n\
               else db.createUser({{ user: name, pwd: process.env.MERKEB_PASSWORD, roles: roles(name) }});\n\
             }}\n\
             print(whose);"
        ),
    )
    .await?;
    if said.lines().last() == Some("else") {
        return Err(not_ours(name));
    }
    // Ready means that an app can log in, not that the user was made.
    let env = BTreeMap::from([(
        "MERKEB_URI",
        address(name, &spec.password, settings.port, name),
    )]);
    shell(
        "new Mongo(process.env.MERKEB_URI).getDB(process.env.MERKEB_URI.split('/').pop()).getCollectionNames();",
        &env,
    )
    .await
    .with_context(|| {
        format!(
            "The database '{name}' was made, but its user cannot log in over 127.0.0.1:{}",
            settings.port
        )
    })?;
    Ok(i64::from(settings.port))
}

/// Make sure the database is one merkeb created and is there.
pub(super) async fn claim(spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    let settings = ensure_server().await?;
    claimed(&settings, spec).await
}

pub(super) async fn drop_database(spec: &DatabaseSpec) -> Result<()> {
    check(spec)?;
    // Nothing was ever installed here: there is nothing to drop.
    if settings().is_none() {
        return Ok(());
    }
    let settings = ensure_server().await?;
    let name = &spec.name;
    let said = admin(
        &settings,
        spec,
        &format!(
            "{WHOSE}if (whose === 'ours') {{\n\
               clear('{}', '{}');\n\
               clear(name, name);\n\
               owned.deleteOne({{ _id: name }});\n\
             }}\n\
             print(whose);",
            incoming(name),
            trial_user(name)
        ),
    )
    .await?;
    match said.lines().last().unwrap_or_default() {
        "ours" | "nobody" => Ok(()),
        _ => Err(not_ours(name)),
    }
}

/// How much room the database takes.
pub(super) async fn size(spec: &DatabaseSpec) -> Result<u64> {
    let settings = ensure_server().await?;
    let said = admin(
        &settings,
        spec,
        "const stats = server.getDB(name).stats();\nprint(String(Math.round(Number(stats.dataSize) + Number(stats.indexSize))));",
    )
    .await?;
    said.lines()
        .last()
        .unwrap_or_default()
        .parse()
        .context("MongoDB did not say how large the database is")
}

/// Write the file a tool reads its login from: a password is never on a
/// command line.
fn config(file: &Path, uri: &str) -> Result<()> {
    sandbox::write_private(file, format!("uri: \"{uri}\"\n").as_bytes())?;
    #[cfg(unix)]
    if let Some(user) = super::tool_user() {
        sandbox::set(file, user.uid, user.gid, 0o600)?;
    }
    Ok(())
}

/// Dump the database to `file`, gzipped, as its own user.
pub(super) async fn dump(spec: &DatabaseSpec, file: &Path) -> Result<()> {
    let settings = ensure_server().await?;
    let login = file.with_extension("login");
    config(
        &login,
        &address(&spec.name, &spec.password, settings.port, &spec.name),
    )?;
    let run = tool(&program("mongodump").to_string_lossy())
        .arg(format!("--config={}", login.display()))
        .arg(format!("--archive={}", file.display()))
        .args(["--gzip", "--quiet"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let output = tokio::time::timeout(TRANSFER_LIMIT, run).await;
    let _ = std::fs::remove_file(&login);
    let output = output
        .context("`mongodump` did not finish in time")?
        .context("`mongodump` could not be started")?;
    if !output.status.success() {
        bail!(
            "`mongodump` failed: {}",
            tail(&[output.stdout, output.stderr].concat())
        );
    }
    if !matches!(packing(file).await, Ok(Some(true))) {
        bail!("`mongodump` did not write an archive");
    }
    Ok(())
}

/// Whether a file is an archive of `mongodump`, and whether it is gzipped:
/// `None` when it is something else.
async fn packing(file: &Path) -> Result<Option<bool>> {
    let start = read_start(file).await?;
    if start.starts_with(&ARCHIVE_MAGIC) {
        return Ok(Some(false));
    }
    if !start.starts_with(GZIP_MAGIC) {
        return Ok(None);
    }
    let file = file.to_path_buf();
    let inside = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut start = [0u8; 4];
        flate2::read::GzDecoder::new(std::fs::File::open(file)?)
            .read_exact(&mut start)
            .map(|()| start)
    })
    .await?;
    Ok(matches!(inside, Ok(start) if start == ARCHIVE_MAGIC).then_some(true))
}

/// Check that a file is an archive of `mongodump`. Returns whether it is
/// gzipped. Nothing is changed.
pub(super) async fn inspect(file: &Path) -> Result<bool> {
    packing(file).await?.context(
        "The file is not a MongoDB dump. A dump is an archive made with `mongodump --archive`, gzipped (`--gzip`) or not",
    )
}

/// What `mongorestore` is run with to load an archive from its input into
/// one database, whatever the databases in the archive are called.
fn load_command(gzipped: bool) -> String {
    format!(
        "umask 077\n\
         printf 'uri: \"%s\"\\n' \"$MERKEB_URI\" > /tmp/login\n\
         out=$({} --config=/tmp/login --archive {}--drop \
         --nsExclude 'admin.*' --nsExclude 'config.*' --nsExclude 'local.*' \
         --nsFrom '$db$.$collection$' --nsTo \"$MERKEB_DB.\\$collection\\$\" 2>&1)\n\
         code=$?\n\
         printf '%s\\n' \"$out\" | tail -n 4 >&2\n\
         exit $code",
        program("mongorestore").display(),
        if gzipped { "--gzip " } else { "" }
    )
}

/// How many documents `mongorestore` says it could not restore.
fn failed(last: &str) -> u64 {
    last.split(" document(s) failed to restore")
        .next()
        .and_then(|before| before.split_whitespace().last())
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// Load an archive into a database as a user of it, shut off from the
/// server. Returns how many documents did not arrive.
async fn load(
    loader: &Loader,
    id: Uuid,
    uri: String,
    database: &str,
    file: &Path,
    gzipped: bool,
) -> Result<u64> {
    let env = BTreeMap::from([
        ("MERKEB_URI".to_string(), uri),
        ("MERKEB_DB".to_string(), database.to_string()),
    ]);
    let ran = loader
        .confined(id, "mongorestore", &load_command(gzipped), &env, file)
        .await?;
    if !ran.clean {
        bail!(
            "The archive could not be loaded: {}",
            if ran.last.is_empty() {
                "`mongorestore` failed"
            } else {
                &ran.last
            }
        );
    }
    Ok(failed(&ran.last))
}

/// Load an archive into a database beside the real one, as a user that
/// can reach that database only. Nothing of the real one is touched.
pub(super) async fn try_out(
    loader: &Loader,
    spec: &DatabaseSpec,
    file: &Path,
    gzipped: bool,
) -> Result<()> {
    let settings = ensure_server().await?;
    let name = &spec.name;
    let (database, user) = (incoming(name), trial_user(name));
    let password = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let mut trial = spec.clone();
    trial.password = password.clone();
    let clear = format!("clear('{database}', '{user}');");
    let result = async {
        admin(
            &settings,
            &trial,
            &format!(
                "{clear}\nserver.getDB('{database}').createUser({{ user: '{user}', pwd: process.env.MERKEB_PASSWORD, roles: roles('{database}') }});"
            ),
        )
        .await?;
        let uri = loading_address(&user, &password, settings.port, &database);
        let lost = load(loader, spec.id, uri, &database, file, gzipped).await?;
        if lost > 0 {
            bail!("{lost} document(s) of the archive could not be loaded");
        }
        Ok(())
    }
    .await;
    let cleared = admin(&settings, spec, &clear).await.map(|_| ());
    result?;
    cleared
}

/// Empty the real database and load an archive into it, as its own user.
pub(super) async fn fill(
    loader: &Loader,
    spec: &DatabaseSpec,
    file: &Path,
    gzipped: bool,
) -> Result<()> {
    let settings = ensure_server().await?;
    let name = &spec.name;
    admin(&settings, spec, "server.getDB(name).dropDatabase();").await?;
    let uri = loading_address(name, &spec.password, settings.port, name);
    let lost = load(loader, spec.id, uri, name, file, gzipped).await?;
    if lost > 0 {
        bail!("{lost} document(s) of the archive could not be loaded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_read_from_what_the_installer_wrote() {
        let found = parse("port=27018\npassword=abc123\n").unwrap();
        assert_eq!(found.port, 27018);
        assert_eq!(found.password, "abc123");
        assert!(parse("port=27018\n").is_none());
        assert!(parse("port=\npassword=x\n").is_none());
        assert!(parse("port=many\npassword=x\n").is_none());
        assert!(parse("").is_none());
    }

    #[test]
    fn a_user_logs_in_where_it_is_kept() {
        assert_eq!(
            address("shop_mongodb", "pw", 27017, "shop_mongodb"),
            "mongodb://shop_mongodb:pw@127.0.0.1:27017/shop_mongodb"
        );
        assert_eq!(trial_user("shop"), "shop_mkb_load");
        // A dump of a database of another name has to go in too.
        assert_eq!(
            loading_address("shop_mongodb", "pw", 27017, "shop_mongodb"),
            "mongodb://shop_mongodb:pw@127.0.0.1:27017/?authSource=shop_mongodb"
        );
    }

    #[test]
    fn an_archive_goes_into_one_database_whatever_it_was_dumped_from() {
        let command = load_command(true);
        assert!(command.contains("--archive --gzip --drop"), "{command}");
        assert!(
            command.contains("--nsFrom '$db$.$collection$' --nsTo \"$MERKEB_DB.\\$collection\\$\""),
            "{command}"
        );
        // What belongs to the server itself is never loaded.
        for kept_out in ["admin.*", "config.*", "local.*"] {
            assert!(command.contains(&format!("--nsExclude '{kept_out}'")));
        }
        // The password comes from the environment into a file of the
        // process's own, not onto the command line.
        assert!(command.contains("\"$MERKEB_URI\" > /tmp/login"));
        assert!(command.contains("--config=/tmp/login"));
        assert!(!load_command(false).contains("--gzip"));
    }

    #[test]
    fn documents_that_did_not_arrive_are_counted() {
        let fine = "2026-12-31T10:00:00.000+0000\t12 document(s) restored successfully. 0 document(s) failed to restore.";
        let lost = "2026-12-31T10:00:00.000+0000\t9 document(s) restored successfully. 3 document(s) failed to restore.";
        assert_eq!(failed(fine), 0);
        assert_eq!(failed(lost), 3);
        assert_eq!(failed("something else"), 0);
        assert_eq!(failed(""), 0);
    }

    #[tokio::test]
    async fn an_archive_is_known_by_how_it_begins() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("merkeb-agent-mongo-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain.archive");
        std::fs::write(&plain, [0x6d, 0xe2, 0x99, 0x81, 0, 0, 0, 0]).unwrap();
        let packed = dir.join("packed.gz");
        let mut encoder = flate2::write::GzEncoder::new(
            std::fs::File::create(&packed).unwrap(),
            flate2::Compression::default(),
        );
        encoder
            .write_all(&[0x6d, 0xe2, 0x99, 0x81, 1, 2, 3])
            .unwrap();
        encoder.finish().unwrap();
        let sql = dir.join("dump.sql.gz");
        let mut encoder = flate2::write::GzEncoder::new(
            std::fs::File::create(&sql).unwrap(),
            flate2::Compression::default(),
        );
        encoder.write_all(b"CREATE TABLE notes(id INT);").unwrap();
        encoder.finish().unwrap();
        let words = dir.join("words.txt");
        std::fs::write(&words, "these are words").unwrap();

        assert!(!inspect(&plain).await.unwrap());
        assert!(inspect(&packed).await.unwrap());
        for other in [&sql, &words] {
            let said = inspect(other).await.unwrap_err().to_string();
            assert!(said.contains("is not a MongoDB dump"), "{said}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
