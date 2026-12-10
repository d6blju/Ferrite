//! Two-level device registry (`devices.toml`), first-connect probing,
//! alias management, and ChaCha20-Poly1305 encrypted credential vault.

pub mod probe;
pub mod registry;
pub mod vault;

use thiserror::Error;

pub use probe::{format_probe_card, probe_device, ProbeReport};
pub use registry::{
    ConnMethod, DeviceEntry, DeviceOs, DeviceRegistry, ProbedInfo, RdpConfig, RegisterScope,
};
pub use vault::{CredentialVault, SecretCredential};

#[derive(Debug, Error)]
pub enum DeviceError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TOML parse error: {0}")]
    TomlDe(#[from] toml::de::Error),
    #[error("TOML serialize error: {0}")]
    TomlSer(#[from] toml::ser::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("vault encryption/decryption failed")]
    Crypto,
    #[error("device not found: {0}")]
    NotFound(String),
}
