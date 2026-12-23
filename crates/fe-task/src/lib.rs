//! Task lifecycle state machine, WAL recovery scheduling, and poison-step detection.

use std::collections::{HashMap, HashSet};

use fe_proto::{StepOutcome, TaskStatus};
use fe_wal::{analyze_recovery, IncompleteStep, RecoveryAction, WalEntry, WalRecord};
use thiserror::Error;

pub const POISON_THRESHOLD: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    NoEdits,
    Required,
    Checking(u32),
    Passed,
}

impl Verification {
    pub fn finish(&mut self, step: u32, outcome: StepOutcome) {
        if *self == Self::Checking(step) {
            *self = if outcome == StepOutcome::Ok { Self::Passed } else { Self::Required };
        }
    }

    pub fn pending(self) -> bool {
        matches!(self, Self::Required | Self::Checking(_))
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TaskError {
    #[error("invalid state transition from {from} to {to}")]
    InvalidTransition { from: TaskStatus, to: TaskStatus },
    #[error("poison step detected: {0}")]
    Poisoned(String),
}

#[derive(Debug, Clone)]
pub struct TaskState {
    pub task_id: String,
    pub goal: String,
    pub status: TaskStatus,
    pub turns: u32,
    pub next_step_seq: u32,
    pub completed_turns: HashSet<u32>,
    pub cached_responses: HashMap<u32, String>,
    pub completed_steps: HashSet<u32>,
    pub pending_recovery: Vec<IncompleteStep>,
    pub crash_counts: HashMap<String, u32>,
    pub summary: Option<String>,
    pub last_error: Option<String>,
    pub verification: Verification,
    pub last_edit_turn: u32,
    pub last_check_turn: u32,
    pending_check_step: Option<u32>,
    pub last_check_error: Option<String>,
}

impl TaskState {
    pub fn new(task_id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            goal: goal.into(),
            status: TaskStatus::Pending,
            turns: 0,
            next_step_seq: 1,
            completed_turns: HashSet::new(),
            cached_responses: HashMap::new(),
            completed_steps: HashSet::new(),
            pending_recovery: Vec::new(),
            crash_counts: HashMap::new(),
            summary: None,
            last_error: None,
            verification: Verification::NoEdits,
            last_edit_turn: 0,
            last_check_turn: 0,
            pending_check_step: None,
            last_check_error: None,
        }
    }

    pub fn transition(&mut self, next: TaskStatus) -> Result<(), TaskError> {
        let allowed = match (self.status, next) {
            (TaskStatus::Pending, TaskStatus::Running) => true,
            (TaskStatus::Running, TaskStatus::WaitingApproval)
            | (TaskStatus::Running, TaskStatus::Suspended)
            | (TaskStatus::Running, TaskStatus::Poisoned)
            | (TaskStatus::Running, TaskStatus::Completed)
            | (TaskStatus::Running, TaskStatus::Failed) => true,
            (TaskStatus::WaitingApproval, TaskStatus::Running)
            | (TaskStatus::WaitingApproval, TaskStatus::Failed)
            | (TaskStatus::Suspended, TaskStatus::Running)
            | (TaskStatus::Suspended, TaskStatus::Failed) => true,
            (a, b) if a == b => true,
            _ => false,
        };
        if !allowed {
            return Err(TaskError::InvalidTransition {
                from: self.status,
                to: next,
            });
        }
        self.status = next;
        Ok(())
    }

    pub fn allocate_step_seq(&mut self) -> u32 {
        let seq = self.next_step_seq;
        self.next_step_seq += 1;
        seq
    }

    pub fn record_edit(&mut self) {
        self.last_edit_turn = self.turns;
        self.last_check_turn = 0;
        self.pending_check_step = None;
        self.last_check_error = None;
        self.verification = Verification::Required;
    }

    pub fn begin_check(&mut self, step_seq: u32) {
        self.last_check_turn = self.turns;
        self.pending_check_step = Some(step_seq);
        self.last_check_error = None;
        if self.verification != Verification::NoEdits {
            self.verification = Verification::Checking(step_seq);
        }
    }

    /// Keep a bounded diagnostic tail only from the check we actually started.
    /// A pre-edit probe must not impose a completion gate on a read-only task.
    pub fn finish_check(&mut self, step: u32, outcome: StepOutcome, digest: &str) {
        if self.pending_check_step != Some(step) {
            return;
        }
        self.pending_check_step = None;
        self.verification.finish(step, outcome);
        if outcome != StepOutcome::Ok {
            let mut start = digest.len().saturating_sub(768);
            while !digest.is_char_boundary(start) {
                start += 1;
            }
            self.last_check_error = Some(digest[start..].to_owned());
        }
    }

    /// Record a step crash or OOM failure. Triggers `E:POISON@seq` at 3 occurrences.
    pub fn record_crash_or_oom(&mut self, sig: &str, step_seq: u32) -> Result<(), TaskError> {
        let count = self.crash_counts.entry(sig.to_string()).or_insert(0);
        *count += 1;
        if *count >= POISON_THRESHOLD {
            let code = format!("E:POISON@{step_seq}");
            self.status = TaskStatus::Poisoned;
            self.last_error = Some(code.clone());
            self.summary = Some(format!("suspended due to poison step {step_seq}"));
            return Err(TaskError::Poisoned(code));
        }
        Ok(())
    }

    /// Rebuild `TaskState` from WAL entries for `task_id`.
    pub fn recover_from_wal(entries: &[WalEntry], task_id: &str) -> Option<Self> {
        let plan = analyze_recovery(entries, task_id);
        let goal = plan.goal?;

        let mut state = Self::new(task_id, goal);
        state.completed_turns = plan.completed_turns;
        state.completed_steps = plan.completed_steps;
        state.pending_recovery = plan.incomplete_steps;

        let mut max_step = 0u32;
        let mut step_sigs: HashMap<u32, String> = HashMap::new();
        let mut closed_steps: HashSet<u32> = HashSet::new();

        for entry in entries {
            match &entry.record {
                WalRecord::LlmResponse {
                    task_id: tid,
                    turn,
                    response_text,
                    ..
                } if tid == task_id => {
                    state.turns = state.turns.max(*turn);
                    state.cached_responses.insert(*turn, response_text.clone());
                }
                // Live explore sub-turns advance `turns` without a parent
                // LlmResponse. Count them in WAL order so a recovered task keeps
                // the same turn budget; never cache them as parent actions.
                WalRecord::ExploreLlmResponse { task_id: tid, .. } if tid == task_id => {
                    state.turns += 1;
                }
                WalRecord::StepBegin {
                    task_id: tid,
                    step_seq,
                    cmd,
                    ..
                } if tid == task_id => {
                    max_step = max_step.max(*step_seq);
                    step_sigs.insert(*step_seq, cmd.clone());
                }
                WalRecord::FileVersion { task_id: tid, .. } if tid == task_id => {
                    state.record_edit();
                }
                WalRecord::CodeCheck { task_id: tid, step_seq } if tid == task_id => {
                    state.begin_check(*step_seq);
                }
                WalRecord::StepEnd {
                    task_id: tid,
                    step_seq,
                    outcome,
                    digest,
                    ..
                } if tid == task_id => {
                    closed_steps.insert(*step_seq);
                    state.finish_check(*step_seq, *outcome, digest);
                    if *outcome == StepOutcome::Oom {
                        if let Some(sig) = step_sigs.get(step_seq) {
                            let _ = state.record_crash_or_oom(sig, *step_seq);
                        }
                    } else if *outcome == StepOutcome::Poison {
                        state.status = TaskStatus::Poisoned;
                        state.last_error = Some(format!("E:POISON@{step_seq}"));
                    }
                }
                WalRecord::TaskFinished {
                    task_id: tid,
                    status,
                    summary,
                } if tid == task_id => {
                    state.status = *status;
                    state.summary = Some(summary.clone());
                }
                _ => {}
            }
        }

        state.next_step_seq = max_step + 1;
        if state.pending_recovery.iter().any(|step| step.idem_key.ends_with(":code")) {
            state.verification = Verification::Required;
        }

        if let Some(finished) = plan.finished_status {
            state.status = finished;
            return Some(state);
        }

        // Count incomplete (crashed mid-execution) steps toward poison threshold.
        let retries: Vec<(String, u32)> = state
            .pending_recovery
            .iter()
            .filter(|inc| matches!(inc.action, RecoveryAction::Retry))
            .map(|inc| (inc.cmd.clone(), inc.step_seq))
            .collect();
        for (cmd, seq) in retries {
            if state.status == TaskStatus::Poisoned {
                break;
            }
            let _ = state.record_crash_or_oom(&cmd, seq);
        }

        if state.status == TaskStatus::Poisoned {
            return Some(state);
        }

        if state
            .pending_recovery
            .iter()
            .any(|s| s.action == RecoveryAction::SuspendForApproval)
        {
            state.status = TaskStatus::WaitingApproval;
        } else {
            state.status = TaskStatus::Running;
        }

        Some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fe_proto::{RiskLevel, Target};
    use fe_wal::WalLog;

    #[test]
    fn only_the_matching_check_can_verify_the_latest_patch_after_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let mut wal = WalLog::open(dir.path().join("verify.wal")).unwrap();
        let recover = |wal: &mut WalLog| {
            let (entries, _) = wal.replay().unwrap();
            TaskState::recover_from_wal(&entries, "t").unwrap().verification
        };
        let edit = |version| WalRecord::FileVersion {
            task_id: "t".into(), path: "a".into(), hash: "h".into(), version, sent_ranges: vec![],
        };
        let end = |step_seq, outcome| WalRecord::StepEnd {
            task_id: "t".into(), step_seq, rc: Some(0), handle: None,
            digest: if outcome == StepOutcome::Ok { "ok check passed" } else { "E:TIMEOUT" }.into(),
            outcome,
        };
        wal.append(WalRecord::TaskCreated { task_id: "t".into(), goal: "fix".into() }).unwrap();
        assert_eq!(recover(&mut wal), Verification::NoEdits);
        let reply = |turn| WalRecord::LlmResponse {
            task_id: "t".into(), turn, response_text: "action".into(), output_tokens: 1,
        };
        wal.append(reply(24)).unwrap();
        wal.append(edit(2)).unwrap();
        wal.append(end(1, StepOutcome::Ok)).unwrap();
        assert!(recover(&mut wal).pending());
        wal.append(reply(26)).unwrap();
        wal.append(WalRecord::CodeCheck { task_id: "t".into(), step_seq: 2 }).unwrap();
        wal.append(end(3, StepOutcome::Ok)).unwrap();
        assert!(recover(&mut wal).pending());
        wal.append(end(2, StepOutcome::Ok)).unwrap();
        assert_eq!(recover(&mut wal), Verification::Passed);
        wal.append(reply(27)).unwrap();
        let (entries, _) = wal.replay().unwrap();
        let restored = TaskState::recover_from_wal(&entries, "t").unwrap();
        assert_eq!((restored.last_edit_turn, restored.last_check_turn), (24, 26));
        wal.append(edit(3)).unwrap();
        assert!(recover(&mut wal).pending());
        wal.append(WalRecord::CodeCheck { task_id: "t".into(), step_seq: 4 }).unwrap();
        wal.append(end(4, StepOutcome::Timeout)).unwrap();
        assert!(recover(&mut wal).pending());
        let (entries, _) = wal.replay().unwrap();
        let restored = TaskState::recover_from_wal(&entries, "t").unwrap();
        assert_eq!(restored.last_check_error.as_deref(), Some("E:TIMEOUT"));
    }

    #[test]
    fn failed_check_tail_is_bounded_and_invalidated() {
        let mut task = TaskState::new("id", "probe");
        task.begin_check(1);
        task.finish_check(2, StepOutcome::Error, "unrelated");
        assert!(task.last_check_error.is_none());
        task.finish_check(1, StepOutcome::Error, &format!("{}rustc", "错".repeat(300)));
        assert_eq!(task.verification, Verification::NoEdits);
        let diagnostic = task.last_check_error.as_ref().unwrap();
        assert!(diagnostic.len() <= 768 && diagnostic.ends_with("rustc"));
        task.record_edit();
        assert!(task.last_check_error.is_none());
        task.begin_check(3);
        task.finish_check(3, StepOutcome::Error, "bad");
        task.begin_check(4);
        task.finish_check(4, StepOutcome::Ok, "passed");
        assert!(task.last_check_error.is_none());
    }

    #[test]
    fn valid_and_invalid_transitions() {
        let mut t = TaskState::new("t1", "goal");
        assert_eq!(t.status, TaskStatus::Pending);
        t.transition(TaskStatus::Running).unwrap();
        t.transition(TaskStatus::Completed).unwrap();
        assert!(t.transition(TaskStatus::Running).is_err());
    }

    #[test]
    fn poison_triggered_after_three_ooms() {
        let mut t = TaskState::new("t1", "oom test");
        t.transition(TaskStatus::Running).unwrap();
        assert!(t.record_crash_or_oom("heavy-cmd", 1).is_ok());
        assert!(t.record_crash_or_oom("heavy-cmd", 2).is_ok());
        let err = t.record_crash_or_oom("heavy-cmd", 3).unwrap_err();
        assert_eq!(err, TaskError::Poisoned("E:POISON@3".into()));
        assert_eq!(t.status, TaskStatus::Poisoned);
        assert_eq!(t.last_error.as_deref(), Some("E:POISON@3"));
    }

    #[test]
    fn wal_recovery_handles_r2_uncertain_r3_approval_and_poison() {
        let dir = tempfile::tempdir().unwrap();
        let wal_path = dir.path().join("task.wal");
        let mut wal = WalLog::open(&wal_path).unwrap();

        wal.append(WalRecord::TaskCreated {
            task_id: "t-r2".into(),
            goal: "restart nginx".into(),
        })
        .unwrap();
        wal.append(WalRecord::StepBegin {
            task_id: "t-r2".into(),
            step_seq: 1,
            target: Target::Local,
            cmd: "systemctl restart nginx".into(),
            risk: RiskLevel::R2,
            idem_key: "k1".into(),
        })
        .unwrap();

        wal.append(WalRecord::TaskCreated {
            task_id: "t-r3".into(),
            goal: "cleanup".into(),
        })
        .unwrap();
        wal.append(WalRecord::StepBegin {
            task_id: "t-r3".into(),
            step_seq: 1,
            target: Target::Local,
            cmd: "rm -rf /data/old".into(),
            risk: RiskLevel::R3,
            idem_key: "k2".into(),
        })
        .unwrap();

        wal.append(WalRecord::TaskCreated {
            task_id: "t-poison".into(),
            goal: "bad job".into(),
        })
        .unwrap();
        for seq in 1..=3 {
            wal.append(WalRecord::StepBegin {
                task_id: "t-poison".into(),
                step_seq: seq,
                target: Target::Local,
                cmd: "oom-proc".into(),
                risk: RiskLevel::R0,
                idem_key: format!("kp-{seq}"),
            })
            .unwrap();
            wal.append(WalRecord::StepEnd {
                task_id: "t-poison".into(),
                step_seq: seq,
                rc: Some(137),
                handle: None,
                digest: "killed".into(),
                outcome: StepOutcome::Oom,
            })
            .unwrap();
        }

        let (entries, _) = wal.replay().unwrap();

        let r2 = TaskState::recover_from_wal(&entries, "t-r2").unwrap();
        assert_eq!(r2.status, TaskStatus::Running);
        assert_eq!(r2.pending_recovery[0].action, RecoveryAction::ProbeUncertain);

        let r3 = TaskState::recover_from_wal(&entries, "t-r3").unwrap();
        assert_eq!(r3.status, TaskStatus::WaitingApproval);

        let poison = TaskState::recover_from_wal(&entries, "t-poison").unwrap();
        assert_eq!(poison.status, TaskStatus::Poisoned);
        assert_eq!(poison.last_error.as_deref(), Some("E:POISON@3"));
    }
}
