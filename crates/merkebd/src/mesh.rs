//! What the servers of one merkeb prove themselves to each other with.
//!
//! An app on several servers is reached through its first: that server
//! shares the requests out, and asks the others over HTTPS on the port
//! they already have open. Each side shows a certificate signed here, so
//! a server answers only its own kind, and what it is sent it sends to
//! nobody else. The authority is made the first time it is needed and
//! never leaves this machine; its key is kept sealed like a secret.

use crate::repo::settings;
use crate::state::AppState;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use shared::Mesh;
use sqlx::Row;
use uuid::Uuid;

const CA_CERT: &str = "mesh_ca_cert";
const CA_KEY: &str = "mesh_ca_key";

/// The authority's own description. A certificate is signed in its name,
/// so this stays the same for as long as the authority is used.
fn authority() -> Result<CertificateParams, String> {
    let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
    params
        .distinguished_name
        .push(DnType::CommonName, "merkeb servers");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(params)
}

/// A new authority: its certificate and its key.
fn new_authority() -> Result<(String, String), String> {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
    let cert = authority()?.self_signed(&key).map_err(|e| e.to_string())?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// A certificate for one server, good for asking and for answering under
/// any app's name between servers.
fn new_server(server: &str, authority_key: &str) -> Result<(String, String), String> {
    let authority_key = KeyPair::from_pem(authority_key).map_err(|e| e.to_string())?;
    let issuer = Issuer::new(authority()?, authority_key);
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|e| e.to_string())?;
    let mut params = CertificateParams::new(vec![format!("*.{}", shared::INNER_DOMAIN)])
        .map_err(|e| e.to_string())?;
    params
        .distinguished_name
        .push(DnType::CommonName, format!("merkeb server {server}"));
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    let cert = params.signed_by(&key, &issuer).map_err(|e| e.to_string())?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// What a server has to know to be let through to `database` on another:
/// told to the two servers and to nobody else. It follows from the
/// authority's key, so it is the same every time it is asked for.
pub async fn pass(state: &AppState, database: Uuid) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let sealed = settings::get(&state.db, CA_KEY)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the servers have nothing to know each other by yet")?;
    let key = state.vault.unseal(&sealed)?;
    let mut hash = Sha256::new();
    hash.update(b"merkeb database door\n");
    hash.update(key.as_bytes());
    hash.update(database.as_bytes());
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// What `agent_id` proves itself with, made now if it has none yet.
pub async fn identity(state: &AppState, agent_id: Uuid) -> Result<Mesh, String> {
    // One at a time: two servers asking at once must get the one authority.
    let _one = state.changes.lock().await;
    let db = &state.db;
    let stored = (
        settings::text(db, CA_CERT)
            .await
            .map_err(|e| e.to_string())?,
        settings::get(db, CA_KEY).await.map_err(|e| e.to_string())?,
    );
    let (ca, ca_key) = match stored {
        (Some(ca), Some(sealed)) => (ca, state.vault.unseal(&sealed)?),
        _ => {
            let (ca, key) = new_authority()?;
            settings::set(db, CA_KEY, &state.vault.seal(&key))
                .await
                .map_err(|e| e.to_string())?;
            settings::set(db, CA_CERT, ca.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            (ca, key)
        }
    };

    let row = sqlx::query("SELECT name, mesh_cert, mesh_key FROM agents WHERE id = $1")
        .bind(agent_id)
        .fetch_one(db)
        .await
        .map_err(|e| e.to_string())?;
    let name: String = row.try_get("name").map_err(|e| e.to_string())?;
    let cert: Option<String> = row.try_get("mesh_cert").map_err(|e| e.to_string())?;
    let sealed: Option<Vec<u8>> = row.try_get("mesh_key").map_err(|e| e.to_string())?;
    if let (Some(cert), Some(sealed)) = (cert, sealed)
        && let Ok(key) = state.vault.unseal(&sealed)
    {
        return Ok(Mesh { ca, cert, key });
    }
    let (cert, key) = new_server(&name, &ca_key)?;
    sqlx::query("UPDATE agents SET mesh_cert = $2, mesh_key = $3 WHERE id = $1")
        .bind(agent_id)
        .bind(&cert)
        .bind(state.vault.seal(&key))
        .execute(db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Mesh { ca, cert, key })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_certificate_is_signed_by_the_authority_and_by_no_other() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (ca, ca_key) = new_authority().unwrap();
        let (cert, key) = new_server("main", &ca_key).unwrap();
        assert!(key.contains("PRIVATE KEY"));

        let der = |pem: &str| {
            rustls_pemfile::certs(&mut pem.as_bytes())
                .next()
                .unwrap()
                .unwrap()
        };
        let verifier = |authority: &str| {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der(authority)).unwrap();
            rustls::client::WebPkiServerVerifier::builder(roots.into())
                .build()
                .unwrap()
        };
        let name =
            rustls::pki_types::ServerName::try_from(shared::inner_host(Uuid::new_v4())).unwrap();
        let now = rustls::pki_types::UnixTime::now();
        use rustls::client::danger::ServerCertVerifier;
        verifier(&ca)
            .verify_server_cert(&der(&cert), &[], &name, &[], now)
            .expect("signed by the authority, for any app's name between servers");

        // Not good for a name outside, and not under another authority.
        let outside = rustls::pki_types::ServerName::try_from("shop.example.com").unwrap();
        assert!(
            verifier(&ca)
                .verify_server_cert(&der(&cert), &[], &outside, &[], now)
                .is_err()
        );
        let (other, _) = new_authority().unwrap();
        assert!(
            verifier(&other)
                .verify_server_cert(&der(&cert), &[], &name, &[], now)
                .is_err()
        );

        // And it is taken from one who asks, as well as from one who answers.
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der(&ca)).unwrap();
        rustls::server::WebPkiClientVerifier::builder(roots.into())
            .build()
            .unwrap()
            .verify_client_cert(&der(&cert), &[], now)
            .expect("good for asking too");
    }
}
