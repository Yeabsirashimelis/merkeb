//! Keeps Caddy's configuration in step with the domains of the apps on this
//! server. Caddy terminates HTTPS, obtaining certificates by itself, and
//! forwards each domain to the port of its app.

use shared::{AppSpec, DesiredState};
use std::path::PathBuf;
use std::sync::Mutex;

/// Default command that makes Caddy load the configuration again. It talks to
/// Caddy's local admin endpoint, so it needs no special privileges.
pub const DEFAULT_RELOAD: &str = "caddy reload --config /etc/caddy/Caddyfile";

pub struct Proxy {
    /// Directory the main Caddyfile imports `*.caddy` files from.
    dir: PathBuf,
    reload: String,
    /// What was last applied successfully.
    applied: Mutex<Option<String>>,
}

/// The Caddy configuration for the given apps. Stopped apps and apps without
/// domains get no entry.
pub fn render(specs: &[AppSpec]) -> String {
    let mut sites: Vec<(&str, String)> = specs
        .iter()
        .filter(|spec| spec.desired == DesiredState::Running && !spec.domains.is_empty())
        .map(|spec| (spec.name.as_str(), site(spec)))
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
fn site(spec: &AppSpec) -> String {
    let domains = spec.domains.join(", ");
    let port = spec.config.port;
    if spec.mounts.is_empty() {
        return format!(
            "# {}\n{domains} {{\n\treverse_proxy 127.0.0.1:{port}\n}}\n",
            spec.name
        );
    }

    let mut site = format!("# {}\n{domains} {{\n", spec.name);
    for (number, mount) in spec.mounts.iter().enumerate() {
        // Both `/api` itself and everything below it.
        site.push_str(&format!(
            "\t# {}\n\t@mount{number} path {} {}/*\n\thandle @mount{number} {{\n\t\treverse_proxy 127.0.0.1:{}\n\t}}\n",
            mount.app, mount.path, mount.path, mount.port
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
        }
    }

    /// Write the configuration and reload Caddy when anything changed. A
    /// failure is retried the next time the server sends the app list.
    pub async fn apply(&self, specs: &[AppSpec]) {
        let config = render(specs);
        if self.applied.lock().unwrap().as_deref() == Some(config.as_str()) {
            return;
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
            }
            Err(e) => eprintln!("Could not update the proxy: {e}"),
        }
    }

    async fn write_and_reload(&self, config: &str) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| format!("create {}: {e}", self.dir.display()))?;
        let path = self.dir.join("apps.caddy");
        tokio::fs::write(&path, config)
            .await
            .map_err(|e| format!("write {}: {e}", path.display()))?;

        let mut command = crate::process::shell_command(&self.reload);
        let output = command
            .output()
            .await
            .map_err(|e| format!("run `{}`: {e}", self.reload))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr
                .lines()
                .last()
                .unwrap_or("no output")
                .trim()
                .to_string();
            Err(format!("`{}` failed: {last}", self.reload))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::ReleaseConfig;
    use std::collections::BTreeMap;
    use uuid::Uuid;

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
                build: None,
                port,
                env: BTreeMap::new(),
                health_path: None,
                stop_timeout: None,
                runtime: None,
                release_command: None,
                static_dir: None,
            },
            domains: domains.iter().map(|d| d.to_string()).collect(),
            mounts: Vec::new(),
        }
    }

    #[test]
    fn mounted_apps_answer_under_their_path() {
        let mut web = spec("web", 3000, &["shop.example.com"], DesiredState::Running);
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
        }];
        let config = render(&[web]);
        assert!(
            config.contains(
                "shop.example.com {\n\t# api\n\t@mount0 path /api /api/*\n\thandle @mount0 {\n\t\treverse_proxy 127.0.0.1:4000\n\t}\n\thandle {\n\t\treverse_proxy 127.0.0.1:3000\n\t}\n}\n"
            ),
            "{config}"
        );
    }

    #[test]
    fn renders_one_site_per_running_app_with_domains() {
        let config = render(&[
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
        ]);

        assert!(
            config.contains("example.com, www.example.com {\n\treverse_proxy 127.0.0.1:3000\n}")
        );
        assert!(config.contains("api.example.com {\n\treverse_proxy 127.0.0.1:4000\n}"));
        assert!(!config.contains("5000"));
        assert!(!config.contains("paused.example.com"));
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
        proxy.apply(&apps).await;
        proxy.apply(&apps).await;
        assert_eq!(reloads(), 1);
        let written = std::fs::read_to_string(dir.join("caddy").join("apps.caddy")).unwrap();
        assert!(written.contains("example.com {"));

        proxy.apply(&[]).await;
        assert_eq!(reloads(), 2);
        let written = std::fs::read_to_string(dir.join("caddy").join("apps.caddy")).unwrap();
        assert!(!written.contains("example.com"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn a_failed_reload_is_tried_again() {
        let dir = std::env::temp_dir().join(format!("merkeb-agent-proxy-{}", Uuid::new_v4()));
        let proxy = Proxy::new(dir.clone(), Some("exit 3".to_string()));
        proxy.apply(&[]).await;
        assert!(proxy.applied.lock().unwrap().is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
