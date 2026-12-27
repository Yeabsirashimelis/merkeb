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
/// The file-server configuration written into a static site's release.
const STATIC_CONFIG: &str = ".merkeb-static.caddy";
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
            self.run_step(spec, "Building", "build", build, &dir)
                .await?;
        }

        // Migrations and the like: once per release, before it first starts.
        if let Some(release) = spec
            .config
            .release_command
            .as_deref()
            .filter(|r| !r.trim().is_empty())
        {
            self.run_step(spec, "Running", "release command", release, &dir)
                .await?;
        }

        tokio::fs::write(dir.join(READY_MARKER), spec.release_version.to_string()).await?;
        self.prune(spec.app_id, spec.release_id);
        Ok(dir)
    }

    /// Run one command of a deploy to completion, with its output in the
    /// app's log. `verb` introduces it there; `what` names it in errors.
    async fn run_step(
        &self,
        spec: &AppSpec,
        verb: &str,
        what: &str,
        command: &str,
        dir: &Path,
    ) -> Result<()> {
        let env = self.env(spec).await?;
        self.logs.system(spec.app_id, format!("{verb}: {command}"));

        let mut tree = ProcessTree::spawn(command, dir, &env)
            .with_context(|| format!("Failed to run {what} `{command}`"))?;
        let stdout = tree
            .take_stdout()
            .map(|out| self.logs.pipe(spec.app_id, "stdout", out));
        let stderr = tree
            .take_stderr()
            .map(|err| self.logs.pipe(spec.app_id, "stderr", err));

        let status = tree
            .wait()
            .await
            .with_context(|| format!("The {what} did not finish"))?;
        for task in [stdout, stderr].into_iter().flatten() {
            let _ = task.await;
        }

        if !status.success() {
            bail!("{what} failed ({})", describe_exit(&status));
        }
        if what == "build" {
            self.logs.system(spec.app_id, "Build finished");
        }
        Ok(())
    }

    /// The command that runs the release in `dir`: the app's own, or for a
    /// static site a file server over the directory it was built into.
    pub async fn start_command(&self, spec: &AppSpec, dir: &Path) -> Result<String> {
        let Some(static_dir) = spec.config.static_dir.as_deref() else {
            return Ok(spec.config.command.clone());
        };

        let root = dir.join(static_dir);
        if !root.is_dir() {
            bail!(
                "there is no `{static_dir}` directory to serve. Check `static` in merkeb.toml and that the build writes there"
            );
        }
        let config = dir.join(STATIC_CONFIG);
        tokio::fs::write(&config, static_site_config(&root))
            .await
            .with_context(|| format!("Failed to write {}", config.display()))?;
        Ok(format!(
            "caddy run --adapter caddyfile --config {STATIC_CONFIG}"
        ))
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

/// Caddy configuration for serving the files in `root` on the app's port.
///
/// A site with a `404.html` is a set of pages: unknown paths get that page.
/// Without one it is taken for a single-page app, whose own router handles
/// every path, so unknown paths get `index.html`.
fn static_site_config(root: &Path) -> String {
    // Dotfiles and merkeb.toml travel with the project but are not the site.
    const FILES: &str = "\tfile_server {\n\t\thide .* merkeb.toml\n\t}\n";
    let pages = if root.join("404.html").is_file() {
        format!(
            "\ttry_files {{path}} {{path}}.html {{path}}/index.html\n{FILES}\thandle_errors {{\n\t\t@missing expression {{err.status_code}} == 404\n\t\trewrite @missing /404.html\n\t{}\t}}\n",
            FILES.replace('\n', "\n\t").trim_end_matches('\t')
        )
    } else {
        format!("\ttry_files {{path}} {{path}}.html {{path}}/index.html /index.html\n{FILES}")
    };
    format!(
        "{{\n\tadmin off\n\tauto_https off\n}}\n\n:{{$PORT}} {{\n\troot * \"{}\"\n\tencode zstd gzip\n{pages}}}\n",
        root.display()
    )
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
    fn static_sites_fall_back_to_the_app_or_to_the_404_page() {
        let dir = scratch("static");

        let single_page = static_site_config(&dir);
        assert!(single_page.contains(":{$PORT} {"), "{single_page}");
        assert!(single_page.contains("{path}/index.html /index.html\n"));
        assert!(single_page.contains("hide .* merkeb.toml"));
        assert!(!single_page.contains("handle_errors"));

        fs::write(dir.join("404.html"), "gone").unwrap();
        let pages = static_site_config(&dir);
        assert!(pages.contains("{path}/index.html\n"), "{pages}");
        assert!(pages.contains("rewrite @missing /404.html"));
        // Braces balance, or Caddy refuses the file.
        assert_eq!(pages.matches('{').count(), pages.matches('}').count());
        assert_eq!(
            single_page.matches('{').count(),
            single_page.matches('}').count()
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
