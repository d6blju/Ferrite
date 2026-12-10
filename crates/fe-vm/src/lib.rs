//! Micro-VM configuration, host-side memory/disk reclamation, and metrics auditing.

pub mod config;
pub mod reclaim;

use thiserror::Error;

pub use config::{build_down_commands, build_up_commands, render_wslconfig, VmBackend, VmSpec};
pub use reclaim::{
    compact_sparse_file, create_sparse_file, measure_sparse_file, read_recent_metrics,
    render_compact_plan, HostMetrics,
};

#[derive(Debug, Error)]
pub enum VmError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("file not found: {0}")]
    NotFound(String),
}
