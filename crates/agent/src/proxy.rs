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
    /// The machine of the control server, as this agent reaches it.
    control: Option<String>,
}

/// The apps with every server named by an address: the one on the
/// control server's machine is where this agent asks for its work.
fn placed(specs: &[AppSpec], control: Option<&str>) -> Vec<AppSpec> {
    let address = |given: &String| match given == shared::CONTROL_MACHINE {
        true => control.map(str::to_string),
        false => Some(given.clone()),
    };
    specs
        .iter()
        .cloned()
        .map(|mut spec| {
            spec.peers = spec.peers.iter().filter_map(address).collect();
            spec.others = spec.others.iter().filter_map(address).collect();
            spec.first = spec.first.as_ref().and_then(address);
            spec
        })
        .collect()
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
    // servers run it too, to all of them in turn. Every server of an app
    // answers for its domains, so each shares them out.
    let ways: HashMap<&str, Way> = specs
        .iter()
        .map(|spec| {
            let shared = match mesh {
                Some(mesh)
                    if !spec.peers.is_empty()
                        && serves(&spec)
                        && (!spec.instance || !spec.domains.is_empty()) =>
                {
                    Some((spec, mesh))
                }
                _ => None,
            };
            (
                spec.name.as_str(),
                Way {
                    port: port_of(spec),
                    // Nothing has answered here yet, or it was stopped, or
                    // what runs here is not what the others run: the
                    // others take the requests alone meanwhile.
                    here: routes.contains_key(&spec.app_id)
                        && (!spec.behind || spec.peers.is_empty()),
                    shared,
                },
            )
        })
        .collect();

    let mut sites: Vec<(&str, String)> = Vec::new();
    for spec in specs.iter().filter(serves) {
        let way = &ways[spec.name.as_str()];
        if !spec.domains.is_empty() {
            for block in site(spec, way, &ways, mesh) {
                sites.push((spec.name.as_str(), block));
            }
        }
        // What the other servers of the app ask this one for, under the
        // app's name between servers.
        if let Some(mesh) = mesh
            && spec.spread
            && (spec.instance
                || routes.contains_key(&spec.app_id)
                || (!spec.mounts.is_empty() && !spec.others.is_empty()))
        {
            sites.push((
                spec.name.as_str(),
                inner_site(
                    spec,
                    way.port,
                    routes.contains_key(&spec.app_id),
                    &ways,
                    mesh,
                ),
            ));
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

/// Whether a certificate authority gives certificates for a name. For
/// the others Caddy makes one of its own.
fn public_name(domain: &str) -> bool {
    let name = domain.trim_end_matches('.').to_ascii_lowercase();
    name.contains('.')
        && name.parse::<std::net::IpAddr>().is_err()
        && ![".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|ending| name.ends_with(ending))
}

/// An address of a server as it is written in the address of a request.
fn host(address: &str) -> String {
    match address.contains(':') {
        true => format!("[{address}]"),
        false => address.to_string(),
    }
}

/// Who a request was first made to, where it is forwarded from.
#[derive(Clone, Copy, PartialEq)]
enum Asked {
    /// In a site of the app's own domains: the name it came under.
    Here,
    /// In a site that another server of the app asks: the name that
    /// server says it came under.
    Elsewhere,
}

impl Asked {
    fn name(self) -> &'static str {
        match self {
            Asked::Here => "{http.request.hostport}",
            Asked::Elsewhere => "{http.request.header.X-Merkeb-Host}",
        }
    }
}

/// A `reverse_proxy` to the sites that servers ask each other for an app
/// under, each line starting with `indent`. With `policy`, the requests
/// are shared out among them.
fn between(
    indent: &str,
    to: &[String],
    app_id: Uuid,
    asked: Asked,
    shared_out: bool,
    mesh: &MeshFiles,
) -> String {
    let inner = shared::inner_host(app_id);
    let mut lines = vec![
        format!("reverse_proxy {} {{", to.join(" ")),
        // The others know the app by its name between servers; the
        // name it was asked for under travels beside it.
        format!("\theader_up Host {inner}"),
        format!("\theader_up X-Merkeb-Host {}", asked.name()),
    ];
    if asked == Asked::Elsewhere {
        // Who asked first is said by a server of this merkeb.
        lines.push("\ttrusted_proxies 0.0.0.0/0 ::/0".to_string());
    }
    if shared_out {
        lines.extend([
            "\tlb_policy round_robin".to_string(),
            // A server that does not answer is passed over at once, and
            // left alone for a while.
            "\tlb_try_duration 5s".to_string(),
            "\tlb_try_interval 250ms".to_string(),
            "\tfail_duration 10s".to_string(),
            // So is one whose app does not answer its own proxy.
            "\tunhealthy_status 502".to_string(),
        ]);
    }
    lines.extend([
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
    ]);
    lines
        .iter()
        .map(|line| format!("{indent}{line}\n"))
        .collect()
}

/// A `reverse_proxy` to a port of this server, for a request another
/// server of the app passed on.
fn to_port(indent: &str, port: i64) -> String {
    [
        format!("reverse_proxy 127.0.0.1:{port} {{"),
        "\theader_up Host {http.request.header.X-Merkeb-Host}".to_string(),
        "\theader_up -X-Merkeb-Host".to_string(),
        "\ttrusted_proxies 0.0.0.0/0 ::/0".to_string(),
        "}".to_string(),
    ]
    .iter()
    .map(|line| format!("{indent}{line}\n"))
    .collect()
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
    fn forward(&self, indent: &str, asked: Asked) -> String {
        let Some((spec, mesh)) = &self.shared else {
            return match asked {
                Asked::Here => format!("{indent}reverse_proxy 127.0.0.1:{}\n", self.port),
                Asked::Elsewhere => to_port(indent, self.port),
            };
        };
        // This server first, through its own site for the app, so that
        // every one is asked the same way.
        let mut to: Vec<String> = Vec::new();
        if self.here {
            to.push("https://127.0.0.1:443".to_string());
        }
        for peer in &spec.peers {
            to.push(format!("https://{}:443", host(peer)));
        }
        between(indent, &to, spec.app_id, asked, true, mesh)
    }
}

/// The site another server asks for an app under. It answers only one
/// that shows a certificate of this merkeb, so what such a one says about
/// who asked first is believed.
///
/// On the app's first server it also takes what is mounted under the
/// app's address: the other servers pass those paths on to here, where
/// the mounted apps run.
fn inner_site(
    spec: &AppSpec,
    port: i64,
    here: bool,
    ways: &HashMap<&str, Way>,
    mesh: &MeshFiles,
) -> String {
    let mut site = format!(
        "# {name}, as the app's servers ask each other for it\n\
         https://{inner} {{\n\
         \ttls {cert} {key} {{\n\
         \t\tclient_auth {{\n\
         \t\t\tmode require_and_verify\n\
         \t\t\ttrusted_ca_cert_file {ca}\n\
         \t\t}}\n\
         \t}}\n",
        name = spec.name,
        inner = shared::inner_host(spec.app_id),
        cert = mesh.cert.display(),
        key = mesh.key.display(),
        ca = mesh.ca.display(),
    );
    if spec.instance || spec.mounts.is_empty() {
        site.push_str(&to_port("\t", port));
        site.push_str("}\n");
        return site;
    }
    for (number, mount) in spec.mounts.iter().enumerate() {
        let strip = match mount.strip {
            true => format!("\t\turi strip_prefix {}\n", mount.path),
            false => String::new(),
        };
        let forward = match ways.get(mount.app.as_str()) {
            Some(way) => way.forward("\t\t", Asked::Elsewhere),
            None => to_port("\t\t", mount.port),
        };
        site.push_str(&format!(
            "\t# {}\n\t@mount{number} path {} {}/*\n\thandle @mount{number} {{\n{strip}{forward}\t}}\n",
            mount.app, mount.path, mount.path,
        ));
    }
    let app = match here {
        true => to_port("\t\t", port),
        // Nothing of the app itself answers here now.
        false => "\t\trespond 502\n".to_string(),
    };
    site.push_str(&format!("\thandle {{\n{app}\t}}\n}}\n"));
    site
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

/// What is written in the site of an app's domains: they go to the app,
/// except the paths other apps are mounted under, which go to those.
fn routing(
    spec: &AppSpec,
    way: &Way,
    ways: &HashMap<&str, Way>,
    mesh: Option<&MeshFiles>,
) -> String {
    if spec.mounts.is_empty() {
        return way.forward("\t", Asked::Here);
    }
    let mut lines = String::new();
    for (number, mount) in spec.mounts.iter().enumerate() {
        // Both `/api` itself and everything below it.
        let mut strip = if mount.strip {
            format!("\t\turi strip_prefix {}\n", mount.path)
        } else {
            String::new()
        };
        let local = ways
            .get(mount.app.as_str())
            .filter(|way| !spec.instance || way.here);
        let forward = match (local, spec.instance) {
            (Some(way), _) => way.forward("\t\t", Asked::Here),
            (None, false) => format!("\t\treverse_proxy 127.0.0.1:{}\n", mount.port),
            // Mounted apps run on the app's first server, and on this
            // one only when they are on it as well and answer. From
            // here the path is else passed on to the first server as it
            // came, which does with it what it does with its own.
            (None, true) => {
                strip.clear();
                match (&spec.first, mesh) {
                    (Some(first), Some(mesh)) => between(
                        "\t\t",
                        &[format!("https://{}:443", host(first))],
                        spec.app_id,
                        Asked::Here,
                        false,
                        mesh,
                    ),
                    _ => "\t\trespond 502\n".to_string(),
                }
            }
        };
        lines.push_str(&format!(
            "\t# {}\n\t@mount{number} path {} {}/*\n\thandle @mount{number} {{\n{strip}{forward}\t}}\n",
            mount.app, mount.path, mount.path,
        ));
    }
    lines.push_str(&format!(
        "\thandle {{\n{}\t}}\n",
        way.forward("\t\t", Asked::Here)
    ));
    lines
}

/// Where a certificate authority's question is passed on to: each of the
/// other servers in turn, until one knows the answer.
fn passed_on(indent: &str, others: &[String]) -> String {
    let to: Vec<String> = others
        .iter()
        .map(|other| format!("http://{}:80", host(other)))
        .collect();
    let mut lines = vec![
        format!("reverse_proxy {} {{", to.join(" ")),
        // One that is asked this way does not ask on.
        "\theader_up X-Merkeb-Proof 1".to_string(),
        // The first of them that can be reached.
        "\tlb_policy first".to_string(),
        "\tlb_try_duration 3s".to_string(),
        "\tlb_try_interval 250ms".to_string(),
        "\tfail_duration 30s".to_string(),
    ];
    let mut text: String = String::new();
    if others.len() > 1 {
        lines.push("\t@unknown status 404".to_string());
        lines.push("\thandle_response @unknown {".to_string());
        for line in &lines {
            text.push_str(&format!("{indent}{line}\n"));
        }
        text.push_str(&passed_on(&format!("{indent}\t\t"), &others[1..]));
        text.push_str(&format!("{indent}\t}}\n{indent}}}\n"));
    } else {
        lines.push("}".to_string());
        for line in &lines {
            text.push_str(&format!("{indent}{line}\n"));
        }
    }
    text
}

/// The site blocks of one app's domains.
///
/// The domains of an app on several servers lead to any of them, and
/// each asks for a certificate of its own. The authority checks a name
/// by asking whichever server its DNS hands out, so every server passes
/// a question that is not its own on to the others, and none takes the
/// kind of check that cannot be passed on.
fn site(
    spec: &AppSpec,
    way: &Way,
    ways: &HashMap<&str, Way>,
    mesh: Option<&MeshFiles>,
) -> Vec<String> {
    let routing = routing(spec, way, ways, mesh);
    let block = |domains: &[&String], tls: &str| {
        let domains: Vec<&str> = domains.iter().map(|domain| domain.as_str()).collect();
        format!(
            "# {}\n{} {{\n{tls}{routing}}}\n",
            spec.name,
            domains.join(", ")
        )
    };
    let (public, own): (Vec<&String>, Vec<&String>) = match spec.others.is_empty() {
        true => (Vec::new(), spec.domains.iter().collect()),
        false => spec.domains.iter().partition(|domain| public_name(domain)),
    };
    let mut blocks = Vec::new();
    if !own.is_empty() {
        blocks.push(block(&own, ""));
    }
    if !public.is_empty() {
        blocks.push(block(
            &public,
            "\ttls {\n\t\tissuer acme {\n\t\t\tdisable_tlsalpn_challenge\n\t\t}\n\t}\n",
        ));
        let plain: Vec<String> = public
            .iter()
            .map(|domain| format!("http://{domain}"))
            .collect();
        blocks.push(format!(
            "# {name}, asked by a certificate authority what another of its servers was to prove\n\
             {names} {{\n\
             \t@proof path /.well-known/acme-challenge/*\n\
             \thandle @proof {{\n\
             \t\t@passed header X-Merkeb-Proof *\n\
             \t\thandle @passed {{\n\
             \t\t\trespond 404\n\
             \t\t}}\n\
             \t\thandle {{\n\
             {passed}\
             \t\t}}\n\
             \t}}\n\
             \thandle {{\n\
             \t\tredir https://{{host}}{{uri}} 308\n\
             \t}}\n\
             }}\n",
            name = spec.name,
            names = plain.join(", "),
            passed = passed_on("\t\t\t", &spec.others),
        ));
    }
    blocks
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
            control: None,
        }
    }

    /// Say where this agent asks the control server for its work.
    pub fn asking(mut self, control: Option<String>) -> Self {
        self.control = control;
        self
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
        let specs = placed(specs, self.control.as_deref());
        let mut config = render(&specs, routes, mesh.as_ref());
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
            others: Vec::new(),
            first: None,
            behind: false,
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
    fn every_server_of_an_app_answers_for_its_domains() {
        let mut web = spec(
            "web",
            3000,
            &["example.com", "web.localhost"],
            DesiredState::Running,
        );
        web.instance = true;
        web.spread = true;
        web.peers = vec!["10.0.0.1".to_string()];
        web.others = vec!["10.0.0.1".to_string(), "2001:db8::3".to_string()];
        web.first = Some("10.0.0.1".to_string());
        let inner = shared::inner_host(web.app_id);
        let live = HashMap::from([(web.app_id, 20004)]);
        let config = render(std::slice::from_ref(&web), &live, Some(&mesh()));

        // The name only this network knows gets a certificate of Caddy's own.
        assert!(
            config.contains(
                "# web\nweb.localhost {\n\treverse_proxy https://127.0.0.1:443 https://10.0.0.1:443 {\n"
            ),
            "{config}"
        );
        // The one of the internet is proved over HTTP alone, which can be
        // passed on, and is shared out the same.
        assert!(
            config.contains(
                "# web\nexample.com {\n\ttls {\n\t\tissuer acme {\n\t\t\tdisable_tlsalpn_challenge\n\t\t}\n\t}\n\treverse_proxy https://127.0.0.1:443 https://10.0.0.1:443 {\n"
            ),
            "{config}"
        );
        assert!(!config.contains("http://web.localhost"), "{config}");
        // What a certificate authority asks here for another server goes
        // to each of the others until one knows it, and one that is asked
        // that way asks nobody.
        let proof = "http://example.com {\n\
            \t@proof path /.well-known/acme-challenge/*\n\
            \thandle @proof {\n\
            \t\t@passed header X-Merkeb-Proof *\n\
            \t\thandle @passed {\n\
            \t\t\trespond 404\n\
            \t\t}\n\
            \t\thandle {\n\
            \t\t\treverse_proxy http://10.0.0.1:80 http://[2001:db8::3]:80 {\n\
            \t\t\t\theader_up X-Merkeb-Proof 1\n\
            \t\t\t\tlb_policy first\n\
            \t\t\t\tlb_try_duration 3s\n\
            \t\t\t\tlb_try_interval 250ms\n\
            \t\t\t\tfail_duration 30s\n\
            \t\t\t\t@unknown status 404\n\
            \t\t\t\thandle_response @unknown {\n\
            \t\t\t\t\treverse_proxy http://[2001:db8::3]:80 {\n\
            \t\t\t\t\t\theader_up X-Merkeb-Proof 1\n\
            \t\t\t\t\t\tlb_policy first\n\
            \t\t\t\t\t\tlb_try_duration 3s\n\
            \t\t\t\t\t\tlb_try_interval 250ms\n\
            \t\t\t\t\t\tfail_duration 30s\n\
            \t\t\t\t\t}\n\
            \t\t\t\t}\n\
            \t\t\t}\n\
            \t\t}\n\
            \t}\n\
            \thandle {\n\
            \t\tredir https://{host}{uri} 308\n\
            \t}\n\
            }\n";
        assert!(config.contains(proof), "{config}");
        // Its site between servers is as before.
        assert!(
            config.contains(&format!(
                "https://{inner} {{\n\ttls /m/cert.pem /m/key.pem {{\n\t\tclient_auth {{\n\t\t\tmode require_and_verify\n\t\t\ttrusted_ca_cert_file /m/ca.pem\n\t\t}}\n\t}}\n\treverse_proxy 127.0.0.1:20004 {{\n"
            )),
            "{config}"
        );
        assert_eq!(config.matches('{').count(), config.matches('}').count());

        // With nobody else up, it answers alone, and still passes on what
        // is asked for the others.
        let mut alone = web.clone();
        alone.peers.clear();
        let config = render(std::slice::from_ref(&alone), &live, Some(&mesh()));
        assert!(
            config.contains("example.com {\n\ttls {\n\t\tissuer acme {\n\t\t\tdisable_tlsalpn_challenge\n\t\t}\n\t}\n\treverse_proxy 127.0.0.1:20004\n}"),
            "{config}"
        );
        assert!(config.contains("http://example.com {"), "{config}");

        // Running another release than the others: they answer, not it.
        let mut behind = web.clone();
        behind.behind = true;
        let config = render(std::slice::from_ref(&behind), &live, Some(&mesh()));
        assert!(
            config.contains("web.localhost {\n\treverse_proxy https://10.0.0.1:443 {\n"),
            "{config}"
        );
        // Unless it is all there is.
        behind.peers.clear();
        let config = render(std::slice::from_ref(&behind), &live, Some(&mesh()));
        assert!(
            config.contains("web.localhost {\n\treverse_proxy 127.0.0.1:20004\n}"),
            "{config}"
        );

        // The first server does the same with its names.
        let mut first = spec("web", 3000, &["example.com"], DesiredState::Running);
        first.spread = true;
        first.peers = vec!["10.0.0.7".to_string()];
        first.others = vec!["10.0.0.7".to_string()];
        let live = HashMap::from([(first.app_id, 3000)]);
        let config = render(std::slice::from_ref(&first), &live, Some(&mesh()));
        assert!(
            config.contains("example.com {\n\ttls {\n\t\tissuer acme {\n\t\t\tdisable_tlsalpn_challenge\n\t\t}\n\t}\n\treverse_proxy https://127.0.0.1:443 https://10.0.0.7:443 {\n"),
            "{config}"
        );
        assert!(
            config.contains("\t\t\treverse_proxy http://10.0.0.7:80 {\n\t\t\t\theader_up X-Merkeb-Proof 1\n\t\t\t\tlb_policy first\n\t\t\t\tlb_try_duration 3s\n\t\t\t\tlb_try_interval 250ms\n\t\t\t\tfail_duration 30s\n\t\t\t}\n"),
            "{config}"
        );
        assert!(!config.contains("handle_response"), "{config}");
        assert_eq!(config.matches('{').count(), config.matches('}').count());
        // Its other server down, it still has its site for it: that one
        // may be up and asking while the control server thinks otherwise.
        first.peers.clear();
        let config = render(std::slice::from_ref(&first), &live, Some(&mesh()));
        assert!(
            config.contains(&format!("https://{} {{", shared::inner_host(first.app_id))),
            "{config}"
        );
    }

    #[test]
    fn names_of_the_internet_are_told_from_those_of_a_network() {
        for name in [
            "example.com",
            "shop.example.co.uk",
            "st.example.test",
            "a.b",
        ] {
            assert!(public_name(name), "{name}");
        }
        for name in [
            "localhost",
            "web.localhost",
            "printer.local",
            "db.internal",
            "nas.home.arpa",
            "10.0.0.7",
            "2001:db8::7",
            "intranet",
        ] {
            assert!(!public_name(name), "{name}");
        }
    }

    #[test]
    fn what_is_mounted_under_an_app_is_reached_from_its_other_servers() {
        let mount = |strip: bool| shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip,
        };
        // On another server of `web`, `api` does not run: the path goes
        // to the first server as it came.
        let mut web = spec("web", 3000, &["web.localhost"], DesiredState::Running);
        web.instance = true;
        web.spread = true;
        web.peers = vec!["10.0.0.1".to_string()];
        web.others = vec!["10.0.0.1".to_string()];
        web.first = Some("10.0.0.1".to_string());
        web.mounts = vec![mount(true)];
        let inner = shared::inner_host(web.app_id);
        let live = HashMap::from([(web.app_id, 20004)]);
        let config = render(std::slice::from_ref(&web), &live, Some(&mesh()));
        let passed = format!(
            "\t@mount0 path /api /api/*\n\
             \thandle @mount0 {{\n\
             \t\treverse_proxy https://10.0.0.1:443 {{\n\
             \t\t\theader_up Host {inner}\n\
             \t\t\theader_up X-Merkeb-Host {{http.request.hostport}}\n\
             \t\t\ttransport http {{\n\
             \t\t\t\ttls_server_name {inner}\n\
             \t\t\t\ttls_client_auth /m/cert.pem /m/key.pem\n\
             \t\t\t\ttls_trusted_ca_certs /m/ca.pem\n\
             \t\t\t}}\n\
             \t\t}}\n\
             \t}}\n"
        );
        assert!(config.contains(&passed), "{config}");
        assert!(!config.contains("strip_prefix"), "{config}");
        assert!(!config.contains(":4000"), "{config}");
        assert!(
            config.contains(
                "\thandle {\n\t\treverse_proxy https://127.0.0.1:443 https://10.0.0.1:443 {\n"
            ),
            "{config}"
        );
        assert_eq!(config.matches('{').count(), config.matches('}').count());
        // Without a way to the first server, the path is refused, not
        // sent to a port that is somebody else's here.
        let mut lost = web.clone();
        lost.first = None;
        let config = render(std::slice::from_ref(&lost), &live, Some(&mesh()));
        assert!(
            config.contains("\thandle @mount0 {\n\t\trespond 502\n\t}\n"),
            "{config}"
        );

        // The first server takes such a path under the app's name between
        // servers, and does with it what it does with its own.
        let mut first = spec("web", 3000, &["web.localhost"], DesiredState::Running);
        first.spread = true;
        first.peers = vec!["10.0.0.7".to_string()];
        first.others = vec!["10.0.0.7".to_string()];
        first.mounts = vec![mount(true)];
        let api = spec("api", 4000, &[], DesiredState::Running);
        let inner = shared::inner_host(first.app_id);
        let live = HashMap::from([(first.app_id, 20001), (api.app_id, 20002)]);
        let config = render(&[first.clone(), api.clone()], &live, Some(&mesh()));
        let taken = format!(
            "https://{inner} {{\n\
             \ttls /m/cert.pem /m/key.pem {{\n\
             \t\tclient_auth {{\n\
             \t\t\tmode require_and_verify\n\
             \t\t\ttrusted_ca_cert_file /m/ca.pem\n\
             \t\t}}\n\
             \t}}\n\
             \t# api\n\
             \t@mount0 path /api /api/*\n\
             \thandle @mount0 {{\n\
             \t\turi strip_prefix /api\n\
             \t\treverse_proxy 127.0.0.1:20002 {{\n\
             \t\t\theader_up Host {{http.request.header.X-Merkeb-Host}}\n\
             \t\t\theader_up -X-Merkeb-Host\n\
             \t\t\ttrusted_proxies 0.0.0.0/0 ::/0\n\
             \t\t}}\n\
             \t}}\n\
             \thandle {{\n\
             \t\treverse_proxy 127.0.0.1:20001 {{\n\
             \t\t\theader_up Host {{http.request.header.X-Merkeb-Host}}\n\
             \t\t\theader_up -X-Merkeb-Host\n\
             \t\t\ttrusted_proxies 0.0.0.0/0 ::/0\n\
             \t\t}}\n\
             \t}}\n\
             }}\n"
        );
        assert!(config.contains(&taken), "{config}");
        // Its own site strips the path and goes to the port, as ever.
        assert!(
            config.contains("\thandle @mount0 {\n\t\turi strip_prefix /api\n\t\treverse_proxy 127.0.0.1:20002\n\t}\n"),
            "{config}"
        );
        assert_eq!(config.matches('{').count(), config.matches('}').count());
        // While the app itself does not answer on the first server, what
        // is mounted under it still does.
        let only_api = HashMap::from([(api.app_id, 20002)]);
        let config = render(&[first, api], &only_api, Some(&mesh()));
        assert!(
            config.contains(&format!("https://{inner} {{"))
                && config.contains("\thandle {\n\t\trespond 502\n\t}\n}\n"),
            "{config}"
        );
    }

    #[test]
    fn the_server_on_the_control_servers_machine_is_found_where_the_agent_asks() {
        let mut web = spec("web", 3000, &["web.localhost"], DesiredState::Running);
        web.instance = true;
        web.spread = true;
        web.peers = vec!["control".to_string(), "10.0.0.9".to_string()];
        web.others = web.peers.clone();
        web.first = Some("control".to_string());
        let named = placed(std::slice::from_ref(&web), Some("203.0.113.5"));
        assert_eq!(named[0].peers, ["203.0.113.5", "10.0.0.9"]);
        assert_eq!(named[0].others, ["203.0.113.5", "10.0.0.9"]);
        assert_eq!(named[0].first.as_deref(), Some("203.0.113.5"));
        // An agent that does not know where it asks leaves it out.
        let named = placed(std::slice::from_ref(&web), None);
        assert_eq!(named[0].peers, ["10.0.0.9"]);
        assert_eq!(named[0].others, ["10.0.0.9"]);
        assert_eq!(named[0].first, None);

        // And it is what is written.
        let dir = std::env::temp_dir().join(format!("merkeb-proxy-{}", Uuid::new_v4()));
        let proxy = Proxy::new(dir.clone(), Some("true".to_string()))
            .asking(Some("merkeb.example.com".to_string()));
        proxy
            .trust(Some(&Mesh {
                ca: "ca".to_string(),
                cert: "cert".to_string(),
                key: "key".to_string(),
            }))
            .unwrap();
        let live = HashMap::from([(web.app_id, 20004)]);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(proxy.apply(std::slice::from_ref(&web), &live));
        let written = std::fs::read_to_string(dir.join("apps.caddy")).unwrap();
        assert!(
            written.contains(
                "reverse_proxy https://127.0.0.1:443 https://merkeb.example.com:443 https://10.0.0.9:443 {"
            ),
            "{written}"
        );
        assert!(!written.contains("control"), "{written}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_app_mounted_here_that_does_not_answer_here_is_asked_for_at_the_first_server() {
        let mut web = spec("web", 3000, &["web.localhost"], DesiredState::Running);
        web.instance = true;
        web.spread = true;
        web.peers = vec!["10.0.0.1".to_string()];
        web.others = vec!["10.0.0.1".to_string()];
        web.first = Some("10.0.0.1".to_string());
        web.mounts = vec![shared::Mount {
            path: "/api".to_string(),
            app: "api".to_string(),
            port: 4000,
            strip: true,
        }];
        let mut api = spec("api", 4000, &[], DesiredState::Running);
        api.instance = true;
        api.spread = true;
        api.peers = vec!["10.0.0.1".to_string()];
        // Both answer here: the path stays on this server.
        let live = HashMap::from([(web.app_id, 20004), (api.app_id, 20005)]);
        let config = render(&[web.clone(), api.clone()], &live, Some(&mesh()));
        assert!(
            config.contains(
                "\thandle @mount0 {\n\t\turi strip_prefix /api\n\t\treverse_proxy 127.0.0.1:20005\n\t}\n"
            ),
            "{config}"
        );
        // The mounted one is not up here yet: the first server has it.
        let live = HashMap::from([(web.app_id, 20004)]);
        let config = render(&[web.clone(), api.clone()], &live, Some(&mesh()));
        assert!(
            config.contains("\thandle @mount0 {\n\t\treverse_proxy https://10.0.0.1:443 {\n"),
            "{config}"
        );
        assert!(!config.contains("strip_prefix"), "{config}");
        // Or it runs another release here than its servers agree on.
        api.behind = true;
        let live = HashMap::from([(web.app_id, 20004), (api.app_id, 20005)]);
        let config = render(&[web, api], &live, Some(&mesh()));
        assert!(
            config.contains("\thandle @mount0 {\n\t\treverse_proxy https://10.0.0.1:443 {\n"),
            "{config}"
        );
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
