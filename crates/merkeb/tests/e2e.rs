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

struct Platform {
    root: PathBuf,
    api_port: u16,
    merkebd: Child,
    agent: Option<Child>,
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

    // ── Delete ──────────────────────────────────────────────────────────────
    platform.ok(&app_dir, &["delete", "--yes"]);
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
        "deleted the app 'web'",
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
