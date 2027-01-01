//! `merkeb dashboard` — the apps, databases and servers in a browser.
//!
//! The page is served from this computer alone, for as long as the command
//! runs, and talks to the server through this program with the login the
//! CLI has. The server gets no new door, and the page no login of its own.

use crate::api::ApiClient;
use crate::commands::auth_cmd;
use crate::{auth, output};
use anyhow::{Context, Result, anyhow, bail};
use reqwest::Method;
use std::io::Read;
use std::sync::{Arc, RwLock};
use tokio::runtime::Handle;
use uuid::Uuid;

const PAGE: &str = include_str!("../dashboard.html");
/// The header the page proves itself with on every request.
const KEY_HEADER: &str = "X-Merkeb-Key";
const DEFAULT_PORT: u16 = 4770;
/// More than any request the page makes.
const BODY_LIMIT: usize = 1 << 20;
const THREADS: usize = 8;

const HTML: &str = "text/html; charset=utf-8";
const JSON: &str = "application/json";

/// A request as the dashboard looks at it.
pub struct Asked<'a> {
    pub method: &'a str,
    /// Path and query, as sent.
    pub url: &'a str,
    pub host: Option<&'a str>,
    pub origin: Option<&'a str>,
    pub key: Option<&'a str>,
    pub body: Vec<u8>,
}

#[derive(Debug, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

fn refusal(status: u16, why: &str) -> Reply {
    Reply {
        status,
        content_type: JSON,
        body: serde_json::to_vec(&shared::ErrorBody {
            error: why.to_string(),
        })
        .unwrap_or_default(),
    }
}

/// Whether two strings are the same, taking as long whatever differs.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |differs, (x, y)| differs | (x ^ y))
            == 0
}

/// Passes a request on to the server: method, path and body in, status
/// and body out.
pub type Upstream<'a> = &'a dyn Fn(Method, &str, Option<Vec<u8>>) -> Result<(u16, Vec<u8>)>;

/// What decides who the dashboard answers.
pub struct Door {
    /// Made anew each time the dashboard starts, and given to the page in
    /// the address it is opened with.
    key: String,
    port: u16,
    /// Who is logged in and where, for the page to show.
    session: Vec<u8>,
}

impl Door {
    pub fn new(key: String, port: u16, session: &serde_json::Value) -> Self {
        Self {
            key,
            port,
            session: serde_json::to_vec(session).unwrap_or_default(),
        }
    }

    /// The names this computer has for the dashboard. A page of another
    /// site that was pointed at this computer does not come under them.
    fn hosts(&self) -> [String; 2] {
        [
            format!("127.0.0.1:{}", self.port),
            format!("localhost:{}", self.port),
        ]
    }

    /// Answer a request. `upstream` passes one on to the server and gives
    /// back its status and body.
    pub fn answer(&self, asked: Asked, upstream: Upstream) -> Reply {
        let hosts = self.hosts();
        if !asked
            .host
            .is_some_and(|host| hosts.iter().any(|name| name.eq_ignore_ascii_case(host)))
        {
            return refusal(403, "This dashboard answers only on this computer.");
        }
        let path = asked.url.split('?').next().unwrap_or(asked.url);

        if asked.method == "GET" && (path == "/" || path == "/index.html") {
            return Reply {
                status: 200,
                content_type: HTML,
                body: PAGE.as_bytes().to_vec(),
            };
        }
        if path != "/local/session" && !path.starts_with("/api/") {
            return refusal(404, "There is nothing here.");
        }

        // Everything past the page itself is for the page alone.
        if !asked.key.is_some_and(|key| same(key, &self.key)) {
            return refusal(
                401,
                "This page was not opened by `merkeb dashboard`, or by an earlier run of it. Use the address the command prints.",
            );
        }
        if asked.origin.is_some_and(|origin| {
            !hosts
                .iter()
                .any(|name| origin.eq_ignore_ascii_case(&format!("http://{name}")))
        }) {
            return refusal(403, "This request comes from another site.");
        }

        if path == "/local/session" {
            return Reply {
                status: 200,
                content_type: JSON,
                body: self.session.clone(),
            };
        }

        let Ok(method) = asked.method.parse::<Method>() else {
            return refusal(405, "The dashboard does not make requests of that kind.");
        };
        if ![Method::GET, Method::POST, Method::PUT, Method::DELETE].contains(&method) {
            return refusal(405, "The dashboard does not make requests of that kind.");
        }
        // The part after /api is the server's own path.
        let target = &asked.url["/api".len()..];
        let target_path = &path["/api".len()..];
        // Only what the page asks for is passed on, and a path that walks
        // upwards could end somewhere else.
        if !allowed(&method, target_path)
            || target_path
                .split('/')
                .any(|part| part == ".." || part == ".")
            || target_path.contains('\\')
            || target_path.contains('%')
        {
            return refusal(403, "The dashboard does not reach that part of the server.");
        }
        let body = (!asked.body.is_empty()).then_some(asked.body);
        match upstream(method, target, body) {
            Ok((status, body)) => Reply {
                status,
                content_type: JSON,
                body,
            },
            Err(e) => refusal(502, &format!("{e:#}")),
        }
    }
}

/// Whether this is a request the page makes. What it never asks for is
/// passed on for nobody: the addresses of databases, access tokens, keys,
/// other people's accounts, and what agents say to the server.
fn allowed(method: &Method, path: &str) -> bool {
    let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    matches!(
        (method.as_str(), parts.as_slice()),
        (
            "GET",
            ["apps" | "databases" | "servers" | "audit" | "alerts"]
        ) | ("POST", ["alerts"])
            | ("POST", ["alerts", _, "test"])
            | ("DELETE", ["alerts", _])
            | ("GET" | "DELETE", ["apps" | "databases", _])
            | (
                "GET",
                [
                    "apps",
                    _,
                    "logs" | "metrics" | "releases" | "domains" | "secrets" | "registries"
                ]
            )
            | (
                "POST",
                [
                    "apps",
                    _,
                    "start" | "stop" | "restart" | "rollback" | "domains"
                ]
            )
            | ("GET", ["apps", _, "jobs"])
            | ("GET", ["apps", _, "jobs", _, "runs"])
            | ("POST", ["apps", _, "jobs", _, "run"])
            | ("PUT" | "DELETE", ["apps", _, "secrets" | "registries", _])
            | ("DELETE", ["apps", _, "domains", _])
            | ("GET" | "POST", ["databases", _, "backups"])
            | ("GET", ["databases", _, "backups" | "restores", _])
            | ("POST", ["databases", _, "restores"])
    )
}

/// Open an address in the browser the person uses.
fn open_browser(url: &str) -> bool {
    use std::process::{Command, Stdio};
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn listen(port: Option<u16>) -> Result<tiny_http::Server> {
    let bind = |port: u16| tiny_http::Server::http(("127.0.0.1", port));
    match port {
        Some(port) => bind(port).map_err(|e| {
            anyhow!("Port {port} cannot be used ({e}). Leave --port out to have one chosen.")
        }),
        // The usual port, so the address stays the same from one run to
        // the next, or else any free one.
        None => bind(DEFAULT_PORT)
            .or_else(|_| bind(0))
            .map_err(|e| anyhow!("Could not open a port on this computer: {e}")),
    }
}

fn header(request: &tiny_http::Request, name: &'static str) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|header| header.field.equiv(name))
        .map(|header| header.value.as_str().to_string())
}

type Shared = Arc<RwLock<Arc<ApiClient>>>;

fn serve(server: &tiny_http::Server, door: &Door, client: &Shared, runtime: &Handle) {
    while let Ok(mut request) = server.recv() {
        let method = request.method().as_str().to_string();
        let url = request.url().to_string();
        let host = header(&request, "Host");
        let origin = header(&request, "Origin");
        let key = header(&request, KEY_HEADER);
        let mut body = Vec::new();
        let read = request
            .as_reader()
            .take(BODY_LIMIT as u64 + 1)
            .read_to_end(&mut body);
        let reply = if read.is_err() || body.len() > BODY_LIMIT {
            refusal(413, "That is more than the dashboard sends.")
        } else {
            door.answer(
                Asked {
                    method: &method,
                    url: &url,
                    host: host.as_deref(),
                    origin: origin.as_deref(),
                    key: key.as_deref(),
                    body,
                },
                &|method, path, body| {
                    let client = client
                        .read()
                        .map_err(|_| anyhow!("The dashboard lost its login"))?
                        .clone();
                    runtime.block_on(client.forward(method, path, body))
                },
            )
        };

        let mut response =
            tiny_http::Response::from_data(reply.body).with_status_code(reply.status);
        for (name, value) in [
            ("Content-Type", reply.content_type),
            // Nothing the page shows is kept by the browser, and the page
            // loads nothing from anywhere else and sits in no other page.
            ("Cache-Control", "no-store"),
            ("X-Content-Type-Options", "nosniff"),
            ("X-Frame-Options", "DENY"),
            ("Referrer-Policy", "no-referrer"),
            (
                "Content-Security-Policy",
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
        ] {
            if let Ok(header) = tiny_http::Header::from_bytes(name, value) {
                response.add_header(header);
            }
        }
        let _ = request.respond(response);
    }
}

pub async fn run(port: Option<u16>, no_open: bool) -> Result<()> {
    let login = auth::require_login()?;
    let client = ApiClient::with_credentials(&login)?;
    let me: serde_json::Value = client.get("/auth/me").await?;
    let session = serde_json::json!({
        "server": client.server(),
        "username": me["username"],
        "is_admin": me["is_admin"],
        "version": crate::releases::VERSION,
    });

    let server = Arc::new(listen(port)?);
    let port = server
        .server_addr()
        .to_ip()
        .map(|address| address.port())
        .context("The dashboard's port could not be read")?;
    let key = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let address = format!("http://127.0.0.1:{port}");
    // After the #, where a browser keeps it to itself: it is sent to no
    // server and is in no log.
    let opening = format!("{address}/#key={key}");
    let door = Arc::new(Door::new(key, port, &session));
    let client: Shared = Arc::new(RwLock::new(Arc::new(client)));

    let runtime = Handle::current();
    for _ in 0..THREADS {
        let (server, door, client, runtime) = (
            server.clone(),
            door.clone(),
            client.clone(),
            runtime.clone(),
        );
        std::thread::spawn(move || serve(&server, &door, &client, &runtime));
    }

    // A dashboard left open stays logged in, as the CLI does while in use.
    let renewed = client.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
            auth_cmd::renew_login().await;
            if let (Ok(fresh), Ok(mut held)) = (ApiClient::from_login(), renewed.write()) {
                *held = Arc::new(fresh);
            }
        }
    });

    output::success(&format!(
        "The dashboard of {} is at {address}",
        session["server"].as_str().unwrap_or("the server")
    ));
    if no_open || !open_browser(&opening) {
        output::info("Open it with this address, which holds the key to it:");
    } else {
        output::info("It is open in your browser. To open it again:");
    }
    println!("  {opening}");
    output::hint("It answers only this computer, and stops when you press Ctrl+C.");

    if tokio::signal::ctrl_c().await.is_err() {
        bail!("Could not wait for Ctrl+C");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const KEY: &str = "0123456789abcdef";

    fn door() -> Door {
        Door::new(
            KEY.to_string(),
            4770,
            &serde_json::json!({ "username": "ada" }),
        )
    }

    fn asked<'a>(method: &'a str, url: &'a str) -> Asked<'a> {
        Asked {
            method,
            url,
            host: Some("127.0.0.1:4770"),
            origin: None,
            key: Some(KEY),
            body: Vec::new(),
        }
    }

    /// A server that must not be asked anything.
    fn untouched(_: Method, path: &str, _: Option<Vec<u8>>) -> Result<(u16, Vec<u8>)> {
        panic!("{path} was passed on to the server")
    }

    fn error_of(reply: &Reply) -> String {
        serde_json::from_slice::<shared::ErrorBody>(&reply.body)
            .unwrap()
            .error
    }

    #[test]
    fn the_page_is_given_without_a_key_and_holds_none() {
        let mut request = asked("GET", "/");
        request.key = None;
        let reply = door().answer(request, &untouched);
        assert_eq!((reply.status, reply.content_type), (200, HTML));
        assert!(!String::from_utf8(reply.body).unwrap().contains(KEY));
    }

    #[test]
    fn a_request_is_passed_on_as_it_was_made() {
        let seen = RefCell::new(Vec::new());
        let mut request = asked("PUT", "/api/apps/1/secrets/KEY?restart=true");
        request.origin = Some("http://127.0.0.1:4770");
        request.body = b"{\"value\":\"x\"}".to_vec();
        let reply = door().answer(request, &|method, path, body| {
            seen.borrow_mut().push((method, path.to_string(), body));
            Ok((201, b"{\"restarted\":true}".to_vec()))
        });
        assert_eq!(
            reply,
            Reply {
                status: 201,
                content_type: JSON,
                body: b"{\"restarted\":true}".to_vec()
            }
        );
        assert_eq!(
            seen.into_inner(),
            [(
                Method::PUT,
                "/apps/1/secrets/KEY?restart=true".to_string(),
                Some(b"{\"value\":\"x\"}".to_vec())
            )]
        );
    }

    #[test]
    fn a_refusal_of_the_server_reaches_the_page_as_it_is() {
        let reply = door().answer(asked("GET", "/api/apps/1"), &|_, _, body| {
            assert_eq!(body, None);
            Ok((404, b"{\"error\":\"No such app\"}".to_vec()))
        });
        assert_eq!(reply.status, 404);
        assert_eq!(error_of(&reply), "No such app");
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_said_so() {
        let reply = door().answer(asked("GET", "/api/apps"), &|_, _, _| {
            Err(anyhow!("Cannot reach the server"))
        });
        assert_eq!(reply.status, 502);
        assert_eq!(error_of(&reply), "Cannot reach the server");
    }

    #[test]
    fn nothing_is_passed_on_without_the_key() {
        for key in [None, Some(""), Some("0123456789abcdeg"), Some("0123")] {
            for url in ["/api/apps", "/local/session"] {
                let mut request = asked("GET", url);
                request.key = key;
                assert_eq!(door().answer(request, &untouched).status, 401, "{key:?}");
            }
        }
    }

    #[test]
    fn another_site_gets_nothing_even_with_the_key() {
        // A name another site gave this computer, to reach it from a page.
        for host in [None, Some("evil.example:4770"), Some("127.0.0.1:9999")] {
            let mut request = asked("GET", "/api/apps");
            request.host = host;
            assert_eq!(door().answer(request, &untouched).status, 403, "{host:?}");
            let mut page = asked("GET", "/");
            page.host = host;
            assert_eq!(door().answer(page, &untouched).status, 403, "{host:?}");
        }
        for origin in ["https://evil.example", "http://127.0.0.1:9999", "null"] {
            let mut request = asked("POST", "/api/apps/1/stop");
            request.origin = Some(origin);
            assert_eq!(door().answer(request, &untouched).status, 403, "{origin}");
        }
    }

    #[test]
    fn localhost_is_this_computer_too() {
        let mut request = asked("GET", "/local/session");
        request.host = Some("LOCALHOST:4770");
        request.origin = Some("http://localhost:4770");
        let reply = door().answer(request, &untouched);
        assert_eq!(reply.status, 200);
        assert_eq!(reply.body, b"{\"username\":\"ada\"}");
    }

    #[test]
    fn what_agents_say_to_the_server_is_out_of_reach() {
        for url in [
            "/api/agent/spec",
            "/api/agent",
            "/api/apps/../agent/spec",
            "/api/apps/./x",
            "/api/apps/%2e%2e/agent/spec",
            "/api/apps\\..\\agent",
        ] {
            assert_eq!(
                door().answer(asked("GET", url), &untouched).status,
                403,
                "{url}"
            );
        }
    }

    #[test]
    fn what_the_page_never_asks_for_is_passed_on_for_nobody() {
        for (method, url) in [
            // The address of a database, with its password.
            ("GET", "/api/databases/shop/url"),
            // A new access token, a new server's key, the key to backups.
            ("POST", "/api/auth/tokens"),
            ("POST", "/api/servers"),
            ("GET", "/api/offsite/key"),
            ("GET", "/api/snapshot"),
            ("GET", "/api/databases/shop/backups/1/file"),
            // Other people's accounts.
            ("GET", "/api/users"),
            ("PUT", "/api/users/ada/password"),
            ("POST", "/api/auth/password"),
            ("DELETE", "/api/servers/main"),
            ("POST", "/api/apps"),
            ("POST", "/api/apps/1/releases"),
        ] {
            assert_eq!(
                door().answer(asked(method, url), &untouched).status,
                403,
                "{method} {url}"
            );
        }
    }

    #[test]
    fn every_request_of_the_page_is_one_it_may_make() {
        // Each call the page makes: api("POST", `/apps/${id}/stop`) and
        // get(`/apps/${id}`), with what is filled in replaced by a word.
        let call = |text: &str, start: &str, method: &str| -> Vec<(String, String)> {
            text.split(start)
                .skip(1)
                .filter_map(|rest| {
                    let (method, rest) = match method {
                        "" => {
                            let (method, rest) = rest.split_once("\", ")?;
                            (method.to_string(), rest)
                        }
                        method => (method.to_string(), rest),
                    };
                    let quote = rest.chars().next()?;
                    let path = rest[1..].split(quote).next()?;
                    let path = path.split('?').next()?;
                    let mut plain = String::new();
                    let mut rest = path;
                    while let Some((before, after)) = rest.split_once("${") {
                        plain.push_str(before);
                        plain.push('x');
                        rest = after.split_once('}')?.1;
                    }
                    plain.push_str(rest);
                    Some((method, plain))
                })
                .collect()
        };
        let mut calls = call(PAGE, "api(\"", "");
        calls.extend(call(PAGE, "get(", "GET"));
        calls.retain(|(_, path)| path.starts_with('/') && !path.starts_with("/local/"));
        assert!(calls.len() >= 20, "{calls:?}");
        for (method, path) in calls {
            assert!(
                allowed(&method.parse().unwrap(), &path),
                "the page asks for {method} {path}, which is not passed on"
            );
        }
    }

    #[test]
    fn only_the_requests_the_page_makes_are_made() {
        for method in ["PATCH", "OPTIONS", "TRACE", "CONNECT", "what ever"] {
            assert_eq!(
                door().answer(asked(method, "/api/apps"), &untouched).status,
                405,
                "{method}"
            );
        }
        for url in ["/apps", "/api", "/local/other", "/dashboard.html"] {
            assert_eq!(
                door().answer(asked("GET", url), &untouched).status,
                404,
                "{url}"
            );
        }
        assert_eq!(door().answer(asked("POST", "/"), &untouched).status, 404);
    }

    #[test]
    fn the_page_loads_nothing_from_elsewhere() {
        for elsewhere in ["src=\"http", "href=\"http", "url(http", "@import"] {
            assert!(!PAGE.contains(elsewhere), "{elsewhere}");
        }
        // What the server sends is put on the page as text, never as HTML.
        assert!(!PAGE.contains("innerHTML"));
        assert!(!PAGE.contains("document.write"));
        assert!(!PAGE.contains("eval("));
    }
}
