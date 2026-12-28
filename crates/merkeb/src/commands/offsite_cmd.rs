//! Copies of backups, and of the control server's own data, kept
//! somewhere other than the server.

use crate::api::ApiClient;
use crate::auth;
use crate::cli::OffsiteArgs;
use crate::output;
use anyhow::{Result, bail};
use shared::{OffsiteSettings, OffsiteStatus, RecoveryKey};
use std::path::PathBuf;

/// The secret half of the storage's key: from the environment, or asked for.
pub fn secret_key() -> Result<String> {
    let given = std::env::var("MERKEB_OFFSITE_SECRET_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    let key = auth::read_password(given, "Secret access key: ")?;
    if key.trim().is_empty() {
        bail!("The secret access key is needed.");
    }
    Ok(key.trim().to_string())
}

fn show_key(key: &str) {
    println!();
    println!("  Recovery key: {key}");
    println!();
    output::hint(
        "Keep it somewhere that is not this server (a password manager). It is what opens the copies of the server's own data, and without it a lost server cannot be brought back from them. `merkeb offsite key` shows it again while the server lives.",
    );
}

/// `merkeb offsite set`
pub async fn set(args: OffsiteArgs) -> Result<()> {
    let client = ApiClient::from_login()?;
    let settings = OffsiteSettings {
        endpoint: args.endpoint,
        region: args.region,
        bucket: args.bucket,
        prefix: args.prefix,
        access_key: args.access_key,
        secret_key: secret_key()?,
    };
    output::info("Trying the storage: writing, reading and removing a small file…");
    let answer: RecoveryKey = client.put("/offsite", &settings).await?;
    output::success(&format!(
        "Backups are now copied to bucket '{}'.",
        settings.bucket
    ));
    output::hint(
        "Every database backup is copied as soon as it is finished, and the server's own data (accounts, apps, settings, keys, running releases) once a day. `merkeb offsite status` shows how far it is.",
    );
    show_key(&answer.recovery_key);
    Ok(())
}

/// `merkeb offsite status`
pub async fn status() -> Result<()> {
    let client = ApiClient::from_login()?;
    let status: OffsiteStatus = client.get("/offsite").await?;
    if !status.configured {
        output::warn(
            "Backups are kept only on the server itself. If its disk is lost, they are lost with it.",
        );
        output::hint(
            "Name a bucket at any S3-compatible storage (Amazon S3, Backblaze B2, Cloudflare R2, …) with `merkeb offsite set --endpoint … --bucket … --access-key …`, or download a copy to this computer with `merkeb server backup`.",
        );
        return Ok(());
    }
    let place = match status.prefix.as_deref().filter(|prefix| !prefix.is_empty()) {
        Some(prefix) => format!("{}/{prefix}", status.bucket.unwrap_or_default()),
        None => status.bucket.unwrap_or_default(),
    };
    println!(
        "Storage:        {} at {}",
        place,
        status.endpoint.unwrap_or_default()
    );
    println!(
        "Database backups: {} copied, {} waiting",
        status.copied, status.waiting
    );
    if let Some(error) = &status.error {
        output::warn(&format!("The last copy failed: {error}"));
    }
    match status.snapshot_at {
        Some(at) => println!(
            "Server's own data: copied {}",
            at.format("%Y-%m-%d %H:%M UTC")
        ),
        None => println!("Server's own data: not copied yet"),
    }
    if let Some(error) = &status.snapshot_error {
        output::warn(&format!(
            "The last copy of the server's own data failed: {error}"
        ));
    }
    Ok(())
}

/// `merkeb offsite remove`
pub async fn remove() -> Result<()> {
    let client = ApiClient::from_login()?;
    client.delete("/offsite").await?;
    output::success("Backups are no longer copied off the server.");
    output::hint("What is in the bucket was left there.");
    Ok(())
}

/// `merkeb offsite key`
pub async fn key() -> Result<()> {
    let client = ApiClient::from_login()?;
    let answer: RecoveryKey = client.get("/offsite/key").await?;
    show_key(&answer.recovery_key);
    Ok(())
}

/// `merkeb server backup [file]` — the server's own data, and the newest
/// backup of every database, in one sealed file on this computer.
pub async fn download(to: Option<PathBuf>, no_databases: bool) -> Result<()> {
    let client = ApiClient::from_login()?;
    let name = format!(
        "merkeb-{}.mkb",
        chrono::Local::now().format("%Y-%m-%d-%H%M%S")
    );
    let mut path = to.unwrap_or_else(|| PathBuf::from(&name));
    if path.is_dir() {
        path = path.join(&name);
    }
    output::info("The server is putting the snapshot together…");
    let query = if no_databases { "?no_backups=true" } else { "" };
    let bytes = client.download(&format!("/snapshot{query}"), &path).await?;
    let size = if bytes < 1024 * 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    };
    output::success(&format!("Saved {} ({size})", path.display()));
    if no_databases {
        output::hint("The databases' contents are not in it.");
    } else {
        output::hint("It holds the newest backup of every database as well.");
    }
    let answer: RecoveryKey = client.get("/offsite/key").await?;
    output::hint(
        "It is sealed. On a new server, `merkeb setup user@host --restore <file>` puts it back and asks for this key:",
    );
    show_key(&answer.recovery_key);
    Ok(())
}
