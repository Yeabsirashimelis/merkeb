use rustls::ServerConfig;
use rustls_pemfile::{certs, private_key};
use std::env;
use std::fs::File;
use std::io::BufReader;

/// TLS configuration loaded from environment variables
pub struct TlsConfig {
    pub enabled: bool,
    pub server_config: Option<ServerConfig>,
}

impl TlsConfig {
    /// Load TLS configuration from environment variables
    ///
    /// Environment variables:
    /// - TLS_ENABLED: "true" to enable TLS (default: false)
    /// - TLS_CERT_PATH: Path to the certificate PEM file
    /// - TLS_KEY_PATH: Path to the private key PEM file
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let enabled = env::var("TLS_ENABLED")
            .map(|v| v.to_lowercase() == "true")
            .unwrap_or(false);

        if !enabled {
            return Ok(Self {
                enabled: false,
                server_config: None,
            });
        }

        let cert_path = env::var("TLS_CERT_PATH")
            .map_err(|_| "TLS_CERT_PATH must be set when TLS_ENABLED=true")?;
        let key_path = env::var("TLS_KEY_PATH")
            .map_err(|_| "TLS_KEY_PATH must be set when TLS_ENABLED=true")?;

        let server_config = load_rustls_config(&cert_path, &key_path)?;

        Ok(Self {
            enabled: true,
            server_config: Some(server_config),
        })
    }
}

/// Load rustls ServerConfig from certificate and key files
fn load_rustls_config(
    cert_path: &str,
    key_path: &str,
) -> Result<ServerConfig, Box<dyn std::error::Error>> {
    // Load certificate chain
    let cert_file = File::open(cert_path)
        .map_err(|e| format!("Failed to open certificate file '{}': {}", cert_path, e))?;
    let mut cert_reader = BufReader::new(cert_file);
    let cert_chain: Vec<_> = certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to parse certificate file: {}", e))?;

    if cert_chain.is_empty() {
        return Err("No certificates found in certificate file".into());
    }

    // Load private key
    let key_file = File::open(key_path)
        .map_err(|e| format!("Failed to open key file '{}': {}", key_path, e))?;
    let mut key_reader = BufReader::new(key_file);
    let private_key = private_key(&mut key_reader)
        .map_err(|e| format!("Failed to parse key file: {}", e))?
        .ok_or("No private key found in key file")?;

    // Build server config
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert_chain, private_key)
        .map_err(|e| format!("Failed to build TLS config: {}", e))?;

    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[test]
    fn test_tls_disabled_by_default() {
        unsafe {
            env::remove_var("TLS_ENABLED");
            env::remove_var("TLS_CERT_PATH");
            env::remove_var("TLS_KEY_PATH");
        }

        let config = TlsConfig::from_env().unwrap();
        assert!(!config.enabled);
        assert!(config.server_config.is_none());
    }

    #[test]
    fn test_tls_enabled_requires_cert_path() {
        unsafe {
            env::set_var("TLS_ENABLED", "true");
            env::remove_var("TLS_CERT_PATH");
            env::remove_var("TLS_KEY_PATH");
        }

        let result = TlsConfig::from_env();
        assert!(result.is_err());

        unsafe {
            env::remove_var("TLS_ENABLED");
        }
    }

    #[test]
    fn test_tls_loads_valid_certs() {
        // Use the generated test certs in the project root
        unsafe {
            env::set_var("TLS_ENABLED", "true");
            env::set_var("TLS_CERT_PATH", "../../cert.pem");
            env::set_var("TLS_KEY_PATH", "../../key.pem");
        }

        let config = TlsConfig::from_env().unwrap();
        assert!(config.enabled);
        assert!(config.server_config.is_some());

        unsafe {
            env::remove_var("TLS_ENABLED");
            env::remove_var("TLS_CERT_PATH");
            env::remove_var("TLS_KEY_PATH");
        }
    }
}
