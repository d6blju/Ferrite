//! Resource isolation via cgroup v2 / v1 and task work-layer persistence policies.

pub mod cgroup;
pub mod policy;
pub mod warm_pool;
pub mod workspace;

use thiserror::Error;

pub use cgroup::{
    apply_daemon_self_limit, detect_cgroup_mode, CgroupLimits, CgroupMode, TaskCgroup,
    DAEMON_DEFAULT_MEM_BYTES,
};
pub use policy::{EgressAuditEntry, EgressProxy, PathGuard, SeccompPolicy};
pub use warm_pool::{WarmPool, WarmSlot};
pub use workspace::WorkLayer;

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("cgroup unavailable on this host")]
    CgroupUnavailable,
    #[error("E:PATH_DENIED access blocked for path: {0}")]
    PathDenied(String),
    #[error("E:EGRESS_DENIED host not in allowlist: {0}")]
    EgressDenied(String),
}
