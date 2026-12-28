//! Packing a project for upload: which files go, and how they are written.

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use ignore::WalkBuilder;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Extra ignore file, with `.gitignore` syntax, for things that are committed
/// but should not be deployed. A line starting with `!` sends a file that
/// would be kept back.
const IGNORE_FILE: &str = ".merkebignore";

/// Directories that are never part of a deploy, wherever they are: made on
/// and for the machine they were created on.
const NEVER: &[&str] = &[
    ".git",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".parcel-cache",
    ".turbo",
    ".gradle",
    ".nyc_output",
    ".sass-cache",
];

/// What a build writes. Left here when the project is built on the server,
/// which makes it again.
const BUILT: &[&str] = &[
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".output",
    ".angular",
    ".astro",
];

/// Endings of `.env` files that hold no values of their own.
const EXAMPLES: &[&str] = &[
    "example", "sample", "template", "dist", "defaults", "schema",
];

/// Files that belong to a person and not to an app: the keys and passwords
/// of the one who deploys. Never uploaded unless `.merkebignore` asks.
const PERSONAL_FILES: &[&str] = &[
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    ".netrc",
    ".pgpass",
    ".git-credentials",
    ".pypirc",
];
const PERSONAL_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg"];

/// The largest script that is read to mend its line endings, and the
/// largest file that is read to see whether it is a key.
const SCRIPT_LIMIT: u64 = 1024 * 1024;
const KEY_LIMIT: u64 = 64 * 1024;

/// What decides which files of a project are sent.
#[derive(Default, Clone)]
pub struct Options {
    /// Directories that are apps of their own.
    pub apart: Vec<PathBuf>,
    /// The project is built on the server.
    pub builds: bool,
    /// The directory a static site is served from.
    pub static_dir: Option<String>,
}

/// A packed project, in a file that is removed when this is dropped.
pub struct Archive {
    path: PathBuf,
    pub size: u64,
    pub files: usize,
    /// SHA-256 of the archive.
    pub sha256: String,
    /// Not sent: `.env` files that are not read for secrets either, and
    /// personal keys.
    pub kept_back: Vec<String>,
    /// Sent, and holding what looks like a key or a password.
    pub secrets: Vec<String>,
    /// Scripts whose Windows line endings were made Unix ones.
    pub mended: Vec<String>,
}

impl Archive {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Archive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Counts and hashes what is written through it.
struct Counting<W: Write> {
    inner: W,
    hasher: Sha256,
    size: u64,
}

impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

/// Windows has no executable bit, so mark everything executable rather than
/// ship scripts that cannot run on the server.
#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> u32 {
    0o755
}

/// Whether a file named like this is a `.env` file with values in it.
fn is_env_file(name: &str) -> bool {
    match name.strip_prefix(".env") {
        Some("") => true,
        Some(rest) => rest.strip_prefix('.').is_some_and(|rest| {
            !rest
                .split('.')
                .any(|part| EXAMPLES.contains(&part.to_ascii_lowercase().as_str()))
        }),
        None => false,
    }
}

/// The path of an entry inside the archive: relative, with `/`.
fn archive_name(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether a directory is left here.
fn skipped_dir(path: &Path, name: &str, root: &Path, options: &Options) -> bool {
    if NEVER.contains(&name) || options.apart.iter().any(|apart| apart == path) {
        return true;
    }
    // A Python environment, whatever it is called.
    if path.join("pyvenv.cfg").is_file() {
        return true;
    }
    // What cargo builds into: next to a Cargo.toml, or marked as a cache.
    // A folder that is merely called `target` is part of the project.
    if name == "target"
        && (path.join("CACHEDIR.TAG").is_file()
            || path
                .parent()
                .is_some_and(|p| p.join("Cargo.toml").is_file()))
    {
        return true;
    }
    if options.builds {
        if BUILT.contains(&name) {
            return true;
        }
        let at_top = path.parent() == Some(root);
        if at_top && name == "dist" {
            return true;
        }
        if let Some(served) = options.static_dir.as_deref()
            && !matches!(served.trim_matches('/'), "" | ".")
            && path == root.join(served)
        {
            return true;
        }
    }
    false
}

/// Whether what a small file holds is a key or a password.
fn holds_a_secret(path: &Path, name: &str, size: u64) -> bool {
    let lower = name.to_ascii_lowercase();
    let extension = lower.rsplit_once('.').map(|(_, e)| e).unwrap_or_default();
    if matches!(extension, "p12" | "pfx" | "jks" | "keystore" | "kdbx") {
        return true;
    }
    let looked_at = matches!(extension, "pem" | "key" | "json")
        || matches!(lower.as_str(), ".npmrc" | ".yarnrc" | ".yarnrc.yml");
    if !looked_at || size > KEY_LIMIT {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    match extension {
        "pem" | "key" => text.contains("PRIVATE KEY-----"),
        "json" => text.contains("\"private_key\"") || text.contains("\"client_secret\""),
        _ => ["_authToken", "_auth=", "_password", "npmAuthToken"]
            .iter()
            .any(|mark| text.contains(mark)),
    }
}

/// A script as it has to be on Linux, when it was saved with Windows line
/// endings: `#!/bin/sh\r` names a program that does not exist.
fn mended_script(path: &Path, name: &str, size: u64) -> Option<Vec<u8>> {
    if size > SCRIPT_LIMIT {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let by_name = lower.ends_with(".sh") || lower.ends_with(".bash");
    let bytes = fs::read(path).ok()?;
    if !(by_name || bytes.starts_with(b"#!")) || bytes.contains(&0) {
        return None;
    }
    if !bytes.windows(2).any(|pair| pair == b"\r\n") {
        return None;
    }
    let mut mended = Vec::with_capacity(bytes.len());
    let mut rest = bytes.as_slice();
    while let Some(at) = rest.windows(2).position(|pair| pair == b"\r\n") {
        mended.extend_from_slice(&rest[..at]);
        mended.push(b'\n');
        rest = &rest[at + 2..];
    }
    mended.extend_from_slice(rest);
    Some(mended)
}

/// The way from the directory `from` to `to`, both absolute.
fn relative_link(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - shared];
    parts.extend(
        to[shared..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().to_string()),
    );
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

struct Packer<W: Write> {
    builder: tar::Builder<W>,
    files: usize,
    secrets: Vec<String>,
    mended: Vec<String>,
}

impl<W: Write> Packer<W> {
    fn directory(&mut self, name: &str) -> Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_mode(0o755);
        header.set_mtime(0);
        self.builder
            .append_data(&mut header, format!("{name}/"), io::empty())
            .with_context(|| format!("Failed to add {name} to the archive"))
    }

    fn link(&mut self, name: &str, target: &str) -> Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_mode(0o777);
        header.set_mtime(0);
        self.builder
            .append_link(&mut header, name, target)
            .with_context(|| format!("Failed to add {name} to the archive"))
    }

    fn file(&mut self, path: &Path, name: &str) -> Result<()> {
        let metadata =
            fs::metadata(path).with_context(|| format!("Failed to read {}", path.display()))?;
        let base = name.rsplit('/').next().unwrap_or(name);
        if holds_a_secret(path, base, metadata.len()) {
            self.secrets.push(name.to_string());
        }
        let mut header = tar::Header::new_gnu();
        header.set_mode(file_mode(&metadata));
        header.set_mtime(0);
        if let Some(mended) = mended_script(path, base, metadata.len()) {
            header.set_size(mended.len() as u64);
            self.builder
                .append_data(&mut header, name, mended.as_slice())
                .with_context(|| format!("Failed to add {name} to the archive"))?;
            self.mended.push(name.to_string());
        } else {
            header.set_size(metadata.len());
            let file = fs::File::open(path)
                .with_context(|| format!("Failed to open {}", path.display()))?;
            self.builder
                .append_data(&mut header, name, file)
                .with_context(|| format!("Failed to add {name} to the archive"))?;
        }
        self.files += 1;
        Ok(())
    }

    /// Everything under a directory that a link leads to outside the
    /// project, as if it stood where the link is.
    fn tree(&mut self, dir: &Path, name: &str, depth: usize) -> Result<()> {
        // A link that leads back into itself ends here.
        if depth > 32 {
            return Ok(());
        }
        self.directory(name)?;
        let mut entries: Vec<_> = fs::read_dir(dir)
            .with_context(|| format!("Failed to read {}", dir.display()))?
            .filter_map(|entry| entry.ok())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if NEVER.contains(&file_name.as_str()) {
                continue;
            }
            let path = entry.path();
            let name = format!("{name}/{file_name}");
            match fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => self.tree(&path, &name, depth + 1)?,
                Ok(meta) if meta.is_file() => self.file(&path, &name)?,
                _ => {}
            }
        }
        Ok(())
    }
}

/// The lines of the project's `.merkebignore`, to ask what it sends
/// although it would be kept back.
fn asked_for(dir: &Path) -> Gitignore {
    let mut builder = GitignoreBuilder::new(dir);
    builder.add(dir.join(IGNORE_FILE));
    builder.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Pack `dir` into a gzipped tar archive, honouring `.gitignore` and
/// `.merkebignore`. Paths inside the archive are relative and use `/`.
pub fn pack_project(dir: &Path, options: &Options) -> Result<Archive> {
    let asked = asked_for(dir);
    let kept_back = Arc::new(Mutex::new(Vec::new()));
    let filter = {
        let root = dir.to_path_buf();
        let options = options.clone();
        let kept_back = kept_back.clone();
        move |entry: &ignore::DirEntry| {
            if entry.depth() == 0 {
                return true;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy();
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            let wanted = || {
                path.strip_prefix(&root).is_ok_and(|relative| {
                    asked
                        .matched_path_or_any_parents(relative, is_dir)
                        .is_whitelist()
                })
            };
            let keep_back = |list: &Mutex<Vec<String>>| {
                if let Ok(relative) = path.strip_prefix(&root) {
                    list.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(archive_name(relative));
                }
            };
            if name == ".git" || name == ".DS_Store" || name == "Thumbs.db" {
                return false;
            }
            if is_dir {
                if skipped_dir(path, &name, &root, &options) {
                    return false;
                }
                if PERSONAL_DIRS.contains(&name.as_ref()) && !wanted() {
                    keep_back(&kept_back);
                    return false;
                }
                return true;
            }
            // Settings and passwords of the place the project was written
            // in. `merkeb deploy` offers to store them as secrets instead.
            if is_env_file(&name) {
                if !crate::dotenv::FILES.contains(&name.as_ref()) {
                    keep_back(&kept_back);
                }
                return false;
            }
            if (PERSONAL_FILES.contains(&name.as_ref()) || name.ends_with(".kdbx")) && !wanted() {
                keep_back(&kept_back);
                return false;
            }
            true
        }
    };
    let walker = WalkBuilder::new(dir)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .require_git(false)
        .follow_links(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .filter_entry(filter)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();

    // In a file, not in memory: a project can be larger than what is free.
    let path =
        std::env::temp_dir().join(format!("merkeb-{}.tar.gz", uuid::Uuid::new_v4().simple()));
    let file =
        fs::File::create(&path).with_context(|| format!("Could not create {}", path.display()))?;
    // Removed again should packing fail.
    let mut archive = Archive {
        path,
        size: 0,
        files: 0,
        sha256: String::new(),
        kept_back: Vec::new(),
        secrets: Vec::new(),
        mended: Vec::new(),
    };
    let counting = Counting {
        inner: io::BufWriter::new(file),
        hasher: Sha256::new(),
        size: 0,
    };
    let mut packer = Packer {
        builder: tar::Builder::new(GzEncoder::new(counting, Compression::default())),
        files: 0,
        secrets: Vec::new(),
        mended: Vec::new(),
    };
    let root = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());

    for entry in walker {
        let entry = entry.context("Failed to read the project directory")?;
        if entry.depth() == 0 {
            continue;
        }
        let path = entry.path();
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        let relative = path
            .strip_prefix(dir)
            .with_context(|| format!("{} is outside the project", path.display()))?;
        let name = archive_name(relative);

        if file_type.is_dir() {
            // Also the empty ones: an app that writes into `logs/` or
            // `uploads/` expects them to be there.
            packer.directory(&name)?;
        } else if file_type.is_symlink() {
            // A link to nowhere is left out.
            let Ok(target) = fs::canonicalize(path) else {
                continue;
            };
            if target.starts_with(&root) {
                // Inside the project: still a link on the server.
                let from = path
                    .parent()
                    .and_then(|parent| fs::canonicalize(parent).ok())
                    .unwrap_or_else(|| root.clone());
                packer.link(&name, &relative_link(&from, &target))?;
            } else if target.is_dir() {
                // Outside it: the server has no such place, so what the
                // link leads to goes in its stead.
                packer.tree(&target, &name, 0)?;
            } else if target.is_file() {
                packer.file(&target, &name)?;
            }
        } else if file_type.is_file() {
            packer.file(path, &name)?;
        }
    }

    if packer.files == 0 {
        bail!("There are no files to deploy in this directory");
    }

    let mut counting = packer
        .builder
        .into_inner()
        .context("Failed to finish the archive")?
        .finish()
        .context("Failed to compress the archive")?;
    counting
        .flush()
        .context("Failed to write the archive to the disk")?;
    archive.size = counting.size;
    archive.sha256 = counting
        .hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    archive.files = packer.files;
    archive.secrets = packer.secrets;
    archive.mended = packer.mended;
    archive.kept_back = std::mem::take(&mut *kept_back.lock().unwrap_or_else(|e| e.into_inner()));
    Ok(archive)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-pack-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// Every entry: its name, what kind it is and what it holds (for a
    /// link, where it leads).
    fn entries(archive: &Archive) -> Vec<(String, char, String)> {
        let file = fs::File::open(archive.path()).unwrap();
        let mut tar = tar::Archive::new(GzDecoder::new(file));
        tar.entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().to_string();
                let kind = entry.header().entry_type();
                if kind.is_dir() {
                    (name, 'd', String::new())
                } else if kind.is_symlink() {
                    let target = entry.link_name().unwrap().unwrap();
                    (name, 'l', target.to_string_lossy().to_string())
                } else {
                    let mut content = String::new();
                    entry.read_to_string(&mut content).unwrap();
                    (name, 'f', content)
                }
            })
            .collect()
    }

    fn files(archive: &Archive) -> Vec<String> {
        entries(archive)
            .into_iter()
            .filter(|(_, kind, _)| *kind == 'f')
            .map(|(name, _, _)| name)
            .collect()
    }

    #[test]
    fn packs_sources_and_skips_ignored_and_heavy_directories() {
        let dir = scratch();
        write(&dir, "server.js", "console.log(1)");
        write(&dir, "src/lib/util.js", "export {}");
        write(&dir, "node_modules/dep/index.js", "skip me");
        write(&dir, ".git/config", "skip me");
        write(&dir, ".gitignore", "*.log\nsecret/\n");
        write(&dir, "debug.log", "skip me");
        write(&dir, "secret/key.txt", "skip me");
        write(&dir, ".merkebignore", "docs/\n");
        write(&dir, "docs/readme.md", "skip me");
        write(&dir, ".env.example", "KEEP=1");

        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(
            files(&archive),
            vec![
                ".env.example",
                ".gitignore",
                ".merkebignore",
                "server.js",
                "src/lib/util.js"
            ]
        );
        assert_eq!(archive.files, 5);
        assert_eq!(archive.size, fs::metadata(archive.path()).unwrap().len());
        assert_eq!(archive.sha256.len(), 64);

        // The same files pack to the same archive, and the file goes
        // when it is done with.
        let again = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(again.sha256, archive.sha256);
        let path = archive.path().to_path_buf();
        drop(archive);
        assert!(!path.exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keeps_file_contents() {
        let dir = scratch();
        write(&dir, "a/b.txt", "hello");
        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(
            entries(&archive),
            vec![
                ("a/".to_string(), 'd', String::new()),
                ("a/b.txt".to_string(), 'f', "hello".to_string())
            ]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_project_is_an_error() {
        let dir = scratch();
        assert!(pack_project(&dir, &Options::default()).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn folders_are_left_out_for_what_they_are_not_for_their_name() {
        let dir = scratch();
        write(&dir, "main.py", "print(1)");
        // A folder that is only called `target` or `venv` is the project's.
        write(&dir, "src/target/aim.py", "keep");
        write(&dir, "venv/notes.txt", "keep");
        // Build output of cargo, and Python environments by any name.
        write(&dir, "Cargo.toml", "[package]");
        write(&dir, "target/debug/app", "skip");
        write(&dir, "env39/pyvenv.cfg", "home = /usr/bin");
        write(&dir, "env39/bin/python", "skip");
        write(&dir, ".pytest_cache/v/x", "skip");
        // An empty folder the app writes into.
        fs::create_dir_all(dir.join("uploads")).unwrap();

        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(
            files(&archive),
            vec![
                "Cargo.toml",
                "main.py",
                "src/target/aim.py",
                "venv/notes.txt"
            ]
        );
        assert!(
            entries(&archive)
                .iter()
                .any(|(name, kind, _)| name == "uploads/" && *kind == 'd')
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn what_the_server_builds_is_not_sent() {
        let dir = scratch();
        write(&dir, "package.json", "{}");
        write(&dir, ".next/cache/big", "built");
        write(&dir, "dist/index.html", "built");
        write(&dir, "public/site/index.html", "built");
        write(&dir, "packages/ui/dist/keep.js", "not at the top");
        let all = Options::default();
        let built = Options {
            builds: true,
            static_dir: Some("public/site".to_string()),
            ..Options::default()
        };

        // Nothing builds it on the server: it is what there is to run.
        assert_eq!(
            files(&pack_project(&dir, &all).unwrap()),
            vec![
                ".next/cache/big",
                "dist/index.html",
                "package.json",
                "packages/ui/dist/keep.js",
                "public/site/index.html"
            ]
        );
        assert_eq!(
            files(&pack_project(&dir, &built).unwrap()),
            vec!["package.json", "packages/ui/dist/keep.js"]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn secrets_stay_or_are_named() {
        let dir = scratch();
        write(&dir, "app.js", "1");
        for name in [".env", ".env.local", ".env.production", ".env.staging"] {
            write(&dir, name, "TOKEN=1");
        }
        write(&dir, ".env.production.example", "TOKEN=");
        write(&dir, "id_rsa", "-----BEGIN OPENSSH PRIVATE KEY-----");
        write(&dir, ".ssh/config", "Host x");
        write(&dir, "certs/ca.pem", "-----BEGIN CERTIFICATE-----");
        write(&dir, "certs/server.key", "-----BEGIN PRIVATE KEY-----");
        write(&dir, "firebase.json", "{\"private_key\": \"x\"}");
        write(&dir, "package.json", "{\"name\": \"x\"}");
        write(&dir, ".npmrc", "//registry.npmjs.org/:_authToken=abc");

        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(
            files(&archive),
            vec![
                ".env.production.example",
                ".npmrc",
                "app.js",
                "certs/ca.pem",
                "certs/server.key",
                "firebase.json",
                "package.json"
            ]
        );
        // Not sent, and not read for secrets either: said.
        assert_eq!(archive.kept_back, vec![".env.staging", ".ssh", "id_rsa"]);
        // Sent because the app may need them, and named.
        assert_eq!(
            archive.secrets,
            vec![".npmrc", "certs/server.key", "firebase.json"]
        );

        // Asked for in so many words: sent.
        write(&dir, ".merkebignore", "!id_rsa\n");
        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert!(files(&archive).contains(&"id_rsa".to_string()));
        assert_eq!(archive.kept_back, vec![".env.staging", ".ssh"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn scripts_get_unix_line_endings() {
        let dir = scratch();
        write(&dir, "start.sh", "#!/bin/sh\r\nexec node app.js\r\n");
        write(&dir, "bin/run", "#!/usr/bin/env bash\r\necho hi\r\n");
        write(&dir, "notes.txt", "kept\r\nas it is\r\n");
        write(&dir, "fine.sh", "#!/bin/sh\necho ok\n");

        let archive = pack_project(&dir, &Options::default()).unwrap();
        let found = entries(&archive);
        let content = |name: &str| {
            found
                .iter()
                .find(|(n, _, _)| n == name)
                .map(|(_, _, c)| c.clone())
                .unwrap()
        };
        assert_eq!(content("start.sh"), "#!/bin/sh\nexec node app.js\n");
        assert_eq!(content("bin/run"), "#!/usr/bin/env bash\necho hi\n");
        assert_eq!(content("notes.txt"), "kept\r\nas it is\r\n");
        assert_eq!(archive.mended, vec!["bin/run", "start.sh"]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn names_tell_env_files_from_examples() {
        for secret in [".env", ".env.local", ".env.production", ".env.test.local"] {
            assert!(is_env_file(secret), "{secret}");
        }
        for plain in [
            ".env.example",
            ".env.sample",
            ".env.local.example",
            ".envrc",
            "env.js",
        ] {
            assert!(!is_env_file(plain), "{plain}");
        }
    }

    #[test]
    fn links_lead_the_same_way_on_the_server() {
        assert_eq!(
            relative_link(Path::new("/p/app/bin"), Path::new("/p/app/lib/tool.js")),
            "../lib/tool.js"
        );
        assert_eq!(
            relative_link(Path::new("/p/app"), Path::new("/p/app/shared")),
            "shared"
        );
    }

    #[cfg(unix)]
    #[test]
    fn links_are_kept_and_what_lies_outside_is_brought_along() {
        use std::os::unix::fs::symlink;
        let outside = scratch();
        write(&outside, "shared/util.js", "shared");
        write(&outside, "one.txt", "one");
        let dir = scratch();
        write(&dir, "lib/tool.js", "tool");
        fs::create_dir_all(dir.join("bin")).unwrap();
        symlink("../lib/tool.js", dir.join("bin/tool")).unwrap();
        symlink(outside.join("shared"), dir.join("vendor")).unwrap();
        symlink(outside.join("one.txt"), dir.join("one.txt")).unwrap();
        symlink("nowhere", dir.join("broken")).unwrap();

        let archive = pack_project(&dir, &Options::default()).unwrap();
        assert_eq!(
            entries(&archive),
            vec![
                ("bin/".to_string(), 'd', String::new()),
                ("bin/tool".to_string(), 'l', "../lib/tool.js".to_string()),
                ("lib/".to_string(), 'd', String::new()),
                ("lib/tool.js".to_string(), 'f', "tool".to_string()),
                ("one.txt".to_string(), 'f', "one".to_string()),
                ("vendor/".to_string(), 'd', String::new()),
                ("vendor/util.js".to_string(), 'f', "shared".to_string()),
            ]
        );
        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&outside).ok();
    }
}
