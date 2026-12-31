//! `merkeb db …`: databases on the server, their backups and restores.

use crate::api::{self, ApiClient};
use crate::config::{self, MerkebConfig};
use crate::output;
use anyhow::{Context, Result, bail};
use shared::database::{
    self, BackupInfo, CreateDatabase, DatabaseInfo, DatabaseUrl, RestoreInfo, RestoreRequest,
};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Longest wait for the server to do database work. The first database
/// installs PostgreSQL or MariaDB, which is slow on a small server.
const WAIT: Duration = Duration::from_secs(25 * 60);

/// The app in the current directory, when there is one that was deployed.
fn local_app() -> Option<MerkebConfig> {
    if !config::config_exists() {
        return None;
    }
    config::load_config().ok().filter(|app| app.id.is_some())
}

fn explain_old_server(error: anyhow::Error) -> anyhow::Error {
    if api::is_not_found(&error) && error.to_string().contains("answered 404") {
        error.context(
            "This server runs an older merkeb without databases. Upgrade it with `merkeb server upgrade user@host`",
        )
    } else {
        error
    }
}

/// Work out which database a command is about: the one named, the one the
/// app in this directory uses, or the only one there is.
async fn resolve(client: &ApiClient, name: Option<String>) -> Result<DatabaseInfo> {
    if let Some(name) = name {
        return client
            .get(&format!("/databases/{name}"))
            .await
            .map_err(explain_old_server);
    }
    let mut databases: Vec<DatabaseInfo> =
        client.get("/databases").await.map_err(explain_old_server)?;
    if let Some(app) = local_app() {
        let of_app: Vec<usize> = databases
            .iter()
            .enumerate()
            .filter(|(_, d)| d.apps.contains(&app.name))
            .map(|(position, _)| position)
            .collect();
        match of_app.as_slice() {
            [] => {}
            [position] => return Ok(databases.remove(*position)),
            several => bail!(
                "{} has several databases. Name one of: {}",
                app.name,
                several
                    .iter()
                    .map(|position| databases[*position].name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
    match databases.len() {
        0 => bail!("You have no databases. Create one with `merkeb db create`."),
        1 => Ok(databases.remove(0)),
        _ => bail!(
            "Which database? Name one of: {}",
            databases
                .iter()
                .map(|d| d.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Wait for a database that is being created.
async fn wait_until_ready(client: &ApiClient, name: &str, engine: &str) -> Result<DatabaseInfo> {
    let started = Instant::now();
    let mut explained = false;
    loop {
        let info: DatabaseInfo = client.get(&format!("/databases/{name}")).await?;
        match info.status.as_str() {
            database::READY => return Ok(info),
            database::FAILED => bail!(
                "The database '{name}' could not be created: {}\n  Run the command again to retry.",
                info.message.as_deref().unwrap_or("no reason given")
            ),
            _ => {}
        }
        if !explained && started.elapsed() > Duration::from_secs(6) {
            let server = match engine {
                database::MYSQL => "MariaDB, which serves MySQL databases,",
                database::REDIS => "Redis",
                database::MONGODB => "MongoDB",
                _ => "PostgreSQL",
            };
            output::hint(&format!(
                "{server} is being installed on the server. This happens once and takes a minute or two."
            ));
            explained = true;
        }
        if started.elapsed() > WAIT {
            bail!(
                "The database '{name}' is still not ready. Is the server online? Check with `merkeb server list`."
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// What an app finds a database of an engine under, for a message.
fn found_under(engine: &str) -> &'static str {
    match engine {
        database::MYSQL => "MYSQL_URL (and as MYSQL_HOST, DB_HOST and the like)",
        database::REDIS => "REDIS_URL (and as REDIS_HOST, REDIS_PORT and REDIS_PASSWORD)",
        database::MONGODB => "MONGODB_URI (and as MONGO_URL, MONGODB_HOST and the like)",
        _ => "POSTGRES_URL (and as PGHOST, DB_HOST and the like)",
    }
}

/// Where an app that is given a database finds its address, for a message.
fn address_names(engine: &str) -> &'static str {
    match engine {
        database::MYSQL => {
            "MYSQL_URL, and in DATABASE_URL unless it has a PostgreSQL database as well"
        }
        database::REDIS => "REDIS_URL",
        database::MONGODB => {
            "MONGODB_URI, and in DATABASE_URL unless it has a PostgreSQL or MySQL database as well"
        }
        _ => database::URL_ENV,
    }
}

/// Whether a server turned a kind of database down as one it has never
/// heard of. The kinds this merkeb does not know are refused before the
/// server is asked, so the server is then older than this merkeb.
fn refused_as_unknown(message: &str) -> bool {
    message.contains("is not a kind of database merkeb makes")
}

/// Ask the server for a new database and wait until it can be used.
///
/// A server from before merkeb made anything but PostgreSQL does not know
/// the question and makes a PostgreSQL database whatever was asked for:
/// that one is taken away again, and it is said what to do.
async fn make(
    client: &ApiClient,
    name: &str,
    engine: &'static str,
    server: Option<String>,
    app: Option<Uuid>,
) -> Result<DatabaseInfo> {
    output::info(&format!(
        "Creating the {} database '{name}'…",
        database::engine_title(engine)
    ));
    let made: DatabaseInfo = client
        .post(
            "/databases",
            &CreateDatabase {
                name: name.to_string(),
                server,
                app,
                engine: Some(engine.to_string()),
            },
        )
        .await
        .map_err(explain_old_server)
        .map_err(|error| {
            if refused_as_unknown(&error.to_string()) {
                // This merkeb makes the kind: the server is the one behind.
                anyhow::anyhow!(
                    "This server runs an older merkeb that does not make {} databases yet. Upgrade it with `merkeb server upgrade user@host`, then try again.",
                    database::engine_title(engine)
                )
            } else {
                error
            }
        })?;
    if made.engine != engine {
        let _: Result<DatabaseInfo> = client.delete_json(&format!("/databases/{name}")).await;
        bail!(
            "This server runs an older merkeb that makes PostgreSQL databases only. Upgrade it with `merkeb server upgrade user@host`, then try again."
        );
    }
    wait_until_ready(client, name, engine).await
}

/// Make sure the app has the databases it asks for and wait until they
/// can be used. Returns whether one was created just now.
///
/// An app keeps the database it is connected to, whatever that is called.
/// One that has none gets a new one named after it. A database of that
/// name that exists already is somebody's data: another app's, or what an
/// earlier app of the same name left behind. It is never taken in silence.
pub async fn ensure_for_app(
    client: &ApiClient,
    app: &MerkebConfig,
    app_id: Uuid,
    first_deploy: bool,
) -> Result<bool> {
    let engines = app.engines();
    if engines.is_empty() {
        return Ok(false);
    }
    let all: Vec<DatabaseInfo> = match client.get("/databases").await {
        Ok(all) => all,
        Err(e) => return Err(explain_old_server(e)),
    };
    let mut created = false;
    for (position, engine) in engines.iter().copied().enumerate() {
        if let Some(connected) = all
            .iter()
            .find(|db| db.engine == engine && db.apps.contains(&app.name))
        {
            if connected.status != database::READY {
                wait_until_ready(client, &connected.name, engine).await?;
            }
            continue;
        }

        let name = database::name_for(&app.name, engine);
        if let Some(existing) = all.iter().find(|db| db.name == name) {
            let used_by = if existing.apps.is_empty() {
                "no app uses it now: it is what an earlier app left behind".to_string()
            } else {
                format!("it is the database of {}", existing.apps.join(", "))
            };
            bail!(
                "'{}' needs a {} database, and one named '{name}' exists already ({used_by}). It was not connected, because this app would then read and change that data.\n  To use it all the same, run `merkeb db connect {name}` here. To start empty, delete it with `merkeb db delete {name}`, or create another with `merkeb db create <name>` and connect that.",
                app.name,
                database::engine_title(engine)
            );
        }

        make(client, &name, engine, None, Some(app_id)).await?;
        // With several, the first is the one the names that belong to no
        // kind of database speak of.
        let under = if position == 0 && database::general(engine) {
            format!("{} and as {}", database::URL_ENV, found_under(engine))
        } else {
            found_under(engine).to_string()
        };
        output::success(&format!(
            "Database '{name}' is ready. The app is given its address as {under}."
        ));
        if !first_deploy {
            output::hint(
                "It is empty: an app that was running without one starts with no data in it.",
            );
        }
        created = true;
    }
    Ok(created)
}

/// `merkeb db create [name] [--engine mysql]`
pub async fn create(
    name: Option<String>,
    server: Option<String>,
    engine: Option<String>,
) -> Result<()> {
    let engine = match engine.as_deref() {
        None => database::POSTGRES,
        Some(word) => database::engine_named(word).with_context(|| {
            format!(
                "'{word}' is not a kind of database merkeb makes. It makes: {}.",
                database::ENGINES.join(", ")
            )
        })?,
    };
    let client = ApiClient::from_login()?;
    // Without a name, the database is the one of the app in this directory.
    // A database that was named is connected to nothing: the app may well
    // have one already.
    let (name, app) = match (name, local_app()) {
        (Some(name), _) => (name, None),
        (None, Some(app)) => (database::name_for(&app.name, engine), Some(app)),
        (None, None) => bail!("Give the database a name: `merkeb db create <name>`"),
    };
    database::validate_name(&name).map_err(anyhow::Error::msg)?;

    // A name that is taken is not asked for again: the server would hand
    // back the database that has it.
    let all: Vec<DatabaseInfo> = client.get("/databases").await.map_err(explain_old_server)?;
    if let Some(existing) = all.iter().find(|db| db.name == name)
        && existing.engine != engine
    {
        bail!(
            "The database '{name}' is a {} one. Give the {} one another name.",
            database::engine_title(&existing.engine),
            database::engine_title(engine)
        );
    }
    let info = make(
        &client,
        &name,
        engine,
        server,
        app.as_ref().and_then(|app| app.id),
    )
    .await?;

    output::success(&format!(
        "Database '{name}' is ready on server '{}'",
        info.server
    ));
    match &app {
        Some(app) => output::hint(&format!(
            "{} finds it in {}. It is backed up every day.",
            app.name,
            address_names(&info.engine)
        )),
        None => output::hint(
            "Run `merkeb db connect` in an app's directory to give that app its address.",
        ),
    }
    Ok(())
}

fn size(bytes: i64) -> String {
    match bytes {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / 1024.0 / 1024.0),
        b if b >= 1024 => format!("{} KB", b / 1024),
        b => format!("{b} B"),
    }
}

/// `merkeb db list`
pub async fn list() -> Result<()> {
    let client = ApiClient::from_login()?;
    let databases: Vec<DatabaseInfo> =
        client.get("/databases").await.map_err(explain_old_server)?;
    if databases.is_empty() {
        output::info("No databases.");
        output::hint("Create one with `merkeb db create`.");
        return Ok(());
    }
    println!(
        "{:<28} {:<9} {:<10} {:<12} {:<18} APPS",
        "NAME", "KIND", "STATUS", "SERVER", "LAST BACKUP"
    );
    for db in &databases {
        println!(
            "{:<28} {:<9} {:<10} {:<12} {:<18} {}",
            db.name,
            db.engine,
            db.status.to_lowercase(),
            db.server,
            db.last_backup
                .map(|at| at.format("%Y-%m-%d %H:%M").to_string())
                .unwrap_or_else(|| "none yet".to_string()),
            if db.apps.is_empty() {
                "-".to_string()
            } else {
                db.apps.join(", ")
            }
        );
        if let Some(message) = &db.message {
            output::hint(message);
        }
    }
    Ok(())
}

/// `merkeb db url [name]`
pub async fn url(name: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    let url: DatabaseUrl = client.get(&format!("/databases/{}/url", db.name)).await?;
    println!("{}", url.url);
    if std::io::stdout().is_terminal() {
        output::hint(
            "This address works on the server only: the database does not listen to the internet.",
        );
    }
    Ok(())
}

/// `merkeb db connect [name]` and `merkeb db disconnect [name]`
pub async fn connect(name: Option<String>, connect: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let app = config::load_config()?;
    let app_id = app.require_id()?;
    let db = resolve(&client, name).await?;
    let path = format!("/databases/{}/apps/{app_id}", db.name);
    if connect {
        let _: DatabaseInfo = client.put(&path, &serde_json::json!({})).await?;
        output::success(&format!(
            "{} now finds '{}' in {}",
            app.name,
            db.name,
            address_names(&db.engine)
        ));
    } else {
        let _: DatabaseInfo = client.delete_json(&path).await?;
        output::success(&format!(
            "{} is no longer given the address of '{}'",
            app.name, db.name
        ));
    }
    Ok(())
}

async fn wait_for_backup(client: &ApiClient, db: &str, id: Uuid) -> Result<BackupInfo> {
    let started = Instant::now();
    loop {
        let backup: BackupInfo = client.get(&format!("/databases/{db}/backups/{id}")).await?;
        match backup.status.as_str() {
            database::READY => return Ok(backup),
            database::FAILED => bail!(
                "The backup failed: {}",
                backup.message.as_deref().unwrap_or("no reason given")
            ),
            _ => {}
        }
        if started.elapsed() > WAIT {
            bail!("The backup is still not finished. Is the server online?");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn short(id: Uuid) -> String {
    id.simple().to_string()[..8].to_string()
}

/// A MySQL backup is gzipped SQL, a Redis one a snapshot, a MongoDB one a
/// gzipped archive of `mongodump`, a PostgreSQL one an archive of its own.
fn backup_file_name(db: &DatabaseInfo, backup: &BackupInfo) -> String {
    let ending = match db.engine.as_str() {
        database::MYSQL => "sql.gz",
        database::REDIS => "rdb",
        database::MONGODB => "archive.gz",
        _ => "dump",
    };
    format!(
        "{}-{}.{ending}",
        db.name,
        backup.created_at.format("%Y-%m-%d-%H%M%S")
    )
}

async fn download_to(
    client: &ApiClient,
    db: &DatabaseInfo,
    backup: &BackupInfo,
    to: Option<PathBuf>,
) -> Result<()> {
    let mut path = to.unwrap_or_else(|| PathBuf::from(backup_file_name(db, backup)));
    if path.is_dir() {
        path = path.join(backup_file_name(db, backup));
    }
    let bytes = client
        .download(
            &format!("/databases/{}/backups/{}/file", db.name, backup.id),
            &path,
        )
        .await?;
    output::success(&format!(
        "Saved {} ({})",
        path.display(),
        size(bytes as i64)
    ));
    output::hint(match db.engine.as_str() {
        database::MYSQL => {
            "Restore it anywhere with `gunzip -c <file> | mysql <database>`, or here with `merkeb db restore --file`."
        }
        database::REDIS => {
            "It is a Redis snapshot: any Redis starts from it when it is its `dump.rdb`. Restore it here with `merkeb db restore --file`."
        }
        database::MONGODB => {
            "Restore it anywhere with `mongorestore --gzip --archive=<file>`, or here with `merkeb db restore --file`."
        }
        _ => "Restore it anywhere with `pg_restore`, or here with `merkeb db restore --file`.",
    });
    Ok(())
}

/// `merkeb db backup [name] [--download [file]]`
pub async fn backup(name: Option<String>, download: Option<Option<PathBuf>>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    output::info(&format!("Backing up '{}'…", db.name));
    let requested: BackupInfo = client
        .post_empty(&format!("/databases/{}/backups", db.name))
        .await?;
    let backup = wait_for_backup(&client, &db.name, requested.id).await?;
    output::success(&format!(
        "Backup {} stored on the server ({})",
        short(backup.id),
        size(backup.size)
    ));
    if let Some(to) = download {
        download_to(&client, &db, &backup, to).await?;
    }
    Ok(())
}

/// `merkeb db backups [name]`
pub async fn backups(name: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    let backups: Vec<BackupInfo> = client
        .get(&format!("/databases/{}/backups", db.name))
        .await?;
    if backups.is_empty() {
        output::info(&format!("'{}' has no backups yet.", db.name));
        output::hint("One is made every day. Make one now with `merkeb db backup`.");
        return Ok(());
    }
    println!(
        "{:<10} {:<18} {:<16} {:<10} {:<8} STATUS",
        "BACKUP", "MADE (UTC)", "WHY", "SIZE", "COPY"
    );
    for backup in &backups {
        println!(
            "{:<10} {:<18} {:<16} {:<10} {:<8} {}",
            short(backup.id),
            backup.created_at.format("%Y-%m-%d %H:%M"),
            backup.reason,
            size(backup.size),
            if backup.offsite { "offsite" } else { "-" },
            match (&backup.message, &backup.note) {
                (Some(message), _) => format!("{}: {message}", backup.status.to_lowercase()),
                (None, Some(note)) => format!("{} ({note})", backup.status.to_lowercase()),
                (None, None) => backup.status.to_lowercase(),
            }
        );
    }
    if !backups.iter().any(|backup| backup.offsite) {
        output::hint(
            "These are kept on the server the database is on. An administrator can have them copied elsewhere with `merkeb offsite set`.",
        );
    }
    Ok(())
}

/// Find a backup by the start of its id, or the newest finished one.
async fn pick_backup(client: &ApiClient, db: &str, id: Option<&str>) -> Result<BackupInfo> {
    let backups: Vec<BackupInfo> = client.get(&format!("/databases/{db}/backups")).await?;
    let ready = backups
        .into_iter()
        .filter(|backup| backup.status == database::READY);
    match id {
        None => ready
            .max_by_key(|backup| backup.created_at)
            .with_context(|| format!("'{db}' has no finished backup")),
        Some(id) => {
            let wanted = id.to_lowercase().replace('-', "");
            let mut matches: Vec<BackupInfo> = ready
                .filter(|backup| backup.id.simple().to_string().starts_with(&wanted))
                .collect();
            match matches.len() {
                0 => bail!(
                    "No finished backup of '{db}' starts with '{id}'. See `merkeb db backups`."
                ),
                1 => Ok(matches.remove(0)),
                _ => bail!("Several backups start with '{id}'. Give more of the id."),
            }
        }
    }
}

/// `merkeb db download [backup] [--to file]`
pub async fn download(name: Option<String>, id: Option<String>, to: Option<PathBuf>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    let backup = pick_backup(&client, &db.name, id.as_deref()).await?;
    download_to(&client, &db, &backup, to).await
}

fn confirm(question: &str, expected: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        bail!("This needs a confirmation. Add --yes to go ahead without being asked.");
    }
    print!("{question} ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == expected)
}

/// `merkeb db restore [name] --cancel`
pub async fn cancel_restore(name: Option<String>) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    client
        .delete(&format!("/databases/{}/restores", db.name))
        .await?;
    output::success(&format!(
        "The restore of '{}' is cancelled. Nothing in the database was changed.",
        db.name
    ));
    Ok(())
}

/// `merkeb db restore [name] [--backup id | --file path]`
pub async fn restore(
    name: Option<String>,
    backup: Option<String>,
    file: Option<PathBuf>,
    yes: bool,
) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, name).await?;
    if backup.is_none() && file.is_none() {
        bail!(
            "Say what to restore: `--backup <id>` for one of `merkeb db backups`, or `--file <path>` for a dump on this computer."
        );
    }

    if let Some(file) = &file {
        existing_file(file)?;
    }
    let what = match (&backup, &file) {
        (_, Some(file)) => format!("the file {}", file.display()),
        (Some(id), None) => format!("backup {id}"),
        _ => unreachable!(),
    };
    if !yes {
        output::warn(&format!(
            "Everything in '{}' will be replaced by {what}.",
            db.name
        ));
        output::hint("What it holds now is saved as a backup first, so this can be undone.");
        if !confirm(
            &format!("  Type the database name ({}) to go ahead:", db.name),
            &db.name,
        )? {
            bail!("Nothing was changed.");
        }
    }

    let chosen = match file {
        Some(file) => {
            output::info(&format!("Uploading {}…", file.display()));
            let uploaded: BackupInfo = client
                .upload(&format!("/databases/{}/backups", db.name), &file)
                .await?;
            uploaded
        }
        None => pick_backup(&client, &db.name, backup.as_deref()).await?,
    };

    output::info(&format!("Restoring '{}'…", db.name));
    let requested: RestoreInfo = client
        .post(
            &format!("/databases/{}/restores", db.name),
            &RestoreRequest { backup: chosen.id },
        )
        .await?;
    let started = Instant::now();
    let restore = loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let restore: RestoreInfo = client
            .get(&format!("/databases/{}/restores/{}", db.name, requested.id))
            .await?;
        if restore.status != database::PENDING {
            break restore;
        }
        if started.elapsed() > WAIT {
            bail!(
                "The restore is still not finished. Is the server online? It runs when the server is back, for up to an hour; stop it before then with `merkeb db restore {} --cancel`.",
                db.name
            );
        }
    };
    if restore.status != database::READY {
        bail!(
            "The restore failed: {}",
            restore.message.as_deref().unwrap_or("no reason given")
        );
    }
    output::success(&format!("'{}' now holds {what}", db.name));
    if let Some(note) = &restore.message {
        output::warn(note);
    }
    output::hint(&format!(
        "What it held before is backup {}. Undo with `merkeb db restore --backup {}`.",
        short(restore.safety_backup),
        short(restore.safety_backup)
    ));
    Ok(())
}

/// `merkeb db delete <name>`
pub async fn delete(name: String, yes: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let db = resolve(&client, Some(name)).await?;
    if !yes {
        output::warn(&format!(
            "The database '{}', everything in it and its backups on the server will be deleted for good.",
            db.name
        ));
        output::hint("Keep a copy first with `merkeb db backup --download`.");
        if !confirm(
            &format!("  Type the database name ({}) to delete it:", db.name),
            &db.name,
        )? {
            bail!("Nothing was deleted.");
        }
    }
    let _: DatabaseInfo = client
        .delete_json(&format!("/databases/{}", db.name))
        .await?;

    let started = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        match client
            .get::<DatabaseInfo>(&format!("/databases/{}", db.name))
            .await
        {
            Err(e) if api::is_not_found(&e) => break,
            Err(e) => return Err(e),
            Ok(info) if info.status != database::DELETING => bail!(
                "The database could not be deleted: {}",
                info.message.as_deref().unwrap_or("no reason given")
            ),
            Ok(_) => {}
        }
        if started.elapsed() > Duration::from_secs(120) {
            output::warn(
                "The server has not confirmed yet. The database goes as soon as it is online.",
            );
            return Ok(());
        }
    }
    output::success(&format!("Database '{}' is deleted", db.name));
    Ok(())
}

/// The path an upload reads from, checked before anything is asked or sent.
fn existing_file(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("There is no file at {}", path.display());
    }
    Ok(())
}
