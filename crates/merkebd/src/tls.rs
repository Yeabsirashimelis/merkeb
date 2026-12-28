use rustls::ServerConfig;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls_pemfile::{certs, private_key};
use std::env;
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How often the certificate files are looked at for a renewal.
const LOOK_EVERY: Duration = Duration::from_secs(60);

type BoxError = Box<dyn std::error::Error>;

/// How the API listener is secured.
#[derive(Debug, Clone, PartialEq)]
pub enum TlsMode {
    /// Plain HTTP. Only suitable behind a proxy or on localhost.
    Off,
    /// Use the given certificate and key files.
    Files { cert: PathBuf, key: PathBuf },
    /// Generate a self-signed certificate for these host names and keep it in
    /// the data directory. Clients pin the certificate instead of trusting a CA.
    Auto { hosts: Vec<String> },
}

impl TlsMode {
    /// Read the mode from the environment:
    ///
    /// - `MERKEB_TLS=auto` with `MERKEB_TLS_HOSTS=host1,host2`: self-signed
    /// - `MERKEB_TLS=on` (or the older `TLS_ENABLED=true`) with
    ///   `TLS_CERT_PATH` and `TLS_KEY_PATH`: your own certificate
    /// - anything else: plain HTTP
    pub fn from_env() -> Result<Self, BoxError> {
        let mode = env::var("MERKEB_TLS").unwrap_or_default().to_lowercase();
        let legacy = env::var("TLS_ENABLED")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);

        Self::from_settings(
            &mode,
            legacy,
            env::var("MERKEB_TLS_HOSTS").ok(),
            env::var("TLS_CERT_PATH").ok(),
            env::var("TLS_KEY_PATH").ok(),
        )
    }

    pub fn from_settings(
        mode: &str,
        legacy_enabled: bool,
        hosts: Option<String>,
        cert: Option<String>,
        key: Option<String>,
    ) -> Result<Self, BoxError> {
        match mode {
            "auto" => {
                let mut hosts: Vec<String> = hosts
                    .unwrap_or_default()
                    .split(',')
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
                    .collect();
                for local in ["localhost", "127.0.0.1"] {
                    if !hosts.iter().any(|h| h == local) {
                        hosts.push(local.to_string());
                    }
                }
                Ok(TlsMode::Auto { hosts })
            }
            "on" | "true" | "files" => Self::files(cert, key),
            "" | "off" | "false" if legacy_enabled => Self::files(cert, key),
            "" | "off" | "false" => Ok(TlsMode::Off),
            other => Err(format!("MERKEB_TLS must be 'off', 'on' or 'auto', not '{other}'").into()),
        }
    }

    fn files(cert: Option<String>, key: Option<String>) -> Result<Self, BoxError> {
        Ok(TlsMode::Files {
            cert: cert
                .ok_or("TLS_CERT_PATH must be set when TLS is on")?
                .into(),
            key: key.ok_or("TLS_KEY_PATH must be set when TLS is on")?.into(),
        })
    }

    /// Build the rustls configuration, generating the certificate in `Auto`
    /// mode when it is missing or was made for different host names.
    pub fn server_config(&self, data_dir: &Path) -> Result<Option<ServerConfig>, BoxError> {
        match self {
            TlsMode::Off => Ok(None),
            TlsMode::Files { cert, key } => Ok(Some(load_rustls_config(cert, key)?)),
            TlsMode::Auto { hosts } => {
                let (cert, key) = ensure_self_signed(&data_dir.join("tls"), hosts)?;
                Ok(Some(load_rustls_config(&cert, &key)?))
            }
        }
    }
}

/// Path of the generated certificate, which clients need in order to trust
/// this server.
pub fn self_signed_cert_path(data_dir: &Path) -> PathBuf {
    data_dir.join("tls").join("server.crt")
}

fn ensure_self_signed(dir: &Path, hosts: &[String]) -> Result<(PathBuf, PathBuf), BoxError> {
    let cert_path = dir.join("server.crt");
    let key_path = dir.join("server.key");
    let hosts_path = dir.join("hosts");
    let wanted = hosts.join(",");

    let current = fs::read_to_string(&hosts_path).unwrap_or_default();
    if cert_path.exists() && key_path.exists() && current.trim() == wanted {
        return Ok((cert_path, key_path));
    }

    fs::create_dir_all(dir)?;
    let generated = rcgen::generate_simple_self_signed(hosts.to_vec())
        .map_err(|e| format!("Failed to generate a certificate: {e}"))?;
    fs::write(&cert_path, generated.cert.pem())?;
    fs::write(&key_path, generated.signing_key.serialize_pem())?;
    fs::write(&hosts_path, &wanted)?;
    restrict_permissions(&key_path);

    println!("Generated a self-signed certificate for: {wanted}");
    Ok((cert_path, key_path))
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

/// Read a certificate chain and its key from their files.
fn load_certified(cert_path: &Path, key_path: &Path) -> Result<CertifiedKey, BoxError> {
    let cert_file = fs::File::open(cert_path).map_err(|e| {
        format!(
            "Failed to open certificate file '{}': {e}",
            cert_path.display()
        )
    })?;
    let cert_chain: Vec<_> = certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to parse certificate file: {e}"))?;
    if cert_chain.is_empty() {
        return Err("No certificates found in certificate file".into());
    }

    let key_file = fs::File::open(key_path)
        .map_err(|e| format!("Failed to open key file '{}': {e}", key_path.display()))?;
    let key = private_key(&mut BufReader::new(key_file))
        .map_err(|e| format!("Failed to parse key file: {e}"))?
        .ok_or("No private key found in key file")?;
    let key = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|e| format!("The private key is of a kind that cannot be used: {e}"))?;
    let certified = CertifiedKey::new(cert_chain, key);
    certified
        .keys_match()
        .map_err(|e| format!("The certificate and the key do not belong together: {e}"))?;
    Ok(certified)
}

/// When the certificate files were last written.
fn written(cert_path: &Path, key_path: &Path) -> Option<SystemTime> {
    let cert = fs::metadata(cert_path).and_then(|m| m.modified()).ok()?;
    let key = fs::metadata(key_path).and_then(|m| m.modified()).ok()?;
    Some(cert.max(key))
}

/// Hands out the certificate in the files, reading them again after they
/// change: a certificate that was renewed is used without a restart.
#[derive(Debug)]
struct Renewing {
    cert_path: PathBuf,
    key_path: PathBuf,
    current: Mutex<Current>,
}

#[derive(Debug)]
struct Current {
    certified: Arc<CertifiedKey>,
    written: Option<SystemTime>,
    looked: Instant,
    /// The files as they were when reading them last failed, so that the
    /// same failure is reported once.
    refused: Option<SystemTime>,
}

impl Renewing {
    fn new(cert_path: &Path, key_path: &Path) -> Result<Self, BoxError> {
        Ok(Self {
            current: Mutex::new(Current {
                certified: Arc::new(load_certified(cert_path, key_path)?),
                written: written(cert_path, key_path),
                looked: Instant::now(),
                refused: None,
            }),
            cert_path: cert_path.to_path_buf(),
            key_path: key_path.to_path_buf(),
        })
    }

    /// The certificate to use now, having looked for a newer one when
    /// `every` has passed since the last look.
    fn certificate(&self, every: Duration) -> Arc<CertifiedKey> {
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if current.looked.elapsed() >= every {
            current.looked = Instant::now();
            let now = written(&self.cert_path, &self.key_path);
            if now != current.written && now != current.refused {
                match load_certified(&self.cert_path, &self.key_path) {
                    Ok(certified) => {
                        current.certified = Arc::new(certified);
                        current.written = now;
                        current.refused = None;
                        println!(
                            "Loaded the renewed certificate from {}",
                            self.cert_path.display()
                        );
                    }
                    // Caught between the two files being replaced, or a
                    // bad file: the one in use keeps being used.
                    Err(e) => {
                        current.refused = now;
                        eprintln!(
                            "The certificate files changed but could not be loaded, so the previous certificate stays in use: {e}"
                        );
                    }
                }
            }
        }
        current.certified.clone()
    }
}

impl ResolvesServerCert for Renewing {
    fn resolve(&self, _hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.certificate(LOOK_EVERY))
    }
}

fn load_rustls_config(cert_path: &Path, key_path: &Path) -> Result<ServerConfig, BoxError> {
    let renewing = Renewing::new(cert_path, key_path)?;
    Ok(ServerConfig::builder()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(renewing)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("merkebd-tls-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn install_provider() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    #[test]
    fn off_by_default() {
        let mode = TlsMode::from_settings("", false, None, None, None).unwrap();
        assert_eq!(mode, TlsMode::Off);
        assert!(mode.server_config(&scratch()).unwrap().is_none());
    }

    #[test]
    fn files_mode_requires_both_paths() {
        assert!(TlsMode::from_settings("on", false, None, None, None).is_err());
        assert!(TlsMode::from_settings("on", false, None, Some("c.pem".into()), None).is_err());
        // The older switch still works.
        let mode =
            TlsMode::from_settings("", true, None, Some("c.pem".into()), Some("k.pem".into()))
                .unwrap();
        assert!(matches!(mode, TlsMode::Files { .. }));
    }

    #[test]
    fn unknown_mode_is_rejected() {
        assert!(TlsMode::from_settings("maybe", false, None, None, None).is_err());
    }

    #[test]
    fn missing_files_are_reported() {
        install_provider();
        let mode = TlsMode::Files {
            cert: "does-not-exist-cert.pem".into(),
            key: "does-not-exist-key.pem".into(),
        };
        let message = mode
            .server_config(&scratch())
            .expect_err("missing files must fail")
            .to_string();
        assert!(message.contains("does-not-exist-cert.pem"));
    }

    #[test]
    fn auto_mode_always_covers_localhost() {
        let mode = TlsMode::from_settings(
            "auto",
            false,
            Some("203.0.113.10, merkeb.example.com".into()),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            mode,
            TlsMode::Auto {
                hosts: vec![
                    "203.0.113.10".to_string(),
                    "merkeb.example.com".to_string(),
                    "localhost".to_string(),
                    "127.0.0.1".to_string(),
                ]
            }
        );
    }

    #[test]
    fn auto_mode_generates_once_and_again_when_hosts_change() {
        install_provider();
        let dir = scratch();
        let first = TlsMode::Auto {
            hosts: vec!["localhost".into(), "127.0.0.1".into()],
        };
        assert!(first.server_config(&dir).unwrap().is_some());
        let cert_path = self_signed_cert_path(&dir);
        let original = fs::read_to_string(&cert_path).unwrap();
        assert!(original.contains("BEGIN CERTIFICATE"));

        // Same hosts: the certificate clients pinned must not change.
        assert!(first.server_config(&dir).unwrap().is_some());
        assert_eq!(fs::read_to_string(&cert_path).unwrap(), original);

        // New host name: a new certificate is needed.
        let second = TlsMode::Auto {
            hosts: vec!["10.0.0.5".into(), "localhost".into(), "127.0.0.1".into()],
        };
        assert!(second.server_config(&dir).unwrap().is_some());
        assert_ne!(fs::read_to_string(&cert_path).unwrap(), original);

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_renewed_certificate_is_used_without_a_restart() {
        install_provider();
        let dir = scratch();
        let (cert, key) = (dir.join("cert.pem"), dir.join("key.pem"));
        let write = |host: &str| {
            let made = rcgen::generate_simple_self_signed(vec![host.to_string()]).unwrap();
            fs::write(&cert, made.cert.pem()).unwrap();
            fs::write(&key, made.signing_key.serialize_pem()).unwrap();
            made.cert.der().to_vec()
        };
        let stamp = |seconds: u64| {
            let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + seconds);
            for file in [&cert, &key] {
                fs::File::options()
                    .write(true)
                    .open(file)
                    .unwrap()
                    .set_modified(at)
                    .unwrap();
            }
        };
        let in_use = |renewing: &Renewing| renewing.certificate(Duration::ZERO).cert[0].to_vec();

        let first = write("one.example.com");
        stamp(0);
        let renewing = Renewing::new(&cert, &key).unwrap();
        assert_eq!(in_use(&renewing), first);

        // Renewed: the next connection gets the new one.
        let second = write("two.example.com");
        stamp(60);
        assert_eq!(in_use(&renewing), second);
        // Not looked at again before it is time.
        write("three.example.com");
        stamp(120);
        assert_eq!(
            renewing.certificate(Duration::from_secs(3600)).cert[0].to_vec(),
            second
        );

        // A key that does not belong to the certificate, as when only one
        // of the two files has been replaced so far: the old pair stays.
        let other = rcgen::generate_simple_self_signed(vec!["x.example.com".to_string()]).unwrap();
        fs::write(&key, other.signing_key.serialize_pem()).unwrap();
        stamp(180);
        assert_eq!(in_use(&renewing), second);
        // And once the pair is whole it is taken.
        let fourth = write("four.example.com");
        stamp(240);
        assert_eq!(in_use(&renewing), fourth);
        let _ = fs::remove_dir_all(dir);
    }
}
