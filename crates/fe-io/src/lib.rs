//! Output sanitization and persistent LRU handle pool for Ferrite.

pub mod pool;
pub mod sanitize;

use thiserror::Error;

pub use pool::{HandlePool, IngestResult, PagedPreview};
pub use sanitize::{sanitize_output, SanitizeConfig};

#[derive(Debug, Error)]
pub enum IoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("metadata serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("handle not found: {0}")]
    HandleNotFound(String),
    #[error("invalid regex pattern: {0}")]
    InvalidRegex(#[from] regex::Error),
}
