//! Windows execution adapters: PowerShell invocation/output sanitization,
//! detached Start-Process helpers, and WinRM WS-Man SOAP client with dual timeouts.

pub mod pwsh;
pub mod uia;
pub mod winrm;

use thiserror::Error;

pub use pwsh::{
    poll_detached_windows_cmd, sanitize_pwsh_output, wrap_detached_windows, wrap_pwsh_command,
};
pub use uia::{
    build_rdp_session_cmd, default_windows_dialog_tree, format_uia_tree, prune_uia_tree,
    uia_deploy_and_cleanup_cmds, FallbackRect, PrunedUiaElement, UiaNode, UiaSession,
};
pub use winrm::WinRmClient;

#[derive(Debug, Error)]
pub enum WinError {
    #[error("E:CONNECT_TIMEOUT connecting to WinRM {endpoint}: {reason}")]
    ConnectTimeout { endpoint: String, reason: String },
    #[error("E:IDLE_TIMEOUT on WinRM {endpoint}")]
    IdleTimeout { endpoint: String },
    #[error("WinRM HTTP error ({status}): {body}")]
    HttpStatus { status: u16, body: String },
    #[error("HTTP transport error: {0}")]
    Transport(#[from] reqwest::Error),
}
