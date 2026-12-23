//! Binary Write-Ahead Log (WAL) with BEGIN/END two-phase step intent logging,
//! CRC32-protected frames, tail truncation recovery, and token cost auditing.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fe_proto::{RiskLevel, StepOutcome, Target, TaskStatus};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const WAL_MAGIC: &[u8; 4] = b"FWAL";
const WAL_VERSION: u16 = 1;
const FRAME_HEADER_LEN: usize = 4 + 2 + 4 + 4; // magic + version + len + crc32
const MAX_WAL_PAYLOAD: usize = 16 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum WalError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("postcard codec error: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("unsupported WAL version {0}")]
    UnsupportedVersion(u16),
    #[error("WAL payload length {0} exceeds limit")]
    PayloadTooLarge(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalEntry {
    pub seq: u64,
    pub ts_ms: u64,
    pub record: WalRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalRecord {
    TaskCreated {
        task_id: String,
        goal: String,
    },
    StepBegin {
        task_id: String,
        step_seq: u32,
        target: Target,
        cmd: String,
        risk: RiskLevel,
        idem_key: String,
    },
    StepEnd {
        task_id: String,
        step_seq: u32,
        rc: Option<i32>,
        handle: Option<String>,
        digest: String,
        outcome: StepOutcome,
    },
    LlmRequest {
        task_id: String,
        turn: u32,
        prompt_hash: String,
        input_tokens: u64,
        cached_tokens: u64,
    },
    LlmResponse {
        task_id: String,
        turn: u32,
        response_text: String,
        output_tokens: u64,
    },
    Checkpoint {
        task_id: String,
        up_to_seq: u64,
        snapshot: String,
    },
    FileVersion {
        task_id: String,
        path: String,
        hash: String,
        version: u32,
        sent_ranges: Vec<(u32, u32)>,
    },
    ApprovalState {
        task_id: String,
        step_seq: u32,
        approved: bool,
        approver: String,
    },
    TaskFinished {
        task_id: String,
        status: TaskStatus,
        summary: String,
    },
    BatchExecuted {
        task_id: String,
        step_seq: u32,
        steps_planned: u32,
        steps_executed: u32,
        hit_rate_pct: u8,
        return_line: String,
        blocked_risk: Option<RiskLevel>,
    },
    // Append new variants to keep existing postcard discriminants stable.
    CodeCheck {
        task_id: String,
        step_seq: u32,
    },
    CompletionReview {
        task_id: String,
        turn: u32,
        error: Option<String>,
    },
    BugReproduced {
        task_id: String,
        policy_hash: String,
    },
    ExploreLlmRequest {
        task_id: String,
        parent_step_seq: u32,
        sub_turn: u32,
        prompt_hash: String,
        input_tokens: u64,
        cached_tokens: u64,
    },
    ExploreLlmResponse {
        task_id: String,
        parent_step_seq: u32,
        sub_turn: u32,
        response_text: String,
        output_tokens: u64,
    },
    ExploreStep {
        task_id: String,
        parent_step_seq: u32,
        sub_step_seq: u32,
        cmd: String,
        rc: Option<i32>,
        handle: Option<String>,
        digest: String,
        outcome: StepOutcome,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReplayStats {
    pub valid_entries: usize,
    pub truncated_tail_bytes: u64,
}

/// Append-only binary WAL backed by a file on persistent storage.
pub struct WalLog {
    path: PathBuf,
    file: File,
    next_seq: u64,
    last_replay_stats: ReplayStats,
}

impl WalLog {
    /// Open or create a WAL file, validating all existing frames and truncating any
    /// partial or CRC-corrupted tail left by a crash (`kill -9` / power loss).
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WalError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)?;

        let (entries, valid_end, stats) = scan_and_repair(&mut file)?;
        if stats.truncated_tail_bytes > 0 {
            file.set_len(valid_end)?;
            file.sync_data()?;
        }
        file.seek(SeekFrom::End(0))?;

        let next_seq = entries.last().map(|e| e.seq + 1).unwrap_or(1);
        Ok(Self {
            path,
            file,
            next_seq,
            last_replay_stats: stats,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn last_replay_stats(&self) -> ReplayStats {
        self.last_replay_stats
    }

    pub fn last_seq(&self) -> u64 {
        self.next_seq.saturating_sub(1)
    }

    /// Append a record to the WAL. R2+ `StepBegin` records are immediately `sync_data()`-ed
    /// before execution begins, as required by the two-phase WAL semantics.
    pub fn append(&mut self, record: WalRecord) -> Result<WalEntry, WalError> {
        let must_fsync = matches!(
            &record,
            WalRecord::StepBegin { risk, .. } if *risk >= RiskLevel::R2
        ) || matches!(&record, WalRecord::TaskFinished { .. } | WalRecord::ApprovalState { .. });

        let entry = WalEntry {
            seq: self.next_seq,
            ts_ms: now_ms(),
            record,
        };

        let payload = postcard::to_allocvec(&entry)?;
        if payload.len() > MAX_WAL_PAYLOAD {
            return Err(WalError::PayloadTooLarge(payload.len()));
        }

        let crc = crc32fast::hash(&payload);
        let len = payload.len() as u32;

        let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
        frame.extend_from_slice(WAL_MAGIC);
        frame.extend_from_slice(&WAL_VERSION.to_le_bytes());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&crc.to_le_bytes());
        frame.extend_from_slice(&payload);

        self.file.write_all(&frame)?;
        self.file.flush()?;
        if must_fsync {
            self.file.sync_data()?;
        }

        self.next_seq += 1;
        Ok(entry)
    }

    /// Explicit durable sync for batched commits or graceful shutdown.
    pub fn sync(&mut self) -> Result<(), WalError> {
        self.file.flush()?;
        self.file.sync_data()?;
        Ok(())
    }

    /// Replay all valid entries from the start of the WAL file.
    pub fn replay(&mut self) -> Result<(Vec<WalEntry>, ReplayStats), WalError> {
        let mut reader = File::open(&self.path)?;
        let (entries, _valid_end, stats) = scan_and_repair(&mut reader)?;
        self.last_replay_stats = stats;
        Ok((entries, stats))
    }
}

fn scan_and_repair(file: &mut File) -> Result<(Vec<WalEntry>, u64, ReplayStats), WalError> {
    let total_len = file.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;

    let mut entries = Vec::new();
    let mut offset: u64 = 0;
    let mut truncated_tail_bytes: u64 = 0;

    while offset < total_len {
        let remaining = total_len - offset;
        if remaining < FRAME_HEADER_LEN as u64 {
            truncated_tail_bytes = remaining;
            break;
        }

        let mut hdr = [0u8; FRAME_HEADER_LEN];
        file.read_exact(&mut hdr)?;

        if &hdr[0..4] != WAL_MAGIC {
            truncated_tail_bytes = remaining;
            break;
        }

        let version = u16::from_le_bytes([hdr[4], hdr[5]]);
        if version != WAL_VERSION {
            return Err(WalError::UnsupportedVersion(version));
        }

        let len = u32::from_le_bytes([hdr[6], hdr[7], hdr[8], hdr[9]]) as usize;
        let expected_crc = u32::from_le_bytes([hdr[10], hdr[11], hdr[12], hdr[13]]);

        if len > MAX_WAL_PAYLOAD || (FRAME_HEADER_LEN + len) as u64 > remaining {
            truncated_tail_bytes = remaining;
            break;
        }

        let mut payload = vec![0u8; len];
        file.read_exact(&mut payload)?;

        if crc32fast::hash(&payload) != expected_crc {
            truncated_tail_bytes = remaining;
            break;
        }

        let Ok(entry) = postcard::from_bytes::<WalEntry>(&payload) else {
            truncated_tail_bytes = remaining;
            break;
        };

        entries.push(entry);
        offset += (FRAME_HEADER_LEN + len) as u64;
    }

    let valid_entries = entries.len();
    Ok((
        entries,
        offset,
        ReplayStats {
            valid_entries,
            truncated_tail_bytes,
        },
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Recovery policy for an in-flight step whose `StepBegin` lacked a `StepEnd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Safe to re-execute (R0 or R1).
    Retry,
    /// R2 side-effecting step: never blindly re-run; probe state and emit `E:UNCERTAIN`.
    ProbeUncertain,
    /// R3 high-risk step: suspend and await human approval.
    SuspendForApproval,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteStep {
    pub step_seq: u32,
    pub target: Target,
    pub cmd: String,
    pub risk: RiskLevel,
    pub idem_key: String,
    pub action: RecoveryAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    pub task_id: String,
    pub goal: Option<String>,
    pub finished_status: Option<TaskStatus>,
    pub completed_turns: HashSet<u32>,
    pub completed_steps: HashSet<u32>,
    pub incomplete_steps: Vec<IncompleteStep>,
    pub last_checkpoint: Option<(u64, String)>,
}

/// Analyze replayed WAL entries for `task_id` to determine unfinished steps and
/// already-completed LLM turns (preventing duplicate model calls after restart).
pub fn analyze_recovery(entries: &[WalEntry], task_id: &str) -> RecoveryPlan {
    let mut goal = None;
    let mut finished_status = None;
    let mut completed_turns = HashSet::new();
    let mut completed_steps = HashSet::new();
    let mut open_steps: BTreeMap<u32, IncompleteStep> = BTreeMap::new();
    let mut last_checkpoint = None;

    for entry in entries {
        match &entry.record {
            WalRecord::TaskCreated {
                task_id: tid,
                goal: g,
            } if tid == task_id => {
                goal = Some(g.clone());
            }
            WalRecord::StepBegin {
                task_id: tid,
                step_seq,
                target,
                cmd,
                risk,
                idem_key,
            } if tid == task_id => {
                let action = match risk {
                    RiskLevel::R0 | RiskLevel::R1 => RecoveryAction::Retry,
                    RiskLevel::R2 => RecoveryAction::ProbeUncertain,
                    RiskLevel::R3 => RecoveryAction::SuspendForApproval,
                };
                open_steps.insert(
                    *step_seq,
                    IncompleteStep {
                        step_seq: *step_seq,
                        target: target.clone(),
                        cmd: cmd.clone(),
                        risk: *risk,
                        idem_key: idem_key.clone(),
                        action,
                    },
                );
            }
            WalRecord::StepEnd {
                task_id: tid,
                step_seq,
                ..
            } if tid == task_id => {
                open_steps.remove(step_seq);
                completed_steps.insert(*step_seq);
            }
            WalRecord::LlmResponse {
                task_id: tid, turn, ..
            } if tid == task_id => {
                completed_turns.insert(*turn);
            }
            WalRecord::Checkpoint {
                task_id: tid,
                up_to_seq,
                snapshot,
            } if tid == task_id => {
                last_checkpoint = Some((*up_to_seq, snapshot.clone()));
            }
            WalRecord::ApprovalState {
                task_id: tid,
                step_seq,
                approved,
                ..
            } if tid == task_id => {
                if *approved {
                    if let Some(step) = open_steps.get_mut(step_seq)
                        .filter(|step| step.action == RecoveryAction::SuspendForApproval) {
                        step.action = RecoveryAction::Retry;
                    }
                }
            }
            WalRecord::TaskFinished {
                task_id: tid,
                status,
                ..
            } if tid == task_id => {
                finished_status = Some(*status);
            }
            _ => {}
        }
    }

    RecoveryPlan {
        task_id: task_id.to_string(),
        goal,
        finished_status,
        completed_turns,
        completed_steps,
        incomplete_steps: open_steps.into_values().collect(),
        last_checkpoint,
    }
}

/// Aggregated token & turn audit extracted from WAL records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CostAudit {
    pub total_input_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_output_tokens: u64,
    pub turns: u32,
}

impl CostAudit {
    pub fn from_entries(entries: &[WalEntry], task_id: Option<&str>) -> Self {
        let mut audit = Self::default();
        for entry in entries {
            match &entry.record {
                WalRecord::LlmRequest {
                    task_id: tid,
                    input_tokens,
                    cached_tokens,
                    ..
                }
                | WalRecord::ExploreLlmRequest {
                    task_id: tid,
                    input_tokens,
                    cached_tokens,
                    ..
                } if task_id.is_none_or(|t| t == tid) => {
                    audit.total_input_tokens += *input_tokens;
                    audit.total_cached_tokens += *cached_tokens;
                }
                WalRecord::LlmResponse {
                    task_id: tid,
                    output_tokens,
                    ..
                }
                | WalRecord::ExploreLlmResponse {
                    task_id: tid,
                    output_tokens,
                    ..
                } if task_id.is_none_or(|t| t == tid) => {
                    audit.total_output_tokens += *output_tokens;
                    audit.turns += 1;
                }
                _ => {}
            }
        }
        audit
    }
}

/// Extract historical batch prediction hit-rate percentages (`0..=100`) from WAL entries.
pub fn batch_hit_rates(entries: &[WalEntry]) -> Vec<u8> {
    entries
        .iter()
        .filter_map(|e| match &e.record {
            WalRecord::BatchExecuted { hit_rate_pct, .. } => Some(*hit_rate_pct),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn wal_write_replay_and_tail_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("test.wal");

        {
            let mut wal = WalLog::open(&wal_path).unwrap();
            wal.append(WalRecord::TaskCreated {
                task_id: "t1".into(),
                goal: "check nginx".into(),
            })
            .unwrap();
            wal.append(WalRecord::StepBegin {
                task_id: "t1".into(),
                step_seq: 1,
                target: Target::Local,
                cmd: "ls /tmp".into(),
                risk: RiskLevel::R0,
                idem_key: "k1".into(),
            })
            .unwrap();
            wal.append(WalRecord::StepEnd {
                task_id: "t1".into(),
                step_seq: 1,
                rc: Some(0),
                handle: None,
                digest: "d1".into(),
                outcome: StepOutcome::Ok,
            })
            .unwrap();
        }

        // Simulate crash mid-frame by appending garbage bytes to the WAL tail.
        {
            let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
            f.write_all(b"FWAL\x01\x00\x20\x00\x00\x00deadbeef").unwrap();
        }

        let mut wal = WalLog::open(&wal_path).unwrap();
        assert!(wal.last_replay_stats().truncated_tail_bytes > 0);
        let (entries, stats) = wal.replay().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(stats.truncated_tail_bytes, 0);
    }

    #[test]
    fn recovery_policy_by_risk_and_turn_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("recover.wal");
        let mut wal = WalLog::open(&wal_path).unwrap();

        wal.append(WalRecord::TaskCreated {
            task_id: "t2".into(),
            goal: "restart service".into(),
        })
        .unwrap();
        wal.append(WalRecord::LlmRequest {
            task_id: "t2".into(),
            turn: 1,
            prompt_hash: "ph1".into(),
            input_tokens: 1000,
            cached_tokens: 800,
        })
        .unwrap();
        wal.append(WalRecord::LlmResponse {
            task_id: "t2".into(),
            turn: 1,
            response_text: "exec R2 systemctl restart nginx".into(),
            output_tokens: 40,
        })
        .unwrap();
        // R0 step incomplete
        wal.append(WalRecord::StepBegin {
            task_id: "t2".into(),
            step_seq: 1,
            target: Target::Local,
            cmd: "ps aux".into(),
            risk: RiskLevel::R0,
            idem_key: "k1".into(),
        })
        .unwrap();
        // R2 step incomplete
        wal.append(WalRecord::StepBegin {
            task_id: "t2".into(),
            step_seq: 2,
            target: Target::Local,
            cmd: "systemctl restart nginx".into(),
            risk: RiskLevel::R2,
            idem_key: "k2".into(),
        })
        .unwrap();
        // R3 step incomplete
        wal.append(WalRecord::StepBegin {
            task_id: "t2".into(),
            step_seq: 3,
            target: Target::Local,
            cmd: "rm -rf /var/cache/app".into(),
            risk: RiskLevel::R3,
            idem_key: "k3".into(),
        })
        .unwrap();

        let (entries, _) = wal.replay().unwrap();
        let plan = analyze_recovery(&entries, "t2");
        assert!(plan.completed_turns.contains(&1));
        assert_eq!(plan.incomplete_steps.len(), 3);
        assert_eq!(plan.incomplete_steps[0].action, RecoveryAction::Retry);
        assert_eq!(
            plan.incomplete_steps[1].action,
            RecoveryAction::ProbeUncertain
        );
        assert_eq!(
            plan.incomplete_steps[2].action,
            RecoveryAction::SuspendForApproval
        );

        let audit = CostAudit::from_entries(&entries, Some("t2"));
        assert_eq!(audit.total_input_tokens, 1000);
        assert_eq!(audit.total_cached_tokens, 800);
        assert_eq!(audit.total_output_tokens, 40);
        assert_eq!(audit.turns, 1);
    }

    #[test]
    fn explore_records_ignored_by_recovery_and_counted_in_cost() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("explore.wal");
        let mut wal = WalLog::open(&wal_path).unwrap();

        wal.append(WalRecord::TaskCreated {
            task_id: "t-exp".into(),
            goal: "inspect repo".into(),
        })
        .unwrap();
        wal.append(WalRecord::StepBegin {
            task_id: "t-exp".into(),
            step_seq: 1,
            target: Target::Local,
            cmd: "explore find foo".into(),
            risk: RiskLevel::R0,
            idem_key: "t-exp:1:explore".into(),
        })
        .unwrap();
        wal.append(WalRecord::ExploreLlmRequest {
            task_id: "t-exp".into(),
            parent_step_seq: 1,
            sub_turn: 1,
            prompt_hash: "ph-exp".into(),
            input_tokens: 500,
            cached_tokens: 200,
        })
        .unwrap();
        wal.append(WalRecord::ExploreLlmResponse {
            task_id: "t-exp".into(),
            parent_step_seq: 1,
            sub_turn: 1,
            response_text: "done subagent finished".into(),
            output_tokens: 30,
        })
        .unwrap();
        wal.append(WalRecord::ExploreStep {
            task_id: "t-exp".into(),
            parent_step_seq: 1,
            sub_step_seq: 1,
            cmd: "find foo".into(),
            rc: Some(0),
            handle: None,
            digest: "src/foo.rs:1".into(),
            outcome: StepOutcome::Ok,
        })
        .unwrap();

        let (entries, _) = wal.replay().unwrap();
        let plan = analyze_recovery(&entries, "t-exp");
        assert!(plan.completed_turns.is_empty());
        assert_eq!(plan.incomplete_steps.len(), 1);
        assert_eq!(plan.incomplete_steps[0].idem_key, "t-exp:1:explore");

        let audit = CostAudit::from_entries(&entries, Some("t-exp"));
        assert_eq!(audit.total_input_tokens, 500);
        assert_eq!(audit.total_cached_tokens, 200);
        assert_eq!(audit.total_output_tokens, 30);
        assert_eq!(audit.turns, 1);
    }
}
