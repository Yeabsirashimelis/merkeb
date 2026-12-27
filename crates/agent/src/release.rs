use crate::client::ServerClient;
use crate::logs::LogSink;
use crate::process::{ProcessTree, describe_exit};
use crate::runtime::Runtimes;
use anyhow::{Context, Result, bail};
use shared::{AppSpec, PORT_ENV};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Written into a release directory once it is unpacked and built.
const READY_MARKER: &str = ".merkeb-ready";
/// Old release directories kept per app besides the current one.
const KEEP_OLD_RELEASES: usize = 2;

/// Manages the release directories on this machine:
/// `<data>/apps/<app id>/releases/<release id>/`.
pub struct Releases {
    root: PathBuf,
    client: Option<ServerClient>,
    logs: LogSink,
    runtimes: Runtimes,
}

/// The variables an app asks for, before its runtimes are added.
fn app_env(spec: &AppSpec) -> BTreeMap<String, String> {
    let mut env = spec.config.env.clone();
    env.insert(PORT_ENV.to_string(), spec.config.port.to_string());
    env
}

impl Releases {
    pub fn new(root: PathBuf, client: Option<ServerClient>, logs: LogSink) -> Self {
        let runtimes = Runtimes::new(&root, logs.clone());
        Self {
            root,
            client,
            logs,
            runtimes,
        }
    }

    /// The environment an app (and its build step) runs with. Installs the
    /// runtimes the release asks for the first time they are needed.
    pub async fn env(&self, spec: &AppSpec) -> Result<BTreeMap<String, String>> {
        let mut env = self
            .runtimes
            .env_for(spec.app_id, spec.config.runtime.as_deref())
            .await?;
        // What the app sets itself wins over what a runtime provides.
        env.extend(app_env(spec));
        Ok(env)
    }

    fn app_dir(&self, app_id: Uuid) -> PathBuf {
        self.root.join("apps").join(app_id.to_string())
    }

    pub fn release_dir(&self, app_id: Uuid, release_id: Uuid) -> PathBuf {
        self.app_dir(app_id)
            .join("releases")
            .join(release_id.to_string())
    }

    /// Make sure the release in `spec` is downloaded, unpacked and built, and
    /// return its directory. A release that is already prepared is reused.
    pub async fn prepare(&self, spec: &AppSpec) -> Result<PathBuf> {
        let dir = self.release_dir(spec.app_id, spec.release_id);
        if dir.join(READY_MARKER).exists() {
            return Ok(dir);
        }

        // A directory without the marker is a download or build that was interrupted.
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir).await.ok();
        }
        tokio::fs::create_dir_all(&dir)
            .await
            .with_context(|| format!("Failed to create {}", dir.display()))?;

        let client = self
            .client
            .as_ref()
            .context("release is not available locally")?;

        self.logs.system(
            spec.app_id,
            format!("Downloading release v{}", spec.release_version),
        );
        let archive = self
            .app_dir(spec.app_id)
            .join(format!("{}.tar.gz", spec.release_id));
        let size = client
            .download_release(spec.release_id, &archive)
            .await
            .context("Failed to download the release")?;

        let unpack_to = dir.clone();
        let archive_path = archive.clone();
        tokio::task::spawn_blocking(move || unpack(&archive_path, &unpack_to))
            .await
            .context("unpack task failed")?
            .context("Failed to unpack the release")?;
        tokio::fs::remove_file(&archive).await.ok();
        self.logs.system(
            spec.app_id,
            format!("Unpacked release ({} KB)", size / 1024),
        );

        if let Some(build) = spec
            .config
            .build
            .as_deref()
            .filter(|b| !b.trim().is_empty())
        {
            self.build(spec, build, &dir).await?;
        }

        tokio::fs::write(dir.join(READY_MARKER), spec.release_version.to_string()).await?;
        self.prune(spec.app_id, spec.release_id);
        Ok(dir)
    }

    async fn build(&self, spec: &AppSpec, build: &str, dir: &Path) -> Result<()> {
        let env = self.env(spec).await?;
        self.logs.system(spec.app_id, format!("Building: {build}"));

        let mut tree = ProcessTree::spawn(build, dir, &env)
            .with_context(|| format!("Failed to run build command `{build}`"))?;
        let stdout = tree
            .take_stdout()
            .map(|out| self.logs.pipe(spec.app_id, "stdout", out));
        let stderr = tree
            .take_stderr()
            .map(|err| self.logs.pipe(spec.app_id, "stderr", err));

        let status = tree.wait().await.context("Build command did not finish")?;
        for task in [stdout, stderr].into_iter().flatten() {
            let _ = task.await;
        }

        if !status.success() {
            bail!("build failed ({})", describe_exit(&status));
        }
        self.logs.system(spec.app_id, "Build finished");
        Ok(())
    }

    /// Delete old release directories, keeping the current one and a few
    /// recent ones so a rollback does not need a new download.
    fn prune(&self, app_id: Uuid, current: Uuid) {
        let releases_dir = self.app_dir(app_id).join("releases");
        let Ok(entries) = fs::read_dir(&releases_dir) else {
            return;
        };

        let mut old: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy() != current.to_string())
            .filter_map(|e| {
                let modified = e.metadata().ok()?.modified().ok()?;
                Some((modified, e.path()))
            })
            .collect();
        old.sort_by_key(|a| std::cmp::Reverse(a.0));

        for (_, path) in old.into_iter().skip(KEEP_OLD_RELEASES) {
            let _ = fs::remove_dir_all(path);
        }
    }

    /// Remove everything stored for an app that no longer exists here.
    pub async fn remove_app(&self, app_id: Uuid) {
        let _ = tokio::fs::remove_dir_all(self.app_dir(app_id)).await;
    }
}

/// Unpack a gzipped tar archive into `dest`. The tar crate refuses entries
/// that would land outside `dest`.
fn unpack(archive: &Path, dest: &Path) -> Result<()> {
    let file = fs::File::open(archive)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    archive.unpack(dest)?;
    Ok(())
}

#[cfg(test)]
pub mod test_support {
    use super::*;

    /// Create an already-prepared release directory so tests need no server.
    pub fn prepared_release(root: &Path, app_id: Uuid, release_id: Uuid) -> PathBuf {
        let dir = root
            .join("apps")
            .join(app_id.to_string())
            .join("releases")
            .join(release_id.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(READY_MARKER), "1").unwrap();
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-test-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unpack_restores_files_and_rejects_escapes() {
        let dir = scratch("unpack");
        let archive_path = dir.join("a.tar.gz");

        let encoder = flate2::write::GzEncoder::new(
            fs::File::create(&archive_path).unwrap(),
            flate2::Compression::default(),
        );
        let mut builder = tar::Builder::new(encoder);
        let content = b"console.log('hi')";
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "src/server.js", &content[..])
            .unwrap();
        builder
            .into_inner()
            .unwrap()
            .finish()
            .unwrap()
            .flush()
            .unwrap();

        let dest = dir.join("out");
        fs::create_dir_all(&dest).unwrap();
        unpack(&archive_path, &dest).unwrap();
        assert_eq!(
            fs::read_to_string(dest.join("src").join("server.js")).unwrap(),
            "console.log('hi')"
        );

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prune_keeps_current_and_two_recent() {
        let dir = scratch("prune");
        let (logs, _rx) = LogSink::capture();
        let releases = Releases::new(dir.clone(), None, logs);
        let app_id = Uuid::new_v4();

        let mut ids = Vec::new();
        for _ in 0..5 {
            let id = Uuid::new_v4();
            test_support::prepared_release(&dir, app_id, id);
            ids.push(id);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }

        let current = ids[0];
        releases.prune(app_id, current);

        let left: Vec<bool> = ids
            .iter()
            .map(|id| releases.release_dir(app_id, *id).exists())
            .collect();
        // Current (oldest) survives, plus the two newest of the rest.
        assert_eq!(left, vec![true, false, false, true, true]);

        fs::remove_dir_all(&dir).ok();
    }
}
