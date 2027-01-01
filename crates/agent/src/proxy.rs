//! Keeps Caddy's configuration in step with the domains of the apps on this
//! server. Caddy terminates HTTPS, obtaining certificates by itself, and
//! forwards each domain to the port of its app.

use shared::{AppSpec, DesiredState, Mesh};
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
    /// What this server proves itself to the others with, as last stored.
    trusted: Mutex<Option<Mesh>>,
    /// Where the agent takes connections for databases here, while
    /// other servers reach any.
    door: Mutex<Option<u16>>,
    /// Whether this Caddy can keep such connections over a change of
    /// its configuration.
    lasting: bool,
}

/// The files a server proves itself to the others with, where Caddy
/// reads them.
#[derive(Debug, Clone, PartialEq)]
pub struct MeshFiles {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl MeshFiles {
    pub fn within(dir: &std::path::Path) -> Self {
        let dir = dir.join("mesh");
        Self {
            ca: dir.join("ca.pem"),
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        }
    }

    fn all_there(&self) -> bool {
        [&self.ca, &self.cert, &self.key]
            .iter()
            .all(|path| path.is_file())
    }
}

/// The Caddy configuration for the given apps. Stopped apps get no entry,
/// and neither do apps nobody can ask for: those without domains that no
/// other server sends requests to.
pub fn render(specs: &[AppSpec], routes: &HashMap<Uuid, i64>, mesh: Option<&MeshFiles>) -> String {
    // The port each app answers on right now: the one its running release
    // was started on, which during a deploy is not the one in its settings.
    let port_of = |spec: &AppSpec| {
        routes
            .get(&spec.app_id)
            .copied()
            .unwrap_or(spec.config.port)
    };
    let serves = |spec: &&AppSpec| spec.desired == DesiredState::Running && !spec.config.worker;
    // Where requests for an app go: to its port here, or, when other
    // servers run it too, to all of them in turn.
    let ways: HashMap<&str, Way> = specs
        .iter()
        .map(|spec| {
            let shared = match mesh {
                Some(mesh) if !spec.instance && !spec.peers.is_empty() && serves(&spec) => {
                    Some((spec, mesh))
                }
                _ => None,
            };
            (
                spec.name.as_str(),
                Way {
                    port: port_of(spec),
                    // Nothing has answered here yet, or it was stopped:
                    // the others take the requests alone meanwhile.
                    here: routes.contains_key(&spec.app_id),
                    shared,
                },
            )
        })
        .collect();

    let mut sites: Vec<(&str, String)> = Vec::new();
    for spec in specs.iter().filter(serves) {
        let way = &ways[spec.name.as_str()];
        if !spec.instance && !spec.domains.is_empty() {
            sites.push((spec.name.as_str(), site(spec, way, &ways)));
        }
        // What the first server asks for, here and on the others, under
        // the app's name between servers.
        if let Some(mesh) = mesh
            && (spec.instance || (way.shared.is_some() && way.here))
        {
            sites.push((spec.name.as_str(), inner_site(spec, way.port, mesh)));
        }
    }
    sites.sort();

    let mut config =
        String::from("# Written by merkeb-agent. Do not edit: changes are overwritten.\n");
    for (_, site) in sites {
        config.push('\n');
        config.push_str(&site);
    }
    config
}

/// How one app is reached from this server.
struct Way<'a> {
    port: i64,
    /// Whether a release of the app answers on this server.
    here: bool,
    /// Set when other servers run the app as well.
    shared: Option<(&'a AppSpec, &'a MeshFiles)>,
}

impl Way<'_> {
    /// The `reverse_proxy` of the app, each line starting with `indent`.
    fn forward(&self, indent: &str) -> String {
        let Some((spec, mesh)) = &self.shared else {
            return format!("{indent}reverse_proxy 127.0.0.1:{}\n", self.port);
        };
        let inner = shared::inner_host(spec.app_id);
        // This server first, through its own site for the app, so that
        // every one is asked the same way.
        let mut to: Vec<String> = Vec::new();
        if self.here {
            to.push("https://127.0.0.1:443".to_string());
        }
        for peer in &spec.peers {
            to.push(match peer.contains(':') {
                true => format!("https://[{peer}]:443"),
                false => format!("https://{peer}:443"),
            });
        }
        let lines = [
            format!("reverse_proxy {} {{", to.join(" ")),
            // The others know the app by its name between servers; the
            // name it was asked for under travels beside it.
            format!("\theader_up Host {inner}"),
            "\theader_up X-Merkeb-Host {http.request.hostport}".to_string(),
            "\tlb_policy round_robin".to_string(),
            // A server that does not answer is passed over at once, and
            // left alone for a while.
            "\tlb_try_duration 5s".to_string(),
            "\tlb_try_interval 250ms".to_string(),
            "\tfail_duration 10s".to_string(),
            // So is one whose app does not answer its own proxy.
            "\tunhealthy_status 502".to_string(),
            "\ttransport http {".to_string(),
            format!("\t\ttls_server_name {inner}"),
            format!(
                "\t\ttls_client_auth {} {}",
                mesh.cert.display(),
                mesh.key.display()
            ),
            format!("\t\ttls_trusted_ca_certs {}", mesh.ca.display()),
            "\t}".to_string(),
            "}".to_string(),
        ];
        lines
            .iter()
            .map(|line| format!("{indent}{line}\n"))
            .collect()
    }
}

/// The site another server asks for an app under. It answers only one
/// that shows a certificate of this merkeb, so what such a one says about
/// who asked first is believed.
fn inner_site(spec: &AppSpec, port: i64, mesh: &MeshFiles) -> String {
    format!(
        "# {name}, as the app's servers ask each other for it\n\
         https://{inner} {{\n\
         \ttls {cert} {key} {{\n\
         \t\tclient_auth {{\n\
         \t\t\tmode require_and_verify\n\
         \t\t\ttrusted_ca_cert_file {ca}\n\
         \t\t}}\n\
         \t}}\n\
         \treverse_proxy 127.0.0.1:{port} {{\n\
         \t\theader_up Host {{http.request.header.X-Merkeb-Host}}\n\
         \t\theader_up -X-Merkeb-Host\n\
         \t\ttrusted_proxies 0.0.0.0/0 ::/0\n\
         \t}}\n\
         }}\n",
        name = spec.name,
        inner = shared::inner_host(spec.app_id),
        cert = mesh.cert.display(),
        key = mesh.key.display(),
        ca = mesh.ca.display(),
    )
}

/// Where the other servers of an app reach the databases on this one:
/// who shows a certificate of the authority is handed to the agent, which
/// joins the connection to the database it asks for.
fn door_site(mesh: &MeshFiles, door: u16, lasting: bool) -> String {
    // A connection to a database is held open for hours. Caddy ends such
    // ones when its configuration changes, which is at every deploy on
    // this server, unless it is told to let them be.
    let keep = match lasting {
        true => " {\n\t\tstream_close_delay 8760h\n\t}",
        false => "",
    };
    format!(
        "# databases here, as the other servers of their apps reach them\n\
         https://{host} {{\n\
         \ttls {cert} {key} {{\n\
         \t\tclient_auth {{\n\
         \t\t\tmode require_and_verify\n\
         \t\t\ttrusted_ca_cert_file {ca}\n\
         \t\t}}\n\
         \t}}\n\
         \treverse_proxy 127.0.0.1:{door}{keep}\n\
         }}\n",
        host = shared::DOOR_HOST,
        cert = mesh.cert.display(),
        key = mesh.key.display(),
        ca = mesh.ca.display(),
    )
}

/// What `caddy version` says on this machine, if Caddy is here.
fn installed_caddy() -> Option<String> {
    let output = std::process::Command::new("caddy")
        .arg("version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Whether a Caddy that calls itself `version` knows how to leave open
/// connections alone when its configuration changes: from 2.7 on.
fn keeps_connections(version: Option<&str>) -> bool {
    let Some(version) = version else { return false };
    let mut numbers = version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .map(|number| number.parse::<u32>().ok());
    match (numbers.next().flatten(), numbers.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= (2, 7),
        _ => false,
    }
}

/// The site block of one app: its domains go to the app, except the paths
/// other apps are mounted under, which go to those.
fn site(spec: &AppSpec, way: &Way, ways: &HashMap<&str, Way>) -> String {
    let domains = spec.domains.join(", ");
    if spec.mounts.is_empty() {
        return format!("# {}\n{domains} {{\n{}}}\n", spec.name, way.forward("\t"));
    }

    let mut site = format!("# {}\n{domains} {{\n", spec.name);
    for (number, mount) in spec.mounts.iter().enumerate() {
        // Both `/api` itself and everything below it.
        let strip = if mount.strip {
            format!("\t\turi strip_prefix {}\n", mount.path)
        } else {
            String::new()
        };
        let forward = match ways.get(mount.app.as_str()) {
            Some(way) => way.forward("\t\t"),
            None => format!("\t\treverse_proxy 127.0.0.1:{}\n", mount.port),
        };
        site.push_str(&format!(
            "\t# {}\n\t@mount{number} path {} {}/*\n\thandle @mount{number} {{\n{strip}{forward}\t}}\n",
            mount.app, mount.path, mount.path,
        ));
    }
    site.push_str(&format!("\thandle {{\n{}\t}}\n}}\n", way.forward("\t\t")));
    site
}

impl Proxy {
    pub fn new(dir: PathBuf, reload: Option<String>) -> Self {
        Self {
            dir,
            reload: reload.unwrap_or_else(|| DEFAULT_RELOAD.to_string()),
            applied: Mutex::new(None),
            refused: Mutex::new(None),
            trusted: Mutex::new(None),
            door: Mutex::new(None),
            lasting: keeps_connections(installed_caddy().as_deref()),
        }
    }

    /// Say where the agent takes connections for databases here, or that
    /// no other server reaches any.
    pub fn open(&self, door: Option<u16>) {
        *self.door.lock().unwrap() = door;
    }

    /// Keep what this server proves itself to the others with where
    /// Caddy reads it. The files stay when the control server cannot be
    /// asked, so an app on several servers survives a restart without it.
    pub fn trust(&self, mesh: Option<&Mesh>) -> Result<(), String> {
        let Some(mesh) = mesh else { return Ok(()) };
        if self.trusted.lock().unwrap().as_ref() == Some(mesh) {
            return Ok(());
        }
        let files = MeshFiles::within(&self.dir);
        let dir = files.ca.parent().unwrap_or(&self.dir).to_path_buf();
        std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
        let owner = caddy_user();
        for (path, content) in [
            (&files.ca, &mesh.ca),
            (&files.cert, &mesh.cert),
            (&files.key, &mesh.key),
        ] {
            // The key is for the proxy and nobody else on this machine:
            // an app that could read it could pass for a server.
            crate::sandbox::write_private(path, content.as_bytes())
                .map_err(|e| format!("write {}: {e}", path.display()))?;
            give(path, owner)?;
        }
        give(&dir, owner)?;
        *self.trusted.lock().unwrap() = Some(mesh.clone());
        Ok(())
    }

    fn mesh(&self) -> Option<MeshFiles> {
        let files = MeshFiles::within(&self.dir);
        files.all_there().then_some(files)
    }

    /// Write the configuration and reload Caddy when anything changed.
    /// Returns what went wrong when Caddy did not take it; the file on disk
    /// is then put back to the last one Caddy accepted, so a later restart
    /// of Caddy still finds a configuration that works.
    pub async fn apply(&self, specs: &[AppSpec], routes: &HashMap<Uuid, i64>) -> Option<String> {
        let mesh = self.mesh();
        let mut config = render(specs, routes, mesh.as_ref());
        if let (Some(mesh), Some(door)) = (&mesh, *self.door.lock().unwrap()) {
            config.push_str(&door_site(mesh, door, self.lasting));
        }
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

/// The user Caddy runs as, where it has one of its own.
#[cfg(unix)]
fn caddy_user() -> Option<(u32, u32)> {
    let users = std::fs::read_to_string("/etc/passwd").ok()?;
    users.lines().find_map(|line| {
        let mut fields = line.split(':');
        (fields.next()? == "caddy").then_some(())?;
        fields.next()?;
        Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
    })
}
#[cfg(not(unix))]
fn caddy_user() -> Option<(u32, u32)> {
    None
}

/// Hand a file to the user Caddy runs as. Where Caddy has no user of its
/// own it runs as the one this agent does, and the file is right as it is.
#[cfg(unix)]
fn give(path: &std::path::Path, owner: Option<(u32, u32)>) -> Result<(), String> {
    let Some((user, group)) = owner else {
        return Ok(());
    };
    // Not a failure when this agent is not root: it was started by hand,
    // and so was the Caddy beside it.
    match std::os::unix::fs::chown(path, Some(user), Some(group)) {
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => {
            Err(format!("give {} to the proxy: {e}", path.display()))
        }
        _ => Ok(()),
    }
}
#[cfg(not(unix))]
fn give(_path: &std::path::Path, _owner: Option<(u32, u32)>) -> Result<(), String> {
    Ok(())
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
            instance: false,
            peers: Vec::new(),
            spread: false,
            registries: Vec::new(),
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
        let config = render(&[web], &none(), None);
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
        let config = render(&[web], &none(), None);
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
        let config = render(&[web, api], &routes, None);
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

    fn mesh() -> MeshFiles {
        MeshFiles {
            ca: PathBuf::from("/m/ca.pem"),
            cert: PathBuf::from("/m/cert.pem"),
            key: PathBuf::from("/m/key.pem"),
        }
    }

    #[test]
    fn the_first_server_of_an_app_shares_its_requests_out() {
        let mut web = spec("web", 3000, &["example.com"], DesiredState::Running);
        web.spread = true;
        let inner = shared::inner_host(web.app_id);

        // Nobody else up: as an app on one server.
        let alone = render(std::slice::from_ref(&web), &none(), Some(&mesh()));
        assert_eq!(
            alone,
            render(std::slice::from_ref(&web), &none(), None),
            "{alone}"
        );
        assert!(alone.contains("example.com {\n\treverse_proxy 127.0.0.1:3000\n}"));

        web.peers = vec!["10.0.0.7".to_string(), "2001:db8::7".to_string()];
        // Before anything answers here, the others take the requests.
        let early = render(std::slice::from_ref(&web), &none(), Some(&mesh()));
        assert!(
            early.contains(
                "example.com {\n\treverse_proxy https://10.0.0.7:443 https://[2001:db8::7]:443 {\n"
            ),
            "{early}"
        );
        assert!(!early.contains(&format!("https://{inner} {{")), "{early}");
        let live = HashMap::from([(web.app_id, 3000)]);
        let config = render(std::slice::from_ref(&web), &live, Some(&mesh()));
        // Itself and the others, each asked the same way.
        assert!(
            config.contains(
                "example.com {\n\treverse_proxy https://127.0.0.1:443 https://10.0.0.7:443 https://[2001:db8::7]:443 {\n"
            ),
            "{config}"
        );
        for line in [
            format!("\t\theader_up Host {inner}\n"),
            "\t\theader_up X-Merkeb-Host {http.request.hostport}\n".to_string(),
            "\t\tlb_policy round_robin\n".to_string(),
            "\t\tunhealthy_status 502\n".to_string(),
            format!("\t\t\ttls_server_name {inner}\n"),
            "\t\t\ttls_client_auth /m/cert.pem /m/key.pem\n".to_string(),
            "\t\t\ttls_trusted_ca_certs /m/ca.pem\n".to_string(),
        ] {
            assert!(
                config.contains(&line),
                "{line:?} is missing from:\n{config}"
            );
        }
        // And its own site for what it asks itself, which goes to the app.
        assert!(
            config.contains(&format!(
                "https://{inner} {{\n\ttls /m/cert.pem /m/key.pem {{\n\t\tclient_auth {{\n\t\t\tmode require_and_verify\n\t\t\ttrusted_ca_cert_file /m/ca.pem\n\t\t}}\n\t}}\n\treverse_proxy 127.0.0.1:3000 {{\n\t\theader_up Host {{http.request.header.X-Merkeb-Host}}\n\t\theader_up -X-Merkeb-Host\n\t\ttrusted_proxies 0.0.0.0/0 ::/0\n\t}}\n}}\n"
            )),
            "{config}"
        );
        // Braces pair up: Caddy is given something it can read.
        assert_eq!(config.matches('{').count(), config.matches('}').count());

        // Without the files to prove itself with, it keeps to itself.
        let unproven = render(std::slice::from_ref(&web), &none(), None);
        assert!(
            unproven.contains("\treverse_proxy 127.0.0.1:3000\n"),
            "{unproven}"
        );
        assert!(!unproven.contains("merkeb.internal"), "{unproven}");

        // Stopped, it has no site of either kind.
        web.desired = DesiredState::Stopped;
        let stopped = render(&[web], &none(), Some(&mesh()));
        assert!(!stopped.contains("example.com") && !stopped.contains("merkeb.internal"));
    }

    #[test]
    fn another_server_of_an_app_answers_only_its_first() {
        let mut web = spec("web", 3000, &[], DesiredState::Running);
        web.instance = true;
        web.spread = true;
        let inner = shared::inner_host(web.app_id);
        let routes = HashMap::from([(web.app_id, 20004)]);

        let config = render(std::slice::from_ref(&web), &routes, Some(&mesh()));
        assert!(
            config.contains(&format!("https://{inner} {{\n")),
            "{config}"
        );
        assert!(config.contains("mode require_and_verify"), "{config}");
        // On the port the release that runs was started on.
        assert!(
            config.contains("\treverse_proxy 127.0.0.1:20004 {\n"),
            "{config}"
        );
        assert_eq!(config.matches("reverse_proxy").count(), 1, "{config}");

        // Nothing to prove itself with yet: nothing is opened.
        assert!(!render(std::slice::from_ref(&web), &routes, None).contains("reverse_proxy"));
        // A worker takes no requests on any server.
        web.config.worker = true;
        assert!(!render(&[web], &routes, Some(&mesh())).contains("reverse_proxy"));
    }

    #[test]
    fn an_app_mounted_under_another_is_shared_out_too() {
        let mut web = spec("web", 3000, &["example.com"], DesiredState::Running);
        let mut api = spec("api", 4000, &[], DesiredState::Running);
        api.spread = true;
        api.peers = vec!["10.0.0.7".to_string()];
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip: false,
        }];
        let inner = shared::inner_host(api.app_id);
        let live = HashMap::from([(api.app_id, 4000)]);
        let config = render(&[web, api], &live, Some(&mesh()));
        assert!(
            config.contains(
                "\thandle @mount0 {\n\t\treverse_proxy https://127.0.0.1:443 https://10.0.0.7:443 {\n"
            ),
            "{config}"
        );
        assert!(
            config.contains(&format!("\t\t\t\ttls_server_name {inner}\n")),
            "{config}"
        );
        // The app that is on one server is reached as before.
        assert!(
            config.contains("\thandle {\n\t\treverse_proxy 127.0.0.1:3000\n\t}"),
            "{config}"
        );
        assert!(config.contains(&format!("https://{inner} {{")), "{config}");
        assert_eq!(config.matches('{').count(), config.matches('}').count());
    }

    #[test]
    fn databases_here_are_reached_through_the_agent_by_servers_alone() {
        let old = door_site(&mesh(), 40123, false);
        assert_eq!(
            old,
            "# databases here, as the other servers of their apps reach them\n\
             https://door.merkeb.internal {\n\
             \ttls /m/cert.pem /m/key.pem {\n\
             \t\tclient_auth {\n\
             \t\t\tmode require_and_verify\n\
             \t\t\ttrusted_ca_cert_file /m/ca.pem\n\
             \t\t}\n\
             \t}\n\
             \treverse_proxy 127.0.0.1:40123\n\
             }\n"
        );
        // A Caddy that can is told to leave open connections alone.
        let new = door_site(&mesh(), 40123, true);
        assert!(
            new.contains("\treverse_proxy 127.0.0.1:40123 {\n\t\tstream_close_delay 8760h\n\t}\n"),
            "{new}"
        );
        assert!(keeps_connections(Some("v2.7.0 h1:abc=")));
        assert!(keeps_connections(Some("v2.11.9 h1:abc=")));
        assert!(keeps_connections(Some("2.10.0")));
        assert!(keeps_connections(Some("v3.0.0")));
        assert!(!keeps_connections(Some("2.6.2")));
        assert!(!keeps_connections(Some("v2.6.4 h1:abc=")));
        assert!(!keeps_connections(Some("unknown")));
        assert!(!keeps_connections(None));
    }

    #[cfg(unix)]
    #[test]
    fn what_a_server_proves_itself_with_is_kept_for_the_proxy_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("merkeb-mesh-{}", Uuid::new_v4()));
        let proxy = Proxy::new(dir.clone(), Some("true".to_string()));
        assert_eq!(proxy.mesh(), None);
        proxy.trust(None).unwrap();
        assert_eq!(proxy.mesh(), None);
        let given = Mesh {
            ca: "ca".to_string(),
            cert: "cert".to_string(),
            key: "key".to_string(),
        };
        proxy.trust(Some(&given)).unwrap();
        let files = proxy.mesh().expect("the files are there");
        assert_eq!(std::fs::read_to_string(&files.key).unwrap(), "key");
        assert_eq!(std::fs::read_to_string(&files.ca).unwrap(), "ca");
        let mode = std::fs::metadata(&files.key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // They outlast the agent: one started again finds them.
        assert_eq!(Proxy::new(dir.clone(), None).mesh(), Some(files));
        // Caddy does not take them for configuration.
        assert!(std::fs::read_dir(&dir).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|e| e != "caddy")
        }));
        std::fs::remove_dir_all(dir).unwrap();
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
            None,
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
