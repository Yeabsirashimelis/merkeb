use rustls::ServerConfig;
use rustls_pemfile::{certs, private_key};
use std::env;
use std::fs::File;
use std::io::BufReader;

type BoxError = Box<dyn std::error::Error>;

/// TLS settings for the API listener.
pub struct TlsConfig {
    pub enabled: bool,
    pub server_config: Option<ServerConfig>,
}

impl TlsConfig {
    /// Load TLS configuration from the environment:
    ///
    /// - `TLS_ENABLED`: "true" to serve HTTPS (default: false)
    /// - `TLS_CERT_PATH`: certificate chain in PEM format
    /// - `TLS_KEY_PATH`: private key in PEM format
    pub fn from_env() -> Result<Self, BoxError> {
        let enabled = env::var("TLS_ENABLED")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);
        Self::from_settings(
            enabled,
            env::var("TLS_CERT_PATH").ok(),
            env::var("TLS_KEY_PATH").ok(),
        )
    }

    pub fn from_settings(
        enabled: bool,
        cert_path: Option<String>,
        key_path: Option<String>,
    ) -> Result<Self, BoxError> {
        if !enabled {
            return Ok(Self {
                enabled: false,
                server_config: None,
            });
        }

        let cert_path = cert_path.ok_or("TLS_CERT_PATH must be set when TLS_ENABLED=true")?;
        let key_path = key_path.ok_or("TLS_KEY_PATH must be set when TLS_ENABLED=true")?;

        Ok(Self {
            enabled: true,
            server_config: Some(load_rustls_config(&cert_path, &key_path)?),
        })
    }
}

fn load_rustls_config(cert_path: &str, key_path: &str) -> Result<ServerConfig, BoxError> {
    let cert_file = File::open(cert_path)
        .map_err(|e| format!("Failed to open certificate file '{cert_path}': {e}"))?;
    let cert_chain: Vec<_> = certs(&mut BufReader::new(cert_file))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to parse certificate file: {e}"))?;
    if cert_chain.is_empty() {
        return Err("No certificates found in certificate file".into());
    }

    let key_file =
        File::open(key_path).map_err(|e| format!("Failed to open key file '{key_path}': {e}"))?;
    let key = private_key(&mut BufReader::new(key_file))
        .map_err(|e| format!("Failed to parse key file: {e}"))?
        .ok_or("No private key found in key file")?;

    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, key)
        .map_err(|e| format!("Failed to build TLS config: {e}"))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_needs_no_certificate() {
        let config = TlsConfig::from_settings(false, None, None).unwrap();
        assert!(!config.enabled);
        assert!(config.server_config.is_none());
    }

    #[test]
    fn enabled_requires_both_paths() {
        assert!(TlsConfig::from_settings(true, None, None).is_err());
        assert!(TlsConfig::from_settings(true, Some("cert.pem".into()), None).is_err());
    }

    #[test]
    fn missing_files_are_reported() {
        let result = TlsConfig::from_settings(
            true,
            Some("does-not-exist-cert.pem".into()),
            Some("does-not-exist-key.pem".into()),
        );
        let message = result.err().expect("missing files must fail").to_string();
        assert!(message.contains("does-not-exist-cert.pem"));
    }
}
