use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::DeviceError;

/// Secret credential material; custom `Debug` redacts all sensitive fields so secrets
/// never appear in logs, errors, or WAL context.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct SecretCredential {
    pub password: Option<String>,
    pub private_key_path: Option<String>,
    pub passphrase: Option<String>,
}

impl fmt::Debug for SecretCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretCredential(***REDACTED***)")
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VaultPayload {
    entries: HashMap<String, SecretCredential>,
}

/// Encrypted credential store (`ChaCha20-Poly1305` on `<data_dir>/vault.enc`).
pub struct CredentialVault {
    enc_path: PathBuf,
    key: [u8; 32],
    data: VaultPayload,
}

impl CredentialVault {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, DeviceError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let key_path = dir.join("vault.key");
        let enc_path = dir.join("vault.enc");

        let key = if key_path.exists() {
            let bytes = fs::read(&key_path)?;
            if bytes.len() != 32 {
                return Err(DeviceError::Crypto);
            }
            let mut k = [0u8; 32];
            k.copy_from_slice(&bytes);
            k
        } else {
            let mut k = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut k);
            fs::write(&key_path, &k)?;
            restrict_permissions(&key_path);
            k
        };

        let data = if enc_path.exists() {
            let blob = fs::read(&enc_path)?;
            if blob.len() < 12 {
                return Err(DeviceError::Crypto);
            }
            let (nonce_bytes, ct) = blob.split_at(12);
            let cipher = ChaCha20Poly1305::new(Key::from_slice(&key));
            let pt = cipher
                .decrypt(Nonce::from_slice(nonce_bytes), ct)
                .map_err(|_| DeviceError::Crypto)?;
            serde_json::from_slice(&pt)?
        } else {
            VaultPayload::default()
        };

        Ok(Self {
            enc_path,
            key,
            data,
        })
    }

    pub fn set(&mut self, key_ref: &str, cred: SecretCredential) -> Result<(), DeviceError> {
        let norm = normalize_cred_ref(key_ref);
        self.data.entries.insert(norm, cred);
        self.save()
    }

    pub fn get(&self, key_ref: &str) -> Option<&SecretCredential> {
        let norm = normalize_cred_ref(key_ref);
        self.data.entries.get(&norm)
    }

    pub fn remove(&mut self, key_ref: &str) -> Result<(), DeviceError> {
        let norm = normalize_cred_ref(key_ref);
        self.data.entries.remove(&norm);
        self.save()
    }

    fn save(&self) -> Result<(), DeviceError> {
        let pt = serde_json::to_vec(&self.data)?;
        let mut nonce_bytes = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce_bytes);

        let cipher = ChaCha20Poly1305::new(Key::from_slice(&self.key));
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce_bytes), pt.as_ref())
            .map_err(|_| DeviceError::Crypto)?;

        let mut blob = Vec::with_capacity(12 + ct.len());
        blob.extend_from_slice(&nonce_bytes);
        blob.extend_from_slice(&ct);
        fs::write(&self.enc_path, &blob)?;
        restrict_permissions(&self.enc_path);
        Ok(())
    }
}

fn normalize_cred_ref(r: &str) -> String {
    r.strip_prefix("vault:").unwrap_or(r).to_string()
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_encrypts_persists_and_redacts_debug() {
        let dir = tempfile::tempdir().unwrap();
        let cred = SecretCredential {
            password: Some("SUPER_SECRET_PASSWORD_123".into()),
            private_key_path: Some("/root/.ssh/id_ed25519".into()),
            passphrase: None,
        };
        assert!(!format!("{cred:?}").contains("SUPER_SECRET"));

        {
            let mut vault = CredentialVault::open(dir.path()).unwrap();
            vault.set("vault:215", cred.clone()).unwrap();
        }

        let enc_bytes = fs::read(dir.path().join("vault.enc")).unwrap();
        let enc_text = String::from_utf8_lossy(&enc_bytes);
        assert!(!enc_text.contains("SUPER_SECRET_PASSWORD_123"));

        let reopened = CredentialVault::open(dir.path()).unwrap();
        assert_eq!(reopened.get("vault:215"), Some(&cred));
        assert_eq!(reopened.get("215"), Some(&cred));
    }
}
