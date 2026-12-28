use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::write::GzEncoder;
use ignore::WalkBuilder;
use std::fs;
use std::path::Path;

/// Directories that are never worth uploading: they are either huge, rebuilt
/// by the build step, or specific to the machine they were created on.
const ALWAYS_SKIPPED: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "__pycache__",
    ".venv",
    "venv",
    // Local settings and passwords. The first deploy offers to store them
    // as secrets instead.
    ".env",
    ".env.local",
];

/// Extra ignore file, with `.gitignore` syntax, for things that are committed
/// but should not be deployed.
const IGNORE_FILE: &str = ".merkebignore";

pub struct Archive {
    pub bytes: Vec<u8>,
    pub files: usize,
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

/// Pack `dir` into a gzipped tar archive, honouring `.gitignore` and
/// `.merkebignore`. Paths inside the archive are relative and use `/`.
pub fn pack_project(dir: &Path, apart: &[std::path::PathBuf]) -> Result<Archive> {
    let apart = apart.to_vec();
    let walker = WalkBuilder::new(dir)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .require_git(false)
        .follow_links(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            !ALWAYS_SKIPPED.contains(&name.as_ref())
                && !apart.iter().any(|path| path == entry.path())
        })
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();

    let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::default()));
    let mut files = 0;

    for entry in walker {
        let entry = entry.context("Failed to read the project directory")?;
        let path = entry.path();
        let Some(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            // Directories are implied by the files in them; links are not shipped.
            continue;
        }

        let relative = path
            .strip_prefix(dir)
            .with_context(|| format!("{} is outside the project", path.display()))?;
        let name = relative
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");

        let metadata =
            fs::metadata(path).with_context(|| format!("Failed to read {}", path.display()))?;
        let mut header = tar::Header::new_gnu();
        header.set_size(metadata.len());
        header.set_mode(file_mode(&metadata));
        header.set_mtime(0);
        header.set_cksum();

        let file =
            fs::File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
        builder
            .append_data(&mut header, &name, file)
            .with_context(|| format!("Failed to add {name} to the archive"))?;
        files += 1;
    }

    if files == 0 {
        bail!("There are no files to deploy in this directory");
    }

    let bytes = builder
        .into_inner()
        .context("Failed to finish the archive")?
        .finish()
        .context("Failed to compress the archive")?;

    Ok(Archive { bytes, files })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;
    use std::path::PathBuf;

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

    fn entries(archive: &Archive) -> Vec<(String, String)> {
        let mut tar = tar::Archive::new(GzDecoder::new(&archive.bytes[..]));
        tar.entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().to_string();
                let mut content = String::new();
                entry.read_to_string(&mut content).unwrap();
                (name, content)
            })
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

        let archive = pack_project(&dir, &[]).unwrap();
        let names: Vec<String> = entries(&archive)
            .into_iter()
            .map(|(name, _)| name)
            .collect();

        assert_eq!(
            names,
            vec![
                ".env.example",
                ".gitignore",
                ".merkebignore",
                "server.js",
                "src/lib/util.js"
            ]
        );
        assert_eq!(archive.files, 5);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keeps_file_contents() {
        let dir = scratch();
        write(&dir, "a/b.txt", "hello");
        let archive = pack_project(&dir, &[]).unwrap();
        assert_eq!(
            entries(&archive),
            vec![("a/b.txt".to_string(), "hello".to_string())]
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn empty_project_is_an_error() {
        let dir = scratch();
        assert!(pack_project(&dir, &[]).is_err());
        fs::remove_dir_all(&dir).ok();
    }
}
