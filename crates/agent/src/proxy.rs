//! Keeps Caddy's configuration in step with the domains of the apps on this
//! server. Caddy terminates HTTPS, obtaining certificates by itself, and
//! forwards each domain to the port of its app.

use shared::{AppSpec, DesiredState};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Longest a reload of Caddy may take.
const RELOAD_LIMIT: Duration = Duration::from_secs(30);
/// A configuration Caddy refused is not offered again sooner than this.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// Default command that makes Caddy load the configuration again. It talks to
/// Caddy's local admin endpoint, so it needs no special privileges.
pub const DEFAULT_RELOAD: &str = "caddy reload --config /etc/caddy/Caddyfile";

pub struct Proxy {
    /// Directory the main Caddyfile imports `*.caddy` files from.
    dir: PathBuf,
    reload: String,
    /// What was last applied successfully.
    applied: Mutex<Option<String>>,
    /// What Caddy last refused, and when.
    refused: Mutex<Option<(String, Instant)>>,
}

/// The Caddy configuration for the given apps. Stopped apps and apps without
/// domains get no entry.
pub fn render(specs: &[AppSpec], routes: &HashMap<Uuid, i64>) -> String {
    // The port each app answers on right now: the one its running release
    // was started on, which during a deploy is not the one in its settings.
    let port_of = |spec: &AppSpec| {
        routes
            .get(&spec.app_id)
            .copied()
            .unwrap_or(spec.config.port)
    };
    let by_name: HashMap<&str, i64> = specs
        .iter()
        .map(|spec| (spec.name.as_str(), port_of(spec)))
        .collect();
    let mut sites: Vec<(&str, String)> = specs
        .iter()
        .filter(|spec| {
            spec.desired == DesiredState::Running && !spec.domains.is_empty() && !spec.config.worker
        })
        .map(|spec| (spec.name.as_str(), site(spec, port_of(spec), &by_name)))
        .collect();
    sites.sort();

    let mut config =
        String::from("# Written by merkeb-agent. Do not edit: changes are overwritten.\n");
    for (_, site) in sites {
        config.push('\n');
        config.push_str(&site);
    }
    config
}

/// The site block of one app: its domains go to its port, except the paths
/// other apps are mounted under, which go to theirs.
fn site(spec: &AppSpec, port: i64, ports: &HashMap<&str, i64>) -> String {
    let domains = spec.domains.join(", ");
    if spec.mounts.is_empty() {
        return format!(
            "# {}\n{domains} {{\n\treverse_proxy 127.0.0.1:{port}\n}}\n",
            spec.name
        );
    }

    let mut site = format!("# {}\n{domains} {{\n", spec.name);
    for (number, mount) in spec.mounts.iter().enumerate() {
        // Both `/api` itself and everything below it.
        let strip = if mount.strip {
            format!("\t\turi strip_prefix {}\n", mount.path)
        } else {
            String::new()
        };
        site.push_str(&format!(
            "\t# {}\n\t@mount{number} path {} {}/*\n\thandle @mount{number} {{\n{strip}\t\treverse_proxy 127.0.0.1:{}\n\t}}\n",
            mount.app,
            mount.path,
            mount.path,
            ports.get(mount.app.as_str()).copied().unwrap_or(mount.port)
        ));
    }
    site.push_str(&format!(
        "\thandle {{\n\t\treverse_proxy 127.0.0.1:{port}\n\t}}\n}}\n"
    ));
    site
}

impl Proxy {
    pub fn new(dir: PathBuf, reload: Option<String>) -> Self {
        Self {
            dir,
            reload: reload.unwrap_or_else(|| DEFAULT_RELOAD.to_string()),
            applied: Mutex::new(None),
            refused: Mutex::new(None),
        }
    }

    /// Write the configuration and reload Caddy when anything changed.
    /// Returns what went wrong when Caddy did not take it; the file on disk
    /// is then put back to the last one Caddy accepted, so a later restart
    /// of Caddy still finds a configuration that works.
    pub async fn apply(&self, specs: &[AppSpec], routes: &HashMap<Uuid, i64>) -> Option<String> {
        let config = render(specs, routes);
        if self.applied.lock().unwrap().as_deref() == Some(config.as_str()) {
            return None;
        }
        if let Some((refused, at)) = &*self.refused.lock().unwrap()
            && *refused == config
            && at.elapsed() < RETRY_AFTER
        {
            return None;
        }
        match self.write_and_reload(&config).await {
            Ok(()) => {
                let sites = specs
                    .iter()
                    .filter(|s| s.desired == DesiredState::Running)
                    .map(|s| s.domains.len())
                    .sum::<usize>();
                println!("Proxy updated: {sites} domain(s)");
                *self.applied.lock().unwrap() = Some(config);
                *self.refused.lock().unwrap() = None;
                None
            }
            Err(e) => {
                eprintln!("Could not update the proxy: {e}");
                let first = self
                    .refused
                    .lock()
                    .unwrap()
                    .replace((config.clone(), Instant::now()))
                    .is_none_or(|(before, _)| before != config);
                // Said once per configuration, not on every try.
                first.then_some(e)
            }
        }
    }

    async fn write_and_reload(&self, config: &str) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| format!("create {}: {e}", self.dir.display()))?;
        let path = self.dir.join("apps.caddy");
        let before = tokio::fs::read_to_string(&path).await.ok();
        self.replace(&path, config).await?;

        let mut command = crate::process::shell_command(&self.reload);
        command.kill_on_drop(true);
        let failure = match tokio::time::timeout(RELOAD_LIMIT, command.output()).await {
            Ok(Ok(output)) if output.status.success() => return Ok(()),
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let last = stderr
                    .lines()
                    .last()
                    .unwrap_or("no output")
                    .trim()
                    .to_string();
                format!("`{}` failed: {last}", self.reload)
            }
            Ok(Err(e)) => format!("run `{}`: {e}", self.reload),
            Err(_) => format!(
                "`{}` did not finish within {} seconds",
                self.reload,
                RELOAD_LIMIT.as_secs()
            ),
        };
        // Leave the last configuration Caddy accepted on disk: a restart
        // of Caddy must not trip over the one it just refused.
        let restored = match before {
            Some(before) => self.replace(&path, &before).await,
            None => tokio::fs::remove_file(&path)
                .await
                .map_err(|e| e.to_string()),
        };
        if let Err(e) = restored {
            eprintln!("Could not put the proxy configuration back: {e}");
        }
        Err(failure)
    }

    /// Replace the file in one step: Caddy never reads half of it.
    async fn replace(&self, path: &std::path::Path, config: &str) -> Result<(), String> {
        // Not `*.caddy`, so Caddy does not import the unfinished file.
        let partial = self.dir.join("apps.caddy.partial");
        tokio::fs::write(&partial, config)
            .await
            .map_err(|e| format!("write {}: {e}", partial.display()))?;
        tokio::fs::rename(&partial, path)
            .await
            .map_err(|e| format!("write {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::ReleaseConfig;

    fn spec(name: &str, port: i64, domains: &[&str], desired: DesiredState) -> AppSpec {
        AppSpec {
            app_id: Uuid::new_v4(),
            name: name.to_string(),
            generation: 1,
            desired,
            release_id: Uuid::new_v4(),
            release_version: 1,
            config: ReleaseConfig {
                command: "run".to_string(),
                port,
                ..ReleaseConfig::default()
            },
            domains: domains.iter().map(|d| d.to_string()).collect(),
            mounts: Vec::new(),
            released: false,
            backup_first: None,
            more_backups_first: Vec::new(),
        }
    }

    fn none() -> HashMap<Uuid, i64> {
        HashMap::new()
    }

    #[test]
    fn mounted_apps_answer_under_their_path() {
        let mut web = spec("web", 3000, &["shop.example.com"], DesiredState::Running);
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip: false,
        }];
        let config = render(&[web], &none());
        assert!(
            config.contains(
                "shop.example.com {\n\t# api\n\t@mount0 path /api /api/*\n\thandle @mount0 {\n\t\treverse_proxy 127.0.0.1:4000\n\t}\n\thandle {\n\t\treverse_proxy 127.0.0.1:3000\n\t}\n}\n"
            ),
            "{config}"
        );
    }

    #[test]
    fn a_mount_can_drop_its_path_from_requests() {
        let mut web = spec("web", 3000, &["shop.example.com"], DesiredState::Running);
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip: true,
        }];
        let config = render(&[web], &none());
        assert!(
            config.contains(
                "\thandle @mount0 {\n\t\turi strip_prefix /api\n\t\treverse_proxy 127.0.0.1:4000\n\t}\n"
            ),
            "{config}"
        );
    }

    #[test]
    fn traffic_follows_the_port_a_release_was_started_on() {
        let mut web = spec("web", 3000, &["shop.example.com"], DesiredState::Running);
        let api = spec("api", 4000, &[], DesiredState::Running);
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip: false,
        }];
        // Both were deployed again and now answer on spare ports.
        let routes = HashMap::from([(web.app_id, 20_001), (api.app_id, 20_002)]);
        let config = render(&[web, api], &routes);
        assert!(
            config.contains("handle @mount0 {\n\t\treverse_proxy 127.0.0.1:20002"),
            "{config}"
        );
        assert!(
            config.contains("handle {\n\t\treverse_proxy 127.0.0.1:20001"),
            "{config}"
        );
        assert!(
            !config.contains(":3000") && !config.contains(":4000"),
            "{config}"
        );
    }

    #[test]
    fn renders_one_site_per_running_app_with_domains() {
        let mut worker = spec(
            "worker",
            7000,
            &["worker.example.com"],
            DesiredState::Running,
        );
        worker.config.worker = true;
        let config = render(
            &[
                spec(
                    "web",
                    3000,
                    &["example.com", "www.example.com"],
                    DesiredState::Running,
                ),
                spec("api", 4000, &["api.example.com"], DesiredState::Running),
                spec("internal", 5000, &[], DesiredState::Running),
                spec(
                    "paused",
                    6000,
                    &["paused.example.com"],
                    DesiredState::Stopped,
                ),
                worker,
            ],
            &none(),
        );

        assert!(
            config.contains("example.com, www.example.com {\n\treverse_proxy 127.0.0.1:3000\n}")
        );
        assert!(config.contains("api.example.com {\n\treverse_proxy 127.0.0.1:4000\n}"));
        assert!(!config.contains("5000"));
        assert!(!config.contains("paused.example.com"));
        // A worker answers no requests.
        assert!(!config.contains("worker.example.com"));
        // Sorted by app name, so the file only changes when the content does.
        assert!(config.find("# api").unwrap() < config.find("# web").unwrap());
    }

    #[tokio::test]
    async fn writes_the_file_and_reloads_only_on_change() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-proxy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let counter = dir.join("reloads");
        let reload = format!("echo x >> \"{}\"", counter.display());
        let proxy = Proxy::new(dir.join("caddy"), Some(reload));
        let reloads = || {
            std::fs::read_to_string(&counter)
                .map(|c| c.lines().count())
                .unwrap_or(0)
        };

        let apps = vec![spec("web", 3000, &["example.com"], DesiredState::Running)];
        assert!(proxy.apply(&apps, &none()).await.is_none());
        proxy.apply(&apps, &none()).await;
        assert_eq!(reloads(), 1);
        let written = std::fs::read_to_string(dir.join("caddy").join("apps.caddy")).unwrap();
        assert!(written.contains("example.com {"));

        proxy.apply(&[], &none()).await;
        assert_eq!(reloads(), 2);
        let written = std::fs::read_to_string(dir.join("caddy").join("apps.caddy")).unwrap();
        assert!(!written.contains("example.com"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_refused_configuration_does_not_stay_on_disk() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-proxy-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("apps.caddy");
        std::fs::write(&file, "the last one that worked").unwrap();
        let proxy = Proxy::new(dir.clone(), Some("exit 3".to_string()));

        let apps = vec![spec("web", 3000, &["example.com"], DesiredState::Running)];
        // Reported once, then left alone until it is worth trying again.
        assert!(proxy.apply(&apps, &none()).await.is_some());
        assert!(proxy.apply(&apps, &none()).await.is_none());
        assert!(proxy.applied.lock().unwrap().is_none());
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "the last one that worked"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
