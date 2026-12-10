//! Shared protocol types, risk levels, and length-prefixed postcard framing.

use std::fmt;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;

/// Wire protocol version between `ferctl` and `ferrited`.
pub const PROTOCOL_VERSION: u16 = 1;

/// Upper bound for a single IPC frame (16 MiB) to guard against corrupt headers.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("frame too short: expected at least 4 bytes, got {0}")]
    TruncatedHeader(usize),
    #[error("frame incomplete: expected {expected} payload bytes, got {actual}")]
    TruncatedPayload { expected: usize, actual: usize },
    #[error("frame length {0} exceeds max {MAX_FRAME_LEN}")]
    FrameTooLarge(usize),
    #[error("postcard serialization error: {0}")]
    Postcard(#[from] postcard::Error),
}

/// Command safety classification determining batching and recovery behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RiskLevel {
    /// Read-only inspection commands (ls, cat, grep, status).
    R0,
    /// Reversible writes (tmpfs sandbox, clean git working tree patches).
    R1,
    /// Side-effecting actions (service restart, config change, non-git writes).
    R2,
    /// High-risk destructive/production actions requiring explicit approval.
    R3,
}

impl RiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::R0 => "R0",
            Self::R1 => "R1",
            Self::R2 => "R2",
            Self::R3 => "R3",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim() {
            "R0" | "r0" => Some(Self::R0),
            "R1" | "r1" => Some(Self::R1),
            "R2" | "r2" => Some(Self::R2),
            "R3" | "r3" => Some(Self::R3),
            _ => None,
        }
    }
}

impl fmt::Display for RiskLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Execution target for a step.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Target {
    Local,
    Device(String),
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Device(alias) => write!(f, "@{alias}"),
        }
    }
}

/// Opaque handle identifier into the handle pool (e.g. `H:m1`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HandleId(pub String);

impl fmt::Display for HandleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.starts_with("H:") {
            f.write_str(&self.0)
        } else {
            write!(f, "H:{}", self.0)
        }
    }
}

/// OverlayFS/workspace persistence policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum PersistPolicy {
    #[default]
    None,
    Checkpoint,
    Disk,
}

impl PersistPolicy {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "checkpoint" => Some(Self::Checkpoint),
            "disk" => Some(Self::Disk),
            _ => None,
        }
    }
}

/// Lifecycle state of a task inside `ferrited`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TaskStatus {
    Pending,
    Running,
    WaitingApproval,
    Suspended,
    Poisoned,
    Completed,
    Failed,
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Pending => "Pending",
            Self::Running => "Running",
            Self::WaitingApproval => "WaitingApproval",
            Self::Suspended => "Suspended",
            Self::Poisoned => "Poisoned",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
        };
        f.write_str(s)
    }
}

/// Structured outcome recorded at the end of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StepOutcome {
    Ok,
    Error,
    Timeout,
    IdleTimeout,
    Oom,
    Uncertain,
    Poison,
}

impl fmt::Display for StepOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Ok => "ok",
            Self::Error => "E:ERROR",
            Self::Timeout => "E:TIMEOUT",
            Self::IdleTimeout => "E:IDLE_TIMEOUT",
            Self::Oom => "E:OOM",
            Self::Uncertain => "E:UNCERTAIN",
            Self::Poison => "E:POISON",
        };
        f.write_str(s)
    }
}

/// Single event returned in `ferctl timeline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: String,
    pub detail: String,
}

/// IPC request sent from `ferctl` to `ferrited`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    SubmitTask {
        goal: String,
        persist: PersistPolicy,
    },
    GetStatus {
        task_id: String,
    },
    GetTimeline {
        task_id: String,
    },
    ApproveStep {
        task_id: String,
        step_seq: u32,
        approved: bool,
        approver: String,
    },
}

/// IPC response returned by `ferrited` to `ferctl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonResponse {
    Pong {
        version: u16,
        pid: u32,
    },
    TaskSubmitted {
        task_id: String,
    },
    TaskState {
        task_id: String,
        status: TaskStatus,
        turns: u32,
        steps: u32,
        summary: Option<String>,
    },
    Timeline {
        task_id: String,
        events: Vec<TimelineEvent>,
    },
    ApprovalRecorded {
        task_id: String,
        step_seq: u32,
        approved: bool,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Encode a serializable value into a 4-byte LE length-prefixed postcard frame.
pub fn encode_frame<T: Serialize>(value: &T) -> Result<Vec<u8>, ProtoError> {
    let payload = postcard::to_allocvec(value)?;
    if payload.len() > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode a single 4-byte LE length-prefixed postcard frame, returning `(value, bytes_consumed)`.
pub fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<(T, usize), ProtoError> {
    if buf.len() < 4 {
        return Err(ProtoError::TruncatedHeader(buf.len()));
    }
    let len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(ProtoError::FrameTooLarge(len));
    }
    let total = 4 + len;
    if buf.len() < total {
        return Err(ProtoError::TruncatedPayload {
            expected: len,
            actual: buf.len() - 4,
        });
    }
    let value = postcard::from_bytes(&buf[4..total])?;
    Ok((value, total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_requests_and_responses() {
        let req = DaemonRequest::SubmitTask {
            goal: "diagnose 502 error".into(),
            persist: PersistPolicy::Disk,
        };
        let encoded = encode_frame(&req).unwrap();
        let (decoded, used): (DaemonRequest, usize) = decode_frame(&encoded).unwrap();
        assert_eq!(used, encoded.len());
        assert_eq!(decoded, req);

        let resp = DaemonResponse::TaskState {
            task_id: "t-1".into(),
            status: TaskStatus::Running,
            turns: 2,
            steps: 5,
            summary: Some("checking logs".into()),
        };
        let encoded = encode_frame(&resp).unwrap();
        let (decoded, used): (DaemonResponse, usize) = decode_frame(&encoded).unwrap();
        assert_eq!(used, encoded.len());
        assert_eq!(decoded, resp);
    }

    #[test]
    fn risk_level_ordering() {
        assert!(RiskLevel::R0 < RiskLevel::R1);
        assert!(RiskLevel::R1 < RiskLevel::R2);
        assert!(RiskLevel::R2 < RiskLevel::R3);
        assert_eq!(RiskLevel::parse_str("r2"), Some(RiskLevel::R2));
    }

    #[test]
    fn truncated_frame_errors() {
        assert!(matches!(
            decode_frame::<DaemonRequest>(&[1, 0]),
            Err(ProtoError::TruncatedHeader(2))
        ));
        let req = DaemonRequest::Ping;
        let encoded = encode_frame(&req).unwrap();
        let truncated = &encoded[..encoded.len() - 1];
        assert!(matches!(
            decode_frame::<DaemonRequest>(truncated),
            Err(ProtoError::TruncatedPayload { .. })
        ));
    }
}
