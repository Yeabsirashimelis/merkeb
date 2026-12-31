mod address;
mod alerts;
mod audit;
mod auth;
mod config;
mod db;
mod error;
mod mesh;
mod offsite;
mod repo;
mod routes;
mod snapshot;
mod state;
mod throttle;
mod tls;
mod vault;

use crate::config::Config;
use crate::state::AppState;
use crate::tls::TlsMode;
use actix_web::{App, HttpServer, web};
use std::time::Duration;

/// An agent is considered offline after this long without contact. Agents
/// check in at least every 30 seconds.
const AGENT_TIMEOUT_SECS: i64 = 90;

const HELP: &str = "\
merkebd, the merkeb control server

Usage: merkebd [--version] [--help]
       merkebd reset-password <username>
       merkebd restore <file> [--server <name>]
       merkebd restore --offsite [--server <name>]

`reset-password` gives an account a new, random password and prints it: the
way back in for an administrator who lost theirs. It has to be run on the
server, as the user merkebd runs as, with the same settings.

`restore` puts a snapshot of a merkeb server back into an empty data
directory: one downloaded with `merkeb server backup`, or with --offsite the
newest one in the storage named by MERKEB_OFFSITE_ENDPOINT, _REGION, _BUCKET,
_PREFIX, _ACCESS_KEY and _SECRET_KEY. The recovery key is read from
MERKEB_RECOVERY_KEY, or asked for. --server names the server this machine
takes the place of: its databases are made again from their newest backups.

merkebd takes its settings from environment variables (or a .env file in the
working directory):

  MERKEB_BIND               address to listen on (default 127.0.0.1:8080)
  MERKEB_DATA_DIR           database, releases and keys (default ~/.merkebd)
  MERKEB_TLS                off, auto (self-signed certificate) or on
  MERKEB_TLS_HOSTS          names and addresses for the auto certificate
  TLS_CERT_PATH             certificate file for MERKEB_TLS=on
  TLS_KEY_PATH              private key file for MERKEB_TLS=on
  JWT_SECRET                signing key for login tokens (generated when unset)
  MERKEB_MASTER_KEY         64 hex characters that encrypt secrets (generated when unset)
  MERKEB_OPEN_REGISTRATION  let anyone register an account
  MERKEB_SETUP_TOKEN        what creating the first account from another
                            machine takes (generated and logged when unset)
  MERKEB_MAX_BACKUP_MB      largest database dump a user may upload (default 10240)
  MERKEB_MAX_UPLOAD_MB      largest release archive (default 512)
  MERKEB_KEEP_RELEASES      releases kept per app (default 10)
  MERKEB_PUBLIC_HOST        address of this server as the internet sees it
  MERKEB_BEHIND_PROXY       a reverse proxy is in front of merkebd: servers are
                            known by the address in its X-Forwarded-For header
";

/// What merkebd was started to do.
enum Task {
    Serve,
    ResetPassword(String),
    Restore {
        /// The snapshot file, or none to fetch the newest from the storage.
        file: Option<std::path::PathBuf>,
        server: Option<String>,
    },
}

/// merkebd has no options beyond these; anything else is a mistake worth
/// reporting instead of silently starting a server.
fn handle_arguments() -> Task {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        None => Task::Serve,
        Some("reset-password") => match (args.next(), args.next()) {
            (Some(username), None) => Task::ResetPassword(username),
            _ => {
                eprintln!("error: usage: merkebd reset-password <username>");
                std::process::exit(2);
            }
        },
        Some("restore") => {
            let usage = || -> ! {
                eprintln!(
                    "error: usage: merkebd restore <file> [--server <name>], or merkebd restore --offsite [--server <name>]"
                );
                std::process::exit(2);
            };
            let (mut file, mut offsite, mut server) = (None, false, None);
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--offsite" => offsite = true,
                    "--server" => server = Some(args.next().unwrap_or_else(|| usage())),
                    other if other.starts_with('-') || file.is_some() => usage(),
                    other => file = Some(std::path::PathBuf::from(other)),
                }
            }
            if offsite == file.is_some() {
                usage();
            }
            Task::Restore { file, server }
        }
        Some("--version" | "-V") => {
            println!("merkebd {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Some("--help" | "-h") => {
            print!("{HELP}");
            std::process::exit(0);
        }
        Some(other) => {
            eprintln!("error: unexpected argument '{other}'. Run merkebd --help.");
            std::process::exit(2);
        }
    }
}

/// Put a snapshot back into the data directory, which must be empty of a
/// server's data, and bring its records in line with a fresh machine.
async fn restore(
    config: &Config,
    file: Option<&std::path::Path>,
    server: Option<&str>,
) -> Result<(), String> {
    let key = match std::env::var("MERKEB_RECOVERY_KEY") {
        Ok(key) if !key.trim().is_empty() => key,
        _ => {
            eprintln!("Recovery key:");
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| e.to_string())?;
            line
        }
    };
    let key = snapshot::parse_key(&key)?;

    let mut fetched = None;
    let file = match file {
        Some(file) => file.to_path_buf(),
        None => {
            let setting = |name: &str| std::env::var(name).unwrap_or_default();
            let store = offsite::Store {
                endpoint: setting("MERKEB_OFFSITE_ENDPOINT"),
                region: setting("MERKEB_OFFSITE_REGION"),
                bucket: setting("MERKEB_OFFSITE_BUCKET"),
                prefix: setting("MERKEB_OFFSITE_PREFIX"),
                access_key: setting("MERKEB_OFFSITE_ACCESS_KEY"),
                secret_key: setting("MERKEB_OFFSITE_SECRET_KEY"),
            }
            .checked()?;
            let newest = store.get_bytes(snapshot::LATEST).await.map_err(|e| {
                format!("No snapshot of a merkeb server was found in that storage: {e}")
            })?;
            let newest = String::from_utf8_lossy(&newest).trim().to_string();
            println!("Fetching {newest}…");
            let path = snapshot::scratch_dir(&config.data_dir).join("restore.mkb");
            store.get_file(&newest, &path).await?;
            fetched = Some(snapshot::Scratch(path.clone()));
            path
        }
    };

    let data_dir = config.data_dir.clone();
    let manifest = tokio::task::spawn_blocking(move || snapshot::unpack(&file, &key, &data_dir))
        .await
        .map_err(|e| e.to_string())??;
    drop(fetched);
    let _ = std::fs::remove_dir(snapshot::scratch_dir(&config.data_dir));

    let db = db::connect(&config.database_path())
        .await
        .map_err(|e| format!("The database in the snapshot could not be opened: {e}"))?;
    let restored = snapshot::settle(&db, server)
        .await
        .map_err(|e| e.to_string())?;
    db.close().await;

    println!(
        "Put back a snapshot taken {} by merkeb {}: {} app(s).",
        manifest.created_at.format("%Y-%m-%d %H:%M UTC"),
        manifest.version,
        restored.apps
    );
    if !restored.refilled.is_empty() {
        println!(
            "Made again from their newest backup once the server is connected: {}.",
            restored.refilled.join(", ")
        );
    }
    if !restored.empty.is_empty() {
        println!(
            "Made again EMPTY, because no backup of them exists: {}.",
            restored.empty.join(", ")
        );
    }
    if manifest.master_key_outside {
        println!(
            "The key that seals secrets was not in the snapshot: this server had it in MERKEB_MASTER_KEY. Set it to the same value here."
        );
    }
    Ok(())
}

/// Remove what an upload or a snapshot that was cut off left behind.
fn sweep_leftovers(data_dir: &std::path::Path) {
    fn sweep(dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                sweep(&path);
            } else if path.extension().is_some_and(|ext| ext == "part") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let _ = std::fs::remove_dir_all(snapshot::scratch_dir(data_dir));
    sweep(&data_dir.join("releases"));
    sweep(&data_dir.join("backups"));
}

/// Give an account a new random password, and end its logins.
async fn reset_password(db: &db::Db, username: &str) -> Result<String, String> {
    let user = repo::users::find_by_username(db, username)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("there is no account named '{username}'"))?;
    let password = uuid::Uuid::new_v4().simple().to_string();
    let hash = auth::hash_password(&password).map_err(|e| e.to_string())?;
    repo::users::set_password(db, user.id, &hash)
        .await
        .map_err(|e| e.to_string())?;
    Ok(password)
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let task = handle_arguments();
    dotenvy::dotenv().ok();
    // One TLS backend for the whole process, chosen explicitly.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let config = Config::from_env().expect("Failed to load configuration");
    auth::init_jwt_secret(config.jwt_secret.clone());

    if let Task::Restore { file, server } = &task {
        if let Err(e) = restore(&config, file.as_deref(), server.as_deref()).await {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let db = db::connect(&config.database_path())
        .await
        .expect("Failed to open the database");
    if let Task::ResetPassword(username) = &task {
        match reset_password(&db, username).await {
            Ok(password) => {
                println!("New password for '{username}': {password}");
                println!("Log in with it and choose your own with `merkeb password`.");
                return Ok(());
            }
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    println!("Data directory: {}", config.data_dir.display());
    sweep_leftovers(&config.data_dir);

    // Nothing has been heard from any agent yet in this process.
    if let Err(e) = repo::agents::mark_stale_offline(&db, AGENT_TIMEOUT_SECS).await {
        eprintln!("Startup: could not refresh server status: {e}");
    }
    repo::logs::cleanup(&db).await;

    let cleanup_db = db.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
            repo::logs::cleanup(&cleanup_db).await;
        }
    });

    let health_db = db.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            match repo::agents::mark_stale_offline(&health_db, AGENT_TIMEOUT_SECS).await {
                Ok(count) if count > 0 => println!("Marked {count} server(s) offline"),
                Ok(_) => {}
                Err(e) => eprintln!("Server health check failed: {e}"),
            }
        }
    });

    let tls = TlsMode::from_env()
        .and_then(|mode| {
            let server_config = mode.server_config(&config.data_dir)?;
            if matches!(mode, TlsMode::Auto { .. }) {
                println!(
                    "Certificate for clients: {}",
                    tls::self_signed_cert_path(&config.data_dir).display()
                );
            }
            Ok(server_config)
        })
        .unwrap_or_else(|e| {
            eprintln!("error: TLS configuration: {e}");
            std::process::exit(2);
        });
    // What only the key in the data directory can open.
    let sealed = repo::secrets::count_sealed(&db).await.unwrap_or(0);
    let vault = vault::Vault::open(&config.data_dir, sealed).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        std::process::exit(2);
    });
    // Made ready now, so that the first login with an unknown name takes
    // no longer than any other.
    tokio::task::spawn_blocking(|| auth::waste_a_verification(""));
    let bind = config.bind.clone();
    let state = web::Data::new(AppState::new(db, config, vault));
    if repo::users::count(&state.db).await.unwrap_or(1) == 0 {
        println!("This server has no administrator yet.");
        if state.config.setup_token.is_none() {
            println!(
                "Create the first account from this machine with `merkeb register`, or from another with `merkeb register --setup-token {}`.",
                state.setup_token
            );
        }
    }

    // Automatic database backups.
    let backup_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            if let Err(e) = routes::databases::schedule_backups(&backup_state).await {
                eprintln!("Scheduling database backups failed: {e}");
            }
            // A week of what the apps used.
            let _ =
                repo::metrics::prune(&backup_state.db, chrono::Utc::now() - repo::metrics::kept())
                    .await;
            // Runs of jobs that were asked for of a server that never came.
            let _ = repo::jobs::prune_requests(
                &backup_state.db,
                chrono::Utc::now() - chrono::Duration::days(1),
            )
            .await;
            // A year of who did what.
            let _ = repo::audit::prune(&backup_state.db, chrono::Duration::days(365)).await;
        }
    });

    // Copies of backups, and of this server's own data, outside it.
    tokio::spawn(offsite::run(state.clone()));
    // Telling people when an app or a server goes down.
    tokio::spawn(alerts::run(state.clone()));

    let server = HttpServer::new(move || {
        App::new()
            .app_data(state.clone())
            .app_data(web::JsonConfig::default().limit(8 * 1024 * 1024))
            .wrap(
                actix_web::middleware::DefaultHeaders::new()
                    .add((shared::VERSION_HEADER, env!("CARGO_PKG_VERSION"))),
            )
            .wrap(actix_web::middleware::from_fn(audit::record))
            .configure(routes::configure)
    })
    // Agents hold spec requests open; do not cut them off on shutdown for long.
    .shutdown_timeout(5);

    match tls {
        Some(tls_server_config) => {
            println!("merkebd is listening on https://{bind}");
            server
                .bind_rustls_0_23(bind.as_str(), tls_server_config)?
                .run()
                .await
        }
        None => {
            println!("merkebd is listening on http://{bind}");
            let local = bind.starts_with("127.")
                || bind.starts_with("localhost")
                || bind.starts_with("[::1]");
            if !local {
                eprintln!(
                    "warning: TLS is off and {bind} can be reached from other machines: passwords, tokens and app secrets cross the network unencrypted. Set MERKEB_TLS=auto (and MERKEB_TLS_HOSTS), or MERKEB_TLS=on with a certificate, unless something in front of merkebd does the encrypting."
                );
            }
            server.bind(bind.as_str())?.run().await
        }
    }
}
