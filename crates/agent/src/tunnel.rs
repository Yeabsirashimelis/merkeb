//! The way between the servers of an app to its database.
//!
//! A database answers on its own server only. An app that also runs on
//! other servers finds it there on a port of 127.0.0.1: what an app sends
//! to that port goes to the database's server, over HTTPS on the port the
//! servers already ask each other on, each side showing its certificate.
//! There the proxy hands the connection to this agent's door, which lets
//! through who knows what the control server told the two servers, and
//! joins the connection to the database.

use crate::proxy::MeshFiles;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use shared::{DOOR_HOST, DOOR_PROTOCOL, Door, Tunnel};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{Certificate, ClientConfig, PrivateKey, RootCertStore, ServerName};
use uuid::Uuid;

/// How long the other side has to say what it wants, or to answer.
const PATIENCE: Duration = Duration::from_secs(15);
/// The most a request or an answer may say before its end.
const HEAD_LIMIT: usize = 16 * 1024;
/// How often the same trouble is written down.
const SAY_EVERY: Duration = Duration::from_secs(60);

type Doors = Arc<Mutex<HashMap<Uuid, Door>>>;

/// What was last asked for, kept so that apps find their database after a
/// restart also while the control server cannot be asked.
#[derive(Serialize, Deserialize, Default, PartialEq, Clone)]
struct Asked {
    doors: Vec<Door>,
    tunnels: Vec<Tunnel>,
}

pub struct Passages {
    /// The machine of the control server, as this agent reaches it.
    control: Option<String>,
    mesh: MeshFiles,
    remembered: PathBuf,
    asked: Asked,
    doors: Doors,
    /// Where the door listens once a database here is reached by others.
    door: Option<(u16, JoinHandle<()>)>,
    tunnels: HashMap<Uuid, (Tunnel, JoinHandle<()>)>,
    /// The port the other servers are asked on.
    port: u16,
}

impl Passages {
    /// `server` is the address of the control server; `remembered` a file
    /// of this agent's own.
    pub async fn start(server: &str, mesh: MeshFiles, remembered: PathBuf) -> Self {
        let mut passages = Self {
            control: host_of(server),
            mesh,
            remembered,
            asked: Asked::default(),
            doors: Doors::default(),
            door: None,
            tunnels: HashMap::new(),
            port: 443,
        };
        if let Some(asked) = std::fs::read(&passages.remembered)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Asked>(&bytes).ok())
        {
            passages.set(asked).await;
        }
        passages
    }

    /// Take what the control server asks for now.
    pub async fn apply(&mut self, doors: Vec<Door>, tunnels: Vec<Tunnel>) {
        let asked = Asked { doors, tunnels };
        if asked == self.asked {
            return;
        }
        match serde_json::to_vec(&asked) {
            Ok(bytes) => {
                if let Err(e) = crate::sandbox::write_private(&self.remembered, &bytes) {
                    eprintln!("Could not remember the ways to databases: {e}");
                }
            }
            Err(e) => eprintln!("Could not remember the ways to databases: {e}"),
        }
        self.set(asked).await;
    }

    async fn set(&mut self, asked: Asked) {
        *self.doors.lock().unwrap() = asked
            .doors
            .iter()
            .map(|door| (door.database, door.clone()))
            .collect();
        if !asked.doors.is_empty() && self.door.is_none() {
            match TcpListener::bind(("127.0.0.1", 0)).await {
                Ok(listener) => match listener.local_addr() {
                    Ok(address) => {
                        let doors = self.doors.clone();
                        self.door =
                            Some((address.port(), tokio::spawn(keep_door(listener, doors))));
                    }
                    Err(e) => eprintln!("Could not open the door to databases here: {e}"),
                },
                Err(e) => eprintln!("Could not open the door to databases here: {e}"),
            }
        }

        self.tunnels.retain(|id, (tunnel, task)| {
            let stays = asked
                .tunnels
                .iter()
                .any(|t| t.database == *id && t == tunnel);
            if !stays {
                task.abort();
            }
            stays
        });
        for tunnel in &asked.tunnels {
            if self.tunnels.contains_key(&tunnel.database) {
                continue;
            }
            let Some(to) = tunnel.to.clone().or_else(|| self.control.clone()) else {
                eprintln!(
                    "A database on another server cannot be reached: its server has no address"
                );
                continue;
            };
            let task = tokio::spawn(keep_tunnel(
                tunnel.clone(),
                to,
                self.port,
                self.mesh.clone(),
            ));
            self.tunnels.insert(tunnel.database, (tunnel.clone(), task));
        }
        self.asked = asked;
    }

    /// Where the proxy hands over connections for databases here, while
    /// any is reached by other servers.
    pub fn door_port(&self) -> Option<u16> {
        match self.asked.doors.is_empty() {
            true => None,
            false => self.door.as_ref().map(|(port, _)| *port),
        }
    }
}

impl Drop for Passages {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.door {
            task.abort();
        }
        for (_, task) in self.tunnels.values() {
            task.abort();
        }
    }
}

/// The machine a URL names.
pub fn host_of(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    Some(url.host_str()?.trim_matches(['[', ']']).to_string())
}

/// Write trouble down, but the same kind not more than once a minute: an
/// app that keeps trying would fill the journal.
fn say(last: &Mutex<Option<Instant>>, what: impl FnOnce() -> String) {
    let mut last = last.lock().unwrap();
    if last.is_none_or(|at| at.elapsed() >= SAY_EVERY) {
        *last = Some(Instant::now());
        eprintln!("{}", what());
    }
}

/// Read up to the empty line that ends a request or an answer. Returns
/// what came before it, and what had already arrived after it.
async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> Result<(String, Vec<u8>)> {
    let mut read = Vec::new();
    let mut buffer = [0u8; 2048];
    loop {
        if let Some(end) = read.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = read.split_off(end + 4);
            read.truncate(end);
            return Ok((String::from_utf8_lossy(&read).into_owned(), rest));
        }
        if read.len() > HEAD_LIMIT {
            bail!("too much was said before the end");
        }
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            bail!("the connection ended early");
        }
        read.extend_from_slice(&buffer[..count]);
    }
}

/// The value of a header, whatever case its name is written in.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// Whether two texts are the same, taking as long whatever they differ in.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |differ, (x, y)| differ | (x ^ y))
            == 0
}

/// Pass everything between the two until either ends.
async fn join<A, B>(a: &mut A, b: &mut B)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::io::copy_bidirectional(a, b).await;
    let _ = a.shutdown().await;
    let _ = b.shutdown().await;
}

// ── The door: on the server a database is on ───────────────────────────────

async fn keep_door(listener: TcpListener, doors: Doors) {
    let said = Arc::new(Mutex::new(None));
    loop {
        let Ok((connection, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let doors = doors.clone();
        let said = said.clone();
        tokio::spawn(async move {
            if let Err(e) = let_in(connection, doors).await {
                say(&said, || {
                    format!("A server was not let through to a database: {e:#}")
                });
            }
        });
    }
}

async fn refuse(connection: &mut TcpStream, status: &str) {
    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = connection.write_all(answer.as_bytes()).await;
    let _ = connection.shutdown().await;
}

/// Answer one connection the proxy handed over: join it to the database
/// it asks for, when it knows what it has to.
async fn let_in(mut connection: TcpStream, doors: Doors) -> Result<()> {
    let _ = connection.set_nodelay(true);
    let (head, rest) = tokio::time::timeout(PATIENCE, read_head(&mut connection))
        .await
        .map_err(|_| anyhow!("it did not say what it wanted"))??;
    let asked = head
        .lines()
        .next()
        .and_then(|line| {
            let mut words = line.split(' ');
            (words.next() == Some("GET"))
                .then(|| words.next())
                .flatten()
        })
        .and_then(|path| path.trim_start_matches('/').parse::<Uuid>().ok());
    let turns = header(&head, "upgrade").is_some_and(|to| to.eq_ignore_ascii_case(DOOR_PROTOCOL));
    let shown = header(&head, "authorization").and_then(|value| value.strip_prefix("Bearer "));
    let door = asked.and_then(|id| doors.lock().unwrap().get(&id).cloned());
    let (Some(door), Some(shown), true) = (door, shown, turns) else {
        refuse(&mut connection, "404 Not Found").await;
        bail!("it asked for nothing that is here");
    };
    if !same(shown, &door.token) {
        refuse(&mut connection, "403 Forbidden").await;
        bail!("it does not know what it has to");
    }
    let port = u16::try_from(door.port).context("the database has no port")?;
    let mut database = match TcpStream::connect(("127.0.0.1", port)).await {
        Ok(database) => database,
        Err(e) => {
            refuse(&mut connection, "502 Bad Gateway").await;
            bail!("the database does not answer on port {port}: {e}");
        }
    };
    let _ = database.set_nodelay(true);
    let answer = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {DOOR_PROTOCOL}\r\n\r\n"
    );
    connection.write_all(answer.as_bytes()).await?;
    database.write_all(&rest).await?;
    join(&mut connection, &mut database).await;
    Ok(())
}

// ── The tunnel: on another server of the app ───────────────────────────────

/// What this server shows the database's server, and checks it by.
fn connector(mesh: &MeshFiles) -> Result<TlsConnector> {
    let read = |path: &PathBuf| {
        std::fs::read(path).with_context(|| format!("could not read {}", path.display()))
    };
    let mut roots = RootCertStore::empty();
    for der in rustls_pemfile::certs(&mut read(&mesh.ca)?.as_slice())? {
        roots.add(&Certificate(der))?;
    }
    let certs = rustls_pemfile::certs(&mut read(&mesh.cert)?.as_slice())?
        .into_iter()
        .map(Certificate)
        .collect();
    let key = rustls_pemfile::pkcs8_private_keys(&mut read(&mesh.key)?.as_slice())?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("{} holds no key", mesh.key.display()))?;
    let config = ClientConfig::builder()
        .with_safe_defaults()
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, PrivateKey(key))?;
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn keep_tunnel(tunnel: Tunnel, to: String, port: u16, mesh: MeshFiles) {
    let said = Arc::new(Mutex::new(None));
    let listener = loop {
        let bound = match u16::try_from(tunnel.listen) {
            Ok(listen) => TcpListener::bind(("127.0.0.1", listen))
                .await
                .map_err(|e| e.to_string()),
            Err(_) => Err("it is no port".to_string()),
        };
        match bound {
            Ok(listener) => break listener,
            Err(e) => {
                say(&said, || {
                    format!(
                        "Port {} cannot be opened for a database on another server: {e}",
                        tunnel.listen
                    )
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    };
    let tunnel = Arc::new(tunnel);
    let to = Arc::new(to);
    let mesh = Arc::new(mesh);
    loop {
        let Ok((connection, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        };
        let (tunnel, to, mesh, said) = (tunnel.clone(), to.clone(), mesh.clone(), said.clone());
        tokio::spawn(async move {
            if let Err(e) = carry(connection, &tunnel, &to, port, &mesh).await {
                say(&said, || {
                    format!("The database on the server at {to} could not be reached: {e:#}")
                });
            }
        });
    }
}

/// Take one connection of an app to the database's server.
async fn carry(
    mut connection: TcpStream,
    tunnel: &Tunnel,
    to: &str,
    port: u16,
    mesh: &MeshFiles,
) -> Result<()> {
    let _ = connection.set_nodelay(true);
    let reach = async {
        let stream = TcpStream::connect((to, port))
            .await
            .with_context(|| format!("port {port} there does not answer"))?;
        let _ = stream.set_nodelay(true);
        let name = ServerName::try_from(DOOR_HOST).map_err(|e| anyhow!("{e}"))?;
        let mut stream = connector(mesh)?
            .connect(name, stream)
            .await
            .context("the two servers do not know each other")?;
        let request = format!(
            "GET /{} HTTP/1.1\r\nHost: {DOOR_HOST}\r\nConnection: Upgrade\r\nUpgrade: {DOOR_PROTOCOL}\r\nAuthorization: Bearer {}\r\n\r\n",
            tunnel.database, tunnel.token
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let (head, rest) = read_head(&mut stream).await?;
        let first = head.lines().next().unwrap_or_default();
        if first.split(' ').nth(1) != Some("101") {
            bail!("it answered '{first}'");
        }
        Ok((stream, rest))
    };
    let (mut stream, rest) = tokio::time::timeout(PATIENCE, reach)
        .await
        .map_err(|_| anyhow!("it took too long to answer"))??;
    connection.write_all(&rest).await?;
    join(&mut connection, &mut stream).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
        KeyUsagePurpose,
    };
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::ServerConfig;
    use tokio_rustls::rustls::server::AllowAnyAuthenticatedClient;

    /// An authority and a server certificate signed by it, as the control
    /// server makes them.
    struct Identity {
        ca: String,
        cert: String,
        key: String,
    }

    fn authority() -> (CertificateParams, KeyPair, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let pem = params.self_signed(&key).unwrap().pem();
        (params, key, pem)
    }

    fn identity() -> Identity {
        let (params, ca_key, ca) = authority();
        let issuer = Issuer::new(params, ca_key);
        let key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(vec![format!("*.{}", shared::INNER_DOMAIN)]).unwrap();
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let cert = params.signed_by(&key, &issuer).unwrap().pem();
        Identity {
            ca,
            cert,
            key: key.serialize_pem(),
        }
    }

    fn files(dir: &std::path::Path, identity: &Identity) -> MeshFiles {
        std::fs::create_dir_all(dir).unwrap();
        let files = MeshFiles {
            ca: dir.join("ca.pem"),
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        };
        std::fs::write(&files.ca, &identity.ca).unwrap();
        std::fs::write(&files.cert, &identity.cert).unwrap();
        std::fs::write(&files.key, &identity.key).unwrap();
        files
    }

    /// Something that answers like a database would: every line it is
    /// sent comes back with its name in front.
    async fn database(name: &'static str) -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut connection, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 1024];
                    loop {
                        let count = connection.read(&mut buffer).await.unwrap_or(0);
                        if count == 0 {
                            return;
                        }
                        let mut answer = format!("{name}:").into_bytes();
                        answer.extend_from_slice(&buffer[..count]);
                        if connection.write_all(&answer).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    /// What the proxy does on the database's server: it takes who shows
    /// a certificate of the authority, and hands the connection on.
    async fn proxy(identity: &Identity, door: u16) -> u16 {
        let certs = |pem: &str| -> Vec<Certificate> {
            rustls_pemfile::certs(&mut pem.as_bytes())
                .unwrap()
                .into_iter()
                .map(Certificate)
                .collect()
        };
        let mut roots = RootCertStore::empty();
        for cert in certs(&identity.ca) {
            roots.add(&cert).unwrap();
        }
        let key = rustls_pemfile::pkcs8_private_keys(&mut identity.key.as_bytes())
            .unwrap()
            .remove(0);
        let config = ServerConfig::builder()
            .with_safe_defaults()
            .with_client_cert_verifier(Arc::new(AllowAnyAuthenticatedClient::new(roots)))
            .with_single_cert(certs(&identity.cert), PrivateKey(key))
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (connection, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut outer) = acceptor.accept(connection).await else {
                        return;
                    };
                    let mut inner = TcpStream::connect(("127.0.0.1", door)).await.unwrap();
                    join(&mut outer, &mut inner).await;
                });
            }
        });
        port
    }

    async fn free_port() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        listener.local_addr().unwrap().port()
    }

    /// Say a line on a port of this machine and return the answer, or
    /// nothing when nobody answers.
    async fn ask(port: u16, line: &str) -> Option<String> {
        for _ in 0..50 {
            let Ok(mut connection) = TcpStream::connect(("127.0.0.1", port)).await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            connection.write_all(line.as_bytes()).await.ok()?;
            let mut buffer = [0u8; 1024];
            let count = tokio::time::timeout(Duration::from_secs(10), connection.read(&mut buffer))
                .await
                .ok()?
                .ok()?;
            return (count > 0).then(|| String::from_utf8_lossy(&buffer[..count]).into_owned());
        }
        None
    }

    /// A folder of the test's own, gone when the test is.
    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("merkeb-tunnel-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct World {
        _dir: Temp,
        first: Passages,
        second: Passages,
        orders: Uuid,
        other: Uuid,
        /// The port on the second server that leads to `orders`.
        listen: u16,
        front: u16,
    }

    async fn world() -> World {
        let dir = Temp::new();
        let identity = identity();
        let (orders, other) = (Uuid::new_v4(), Uuid::new_v4());
        let mut first = Passages::start(
            "https://127.0.0.1:8443",
            files(&dir.path().join("first"), &identity),
            dir.path().join("first.json"),
        )
        .await;
        first
            .apply(
                vec![
                    Door {
                        database: orders,
                        port: i64::from(database("orders").await),
                        token: "orders-pass".to_string(),
                    },
                    Door {
                        database: other,
                        port: i64::from(database("other").await),
                        token: "other-pass".to_string(),
                    },
                ],
                Vec::new(),
            )
            .await;
        let front = proxy(&identity, first.door_port().unwrap()).await;
        let mut second = Passages::start(
            "https://127.0.0.1:8443",
            files(&dir.path().join("second"), &identity),
            dir.path().join("second.json"),
        )
        .await;
        second.port = front;
        World {
            _dir: dir,
            first,
            second,
            orders,
            other,
            listen: free_port().await,
            front,
        }
    }

    fn tunnel(database: Uuid, listen: u16, token: &str) -> Tunnel {
        Tunnel {
            database,
            listen: i64::from(listen),
            // Not said: it is the machine of the control server.
            to: None,
            token: token.to_string(),
        }
    }

    #[tokio::test]
    async fn an_app_on_another_server_talks_to_its_database_on_the_first() {
        let mut w = world().await;
        w.second
            .apply(Vec::new(), vec![tunnel(w.orders, w.listen, "orders-pass")])
            .await;
        assert_eq!(
            ask(w.listen, "hello\n").await.as_deref(),
            Some("orders:hello\n")
        );
        // Several at once, each its own connection.
        let asks: Vec<_> = (0..8)
            .map(|n| {
                let listen = w.listen;
                tokio::spawn(async move { ask(listen, &format!("n{n}\n")).await })
            })
            .collect();
        for (n, asked) in asks.into_iter().enumerate() {
            assert_eq!(asked.await.unwrap(), Some(format!("orders:n{n}\n")));
        }

        // It stays what was asked for after a restart with nobody to ask.
        drop(w.second);
        let again = Passages::start(
            "https://127.0.0.1:8443",
            MeshFiles {
                ca: w._dir.path().join("second/ca.pem"),
                cert: w._dir.path().join("second/cert.pem"),
                key: w._dir.path().join("second/key.pem"),
            },
            w._dir.path().join("second.json"),
        )
        .await;
        assert_eq!(again.tunnels.len(), 1);
        assert!(again.door_port().is_none());
        drop(w.first);
    }

    #[tokio::test]
    async fn who_does_not_know_what_it_has_to_is_not_let_through() {
        let mut w = world().await;
        // The word for another database opens neither.
        w.second
            .apply(Vec::new(), vec![tunnel(w.orders, w.listen, "other-pass")])
            .await;
        assert_eq!(ask(w.listen, "hello\n").await, None);
        // The right word does, and to that database alone.
        let listen = free_port().await;
        w.second
            .apply(Vec::new(), vec![tunnel(w.other, listen, "other-pass")])
            .await;
        assert_eq!(
            ask(listen, "hello\n").await.as_deref(),
            Some("other:hello\n")
        );

        // A database no longer reached by others closes at the door.
        w.first
            .apply(
                vec![Door {
                    database: w.orders,
                    port: 1,
                    token: "orders-pass".to_string(),
                }],
                Vec::new(),
            )
            .await;
        assert_eq!(ask(listen, "hello\n").await, None);
        assert!(w.front > 0);
    }

    #[tokio::test]
    async fn a_server_that_shows_no_certificate_of_the_authority_gets_nowhere() {
        let mut w = world().await;
        // The same names, signed by somebody else.
        let stranger = files(&w._dir.path().join("stranger"), &identity());
        let mut passages = Passages::start(
            "https://127.0.0.1:8443",
            stranger,
            w._dir.path().join("s.json"),
        )
        .await;
        passages.port = w.front;
        passages
            .apply(Vec::new(), vec![tunnel(w.orders, w.listen, "orders-pass")])
            .await;
        assert_eq!(ask(w.listen, "hello\n").await, None);
        w.second.apply(Vec::new(), Vec::new()).await;
    }

    #[tokio::test]
    async fn the_door_answers_only_what_it_was_made_for() {
        let w = world().await;
        let door = w.first.door_port().unwrap();
        let said = |request: String| async move {
            let mut connection = TcpStream::connect(("127.0.0.1", door)).await.unwrap();
            connection.write_all(request.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            let _ =
                tokio::time::timeout(Duration::from_secs(5), connection.read_to_end(&mut answer))
                    .await;
            String::from_utf8_lossy(&answer)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        };
        let request = |path: &str, upgrade: &str, pass: &str| {
            format!(
                "GET /{path} HTTP/1.1\r\nHost: {DOOR_HOST}\r\nConnection: Upgrade\r\nUpgrade: {upgrade}\r\nAuthorization: Bearer {pass}\r\n\r\n"
            )
        };
        let orders = w.orders.to_string();
        assert_eq!(
            said(request(&orders, DOOR_PROTOCOL, "wrong")).await,
            "HTTP/1.1 403 Forbidden"
        );
        assert_eq!(
            said(request(
                &Uuid::new_v4().to_string(),
                DOOR_PROTOCOL,
                "orders-pass"
            ))
            .await,
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            said(request(&orders, "websocket", "orders-pass")).await,
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            said("GET / HTTP/1.1\r\nHost: x\r\n\r\n".to_string()).await,
            "HTTP/1.1 404 Not Found"
        );
        assert_eq!(
            host_of("https://[2001:db8::1]:8443").as_deref(),
            Some("2001:db8::1")
        );
        assert_eq!(
            host_of("https://merkeb.example.com").as_deref(),
            Some("merkeb.example.com")
        );
    }
}
