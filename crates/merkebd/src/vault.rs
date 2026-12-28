//! Encryption of secrets at rest. Values are sealed with ChaCha20-Poly1305
//! under a master key that lives outside the database, so a copy of the
//! database alone does not reveal them.

use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use std::fs;
use std::path::Path;

const NONCE_LEN: usize = 12;

pub struct Vault {
    cipher: ChaCha20Poly1305,
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

impl Vault {
    /// Use `MERKEB_MASTER_KEY` (64 hex characters) when set, otherwise the key
    /// file in the data directory, creating it on first start. `sealed` is
    /// how many values the database holds that a key has sealed.
    pub fn open(data_dir: &Path, sealed: i64) -> Result<Self, String> {
        if let Ok(value) = std::env::var("MERKEB_MASTER_KEY")
            && !value.trim().is_empty()
        {
            return Self::from_hex_key(&value)
                .ok_or_else(|| "MERKEB_MASTER_KEY must be 64 hexadecimal characters".to_string());
        }

        let path = data_dir.join("master_key");
        if path.exists() {
            let content = fs::read_to_string(&path)
                .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
            return Self::from_hex_key(&content)
                .ok_or_else(|| format!("{} is not a valid key file", path.display()));
        }

        // A new key opens nothing that an earlier one sealed. Making one
        // here would look like a working server whose every secret and
        // database password is gone for good.
        if sealed > 0 {
            return Err(format!(
                "The key that seals secrets is missing: {} does not exist, but this server holds {sealed} value(s) sealed with it. Put the file back from a copy, or set MERKEB_MASTER_KEY to the key. Without it those secrets and database passwords cannot be read.",
                path.display()
            ));
        }

        let key = ChaCha20Poly1305::generate_key(&mut OsRng);
        fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
        fs::write(&path, to_hex(&key))
            .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
        restrict_permissions(&path);
        println!("Generated a master key for secrets at {}", path.display());
        Ok(Self {
            cipher: ChaCha20Poly1305::new(&key),
        })
    }

    fn from_hex_key(text: &str) -> Option<Self> {
        let bytes = from_hex(text)?;
        if bytes.len() != 32 {
            return None;
        }
        Some(Self {
            cipher: ChaCha20Poly1305::new(Key::from_slice(&bytes)),
        })
    }

    /// Encrypt a value. The random nonce is stored in front of the ciphertext.
    pub fn seal(&self, plain: &str) -> Vec<u8> {
        let nonce = ChaCha20Poly1305::generate_nonce(&mut OsRng);
        let mut sealed = nonce.to_vec();
        sealed.extend(
            self.cipher
                .encrypt(&nonce, plain.as_bytes())
                .expect("encryption with a fresh nonce cannot fail"),
        );
        sealed
    }

    /// Decrypt a value. Fails when the data was altered or sealed with another key.
    pub fn unseal(&self, sealed: &[u8]) -> Result<String, String> {
        if sealed.len() < NONCE_LEN {
            return Err("stored secret is too short".to_string());
        }
        let (nonce, ciphertext) = sealed.split_at(NONCE_LEN);
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .map_err(|_| "secret cannot be decrypted with this master key".to_string())?;
        String::from_utf8(plain).map_err(|_| "secret is not valid text".to_string())
    }
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
impl Vault {
    pub fn for_tests() -> Self {
        Self::from_hex_key(&"ab".repeat(32)).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_never_stores_the_plain_text() {
        let vault = Vault::for_tests();
        let sealed = vault.seal("postgres://user:hunter2@db/prod");
        assert!(!String::from_utf8_lossy(&sealed).contains("hunter2"));
        assert_eq!(
            vault.unseal(&sealed).unwrap(),
            "postgres://user:hunter2@db/prod"
        );
        // The same value encrypts differently every time.
        assert_ne!(sealed, vault.seal("postgres://user:hunter2@db/prod"));
    }

    #[test]
    fn rejects_tampering_and_other_keys() {
        let vault = Vault::for_tests();
        let mut sealed = vault.seal("value");
        let last = sealed.len() - 1;
        sealed[last] ^= 1;
        assert!(vault.unseal(&sealed).is_err());
        assert!(vault.unseal(b"short").is_err());

        let other = Vault::from_hex_key(&"cd".repeat(32)).unwrap();
        assert!(other.unseal(&vault.seal("value")).is_err());
    }

    #[test]
    fn the_key_file_is_created_once_and_reused() {
        let dir = std::env::temp_dir().join(format!("merkebd-vault-{}", uuid::Uuid::new_v4()));
        let first = Vault::open(&dir, 0).unwrap();
        let sealed = first.seal("value");
        let second = Vault::open(&dir, 3).unwrap();
        assert_eq!(second.unseal(&sealed).unwrap(), "value");
        assert_eq!(
            fs::read_to_string(dir.join("master_key")).unwrap().len(),
            64
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_key_is_not_replaced_when_it_sealed_something() {
        let dir = std::env::temp_dir().join(format!("merkebd-vault-{}", uuid::Uuid::new_v4()));
        let Err(error) = Vault::open(&dir, 2) else {
            panic!("a new key was made for a server that holds sealed values");
        };
        assert!(error.contains("is missing"));
        assert!(!dir.join("master_key").exists());
    }

    #[test]
    fn bad_keys_are_rejected() {
        assert!(Vault::from_hex_key("abcd").is_none());
        assert!(Vault::from_hex_key(&"zz".repeat(32)).is_none());
    }
}
