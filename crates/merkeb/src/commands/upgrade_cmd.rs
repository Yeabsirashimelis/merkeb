//! `merkeb version` and `merkeb upgrade` (replacing this program with the newest release).

use crate::api::ApiClient;
use crate::auth;
use crate::output;
use crate::releases::{self, VERSION};
use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

pub async fn version() -> Result<()> {
    println!("merkeb {VERSION}");

    let Ok(creds) = auth::require_login() else {
        return Ok(());
    };
    let client = ApiClient::with_credentials(&creds)?;
    match client.get::<serde_json::Value>("/health").await {
        Ok(health) => {
            let server = health["version"].as_str().unwrap_or("unknown");
            println!("server {server} ({})", client.server());
            if server != VERSION {
                output::warn("The CLI and the server are different versions.");
                output::hint(
                    "Run `merkeb upgrade` and `merkeb server upgrade <user@host>` to bring them in line.",
                );
            }
        }
        Err(e) => output::warn(&format!("Could not ask the server for its version: {e:#}")),
    }
    Ok(())
}

async fn download(http: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let response =
        http.get(url).send().await.map_err(|_| {
            anyhow::anyhow!("Could not reach {url}. Check your internet connection.")
        })?;
    if !response.status().is_success() {
        bail!("{url} answered {}", response.status());
    }
    Ok(response.bytes().await?.to_vec())
}

/// Pull one file out of a release archive.
fn extract(archive: &[u8], wanted: &str) -> Result<Vec<u8>> {
    let mut tar = tar::Archive::new(GzDecoder::new(archive));
    for entry in tar.entries().context("The downloaded archive is damaged")? {
        let mut entry = entry.context("The downloaded archive is damaged")?;
        let is_wanted = entry
            .path()?
            .file_name()
            .is_some_and(|name| name.to_string_lossy() == wanted);
        if is_wanted {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            return Ok(bytes);
        }
    }
    bail!("The release archive does not contain {wanted}")
}

/// Swap the running program for `new_program`. A running executable cannot be
/// overwritten on Windows, but it can be renamed out of the way.
fn replace_executable(current: &Path, new_program: &[u8]) -> Result<()> {
    let staged = current.with_extension("new");
    let hint = || {
        format!(
            "Could not write next to {}. Run the command with enough rights, or install again with the install script.",
            current.display()
        )
    };
    std::fs::write(&staged, new_program).with_context(hint)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(windows)]
    {
        let old = current.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(current, &old).with_context(hint)?;
        if let Err(e) = std::fs::rename(&staged, current) {
            // Never leave the computer without the program.
            let _ = std::fs::rename(&old, current);
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(hint);
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        if let Err(e) = std::fs::rename(&staged, current) {
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(hint);
        }
        Ok(())
    }
}

pub async fn upgrade(force: bool) -> Result<()> {
    let asset = releases::asset_name(std::env::consts::OS, std::env::consts::ARCH)?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent(format!("merkeb/{VERSION}"))
        .build()?;

    output::info("Checking for a newer version…");
    let latest = download(&http, &releases::latest_url("version.txt")).await?;
    let latest = String::from_utf8_lossy(&latest)
        .trim()
        .trim_start_matches('v')
        .to_string();
    if latest.is_empty() || latest.len() > 32 {
        bail!("The release server gave an unexpected version.");
    }
    if !force && !releases::is_newer(&latest, VERSION) {
        output::success(&format!("merkeb {VERSION} is the newest version."));
        return Ok(());
    }

    // That version by name, not "the latest" a second time: a release
    // published in between would otherwise give a program and a checksum
    // of two different versions.
    output::info(&format!("Downloading merkeb {latest}…"));
    let archive = download(&http, &releases::release_url(&latest, &asset)).await?;
    let published = download(
        &http,
        &releases::release_url(&latest, &format!("{asset}.sha256")),
    )
    .await
    .context("Could not download the checksum of the release")?;
    let expected = releases::checksum_in(&String::from_utf8_lossy(&published))
        .context("The release's checksum file is not a checksum")?;
    let actual = releases::sha256_hex(&archive);
    if expected != actual {
        bail!(
            "The download does not match its published checksum (expected {expected}, got {actual}). Nothing was changed. Try again."
        );
    }
    let program = extract(&archive, &format!("merkeb{}", std::env::consts::EXE_SUFFIX))?;

    let current = std::env::current_exe().context("Could not find where merkeb is installed")?;
    replace_executable(&current, &program)?;
    output::success(&format!("Upgraded merkeb from {VERSION} to {latest}."));
    output::hint("Servers are upgraded separately: `merkeb server upgrade <user@host>`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;

    fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (name, content) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            builder.append_data(&mut header, name, *content).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn extracts_the_named_program_wherever_it_sits() {
        let bytes = archive(&[
            ("merkebd", b"server"),
            ("bin/merkeb", b"cli"),
            ("merkeb-agent", b"agent"),
        ]);
        assert_eq!(extract(&bytes, "merkeb").unwrap(), b"cli");
        assert_eq!(extract(&bytes, "merkebd").unwrap(), b"server");
        assert!(extract(&bytes, "missing").is_err());
        assert!(extract(b"not an archive", "merkeb").is_err());
    }

    #[test]
    fn replaces_a_program_file() {
        let dir = std::env::temp_dir().join(format!("merkeb-upgrade-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join(format!("merkeb{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&program, b"old").unwrap();

        replace_executable(&program, b"new").unwrap();
        assert_eq!(std::fs::read(&program).unwrap(), b"new");
        // Upgrading twice must work too (a leftover .old file is cleared).
        replace_executable(&program, b"newer").unwrap();
        assert_eq!(std::fs::read(&program).unwrap(), b"newer");

        std::fs::remove_dir_all(&dir).ok();
    }
}
