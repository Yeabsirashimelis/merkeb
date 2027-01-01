//! End-to-end test: a real `merkebd`, a real `merkeb-agent` and the real `merkeb`
//! binary, driven the way a user would drive them, deploying a small Node app.
//!
//! The test is skipped when Node.js is not installed.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const SERVER_JS: &str = r#"
const http = require("http");
const port = process.env.PORT;
http.createServer((req, res) => {
  if (req.url === "/crash") { res.end("bye"); setTimeout(() => process.exit(1), 20); return; }
  res.end((process.env.GREETING || "hello") + " from the app");
}).listen(port, () => console.log("listening on " + port));
process.on("SIGTERM", () => process.exit(0));
"#;

fn exe(name: &str) -> PathBuf {
    // All workspace binaries land next to the CLI binary.
    let dir = Path::new(env!("CARGO_BIN_EXE_merkeb")).parent().unwrap();
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// Build the server and agent if `cargo test` has not produced them yet.
fn ensure_binaries() {
    if exe("merkebd").exists() && exe("merkeb-agent").exists() {
        return;
    }
    let status = Command::new(env!("CARGO"))
        .args(["build", "-p", "merkebd", "-p", "merkeb-agent"])
        .status()
        .expect("run cargo build");
    assert!(status.success(), "building merkebd and merkeb-agent failed");
}

fn node_available() -> bool {
    Command::new("node")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Minimal HTTP GET. Returns the body, or None when nothing answers.
fn http_get(port: u16, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
}

/// Send a request as written. Returns the status and the body, or None
/// when nothing answers.
fn http_request(port: u16, request: &str) -> Option<(u16, String)> {
    try_http_request(port, request).ok()
}

/// The same, saying what went wrong when nothing usable came back.
fn try_http_request(port: u16, request: &str) -> Result<(u16, String), String> {
    let mut stream =
        TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("connecting: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("sending: {e}"))?;
    let mut response = Vec::new();
    let read = stream.read_to_end(&mut response);
    let response = String::from_utf8_lossy(&response).to_string();
    if let Err(e) = read {
        return Err(format!("reading: {e}, after {response:?}"));
    }
    let (head, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| format!("no end of the headers in {response:?}"))?;
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| format!("no status in {head:?}"))?;
    Ok((status, body.to_string()))
}

fn wait_for<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Where alerts are sent in this test: keeps the body of every POST.
struct Receiver {
    port: u16,
    got: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl Receiver {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = got.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                let body = loop {
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break body.to_string();
                        }
                    }
                    match stream.read(&mut buffer) {
                        Ok(read) if read > 0 => request.extend_from_slice(&buffer[..read]),
                        _ => break String::new(),
                    }
                };
                kept.lock().unwrap().push(body);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        Receiver { port, got }
    }

    fn count(&self, part: &str) -> usize {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|body| body.contains(part))
            .count()
    }

    /// The first body that holds `part`, waited for.
    fn wait_for(&self, what: &str, part: &str) -> String {
        wait_for(what, Duration::from_secs(120), || {
            self.got
                .lock()
                .unwrap()
                .iter()
                .find(|body| body.contains(part))
                .cloned()
        })
    }
}

struct Platform {
    root: PathBuf,
    api_port: u16,
    merkebd: Child,
    agent: Option<Child>,
    /// Agents of further servers.
    more: Vec<Child>,
}

impl Platform {
    fn start() -> Self {
        let root = std::env::temp_dir().join(format!("merkeb-e2e-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("server")).unwrap();
        let api_port = free_port();

        let merkebd = Command::new(exe("merkebd"))
            .current_dir(&root)
            .env("MERKEB_DATA_DIR", root.join("server"))
            .env("MERKEB_BIND", format!("127.0.0.1:{api_port}"))
            .env_remove("JWT_SECRET")
            .env_remove("TLS_ENABLED")
            .stdout(Stdio::null())
            // Kept so a failing run can show what the server complained about.
            .stderr(fs::File::create(root.join("merkebd.log")).unwrap())
            .spawn()
            .expect("start merkebd");

        let platform = Self {
            root,
            api_port,
            merkebd,
            agent: None,
            more: Vec::new(),
        };
        wait_for("merkebd to listen", Duration::from_secs(30), || {
            http_get(platform.api_port, "/health")
        });
        platform
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.api_port)
    }

    /// Run the CLI as the user whose login lives in `home`, inside `dir`.
    fn merkeb_as(&self, home: &str, dir: &Path, args: &[&str]) -> Output {
        Command::new(exe("merkeb"))
            .args(args)
            .current_dir(dir)
            .env("MERKEB_HOME", self.root.join(home))
            .env("NO_COLOR", "1")
            .env("MERKEB_REGISTRY_PASSWORD", "e2e-registry-password")
            .env_remove("MERKEB_SERVER")
            .env_remove("MERKEB_PASSWORD")
            .stdin(Stdio::null())
            .output()
            .expect("run merkeb")
    }

    fn merkeb(&self, dir: &Path, args: &[&str]) -> Output {
        self.merkeb_as("home", dir, args)
    }

    /// The last lines the server wrote to its error output.
    fn server_log(&self) -> String {
        let log = fs::read_to_string(self.root.join("merkebd.log")).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    }

    /// Run the CLI and require it to succeed. Returns stdout.
    fn ok(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.merkeb(dir, args);
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(
            output.status.success(),
            "`merkeb {}` failed\nstdout: {stdout}\nstderr: {}\nserver log:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr),
            self.server_log()
        );
        stdout
    }

    fn start_agent(&mut self, api_key: &str) {
        let agent = Command::new(exe("merkeb-agent"))
            .current_dir(&self.root)
            .args(["--server", &self.url(), "--api-key", api_key])
            .arg("--data-dir")
            .arg(self.root.join("agent"))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start merkeb-agent");
        self.agent = Some(agent);
    }

    /// The agent of the server `name`, with everything of its own. One
    /// that is `proxied` has a proxy that takes whatever it is given.
    fn start_agent_named(&mut self, name: &str, api_key: &str, proxied: bool) {
        let mut agent = Command::new(exe("merkeb-agent"));
        agent
            .current_dir(&self.root)
            .args(["--server", &self.url(), "--api-key", api_key])
            .arg("--data-dir")
            .arg(self.root.join(format!("agent-{name}")));
        if proxied {
            agent
                .arg("--caddy-dir")
                .arg(self.root.join(format!("caddy-{name}")))
                .args(["--caddy-reload", "exit 0"]);
        }
        let agent = agent
            .stdout(Stdio::null())
            .stderr(fs::File::create(self.root.join(format!("agent-{name}.log"))).unwrap())
            .spawn()
            .expect("start merkeb-agent");
        self.more.push(agent);
    }

    fn project(&self, name: &str, port: u16) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("server.js"), SERVER_JS).unwrap();
        fs::write(
            dir.join("merkeb.toml"),
            format!("name = \"{name}\"\ncommand = \"node server.js\"\nport = {port}\n"),
        )
        .unwrap();
        dir
    }
}

/// Ask a process to exit cleanly where the platform allows it, so the agent
/// can stop its apps, then make sure it is gone.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

impl Drop for Platform {
    fn drop(&mut self) {
        for agent in &mut self.more {
            stop(agent);
        }
        if let Some(agent) = &mut self.agent {
            stop(agent);
        }
        stop(&mut self.merkebd);
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn deploy_lifecycle_through_the_cli() {
    if !node_available() {
        eprintln!("skipping: Node.js is not installed");
        return;
    }
    ensure_binaries();

    let mut platform = Platform::start();
    let root = platform.root.clone();
    let url = platform.url();
    let app_port = free_port();

    // ── Accounts ────────────────────────────────────────────────────────────
    let out = platform.merkeb(&root, &["status"]);
    assert!(!out.status.success(), "commands must fail before login");

    let out = platform.ok(
        &root,
        &[
            "register",
            "-u",
            "admin",
            "-p",
            "admin-pass-1",
            "--server",
            &url,
        ],
    );
    assert!(out.contains("administrator"), "{out}");

    let out = platform.merkeb_as(
        "stranger",
        &root,
        &[
            "register",
            "-u",
            "eve",
            "-p",
            "eve-password",
            "--server",
            &url,
        ],
    );
    assert!(
        !out.status.success(),
        "registration must close after the first account"
    );

    // ── A server and its agent ──────────────────────────────────────────────
    let app_dir = platform.project("web", app_port);
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(
        !out.status.success(),
        "deploying without a server must fail"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("No servers yet"));

    let out = platform.ok(&root, &["server", "create", "box"]);
    let api_key = out
        .lines()
        .find_map(|line| line.trim().strip_prefix("API key: "))
        .expect("server create prints the key")
        .to_string();
    platform.start_agent(&api_key);

    wait_for("the server to come online", Duration::from_secs(30), || {
        platform
            .ok(&root, &["server", "list"])
            .contains("ONLINE")
            .then_some(())
    });

    // ── First deploy ────────────────────────────────────────────────────────
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("is running (release v1)"), "{out}");
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("hello from the app")
    );

    let status = platform.ok(&app_dir, &["status"]);
    assert!(status.contains("RUNNING"), "{status}");
    assert!(status.contains("box"), "{status}");
    assert!(
        fs::read_to_string(app_dir.join("merkeb.toml"))
            .unwrap()
            .contains("id = ")
    );

    let logs = platform.ok(&app_dir, &["logs"]);
    assert!(logs.contains(&format!("listening on {app_port}")), "{logs}");

    // ── A new release with a changed variable ───────────────────────────────
    platform.ok(&app_dir, &["env", "set", "GREETING=goodbye"]);
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("release v2"), "{out}");
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    // ── Releases and rollback ───────────────────────────────────────────────
    let releases = platform.ok(&app_dir, &["releases"]);
    assert!(
        releases.contains("* v2") && releases.contains("  v1"),
        "{releases}"
    );

    platform.ok(&app_dir, &["rollback"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("hello from the app")
    );
    let out = platform.merkeb(&app_dir, &["rollback"]);
    assert!(!out.status.success(), "there is nothing before v1");
    platform.ok(&app_dir, &["rollback", "2"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    // ── Crash recovery ──────────────────────────────────────────────────────
    http_get(app_port, "/crash");
    wait_for(
        "the app to be restarted after a crash",
        Duration::from_secs(30),
        || {
            let up = http_get(app_port, "/").is_some();
            let counted = platform.ok(&app_dir, &["status"]).contains("Restarts   1");
            (up && counted).then_some(())
        },
    );

    // ── Secrets override merkeb.toml and never come back out ──────────────────
    platform.ok(&app_dir, &["secret", "set", "GREETING=classified"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("classified from the app")
    );
    let listed = platform.ok(&app_dir, &["secret", "list"]);
    assert!(
        listed.contains("GREETING") && !listed.contains("classified"),
        "{listed}"
    );
    assert!(
        !fs::read_to_string(app_dir.join("merkeb.toml"))
            .unwrap()
            .contains("classified")
    );
    // ── Registry logins are kept for the app and never come back out ──────
    let none = platform.ok(&app_dir, &["registry", "list"]);
    assert!(none.contains("logged in at no registry"), "{none}");
    platform.ok(
        &app_dir,
        &["registry", "login", "GHCR.io", "--username", "ada"],
    );
    platform.ok(
        &app_dir,
        &["registry", "login", "https://index.docker.io/", "-u", "hub"],
    );
    // Logging in again changes the login that is there.
    platform.ok(&app_dir, &["registry", "login", "ghcr.io", "-u", "bot"]);
    let listed = platform.ok(&app_dir, &["registry", "list"]);
    let rows: Vec<Vec<&str>> = listed
        .lines()
        .map(|line| line.split_whitespace().take(2).collect())
        .collect();
    assert!(
        rows.contains(&vec!["ghcr.io", "bot"])
            && rows.contains(&vec!["docker.io", "hub"])
            && !listed.contains("ada")
            && !listed.contains("e2e-registry-password"),
        "{listed}"
    );
    let refused = platform.merkeb(
        &app_dir,
        &["registry", "login", "ghcr.io/team", "--username", "ada"],
    );
    let said = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        !refused.status.success() && said.contains("is not the name of a registry"),
        "{said}"
    );
    platform.ok(&app_dir, &["registry", "logout", "ghcr.io"]);
    platform.ok(&app_dir, &["registry", "logout", "docker.io"]);
    let again = platform.merkeb(&app_dir, &["registry", "logout", "ghcr.io"]);
    let said = String::from_utf8_lossy(&again.stderr).to_string();
    assert!(
        !again.status.success() && said.contains("not logged in at 'ghcr.io'"),
        "{said}"
    );
    let none = platform.ok(&app_dir, &["registry", "list"]);
    assert!(none.contains("logged in at no registry"), "{none}");

    platform.ok(&app_dir, &["secret", "remove", "GREETING"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    // ── Domains ─────────────────────────────────────────────────────────────
    platform.ok(&app_dir, &["domain", "add", "Web.Example.Test"]);
    assert!(
        platform
            .ok(&app_dir, &["status"])
            .contains("https://web.example.test")
    );
    let out = platform.merkeb(&app_dir, &["domain", "add", "not a domain"]);
    assert!(!out.status.success());
    platform.ok(&app_dir, &["domain", "remove", "web.example.test"]);
    assert!(
        !platform
            .ok(&app_dir, &["status"])
            .contains("web.example.test")
    );

    // ── Stop, start, restart ────────────────────────────────────────────────
    platform.ok(&app_dir, &["stop"]);
    assert_eq!(
        http_get(app_port, "/"),
        None,
        "a stopped app must not answer"
    );

    platform.ok(&app_dir, &["start"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    platform.ok(&app_dir, &["restart"]);
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    // ── What the app uses ───────────────────────────────────────────────────
    // An agent started by hand, as this one is, has nothing to read it from.
    let out = platform.ok(&app_dir, &["metrics"]);
    assert!(out.contains("No readings of web in the last hour"), "{out}");
    let out = platform.merkeb(&app_dir, &["metrics", "--hours", "200"]);
    assert!(!out.status.success(), "a week is all that is kept");
    // What an agent on a server set up by merkeb sends with its report.
    let app_id = fs::read_to_string(app_dir.join("merkeb.toml"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("id = \""))
        .and_then(|rest| rest.split('"').next())
        .expect("the app has an id")
        .to_string();
    let send_usage = |key: &str, app: &str| {
        let body = format!(
            "{{\"proxy\":false,\"apps\":[],\"usage\":[{{\"app_id\":\"{app}\",\"cpu\":12.5,\"memory\":52428800}}]}}"
        );
        http_request(
            platform.api_port,
            &format!(
                "POST /agent/report HTTP/1.0\r\nHost: 127.0.0.1\r\nX-Agent-Key: {key}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        )
        .expect("the server did not answer")
    };
    // Not without the key of the server the app is on.
    assert_eq!(send_usage("not-the-key", &app_id).0, 401);
    let out = platform.ok(&app_dir, &["metrics"]);
    assert!(out.contains("No readings"), "{out}");
    let (status, answer) = send_usage(&api_key, &app_id);
    assert_eq!(status, 200, "{answer}");
    let out = platform.ok(&app_dir, &["metrics"]);
    assert!(out.contains("web, the last hour: 1 reading"), "{out}");
    assert!(out.contains("Memory  latest 50 MB"), "{out}");
    assert!(out.contains("CPU     latest 12.5%"), "{out}");
    assert!(out.contains('█'), "{out}");

    // ── Another app cannot take the same port on the same server ────────────
    let clash_dir = platform.project("clash", app_port);
    let out = platform.merkeb(&clash_dir, &["deploy"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already used by 'web'"));

    // ── A second user sees and controls nothing of the first ────────────────
    platform.ok(&root, &["user", "add", "-u", "bob", "-p", "bob-password-1"]);
    let out = platform.merkeb_as(
        "bob",
        &root,
        &[
            "login",
            "-u",
            "bob",
            "-p",
            "bob-password-1",
            "--server",
            &url,
        ],
    );
    assert!(out.status.success());
    let out = platform.merkeb_as("bob", &root, &["apps"]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("web"));
    for command in [
        &["status"][..],
        &["stop"],
        &["logs"],
        &["metrics"],
        &["delete", "--yes"],
    ] {
        let out = platform.merkeb_as("bob", &app_dir, command);
        assert!(
            !out.status.success(),
            "bob must not be able to run {command:?}"
        );
    }
    let out = platform.merkeb_as("bob", &root, &["server", "create", "evil"]);
    assert!(!out.status.success(), "only administrators may add servers");
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );

    // ── The dashboard ───────────────────────────────────────────────────────
    let dashboard_port = free_port();
    let mut dashboard = Command::new(exe("merkeb"))
        .args(["dashboard", "--no-open", "--port"])
        .arg(dashboard_port.to_string())
        .current_dir(&root)
        .env("MERKEB_HOME", root.join("home"))
        .env("NO_COLOR", "1")
        .env_remove("MERKEB_SERVER")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the dashboard");
    // It prints the address to open it with, which holds the key. What it
    // prints is read for as long as it runs: a program whose output nobody
    // takes any more is ended by its next line, like any other.
    let key = {
        use std::io::BufRead;
        let printed = std::io::BufReader::new(dashboard.stdout.take().unwrap());
        let (found, key) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in printed.lines().map_while(Result::ok) {
                if let Some((_, key)) = line.split_once("#key=") {
                    let _ = found.send(key.trim().to_string());
                }
            }
        });
        key.recv_timeout(Duration::from_secs(60))
            .expect("the dashboard printed no address")
    };
    let here = format!("127.0.0.1:{dashboard_port}");
    let ask = |method: &str, path: &str, host: &str, key: Option<&str>| {
        let key = key.map_or(String::new(), |key| format!("X-Merkeb-Key: {key}\r\n"));
        try_http_request(
            dashboard_port,
            &format!("{method} {path} HTTP/1.0\r\nHost: {host}\r\n{key}Content-Length: 0\r\n\r\n"),
        )
        .unwrap_or_else(|why| panic!("the dashboard did not answer {method} {path}: {why}"))
    };
    let (status, page) = ask("GET", "/", &here, None);
    assert_eq!(status, 200);
    assert!(page.contains("<title>merkeb</title>") && !page.contains(&key));
    // The page is for anybody on this computer; what is behind it is not.
    assert_eq!(ask("GET", "/api/apps", &here, None).0, 401);
    assert_eq!(ask("GET", "/api/apps", &here, Some("wrong")).0, 401);
    assert_eq!(
        ask("GET", "/api/apps", "elsewhere.example", Some(&key)).0,
        403
    );
    let (status, session) = ask("GET", "/local/session", &here, Some(&key));
    assert_eq!(status, 200);
    assert!(session.contains("\"username\":\"admin\""), "{session}");
    let (status, apps) = ask("GET", "/api/apps", &here, Some(&key));
    assert_eq!(status, 200, "{apps}");
    assert!(apps.contains("\"name\":\"web\""), "{apps}");
    // What it does goes through to the server, as the same account.
    let id = apps
        .split("\"name\":\"web\"")
        .next()
        .and_then(|before| before.rsplit("\"id\":\"").next())
        .and_then(|rest| rest.split('"').next())
        .expect("the app has no id")
        .to_string();
    let (status, stopped) = ask("POST", &format!("/api/apps/{id}/stop"), &here, Some(&key));
    assert_eq!(status, 200, "{stopped}");
    wait_for(
        "the dashboard's stop to reach the app",
        Duration::from_secs(30),
        || http_get(app_port, "/").is_none().then_some(()),
    );
    let (status, started) = ask("POST", &format!("/api/apps/{id}/start"), &here, Some(&key));
    assert_eq!(status, 200, "{started}");
    wait_for(
        "the dashboard's start to reach the app",
        Duration::from_secs(60),
        || http_get(app_port, "/"),
    );
    // What the app uses, as the page asks for it.
    let (status, used) = ask(
        "GET",
        &format!("/api/apps/{id}/metrics?hours=1"),
        &here,
        Some(&key),
    );
    assert_eq!(status, 200, "{used}");
    assert!(
        used.contains("\"cpu\":12.5") && used.contains("\"memory\":52428800"),
        "{used}"
    );
    // A refusal of the server arrives as the server gave it.
    let (status, missing) = ask(
        "GET",
        "/api/apps/00000000-0000-0000-0000-000000000000",
        &here,
        Some(&key),
    );
    assert_eq!(status, 404, "{missing}");
    stop(&mut dashboard);
    assert!(http_request(dashboard_port, "GET / HTTP/1.0\r\n\r\n").is_none());

    // ── Alerts ──────────────────────────────────────────────────────────────
    let out = platform.ok(&root, &["alerts"]);
    assert!(out.contains("You are not told"), "{out}");
    let receiver = Receiver::start();
    let hook = format!("http://127.0.0.1:{}/hook", receiver.port);
    // Nothing listens there: the test message does not arrive, and the
    // alert is not added.
    let dead = format!("http://127.0.0.1:{}/hook", free_port());
    let out = platform.merkeb(&root, &["alerts", "add", &dead]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("so the alert was not added"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = platform.ok(&root, &["alerts", "add", &hook, "--name", "hook"]);
    assert!(out.contains("Alert 'hook' added"), "{out}");
    assert!(!out.contains("/hook"), "the address is shown: {out}");
    let test = receiver.wait_for("the test message", "\"event\":\"test\"");
    assert!(test.contains("this is where admin is told"), "{test}");
    let out = platform.merkeb(&root, &["alerts", "add", &hook, "--name", "hook"]);
    assert!(!out.status.success(), "two alerts of one name");
    let out = platform.ok(&root, &["alerts"]);
    assert!(
        out.contains("hook") && out.contains("json") && out.contains("127.0.0.1"),
        "{out}"
    );
    assert!(!out.contains("/hook"), "the address is listed: {out}");
    platform.ok(&root, &["alerts", "test"]);
    assert_eq!(receiver.count("\"event\":\"test\""), 2);
    let out = platform.merkeb(&root, &["alerts", "test", "nothing"]);
    assert!(!out.status.success());

    // Somebody who is not an administrator cannot have the server post to
    // itself or its network, nor hear of other people's apps.
    for (args, why) in [
        (&["alerts", "add", hook.as_str()][..], "https://"),
        (
            &["alerts", "add", "https://localhost:1/hook"],
            "only an administrator's alerts may go",
        ),
        (
            &["alerts", "add", "https://localhost:1/hook", "--all"],
            "Only an administrator",
        ),
    ] {
        let out = platform.merkeb_as("bob", &root, args);
        assert!(!out.status.success(), "bob ran {args:?}");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(why), "{args:?}: {said}");
    }
    let out = platform.merkeb_as("bob", &root, &["alerts"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("You are not told"));
    let out = platform.merkeb_as("bob", &root, &["alerts", "remove", "hook"]);
    assert!(!out.status.success(), "bob removed the alert of another");

    // The app stops by itself and is started again: that is told.
    http_get(app_port, "/crash");
    let restarted = receiver.wait_for("word of the restart", "\"event\":\"app_restarted\"");
    assert!(
        restarted.contains("\"app\":\"web\"") && restarted.contains("\"server\":\"box\""),
        "{restarted}"
    );
    wait_for("the app to be back", Duration::from_secs(30), || {
        http_get(app_port, "/")
    });

    // A release that does not start: the one before keeps answering, and
    // that is told. With one that starts again, that too.
    fs::write(app_dir.join("server.js"), "process.exit(3);\n").unwrap();
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(
        !out.status.success(),
        "a release that exits at once deployed"
    );
    let failed = receiver.wait_for("word of the failed release", "\"event\":\"release_failed\"");
    assert!(failed.contains("keeps answering"), "{failed}");
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("goodbye from the app")
    );
    fs::write(app_dir.join("server.js"), SERVER_JS).unwrap();
    platform.ok(&app_dir, &["deploy"]);
    let recovered = receiver.wait_for("word of the recovery", "\"event\":\"app_recovered\"");
    assert!(
        recovered.contains("web is running again on box."),
        "{recovered}"
    );
    assert_eq!(receiver.count("\"event\":\"release_failed\""), 1);
    assert_eq!(receiver.count("\"event\":\"app_down\""), 0);
    let out = platform.ok(&root, &["alerts"]);
    assert!(!out.contains("did not arrive"), "{out}");

    // ── Kinds of database ───────────────────────────────────────────────────
    // A kind merkeb does not make is said before anything is asked of the
    // server, in merkeb.toml and on the command line.
    let before_database = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
    fs::write(
        app_dir.join("merkeb.toml"),
        format!("database = \"oracle\"\n{before_database}"),
    )
    .unwrap();
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(
        !out.status.success(),
        "an unknown kind of database must be refused"
    );
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("'oracle', which is not a kind of database merkeb makes"),
        "{said}"
    );
    assert!(said.contains("postgres, mysql, mongodb, redis"), "{said}");
    fs::write(app_dir.join("merkeb.toml"), &before_database).unwrap();
    let out = platform.merkeb(&root, &["db", "create", "things", "--engine", "oracle"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("'oracle' is not a kind of database merkeb makes"),
        "{said}"
    );
    // The names a restore works under are nobody's to take.
    let out = platform.merkeb(
        &root,
        &["db", "create", "shop_mkb_new", "--engine", "mysql"],
    );
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(said.contains("working copies"), "{said}");
    let out = platform.ok(&root, &["db", "list"]);
    assert!(
        !out.contains("things") && !out.contains("shop_mkb_new"),
        "{out}"
    );
    // A Redis is a service of its own on a server. This machine is none:
    // that is said, and what was asked for can be taken back.
    let out = platform.merkeb(&root, &["db", "create", "cache", "--engine", "redis"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("Redis databases need a Linux server set up by merkeb"),
        "{said}"
    );
    let out = platform.ok(&root, &["db", "list"]);
    assert!(out.contains("cache") && out.contains("redis"), "{out}");
    platform.ok(&root, &["db", "delete", "cache", "--yes"]);
    let out = platform.ok(&root, &["db", "list"]);
    assert!(!out.contains("cache"), "{out}");
    // The same goes for MongoDB, which is a service of merkeb's own.
    let out = platform.merkeb(&root, &["db", "create", "docs", "--engine", "mongo"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("MongoDB databases need a Linux server set up by merkeb"),
        "{said}"
    );
    let out = platform.ok(&root, &["db", "list"]);
    assert!(out.contains("docs") && out.contains("mongodb"), "{out}");
    platform.ok(&root, &["db", "delete", "docs", "--yes"]);
    let out = platform.ok(&root, &["db", "list"]);
    assert!(!out.contains("docs"), "{out}");

    // ── A Dockerfile ────────────────────────────────────────────────────────
    // A project merkeb cannot build is set up from its Dockerfile. This
    // agent is run by hand, and cannot build one: that is said before
    // anything is uploaded, and no app is left half made on the way.
    let box_dir = root.join("box");
    std::fs::create_dir_all(&box_dir).unwrap();
    std::fs::write(box_dir.join("pom.xml"), "<project/>").unwrap();
    std::fs::write(
        box_dir.join("Dockerfile"),
        "FROM eclipse-temurin:21\nVOLUME /data\nEXPOSE 8123\nCMD [\"java\", \"-jar\", \"app.jar\"]\n",
    )
    .unwrap();
    let out = platform.merkeb(&box_dir, &["deploy", "--no-domain"]);
    assert!(!out.status.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("for a Dockerfile project"), "{said}");
    assert!(said.contains("cannot build a Dockerfile"), "{said}");
    let written = std::fs::read_to_string(box_dir.join("merkeb.toml")).unwrap();
    assert!(written.contains("dockerfile = \"Dockerfile\""), "{written}");
    assert!(written.contains("port = 8123"), "{written}");
    assert!(written.contains("persist = [\"/data\"]"), "{written}");
    platform.ok(&box_dir, &["delete", "--yes"]);

    // ── Scheduled jobs ──────────────────────────────────────────────────────
    let out = platform.ok(&app_dir, &["jobs"]);
    assert!(out.contains("web has no scheduled jobs"), "{out}");
    assert!(out.contains("[jobs.cleanup]"), "{out}");
    let without_jobs = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
    // A schedule that is none is said before anything is uploaded.
    fs::write(
        app_dir.join("merkeb.toml"),
        format!(
            "{without_jobs}\n[jobs.report]\nschedule = \"every night\"\ncommand = \"node job.js\"\n"
        ),
    )
    .unwrap();
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(!out.status.success(), "a schedule that is none deployed");
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("the `schedule` of the job `report` is not one")
            && said.contains("five parts"),
        "{said}"
    );
    let out = platform.merkeb(&app_dir, &["jobs", "run", "report"]);
    assert!(!out.status.success(), "ran a job that was never deployed");

    fs::write(
        app_dir.join("job.js"),
        "console.log(`job ${process.env.MERKEB_JOB} says ${process.env.GREETING} and sees port ${process.env.PORT}`);\n",
    )
    .unwrap();
    fs::write(
        app_dir.join("broken.js"),
        "console.error('no luck today'); process.exit(3);\n",
    )
    .unwrap();
    fs::write(app_dir.join("slow.js"), "setTimeout(() => {}, 600000);\n").unwrap();
    fs::write(
        app_dir.join("merkeb.toml"),
        format!(
            "{without_jobs}\n# Once a year, and when asked.\n[jobs.report]\nschedule = \"0 0 1 1 *\"\ncommand = \"node job.js\"\n\n[jobs.broken]\nschedule = \"@yearly\"\ncommand = \"node broken.js\"\n\n[jobs.slow]\nschedule = \"@yearly\"\ncommand = \"node slow.js\"\ntimeout = 1\n\n[jobs.tick]\nschedule = \"* * * * *\"\ncommand = \"node job.js\"\n"
        ),
    )
    .unwrap();
    platform.ok(&app_dir, &["deploy"]);
    // The deploy wrote the file again: the jobs and what is said about
    // them are still in it.
    let written = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
    assert!(
        written.contains("# Once a year, and when asked.") && written.contains("[jobs.tick]"),
        "{written}"
    );
    let out = platform.ok(&app_dir, &["jobs"]);
    for part in [
        "report",
        "0 0 1 1 *",
        "broken",
        "@yearly",
        "slow",
        "tick",
        "* * * * *",
        "never",
    ] {
        assert!(out.contains(part), "missing {part:?} in:\n{out}");
    }
    let out = platform.ok(&app_dir, &["jobs", "runs", "report"]);
    assert!(out.contains("has not run yet"), "{out}");

    // Asked for, a job runs at once, in the release and with what the app
    // has around it, and what it writes is in the app's log.
    let out = platform.ok(&app_dir, &["jobs", "run", "report"]);
    assert!(out.contains("The job 'report' finished in "), "{out}");
    wait_for(
        "the job's output in the log",
        Duration::from_secs(30),
        || {
            let logs = platform.ok(&app_dir, &["logs", "-n", "200"]);
            (logs.contains(&format!("job report says goodbye and sees port {app_port}"))
                && logs.contains("Job report: node job.js")
                && logs.contains("Job report finished in "))
            .then_some(())
        },
    );
    let out = platform.ok(&app_dir, &["jobs", "runs", "report"]);
    assert!(
        out.contains("asked for") && out.contains("finished in "),
        "{out}"
    );

    // One that fails says so, here and where alerts go.
    let out = platform.merkeb(&app_dir, &["jobs", "run", "broken"]);
    assert!(!out.status.success(), "a failed job counted as fine");
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(said.contains("did not end well: exit code 3"), "{said}");
    let told = receiver.wait_for("word of the failed job", "\"event\":\"job_failed\"");
    assert!(
        told.contains("The job broken of web on box failed: exit code 3"),
        "{told}"
    );
    wait_for(
        "the failed job's output in the log",
        Duration::from_secs(30),
        || {
            platform
                .ok(&app_dir, &["logs", "-n", "200"])
                .contains("no luck today")
                .then_some(())
        },
    );
    // One that takes longer than it may is stopped.
    let out = platform.merkeb(&app_dir, &["jobs", "run", "slow"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("stopped after 1 s without finishing"),
        "{said}"
    );
    // Not waited for, it is asked and the command returns.
    let out = platform.ok(&app_dir, &["jobs", "run", "report", "--no-wait"]);
    assert!(out.contains("was asked to run"), "{out}");
    wait_for(
        "the second run of the report",
        Duration::from_secs(30),
        || {
            let out = platform.ok(&app_dir, &["jobs", "runs", "report"]);
            (out.matches("finished in ").count() == 2).then_some(())
        },
    );
    let out = platform.merkeb(&app_dir, &["jobs", "run", "nothing"]);
    assert!(!out.status.success());
    let said = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        said.contains("web has no job named 'nothing'") && said.contains("report"),
        "{said}"
    );
    let out = platform.merkeb(&app_dir, &["jobs", "runs", "report", "-n", "0"]);
    assert!(!out.status.success());

    // When its minute comes, a job runs by itself.
    wait_for(
        "the job that runs every minute",
        Duration::from_secs(90),
        || {
            let out = platform.merkeb(&app_dir, &["jobs", "runs", "tick"]);
            let out = String::from_utf8_lossy(&out.stdout).to_string();
            (out.contains("on time") && out.contains("finished in ")).then_some(())
        },
    );
    let out = platform.ok(&app_dir, &["jobs"]);
    let broken = out.lines().find(|line| line.contains("broken")).unwrap();
    assert!(broken.contains("failed: exit code 3"), "{out}");
    let tick = out.lines().find(|line| line.contains("tick")).unwrap();
    assert!(tick.contains("finished in "), "{out}");

    // Somebody else sees none of it.
    for args in [
        &["jobs"][..],
        &["jobs", "run", "report"],
        &["jobs", "runs", "report"],
    ] {
        let out = platform.merkeb_as("bob", &app_dir, args);
        assert!(!out.status.success(), "bob ran {args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("App not found"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Jobs run while the app does: stopped, they wait.
    platform.ok(&app_dir, &["stop"]);
    wait_for("the app to stop", Duration::from_secs(30), || {
        http_get(app_port, "/").is_none().then_some(())
    });
    let out = platform.ok(&app_dir, &["jobs"]);
    assert!(out.contains("app is stopped"), "{out}");
    let out = platform.merkeb(&app_dir, &["jobs", "run", "report"]);
    assert!(!out.status.success(), "a job of a stopped app ran");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("is stopped, and its jobs run only while it runs"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    platform.ok(&app_dir, &["start"]);
    wait_for("the app to be back", Duration::from_secs(30), || {
        http_get(app_port, "/")
    });
    // Without its jobs in merkeb.toml, the next release has none.
    fs::write(app_dir.join("merkeb.toml"), {
        let now = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
        now.split("# Once a year").next().unwrap().to_string()
    })
    .unwrap();
    platform.ok(&app_dir, &["deploy"]);
    let out = platform.ok(&app_dir, &["jobs"]);
    assert!(out.contains("web has no scheduled jobs"), "{out}");
    // What ran is still on record.
    let out = platform.ok(&app_dir, &["jobs", "runs", "broken"]);
    assert!(out.contains("failed: exit code 3"), "{out}");

    platform.ok(&root, &["alerts", "remove", "hook"]);
    let out = platform.ok(&root, &["alerts"]);
    assert!(out.contains("You are not told"), "{out}");

    // ── Teams ───────────────────────────────────────────────────────────────
    // Bob has no part in the app until it is put into a team he is in, and
    // then as far as what he is in the team goes.
    let own_answer = http_get(app_port, "/").unwrap();
    let as_bob = |args: &[&str]| -> (bool, String) {
        let out = platform.merkeb_as("bob", &app_dir, args);
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let out = platform.ok(&root, &["team", "create", "core"]);
    assert!(
        out.contains("Team 'core' created. You are its owner."),
        "{out}"
    );
    let out = platform.ok(&root, &["team", "add", "core", "bob", "--role", "viewer"]);
    assert!(
        out.contains("'bob' is a viewer of the team 'core'"),
        "{out}"
    );
    // In the team, and the app is still not his to see: it was not put in.
    let (ok, said) = as_bob(&["status"]);
    assert!(!ok && said.contains("App not found"), "{said}");
    let out = platform.ok(&app_dir, &["team", "share", "core"]);
    assert!(out.contains("web is in the team 'core'"), "{out}");

    // A viewer looks.
    let (ok, said) = as_bob(&["status"]);
    assert!(ok, "{said}");
    assert!(said.contains("core (you are a viewer; it is"), "{said}");
    let (ok, said) = as_bob(&["logs"]);
    assert!(ok, "{said}");
    let (ok, said) = as_bob(&["apps"]);
    assert!(
        ok && said.contains("web") && said.contains("team core"),
        "{said}"
    );
    for args in [
        &["restart"][..],
        &["stop"],
        &["deploy", "--force"],
        &["rollback"],
        &["secret", "set", "X=1"],
        &["registry", "login", "ghcr.io", "-u", "bob"],
        &["domain", "add", "bob.example.com"],
        &["jobs", "run", "report"],
        &["team", "unshare"],
        &["delete", "--yes"],
    ] {
        let (ok, said) = as_bob(args);
        assert!(!ok, "a viewer ran {args:?}: {said}");
        assert!(
            said.contains("You can look at 'web' but not change it")
                || said.contains("is not yours to delete or to hand on"),
            "{args:?}: {said}"
        );
    }
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some(own_answer.as_str())
    );
    // Nor does he say who is in the team.
    let (ok, said) = as_bob(&["team", "add", "core", "bob", "--role", "owner"]);
    assert!(
        !ok && said.contains("Only an owner of the team can do this"),
        "{said}"
    );
    let (ok, said) = as_bob(&["team", "show", "core"]);
    assert!(
        ok && said.contains("bob") && said.contains("viewer") && said.contains("web"),
        "{said}"
    );

    // A developer changes, and does not delete.
    platform.ok(&root, &["team", "add", "core", "bob"]);
    let (ok, said) = as_bob(&["secret", "set", "GREETING=from bob"]);
    assert!(ok, "{said}");
    wait_for(
        "the app to have Bob's secret",
        Duration::from_secs(60),
        || (http_get(app_port, "/").as_deref() == Some("from bob from the app")).then_some(()),
    );
    let (ok, said) = as_bob(&["deploy", "--force"]);
    assert!(ok, "{said}");
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("from bob from the app")
    );
    let (ok, said) = as_bob(&["secret", "remove", "GREETING"]);
    assert!(ok, "{said}");
    wait_for(
        "the app to be without Bob's secret",
        Duration::from_secs(60),
        || (http_get(app_port, "/").as_deref() == Some(own_answer.as_str())).then_some(()),
    );
    for args in [&["delete", "--yes"][..], &["team", "unshare"]] {
        let (ok, said) = as_bob(args);
        assert!(!ok, "a developer ran {args:?}: {said}");
        assert!(
            said.contains("is not yours to delete or to hand on"),
            "{said}"
        );
    }
    // What is somebody else's is not his to give to a team either.
    let (ok, said) = as_bob(&["team", "share", "core"]);
    assert!(
        !ok && said.contains("only they can put it into a team"),
        "{said}"
    );

    // A team keeps an owner, and nobody outside it knows of it.
    let out = platform.merkeb(&root, &["team", "add", "core", "admin", "--role", "viewer"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is the only owner of the team 'core'"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = platform.merkeb(&root, &["team", "add", "core", "bob", "--role", "boss"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("It is one of: viewer, developer, owner"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = platform.ok(&root, &["team", "list"]);
    assert!(out.contains("core") && out.contains("owner"), "{out}");

    // Bob leaves, and the app is out of his sight again.
    let (ok, said) = as_bob(&["team", "remove", "core", "bob"]);
    assert!(ok, "{said}");
    let (ok, said) = as_bob(&["status"]);
    assert!(!ok && said.contains("App not found"), "{said}");
    let (ok, said) = as_bob(&["team", "show", "core"]);
    assert!(!ok && said.contains("No team named 'core'"), "{said}");
    let out = platform.ok(&app_dir, &["team", "unshare"]);
    assert!(out.contains("web is in no team any more"), "{out}");
    let out = platform.ok(&root, &["team", "delete", "core"]);
    assert!(out.contains("Team 'core' deleted"), "{out}");
    assert!(
        platform
            .ok(&root, &["team", "list"])
            .contains("You are in no team")
    );

    // ── Deploys from GitLab and Bitbucket ───────────────────────────────────
    // What their pipelines are given, written beside what is there already
    // and taken out again without a trace.
    let git = |args: &[&str]| {
        let done = Command::new("git")
            .args(args)
            .current_dir(&app_dir)
            .output()
            .expect("git runs");
        assert!(done.status.success(), "git {args:?}: {done:?}");
    };
    git(&["init", "-q"]);
    git(&["remote", "add", "origin", "git@gitlab.com:ada/team/web.git"]);
    let own_pipeline = "stages: [check, ship]\ncheck:\n  stage: check\n  script:\n    - npm test\n";
    fs::write(app_dir.join(".gitlab-ci.yml"), own_pipeline).unwrap();
    let out = platform.ok(&app_dir, &["gitlab", "--branch", "main"]);
    assert!(out.contains("Wrote .gitlab/merkeb.yml"), "{out}");
    assert!(
        out.contains("Added it to what .gitlab-ci.yml includes"),
        "{out}"
    );
    assert!(
        out.contains("Created the access token 'gitlab-web'"),
        "{out}"
    );
    assert!(
        out.contains("https://gitlab.com/ada/team/web/-/settings/ci_cd"),
        "{out}"
    );
    assert!(out.contains("Every push to 'main' deploys"), "{out}");
    let job = fs::read_to_string(app_dir.join(".gitlab/merkeb.yml")).unwrap();
    // The pipeline names its own stages: the deploy is in the last of them.
    assert!(job.contains("  stage: 'ship'\n"), "{job}");
    assert!(
        job.contains(&format!(
            "export MERKEB_SERVER=''http://127.0.0.1:{}''",
            platform.api_port
        )),
        "{job}"
    );
    assert!(job.contains("    - 'merkeb deploy'\n"), "{job}");
    assert!(
        fs::read_to_string(app_dir.join(".gitlab-ci.yml"))
            .unwrap()
            .ends_with("include:\n  - local: '.gitlab/merkeb.yml'\n")
    );
    assert!(
        platform
            .ok(&root, &["token", "list"])
            .contains("gitlab-web")
    );
    let out = platform.ok(&app_dir, &["gitlab", "--remove"]);
    assert!(
        out.contains("Removed the access token 'gitlab-web'"),
        "{out}"
    );
    assert!(!app_dir.join(".gitlab").exists());
    assert_eq!(
        fs::read_to_string(app_dir.join(".gitlab-ci.yml")).unwrap(),
        own_pipeline
    );
    assert!(
        !platform
            .ok(&root, &["token", "list"])
            .contains("gitlab-web")
    );
    fs::remove_file(app_dir.join(".gitlab-ci.yml")).unwrap();
    // The wrong command for where the repository is says which is right.
    for (command, right) in [
        ("github", "merkeb gitlab"),
        ("bitbucket", "not a repository at bitbucket.org"),
    ] {
        let out = platform.merkeb(&app_dir, &[command]);
        assert!(!out.status.success(), "{command} took a GitLab repository");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(right),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    git(&[
        "remote",
        "set-url",
        "origin",
        "https://ada@bitbucket.org/ada/web.git",
    ]);
    let out = platform.ok(&app_dir, &["bitbucket", "--branch", "main"]);
    assert!(out.contains("Wrote bitbucket-pipelines.yml"), "{out}");
    assert!(
        out.contains("Created the access token 'bitbucket-web'"),
        "{out}"
    );
    assert!(out.contains("Repository variables"), "{out}");
    let pipeline = fs::read_to_string(app_dir.join("bitbucket-pipelines.yml")).unwrap();
    assert!(
        pipeline.contains("pipelines:\n  branches:\n    'main':\n      # merkeb:begin"),
        "{pipeline}"
    );
    assert!(
        pipeline.contains("            - 'merkeb deploy'\n      # merkeb:end\n"),
        "{pipeline}"
    );
    // A pipeline in which `default` runs for the branch is left alone,
    // and the step is shown to be added by hand.
    let own_pipeline =
        "pipelines:\n  default:\n    - step:\n        script:\n          - npm test\n";
    fs::write(app_dir.join("bitbucket-pipelines.yml"), own_pipeline).unwrap();
    let out = platform.ok(&app_dir, &["bitbucket", "--branch", "main"]);
    assert!(
        out.contains("bitbucket-pipelines.yml was left as it is"),
        "{out}"
    );
    assert!(out.contains("      name: Deploy with merkeb"), "{out}");
    assert_eq!(
        fs::read_to_string(app_dir.join("bitbucket-pipelines.yml")).unwrap(),
        own_pipeline
    );
    let out = platform.ok(&app_dir, &["bitbucket", "--remove"]);
    assert!(
        out.contains("Removed the access token 'bitbucket-web'"),
        "{out}"
    );
    let out = platform.ok(&app_dir, &["bitbucket", "--remove"]);
    assert!(out.contains("there was nothing to remove"), "{out}");
    fs::remove_file(app_dir.join("bitbucket-pipelines.yml")).unwrap();
    fs::remove_dir_all(app_dir.join(".git")).unwrap();

    // ── Previews ────────────────────────────────────────────────────────────
    // The project deployed a second time, beside the app: an app of its
    // own on a port of its own, with the app's secrets, and merkeb.toml
    // left as it is.
    let own = http_get(app_port, "/").unwrap();
    platform.ok(&app_dir, &["secret", "set", "GREETING=previewed"]);
    wait_for(
        "the app to have its secret",
        Duration::from_secs(60),
        || (http_get(app_port, "/").as_deref() == Some("previewed from the app")).then_some(()),
    );
    let written = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
    let out = platform.ok(&app_dir, &["deploy", "--preview", "pr-7"]);
    assert!(out.contains("Created the preview 'web-pr-7'"), "{out}");
    assert!(out.contains("Preview 'pr-7':"), "{out}");
    assert_eq!(
        fs::read_to_string(app_dir.join("merkeb.toml")).unwrap(),
        written
    );
    let preview_port = |listed: &str, name: &str| -> u16 {
        listed
            .lines()
            .find(|line| line.contains(name))
            .and_then(|line| line.rsplit_once("port "))
            .and_then(|(_, port)| port.trim().parse().ok())
            .unwrap_or_else(|| panic!("no port of {name} in: {listed}"))
    };
    let listed = platform.ok(&app_dir, &["preview", "list"]);
    assert!(listed.contains("pr-7, made "), "{listed}");
    let port7 = preview_port(&listed, "web-pr-7");
    // The app's own port is the app's: a preview is given another.
    assert_ne!(port7, app_port);
    assert_eq!(
        http_get(port7, "/").as_deref(),
        Some("previewed from the app")
    );
    assert_eq!(
        http_get(app_port, "/").as_deref(),
        Some("previewed from the app")
    );
    // The secrets it was made with are its own from then on.
    platform.ok(&app_dir, &["secret", "remove", "GREETING"]);
    wait_for(
        "the app to be without its secret",
        Duration::from_secs(60),
        || (http_get(app_port, "/").as_deref() == Some(own.as_str())).then_some(()),
    );
    assert_eq!(
        http_get(port7, "/").as_deref(),
        Some("previewed from the app")
    );
    // Deployed again with nothing changed, it is the same preview.
    let out = platform.ok(&app_dir, &["deploy", "--preview", "pr-7"]);
    assert!(out.contains("has not changed"), "{out}");
    assert!(!out.contains("Created the preview"), "{out}");
    let out = platform.merkeb(&app_dir, &["deploy", "--preview", "PR 7"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be the name of a preview"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The app is deployed as before, and is not the preview.
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("web has not changed"), "{out}");
    // A second one, and the first deleted: the second and the app stay.
    platform.ok(&app_dir, &["deploy", "--preview", "pr-8"]);
    let port8 = preview_port(&platform.ok(&app_dir, &["preview", "list"]), "web-pr-8");
    let out = platform.ok(&app_dir, &["preview", "delete", "pr-7", "--yes"]);
    assert!(
        out.contains("The preview 'pr-7' is deleted (web-pr-7)"),
        "{out}"
    );
    wait_for(
        "the deleted preview to stop",
        Duration::from_secs(30),
        || http_get(port7, "/").is_none().then_some(()),
    );
    let listed = platform.ok(&root, &["apps"]);
    assert!(
        !listed.contains("web-pr-7") && listed.contains("web-pr-8"),
        "{listed}"
    );
    assert_eq!(http_get(port8, "/").as_deref(), Some(own.as_str()));
    assert_eq!(http_get(app_port, "/").as_deref(), Some(own.as_str()));
    let out = platform.ok(&app_dir, &["preview", "delete", "pr-7", "--yes"]);
    assert!(out.contains("nothing to delete"), "{out}");
    // Somebody else has no previews of it to see or to make.
    let out = platform.merkeb_as("bob", &app_dir, &["deploy", "--preview", "pr-9"]);
    assert!(
        !out.status.success(),
        "bob made a preview of an app of ada's"
    );

    // ── Delete ──────────────────────────────────────────────────────────────
    // With the app go its previews.
    platform.ok(&app_dir, &["delete", "--yes"]);
    wait_for(
        "the preview of the deleted app to stop",
        Duration::from_secs(30),
        || http_get(port8, "/").is_none().then_some(()),
    );
    wait_for("the deleted app to stop", Duration::from_secs(30), || {
        http_get(app_port, "/").is_none().then_some(())
    });
    assert!(!platform.ok(&root, &["apps"]).contains("web"));

    // ── Who did what ────────────────────────────────────────────────────────
    let trail = platform.ok(&root, &["audit", "-n", "200"]);
    for line in [
        "added the server 'box'",
        "created the app 'web'",
        "deployed the app 'web'",
        "rolled the app 'web' back",
        "ran the job 'report' of the app 'web'",
        "ran the job 'nothing' of the app 'web'  [failed: not found]",
        "deleted the app 'web'",
        "added the alert 'hook'",
        "removed the alert 'hook'",
        // What was refused is kept too, with who tried.
        "added the server  [refused: not allowed]",
        "added the domain 'not a domain' to the app 'web'  [refused (400)]",
    ] {
        assert!(trail.contains(line), "missing {line:?} in:\n{trail}");
    }
    let bob = trail
        .lines()
        .find(|line| line.contains("added the server  [refused"))
        .unwrap();
    assert!(bob.contains(" bob "), "{bob}");
    // Reading is not recorded, and neither is what agents send.
    assert!(
        !trail.contains("GET /") && !trail.contains("/agent/"),
        "{trail}"
    );
    // Not for everybody to read.
    let out = platform.merkeb_as("bob", &root, &["audit"]);
    assert!(!out.status.success());
}

/// An app on two servers, through the commands. The agents here are
/// started by hand with a proxy that takes whatever it is given, so what
/// is checked is everything but the requests themselves, which the system
/// test sends through a real proxy on real machines.
#[test]
fn an_app_on_several_servers_through_the_cli() {
    if !node_available() {
        eprintln!("skipping: Node.js is not installed");
        return;
    }
    ensure_binaries();

    let mut platform = Platform::start();
    let root = platform.root.clone();
    let url = platform.url();
    platform.ok(
        &root,
        &[
            "register",
            "-u",
            "admin",
            "-p",
            "admin-pass-1",
            "--server",
            &url,
        ],
    );
    for (server, proxied) in [("main", true), ("second", true), ("bare", false)] {
        let out = platform.ok(&root, &["server", "create", server]);
        let api_key = out
            .lines()
            .find_map(|line| line.trim().strip_prefix("API key: "))
            .expect("server create prints the key")
            .to_string();
        platform.start_agent_named(server, &api_key, proxied);
    }
    wait_for(
        "the servers to come online",
        Duration::from_secs(60),
        || {
            (platform
                .ok(&root, &["server", "list"])
                .matches("ONLINE")
                .count()
                == 3)
                .then_some(())
        },
    );
    let proxy_of = |server: &str| {
        fs::read_to_string(root.join(format!("caddy-{server}")).join("apps.caddy"))
            .unwrap_or_default()
    };

    // No fixed port: the app is reached through the proxy on every server.
    let app_dir = root.join("spread");
    fs::create_dir_all(&app_dir).unwrap();
    fs::write(app_dir.join("server.js"), SERVER_JS).unwrap();
    let settings = |also_on: &str, command: &str| {
        let text = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap_or_default();
        let kept: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("id ") || line.starts_with("server "))
            .collect();
        fs::write(
            app_dir.join("merkeb.toml"),
            format!(
                "name = \"spread\"\ncommand = \"{command}\"\n{also_on}{}\n",
                kept.join("\n")
            ),
        )
        .unwrap();
    };

    // A server that is not there, and one without a proxy, are refused
    // before anything runs anywhere else.
    settings(
        "server = \"main\"\nalso_on = [\"nowhere\"]\n",
        "node server.js",
    );
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("Server 'nowhere' not found"), "{err}");
    settings("also_on = [\"bare\"]\n", "node server.js");
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(err.contains("The server 'bare' has no proxy"), "{err}");

    // ── On two servers ──────────────────────────────────────────────────────
    settings("also_on = [\"second\"]\n", "node server.js");
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("spread now also runs on second"), "{out}");
    assert!(
        out.contains("Running on 'main'. Waiting for 'second'"),
        "{out}"
    );
    assert!(out.contains("Running on 'second'"), "{out}");
    assert!(out.contains("is running (release v1)"), "{out}");
    let toml = fs::read_to_string(app_dir.join("merkeb.toml")).unwrap();
    assert!(toml.contains("also_on = [\"second\"]"), "{toml}");
    assert!(toml.contains("server = \"main\""), "{toml}");

    let status = platform.ok(&app_dir, &["status"]);
    assert!(status.contains("On second"), "{status}");
    let apps = platform.ok(&root, &["apps"]);
    assert!(apps.contains("main +second"), "{apps}");
    // Each server's lines say where they are from.
    let logs = wait_for("lines from both servers", Duration::from_secs(60), || {
        let logs = platform.ok(&app_dir, &["logs", "-n", "200"]);
        (logs.contains("[main] listening on") && logs.contains("[second] listening on"))
            .then_some(logs)
    });
    assert!(!logs.contains("[bare]"), "{logs}");

    // The other server answers only its first one, and proves itself with
    // files that are there for the proxy.
    let inner = wait_for(
        "the other server to open the app to the first",
        Duration::from_secs(60),
        || {
            let config = proxy_of("second");
            config.contains(".merkeb.internal {").then_some(config)
        },
    );
    assert!(inner.contains("mode require_and_verify"), "{inner}");
    assert!(
        inner.contains("header_up Host {http.request.header.X-Merkeb-Host}"),
        "{inner}"
    );
    for file in ["ca.pem", "cert.pem", "key.pem"] {
        let path = root.join("caddy-second").join("mesh").join(file);
        let text = fs::read_to_string(&path).unwrap_or_default();
        assert!(
            text.starts_with("-----BEGIN "),
            "{} is not there",
            path.display()
        );
    }
    // The two prove themselves with certificates of their own, signed by
    // the same authority.
    let read = |server: &str, file: &str| {
        fs::read_to_string(root.join(format!("caddy-{server}")).join("mesh").join(file)).unwrap()
    };
    assert_eq!(read("main", "ca.pem"), read("second", "ca.pem"));
    assert_ne!(read("main", "cert.pem"), read("second", "cert.pem"));
    assert_ne!(read("main", "key.pem"), read("second", "key.pem"));

    // ── A release that fails never reaches the other server ────────────────
    settings("also_on = [\"second\"]\n", "node missing.js");
    let out = platform.merkeb(&app_dir, &["deploy"]);
    assert!(
        !out.status.success(),
        "a release that cannot start must fail"
    );
    let status = platform.ok(&app_dir, &["status"]);
    assert!(status.contains("On second"), "{status}");
    let line = status
        .lines()
        .find(|line| line.contains("On second"))
        .unwrap();
    assert!(line.contains("RUNNING"), "{status}");
    assert!(proxy_of("second").contains(".merkeb.internal {"));

    // ── A good one goes to both, the first server first ────────────────────
    settings("also_on = [\"second\"]\n", "node server.js");
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("Running on 'second'"), "{out}");
    let status = platform.ok(&app_dir, &["status"]);
    let line = status
        .lines()
        .find(|line| line.contains("On second"))
        .unwrap();
    assert!(
        line.contains("RUNNING") && !line.contains("(release v"),
        "{status}"
    );

    // Stopping and starting on both is left to the system test: here the
    // two servers are one machine, and started at the same moment they
    // would reach for the same port.

    // A preview of it runs beside the first server only.
    let out = platform.ok(&app_dir, &["deploy", "--preview", "pr-3"]);
    assert!(!out.contains("also runs on"), "{out}");
    let apps = platform.ok(&root, &["apps"]);
    let preview = apps
        .lines()
        .find(|line| line.contains("spread-pr-3"))
        .unwrap();
    assert!(!preview.contains("+second"), "{apps}");
    platform.ok(&app_dir, &["preview", "delete", "pr-3", "--yes"]);

    // ── Back to one server ──────────────────────────────────────────────────
    settings("", "node server.js");
    let out = platform.ok(&app_dir, &["deploy"]);
    assert!(out.contains("spread no longer runs on second"), "{out}");
    wait_for(
        "the other server to let go of the app",
        Duration::from_secs(60),
        || (!proxy_of("second").contains(".merkeb.internal {")).then_some(()),
    );
    let status = platform.ok(&app_dir, &["status"]);
    assert!(!status.contains("On second"), "{status}");
    assert!(
        platform
            .ok(&root, &["audit"])
            .contains("set the servers of")
    );

    platform.ok(&app_dir, &["delete", "--yes"]);
}
