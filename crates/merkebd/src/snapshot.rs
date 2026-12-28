//! A copy of everything this server knows, in one sealed file.
//!
//! It holds the database of accounts, apps and settings and the keys that
//! seal secrets and sign logins; when asked, also the release each app is
//! running and the newest backup of every database. (The copies sent to
//! the storage outside the server leave those out: they are stored there
//! on their own.) Put back
//! on a new machine by `merkebd restore`, it is the same installation.
//!
//! The file is encrypted under the recovery key, because it contains
//! the keys to everything else.

use crate::offsite::Store;
use crate::repo::{databases, settings};
use crate::state::AppState;
use chacha20poly1305::aead::{Aead, KeyInit, OsRng, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use shared::database;
use sqlx::Row;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MAGIC: &[u8] = b"MERKEB-SNAPSHOT-1\n";
/// How much is sealed at a time.
const CHUNK: usize = 1024 * 1024;
/// The object that names the newest copy in the storage.
pub const LATEST: &str = "merkeb/latest";
/// The newest copies of the server's own data that are always kept.
const KEEP_NEWEST: usize = 5;
/// Beyond those, the last copy of each of this many days.
const KEEP_DAYS: usize = 7;

#[derive(Serialize, Deserialize, Debug)]
pub struct Manifest {
    pub version: String,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Whether the newest backup of each database is inside.
    pub backups: bool,
    /// Set when the key that seals secrets was given to the server in
    /// its settings and is therefore not inside.
    #[serde(default)]
    pub master_key_outside: bool,
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A recovery key as somebody typed or pasted it.
pub fn parse_key(text: &str) -> Result<[u8; 32], String> {
    let hex: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    let wrong = || "The recovery key is 64 characters, digits and the letters a to f".to_string();
    if hex.len() != 64 || !hex.is_ascii() {
        return Err(wrong());
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).map_err(|_| wrong())?;
    }
    Ok(key)
}

/// The key snapshots of this server are sealed under, made the first
/// time it is asked for.
pub async fn recovery_key(state: &AppState) -> Result<String, String> {
    if let Some(sealed) = settings::get(&state.db, settings::RECOVERY_KEY)
        .await
        .map_err(|e| e.to_string())?
    {
        return state.vault.unseal(&sealed);
    }
    let key = to_hex(&ChaCha20Poly1305::generate_key(&mut OsRng));
    settings::set(&state.db, settings::RECOVERY_KEY, &state.vault.seal(&key))
        .await
        .map_err(|e| e.to_string())?;
    Ok(key)
}

fn nonce(counter: u64) -> Nonce {
    let mut bytes = [0u8; 12];
    bytes[4..].copy_from_slice(&counter.to_be_bytes());
    *Nonce::from_slice(&bytes)
}

/// Seals what is written to it, a chunk at a time. The last chunk is
/// marked, so a file that was cut short does not open.
struct Sealer<W: Write> {
    out: W,
    cipher: ChaCha20Poly1305,
    buffer: Vec<u8>,
    counter: u64,
}

impl<W: Write> Sealer<W> {
    fn new(mut out: W, key: &[u8; 32]) -> io::Result<Self> {
        out.write_all(MAGIC)?;
        Ok(Self {
            out,
            cipher: ChaCha20Poly1305::new(Key::from_slice(key)),
            buffer: Vec::with_capacity(CHUNK * 2),
            counter: 0,
        })
    }

    fn emit(&mut self, plain: &[u8], last: bool) -> io::Result<()> {
        let sealed = self
            .cipher
            .encrypt(
                &nonce(self.counter),
                Payload {
                    msg: plain,
                    aad: &[last as u8],
                },
            )
            .map_err(|_| io::Error::other("sealing failed"))?;
        self.counter += 1;
        self.out.write_all(&(sealed.len() as u32).to_be_bytes())?;
        self.out.write_all(&sealed)
    }

    fn finish(mut self) -> io::Result<W> {
        let rest = std::mem::take(&mut self.buffer);
        self.emit(&rest, true)?;
        self.out.flush()?;
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        // Something always stays behind for the chunk that ends the file.
        while self.buffer.len() > CHUNK {
            let chunk: Vec<u8> = self.buffer.drain(..CHUNK).collect();
            self.emit(&chunk, false)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Opens what a [`Sealer`] wrote.
struct Opener<R: Read> {
    input: R,
    cipher: ChaCha20Poly1305,
    plain: Vec<u8>,
    at: usize,
    counter: u64,
    ended: bool,
}

impl<R: Read> Opener<R> {
    fn new(mut input: R, key: &[u8; 32]) -> io::Result<Self> {
        let mut magic = vec![0u8; MAGIC.len()];
        input
            .read_exact(&mut magic)
            .ok()
            .filter(|_| magic == MAGIC)
            .ok_or_else(|| io::Error::other("This is not a merkeb snapshot"))?;
        Ok(Self {
            input,
            cipher: ChaCha20Poly1305::new(Key::from_slice(key)),
            plain: Vec::new(),
            at: 0,
            counter: 0,
            ended: false,
        })
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let cut = || io::Error::other("The snapshot is cut short: part of the file is missing");
        let mut length = [0u8; 4];
        self.input.read_exact(&mut length).map_err(|_| cut())?;
        let length = u32::from_be_bytes(length) as usize;
        if length > CHUNK + 64 {
            return Err(io::Error::other("The snapshot is damaged"));
        }
        let mut sealed = vec![0u8; length];
        self.input.read_exact(&mut sealed).map_err(|_| cut())?;
        let nonce = nonce(self.counter);
        let open = |last: u8| {
            self.cipher.decrypt(
                &nonce,
                Payload {
                    msg: &sealed,
                    aad: &[last],
                },
            )
        };
        let (plain, last) = match open(0) {
            Ok(plain) => (plain, false),
            Err(_) => match open(1) {
                Ok(plain) => (plain, true),
                Err(_) if self.counter == 0 => {
                    return Err(io::Error::other(
                        "The recovery key does not open this snapshot",
                    ));
                }
                Err(_) => return Err(io::Error::other("The snapshot is damaged")),
            },
        };
        self.counter += 1;
        self.plain = plain;
        self.at = 0;
        self.ended = last;
        Ok(())
    }
}

impl<R: Read> Read for Opener<R> {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        while self.at == self.plain.len() {
            if self.ended {
                return Ok(0);
            }
            self.next_chunk()?;
        }
        let take = into.len().min(self.plain.len() - self.at);
        into[..take].copy_from_slice(&self.plain[self.at..self.at + take]);
        self.at += take;
        Ok(take)
    }
}

/// Removes a file or directory when it goes out of use.
pub struct Scratch(pub PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.is_dir() {
            let _ = std::fs::remove_dir_all(&self.0);
        } else {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// Where snapshots are put together.
pub fn scratch_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("snapshots")
}

/// Write a snapshot of this server to a new file and return its path.
/// The caller removes the file when done with it.
pub async fn build(
    state: &AppState,
    with_backups: bool,
    with_releases: bool,
) -> Result<PathBuf, String> {
    let data_dir = state.config.data_dir.clone();
    let scratch = scratch_dir(&data_dir);
    tokio::fs::create_dir_all(&scratch)
        .await
        .map_err(|e| e.to_string())?;
    let key = parse_key(&recovery_key(state).await?)?;

    // A copy of the database that is whole in itself, taken while the
    // server goes on working.
    let work = Scratch(scratch.join(format!("{}.work", Uuid::new_v4().simple())));
    tokio::fs::create_dir_all(&work.0)
        .await
        .map_err(|e| e.to_string())?;
    let copy = work.0.join("merkeb.db");
    let literal = copy.to_string_lossy().replace('\'', "''");
    sqlx::query(&format!("VACUUM INTO '{literal}'"))
        .execute(&state.db)
        .await
        .map_err(|e| format!("Copying the database failed: {e}"))?;

    let mut files: Vec<(String, PathBuf)> = vec![("merkeb.db".to_string(), copy)];
    for name in ["master_key", "jwt_secret"] {
        let path = data_dir.join(name);
        if path.is_file() {
            files.push((name.to_string(), path));
        }
    }
    if let Ok(entries) = std::fs::read_dir(data_dir.join("tls")) {
        for entry in entries.flatten() {
            if entry.path().is_file() {
                files.push((
                    format!("tls/{}", entry.file_name().to_string_lossy()),
                    entry.path(),
                ));
            }
        }
    }
    // The release each app runs: without it a restored server could not
    // start the app again.
    let current = if with_releases {
        sqlx::query("SELECT id, current_release_id FROM apps WHERE current_release_id IS NOT NULL")
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    for row in current {
        let app: Uuid = row.try_get("id").map_err(|e| e.to_string())?;
        let release: Uuid = row
            .try_get("current_release_id")
            .map_err(|e| e.to_string())?;
        let path = crate::offsite::local_release(state, app, release).await?;
        if path.is_file() {
            files.push((format!("releases/{app}/{release}.tar.gz"), path));
        }
    }
    if with_backups {
        let ids: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM databases")
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?;
        for database_id in ids {
            let Some(backup) = databases::newest_ready(&state.db, database_id)
                .await
                .map_err(|e| e.to_string())?
            else {
                continue;
            };
            let path = crate::offsite::local_backup(state, database_id, backup).await?;
            if path.is_file() {
                files.push((format!("backups/{database_id}/{backup}.dump"), path));
            }
        }
    }
    let manifest = Manifest {
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: chrono::Utc::now(),
        backups: with_backups,
        master_key_outside: !data_dir.join("master_key").is_file(),
    };
    let manifest = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;

    let out = scratch.join(format!("{}.mkb", Uuid::new_v4().simple()));
    let target = out.clone();
    let written = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let file = std::fs::File::create(&target)?;
        let sealer = Sealer::new(io::BufWriter::new(file), &key)?;
        let mut archive = tar::Builder::new(GzEncoder::new(sealer, Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(manifest.len() as u64);
        header.set_mode(0o600);
        header.set_cksum();
        archive.append_data(&mut header, "manifest.json", manifest.as_slice())?;
        for (name, path) in &files {
            let mut source = std::fs::File::open(path)?;
            let mut header = tar::Header::new_gnu();
            header.set_size(source.metadata()?.len());
            header.set_mode(0o600);
            header.set_cksum();
            archive.append_data(&mut header, name, &mut source)?;
        }
        let sealer = archive.into_inner()?.finish()?;
        let file = sealer
            .finish()?
            .into_inner()
            .map_err(|e| io::Error::other(e.to_string()))?;
        file.sync_all()
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|done| done.map_err(|e| format!("Writing the snapshot failed: {e}")));
    drop(work);
    if let Err(e) = written {
        let _ = tokio::fs::remove_file(&out).await;
        return Err(e);
    }
    Ok(out)
}

/// Copy this server's own data to the storage, and drop the oldest copy
/// beyond those kept.
pub async fn copy_offsite(state: &AppState, store: &Store) -> Result<(), String> {
    let file = Scratch(build(state, false, false).await?);
    let key = format!(
        "merkeb/snapshot-{}.mkb",
        chrono::Utc::now().format("%Y%m%d-%H%M%S")
    );
    store.put_file(&key, &file.0).await?;
    store.put_bytes(LATEST, key.clone().into_bytes()).await?;

    let mut kept: Vec<String> = settings::text(&state.db, settings::SNAPSHOTS)
        .await
        .map_err(|e| e.to_string())?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    kept.push(key);
    let (mut kept, dropped) = thin(kept);
    for old in dropped {
        // One that cannot be removed now is tried again with the next.
        if store.delete(&old).await.is_err() {
            kept.insert(0, old);
        }
    }
    let list = serde_json::to_vec(&kept).map_err(|e| e.to_string())?;
    settings::set(&state.db, settings::SNAPSHOTS, &list)
        .await
        .map_err(|e| e.to_string())
}

/// Which copies to keep and which to drop: the newest few, and before
/// those the last one of each day, so that a mistake made today can still
/// be undone from a copy of last week.
fn thin(mut all: Vec<String>) -> (Vec<String>, Vec<String>) {
    // The names carry their time, so sorting them sorts by age.
    all.sort();
    all.dedup();
    let newest = all.len().saturating_sub(KEEP_NEWEST);
    let day = |key: &str| {
        key.rsplit('/')
            .next()
            .unwrap_or(key)
            .chars()
            .take(17)
            .collect::<String>()
    };
    let mut days: Vec<String> = Vec::new();
    let (mut kept, mut dropped) = (Vec::new(), Vec::new());
    for (index, key) in all.iter().enumerate().rev() {
        if index >= newest {
            kept.push(key.clone());
            continue;
        }
        let day = day(key);
        if !days.contains(&day) && days.len() < KEEP_DAYS {
            days.push(day);
            kept.push(key.clone());
        } else {
            dropped.push(key.clone());
        }
    }
    kept.reverse();
    (kept, dropped)
}

/// What may be inside a snapshot, and nothing else is written.
fn expected(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('\\', "/");
    let plain = path
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    plain
        && (matches!(
            text.as_str(),
            "manifest.json" | "merkeb.db" | "master_key" | "jwt_secret"
        ) || ["tls/", "releases/", "backups/"]
            .iter()
            .any(|dir| text.starts_with(dir)))
}

/// Unpack the snapshot in `file` into `data_dir`, which must not hold a
/// server's data yet.
pub fn unpack(file: &Path, key: &[u8; 32], data_dir: &Path) -> Result<Manifest, String> {
    if data_dir.join("merkeb.db").exists() {
        return Err(format!(
            "{} already holds a merkeb server's data. A snapshot is only put back on a server that has none.",
            data_dir.display()
        ));
    }
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let input = std::fs::File::open(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let opener = Opener::new(io::BufReader::new(input), key).map_err(|e| e.to_string())?;
    let mut archive = tar::Archive::new(GzDecoder::new(opener));
    let mut manifest = None;
    let failed = |e: io::Error| {
        // What a sealed chunk said is more use than "failed to read".
        let mut source: &dyn std::error::Error = &e;
        while let Some(inner) = source.source() {
            source = inner;
        }
        source.to_string()
    };
    for entry in archive.entries().map_err(failed)? {
        let mut entry = entry.map_err(failed)?;
        let path = entry.path().map_err(failed)?.into_owned();
        if !expected(&path) || !entry.header().entry_type().is_file() {
            return Err(format!(
                "The snapshot holds '{}', which does not belong in one. Nothing more was unpacked.",
                path.display()
            ));
        }
        if path == Path::new("manifest.json") {
            let mut text = String::new();
            entry.read_to_string(&mut text).map_err(failed)?;
            manifest = serde_json::from_str::<Manifest>(&text).ok();
            continue;
        }
        let target = data_dir.join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut out).map_err(failed)?;
        out.sync_all().map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
        }
    }
    // Reading to the end is what proves the file was whole.
    manifest.ok_or_else(|| "The snapshot has no description of itself".to_string())
}

/// What putting a snapshot back changed, for the person doing it.
#[derive(Debug, Default, PartialEq)]
pub struct Restored {
    pub apps: i64,
    /// Databases that will be made again and filled from their newest
    /// backup.
    pub refilled: Vec<String>,
    /// Databases that will be made again empty: no backup of them exists.
    pub empty: Vec<String>,
}

/// Bring the records in line with a machine that has nothing on it yet.
/// `server` is the name of the server this machine takes the place of:
/// its databases are made again and filled from their newest backups.
pub async fn settle(db: &crate::db::Db, server: Option<&str>) -> Result<Restored, sqlx::Error> {
    let now = chrono::Utc::now();
    // Work that was under way when the snapshot was taken never finished.
    sqlx::query("UPDATE backups SET status = $1, message = $2, finished_at = $3 WHERE status = $4")
        .bind(database::FAILED)
        .bind("The server was put back from a snapshot before this backup finished.")
        .bind(now)
        .bind(database::PENDING)
        .execute(db)
        .await?;
    sqlx::query("UPDATE restores SET status = $1, message = $2 WHERE status = $3")
        .bind(database::FAILED)
        .bind("The server was put back from a snapshot before this restore ran.")
        .bind(database::PENDING)
        .execute(db)
        .await?;
    sqlx::query("UPDATE agents SET status = 'OFFLINE'")
        .execute(db)
        .await?;

    let mut restored = Restored {
        apps: sqlx::query_scalar("SELECT COUNT(*) FROM apps")
            .fetch_one(db)
            .await?,
        ..Restored::default()
    };
    let Some(server) = server else {
        return Ok(restored);
    };
    let rows = sqlx::query(
        "SELECT d.id, d.name, d.status FROM databases d JOIN agents a ON a.id = d.agent_id
         WHERE a.name = $1 ORDER BY d.name",
    )
    .bind(server)
    .fetch_all(db)
    .await?;
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let name: String = row.try_get("name")?;
        let status: String = row.try_get("status")?;
        if status == database::DELETING {
            // It was on its way out, and on this machine it never was.
            databases::delete(db, id).await?;
            continue;
        }
        sqlx::query(
            "UPDATE databases SET status = $1, message = NULL, updated_at = $2 WHERE id = $3",
        )
        .bind(database::CREATING)
        .bind(now)
        .bind(id)
        .execute(db)
        .await?;
        match databases::newest_ready(db, id).await? {
            Some(backup) => {
                let safety =
                    databases::add_backup(db, id, database::BEFORE_RESTORE, database::PENDING, 0)
                        .await?;
                databases::add_restore(db, id, backup, safety).await?;
                restored.refilled.push(name);
            }
            None => restored.empty.push(name),
        }
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> [u8; 32] {
        parse_key(&"ab".repeat(32)).unwrap()
    }

    fn sealed(content: &[u8]) -> Vec<u8> {
        let mut sealer = Sealer::new(Vec::new(), &key()).unwrap();
        sealer.write_all(content).unwrap();
        sealer.finish().unwrap()
    }

    fn opened(file: &[u8], key: &[u8; 32]) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        Opener::new(file, key)?.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn what_is_sealed_opens_only_whole_and_with_the_key() {
        for size in [0, 1, CHUNK - 1, CHUNK, CHUNK + 1, 3 * CHUNK + 17] {
            let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let file = sealed(&content);
            assert_eq!(opened(&file, &key()).unwrap(), content, "size {size}");
            // Nothing readable is in it.
            if size > 64 {
                assert!(!file.windows(32).any(|w| w == &content[..32]));
            }
        }
        let file = sealed(&vec![7u8; 2 * CHUNK + 5]);
        let other = parse_key(&"cd".repeat(32)).unwrap();
        let wrong = opened(&file, &other).unwrap_err().to_string();
        assert!(wrong.contains("recovery key does not open"), "{wrong}");

        // Cut at the end of a chunk: every chunk left is intact, and it
        // still does not pass for the whole file.
        let first_two = MAGIC.len() + 2 * (4 + CHUNK + 16);
        let cut = opened(&file[..first_two], &key()).unwrap_err().to_string();
        assert!(cut.contains("cut short"), "{cut}");
        let mut damaged = file.clone();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        assert!(opened(&damaged, &key()).is_err());
        assert!(opened(b"something else entirely", &key()).is_err());
    }

    #[test]
    fn the_newest_copies_and_one_a_day_are_kept() {
        let name = |day: u32, time: &str| format!("merkeb/snapshot-202612{day:02}-{time}.mkb");
        let mut all = Vec::new();
        for day in 1..=12 {
            all.push(name(day, "030000"));
            all.push(name(day, "150000"));
        }
        // Today, a busy one.
        for time in ["160000", "160200", "160400", "160600"] {
            all.push(name(12, time));
        }
        let (kept, dropped) = thin(all.clone());
        assert_eq!(kept.len() + dropped.len(), all.len());
        // The five newest.
        assert_eq!(&kept[kept.len() - 5..], &all[all.len() - 5..]);
        // Before them, the last copy of each of seven days.
        let earlier: Vec<&String> = kept[..kept.len() - 5].iter().collect();
        assert_eq!(
            earlier,
            [
                &name(6, "150000"),
                &name(7, "150000"),
                &name(8, "150000"),
                &name(9, "150000"),
                &name(10, "150000"),
                &name(11, "150000"),
                &name(12, "030000"),
            ]
        );
        // Nothing is dropped while there are few.
        assert!(thin(all[..5].to_vec()).1.is_empty());
    }

    #[test]
    fn a_key_is_read_as_people_paste_it() {
        let plain = "0123456789abcdef".repeat(4);
        let spaced = format!(" {}\n", plain.replace("89ab", "89ab - "));
        assert_eq!(parse_key(&plain).unwrap(), parse_key(&spaced).unwrap());
        assert!(parse_key("abc").is_err());
        assert!(parse_key(&"zz".repeat(32)).is_err());
    }

    #[test]
    fn only_what_belongs_in_a_snapshot_is_unpacked() {
        for good in [
            "merkeb.db",
            "master_key",
            "tls/server.key",
            "releases/a/b.tar.gz",
        ] {
            assert!(expected(Path::new(good)), "{good}");
        }
        for bad in [
            "../merkeb.db",
            "/etc/passwd",
            "tls/../../x",
            "other",
            "merkeb.db-wal",
        ] {
            assert!(!expected(Path::new(bad)), "{bad}");
        }
    }
    async fn server(dir: &Path) -> AppState {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("master_key"), "ab".repeat(32)).unwrap();
        std::fs::write(dir.join("jwt_secret"), "signing").unwrap();
        let config = crate::config::Config {
            bind: "127.0.0.1:0".to_string(),
            data_dir: dir.to_path_buf(),
            jwt_secret: "signing".to_string(),
            open_registration: false,
            setup_token: None,
            max_upload_bytes: 1 << 20,
            max_backup_bytes: 1 << 20,
            keep_releases: 10,
            public_host: None,
            behind_proxy: false,
        };
        let db = crate::db::connect(&config.database_path()).await.unwrap();
        AppState::new(db, config, crate::vault::Vault::for_tests())
    }

    #[tokio::test]
    async fn a_server_comes_back_from_its_snapshot() {
        use crate::repo::{agents, apps, users};
        let root = std::env::temp_dir().join(format!("merkeb-snap-{}", Uuid::new_v4().simple()));
        let state = server(&root.join("old")).await;
        let user = users::create(&state.db, "alice", "hash", true)
            .await
            .unwrap();
        let agent = agents::create(&state.db, "main", "key").await.unwrap();
        let other = agents::create(&state.db, "second", "key2").await.unwrap();
        let app = apps::create(&state.db, user, "web", agent).await.unwrap();
        let release = Uuid::new_v4();
        sqlx::query("UPDATE apps SET current_release_id = $1 WHERE id = $2")
            .bind(release)
            .bind(app)
            .execute(&state.db)
            .await
            .unwrap();
        let artifact = state.artifact_path(app, release);
        std::fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        std::fs::write(&artifact, b"the release").unwrap();

        // One database with two backups, one with none, one on another
        // server, and one that was being deleted.
        let shop = databases::create(&state.db, user, agent, "shop", b"x")
            .await
            .unwrap();
        let old = databases::add_backup(&state.db, shop, database::MANUAL, database::READY, 3)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let new = databases::add_backup(&state.db, shop, database::AUTOMATIC, database::READY, 3)
            .await
            .unwrap();
        let unfinished =
            databases::add_backup(&state.db, shop, database::MANUAL, database::PENDING, 0)
                .await
                .unwrap();
        for (id, content) in [(old, "old"), (new, "new")] {
            let path = state.backup_path(shop, id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        databases::create(&state.db, user, agent, "blank", b"x")
            .await
            .unwrap();
        let away = databases::create(&state.db, user, other, "away", b"x")
            .await
            .unwrap();
        databases::set_status(&state.db, away, database::READY, None, Some(5432))
            .await
            .unwrap();
        let going = databases::create(&state.db, user, agent, "going", b"x")
            .await
            .unwrap();
        databases::set_status(&state.db, going, database::DELETING, None, None)
            .await
            .unwrap();

        let file = build(&state, true, true).await.unwrap();
        let key = parse_key(&recovery_key(&state).await.unwrap()).unwrap();
        // Nothing is left behind beside the snapshot itself.
        let left: Vec<_> = std::fs::read_dir(scratch_dir(&state.config.data_dir))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .collect();
        assert_eq!(left.as_slice(), std::slice::from_ref(&file));

        // A server that has data is not written over.
        let refused = unpack(&file, &key, &state.config.data_dir).unwrap_err();
        assert!(refused.contains("already holds"), "{refused}");

        let fresh = root.join("new");
        let manifest = unpack(&file, &key, &fresh).unwrap();
        assert!(manifest.backups && !manifest.master_key_outside);
        assert_eq!(
            std::fs::read_to_string(fresh.join("jwt_secret")).unwrap(),
            "signing"
        );
        assert_eq!(
            std::fs::read(
                fresh
                    .join("releases")
                    .join(app.to_string())
                    .join(format!("{release}.tar.gz"))
            )
            .unwrap(),
            b"the release"
        );
        // The newest backup came along, the older one did not.
        let backups = fresh.join("backups").join(shop.to_string());
        assert_eq!(
            std::fs::read_to_string(backups.join(format!("{new}.dump"))).unwrap(),
            "new"
        );
        assert!(!backups.join(format!("{old}.dump")).exists());

        let db = crate::db::connect(&fresh.join("merkeb.db")).await.unwrap();
        let restored = settle(&db, Some("main")).await.unwrap();
        assert_eq!(restored.apps, 1);
        assert_eq!(restored.refilled, ["shop"]);
        assert_eq!(restored.empty, ["blank"]);
        let status = |name: &'static str| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT status FROM databases WHERE name = $1")
                    .bind(name)
                    .fetch_optional(&db)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(status("shop").await.as_deref(), Some(database::CREATING));
        assert_eq!(status("blank").await.as_deref(), Some(database::CREATING));
        // Another server's database still has its data: it is left alone.
        assert_eq!(status("away").await.as_deref(), Some(database::READY));
        assert_eq!(status("going").await, None);
        let jobs = databases::pending_restores(&db, shop).await.unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].backup, new);
        let stale = databases::backup_of(&db, shop, unfinished)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stale.status, database::FAILED);

        // The same recovery key opens the restored server's snapshots.
        db.close().await;
        state.db.close().await;
        let _ = std::fs::remove_dir_all(root);
    }
}
