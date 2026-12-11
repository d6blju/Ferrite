use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::time::{Duration, Instant};

use fe_dsl::{
    format_batch_return, BatchProgram, BatchReturn, BatchStep, GuardAction, KeepEntry, KeepValue,
    OkRange, ReturnReason,
};
use fe_io::{sanitize_output, HandlePool, IngestResult, IoError, SanitizeConfig};
use fe_proto::RiskLevel;
use tokio::process::Command;

use crate::classify::SafetyClassifier;
use crate::guard::eval_guard;
use crate::ExecError;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepRunOutput {
    pub rc: Option<i32>,
    pub output: String,
    pub timed_out: bool,
}

pub trait StepRunner: Send + Sync {
    fn run<'a>(
        &'a self,
        target: Option<&'a str>,
        cmd: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, StepRunOutput>;
}

/// Default local runner invoking `sh -c` with non-interactive environment guards.
#[derive(Debug, Clone, Default)]
pub struct LocalShellRunner;

impl StepRunner for LocalShellRunner {
    fn run<'a>(
        &'a self,
        target: Option<&'a str>,
        cmd: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, StepRunOutput> {
        Box::pin(async move {
            if let Some(alias) = target {
                return StepRunOutput {
                    rc: Some(1),
                    output: format!("remote target @{alias} not configured yet"),
                    timed_out: false,
                };
            }

            let mut command = Command::new("sh");
            command
                .arg("-c")
                .arg(cmd)
                .env("PAGER", "cat")
                .env("DEBIAN_FRONTEND", "noninteractive")
                .env("GIT_TERMINAL_PROMPT", "0")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            let child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    return StepRunOutput {
                        rc: None,
                        output: format!("spawn failed: {e}"),
                        timed_out: false,
                    };
                }
            };

            match tokio::time::timeout(timeout, child.wait_with_output()).await {
                Ok(Ok(out)) => {
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    let err = String::from_utf8_lossy(&out.stderr);
                    if !err.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&err);
                    }
                    StepRunOutput {
                        rc: out.status.code(),
                        output: combined,
                        timed_out: false,
                    }
                }
                Ok(Err(e)) => StepRunOutput {
                    rc: None,
                    output: format!("wait failed: {e}"),
                    timed_out: false,
                },
                Err(_) => StepRunOutput {
                    rc: None,
                    output: "E:TIMEOUT".to_string(),
                    timed_out: true,
                },
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawKeepEntry {
    pub step: u32,
    pub raw_output: String,
    pub line_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockedStep {
    pub step_num: u32,
    pub cmd: String,
    pub risk: RiskLevel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchExecOutput {
    pub reason: ReturnReason,
    pub at_step: u32,
    pub ok_steps: Vec<u32>,
    pub keeps: Vec<RawKeepEntry>,
    pub steps_planned: u32,
    pub steps_executed: u32,
    pub hit_rate_pct: u8,
    pub blocked_step: Option<BlockedStep>,
}

/// Executes speculative multi-step batch programs while enforcing `R0`/`R1` safety gating.
pub struct BatchExecutor<'a, R: StepRunner> {
    runner: &'a R,
    classifier: &'a SafetyClassifier,
    sanitize_cfg: SanitizeConfig,
}

impl<'a, R: StepRunner> BatchExecutor<'a, R> {
    pub fn new(runner: &'a R, classifier: &'a SafetyClassifier) -> Self {
        Self {
            runner,
            classifier,
            sanitize_cfg: SanitizeConfig::default(),
        }
    }

    pub async fn execute(&self, prog: &BatchProgram) -> Result<BatchExecOutput, ExecError> {
        if prog.steps.is_empty() {
            return Err(ExecError::EmptyBatch);
        }

        let tmp_dir = tempfile::tempdir()?;
        let mut step_index: HashMap<u32, usize> = HashMap::new();
        for (i, s) in prog.steps.iter().enumerate() {
            step_index.insert(s.num, i);
        }

        let mut ref_files: HashMap<u32, std::path::PathBuf> = HashMap::new();
        let mut ok_steps: Vec<u32> = Vec::new();
        let mut keep_map: BTreeMap<u32, RawKeepEntry> = BTreeMap::new();
        let any_explicit_keep = prog.steps.iter().any(|s| s.keep);
        let mut executed_entries: Vec<RawKeepEntry> = Vec::new();

        let total_deadline = Instant::now() + Duration::from_millis(prog.timeout_ms);
        let max_exec = prog.max_steps.min(prog.steps.len() as u32) as usize;
        let steps_planned = prog.steps.len() as u32;

        let mut cursor = 0usize;
        let mut executed = 0u32;
        let mut reason = ReturnReason::Done;
        let mut at_step = prog.steps.last().map(|s| s.num).unwrap_or(1);
        let mut blocked_step = None;

        while cursor < prog.steps.len() && (executed as usize) < max_exec {
            let step: &BatchStep = &prog.steps[cursor];
            let now = Instant::now();
            if now >= total_deadline {
                reason = ReturnReason::Timeout;
                at_step = step.num;
                break;
            }

            // An exec wrapper in a generated step can raise the classified risk.
            let (command, declared_risk) = step_command(&step.command);
            let expanded_cmd = substitute_output_refs(command, &ref_files);

            // Hard safety gate: NEVER execute R2 or R3 inside a batch.
            let risk = self.classifier.classify(&expanded_cmd).max(declared_risk);
            if risk >= RiskLevel::R2 {
                reason = ReturnReason::Return(Some(format!("risk_{risk}")));
                at_step = step.num;
                blocked_step = Some(BlockedStep {
                    step_num: step.num,
                    cmd: step.command.clone(),
                    risk,
                });
                break;
            }

            let remaining = total_deadline.saturating_duration_since(now);
            let run_out = self
                .runner
                .run(step.target.as_deref(), &expanded_cmd, remaining)
                .await;
            executed += 1;

            let cleaned = sanitize_output(&run_out.output, &self.sanitize_cfg);
            let line_count = if cleaned.is_empty() {
                0
            } else {
                cleaned.split('\n').count() as u32
            };

            let ref_path = tmp_dir.path().join(format!("step_{}.out", step.num));
            std::fs::write(&ref_path, cleaned.as_bytes())?;
            ref_files.insert(step.num, ref_path);

            let entry = RawKeepEntry {
                step: step.num,
                raw_output: cleaned.clone(),
                line_count,
            };
            if step.keep {
                keep_map.insert(step.num, entry);
            } else if !any_explicit_keep {
                executed_entries.push(entry);
            }

            if run_out.timed_out {
                if let Some(action) = match_guard(step, &run_out, &cleaned) {
                    match action {
                        GuardAction::Jump(target) => {
                            ok_steps.push(step.num);
                            cursor = step_index[&target];
                            continue;
                        }
                        GuardAction::Return(tag) => {
                            reason = ReturnReason::Return(tag);
                            at_step = step.num;
                            break;
                        }
                        GuardAction::Abort => {
                            reason = ReturnReason::Abort;
                            at_step = step.num;
                            break;
                        }
                    }
                }
                reason = ReturnReason::Timeout;
                at_step = step.num;
                break;
            }

            // Always evaluate guards before checking unexpected non-zero exit codes
            // (e.g. `grep -c` returns rc=1 with output "0").
            if let Some(action) = match_guard(step, &run_out, &cleaned) {
                match action {
                    GuardAction::Jump(target) => {
                        ok_steps.push(step.num);
                        if let Some(&next_idx) = step_index.get(&target) {
                            cursor = next_idx;
                            continue;
                        } else {
                            reason = ReturnReason::Err;
                            at_step = step.num;
                            break;
                        }
                    }
                    GuardAction::Return(tag) => {
                        reason = ReturnReason::Return(tag);
                        at_step = step.num;
                        break;
                    }
                    GuardAction::Abort => {
                        reason = ReturnReason::Abort;
                        at_step = step.num;
                        break;
                    }
                }
            }

            if run_out.rc != Some(0) {
                reason = ReturnReason::Err;
                at_step = step.num;
                break;
            }

            ok_steps.push(step.num);
            at_step = step.num;
            cursor += 1;
        }

        // If the batch finished cleanly without any explicit `@keep`, keep unreferenced
        // step outputs (falling back to the final executed step) so callers never get `keep:none`.
        if keep_map.is_empty()
            && !any_explicit_keep
            && blocked_step.is_none()
            && matches!(reason, ReturnReason::Done)
            && !executed_entries.is_empty()
        {
            let mut referenced = HashSet::new();
            for step in &prog.steps {
                collect_output_refs(&step.command, &mut referenced);
            }
            for entry in &executed_entries {
                if !referenced.contains(&entry.step) {
                    keep_map.insert(entry.step, entry.clone());
                }
            }
            if keep_map.is_empty() {
                if let Some(last) = executed_entries.last() {
                    keep_map.insert(last.step, last.clone());
                }
            }
        }

        let hit_rate_pct = if steps_planned == 0 {
            0
        } else if matches!(reason, ReturnReason::Done) && blocked_step.is_none() {
            ((executed * 100) / steps_planned).min(100) as u8
        } else {
            (((ok_steps.len() as u32) * 100) / steps_planned).min(100) as u8
        };

        Ok(BatchExecOutput {
            reason,
            at_step,
            ok_steps,
            keeps: keep_map.into_values().collect(),
            steps_planned,
            steps_executed: executed,
            hit_rate_pct,
            blocked_step,
        })
    }
}

fn step_command(command: &str) -> (&str, RiskLevel) {
    let wrapper = command
        .split_once(char::is_whitespace)
        .filter(|(verb, _)| *verb == "exec")
        .and_then(|(_, args)| args.trim_start().split_once(char::is_whitespace));
    if let Some((label, inner)) = wrapper {
        if let Some(risk) = RiskLevel::parse_str(label) {
            let inner = inner.trim_start();
            if !inner.is_empty() {
                return (inner, risk);
            }
        }
    }
    (command, RiskLevel::R0)
}

/// Ingest kept outputs through `HandlePool` and format the final `BR:...` return line.
pub fn finalize_batch_return(
    out: &BatchExecOutput,
    pool: &mut HandlePool,
) -> Result<(BatchReturn, String), IoError> {
    let ok = compact_ranges(&out.ok_steps);
    let mut keep = Vec::with_capacity(out.keeps.len());

    for entry in &out.keeps {
        let value = match pool.ingest(&entry.raw_output)? {
            IngestResult::Inline(text) => KeepValue::Inline(text),
            IngestResult::Paged(preview) => KeepValue::Handle {
                id: preview.handle,
                lines: entry.line_count,
            },
        };
        keep.push(KeepEntry {
            step: entry.step,
            value,
        });
    }

    let br = BatchReturn {
        reason: out.reason.clone(),
        at_step: out.at_step,
        ok,
        keep,
    };
    let line = format_batch_return(&br);
    Ok((br, line))
}

fn match_guard(step: &BatchStep, run_out: &StepRunOutput, cleaned: &str) -> Option<GuardAction> {
    for g in &step.guards {
        if eval_guard(&g.cond, run_out.rc, cleaned, run_out.timed_out) {
            return Some(g.action.clone());
        }
    }
    None
}

fn compact_ranges(nums: &[u32]) -> Vec<OkRange> {
    if nums.is_empty() {
        return Vec::new();
    }
    let mut sorted = nums.to_vec();
    sorted.sort_unstable();
    sorted.dedup();

    let mut ranges = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];
    for &n in &sorted[1..] {
        if n == end + 1 {
            end = n;
        } else {
            ranges.push(OkRange { start, end });
            start = n;
            end = n;
        }
    }
    ranges.push(OkRange { start, end });
    ranges
}

fn rewrite_output_refs(
    cmd: &str,
    ref_files: Option<&HashMap<u32, std::path::PathBuf>>,
    refs_out: Option<&mut HashSet<u32>>,
) -> String {
    let bytes = cmd.as_bytes();
    let mut out = if ref_files.is_some() {
        String::with_capacity(cmd.len() + 32)
    } else {
        String::new()
    };
    let mut refs_out = refs_out;
    let mut i = 0usize;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if ref_files.is_some() {
                out.push(b as char);
            }
            if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 1;
                if ref_files.is_some() {
                    out.push(bytes[i] as char);
                }
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' {
            quote = Some(b);
            if ref_files.is_some() {
                out.push(b as char);
            }
            i += 1;
            continue;
        }
        if b == b'@' {
            let at_boundary = i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'|' | b',' | b'(' | b'=');
            if at_boundary {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let followed_by_boundary = j > i + 1
                    && (j == bytes.len()
                        || bytes[j].is_ascii_whitespace()
                        || matches!(bytes[j], b'|' | b';' | b')' | b','));
                if followed_by_boundary {
                    if let Ok(n) = cmd[i + 1..j].parse::<u32>() {
                        if let Some(set) = refs_out.as_deref_mut() {
                            set.insert(n);
                        }
                        if let Some(path) = ref_files.and_then(|files| files.get(&n)) {
                            out.push_str(&shell_quote_path(path));
                            i = j;
                            continue;
                        }
                    }
                }
            }
        }
        let ch = cmd[i..].chars().next().unwrap();
        if ref_files.is_some() {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    out
}

fn substitute_output_refs(cmd: &str, ref_files: &HashMap<u32, std::path::PathBuf>) -> String {
    rewrite_output_refs(cmd, Some(ref_files), None)
}

fn collect_output_refs(cmd: &str, refs_out: &mut HashSet<u32>) {
    let _ = rewrite_output_refs(cmd, None, Some(refs_out));
}

fn shell_quote_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fe_dsl::parse_batch;
    use std::sync::{Arc, Mutex};

    struct MockRunner {
        log: Arc<Mutex<Vec<String>>>,
        responses: HashMap<String, StepRunOutput>,
    }

    impl StepRunner for MockRunner {
        fn run<'a>(
            &'a self,
            _target: Option<&'a str>,
            cmd: &'a str,
            _timeout: Duration,
        ) -> BoxFuture<'a, StepRunOutput> {
            Box::pin(async move {
                self.log.lock().unwrap().push(cmd.to_string());
                for (prefix, resp) in &self.responses {
                    if cmd.starts_with(prefix) {
                        return resp.clone();
                    }
                }
                StepRunOutput {
                    rc: Some(0),
                    output: "ok".into(),
                    timed_out: false,
                }
            })
        }
    }

    #[tokio::test]
    async fn safety_gate_blocks_r2_and_r3_before_execution() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut responses = HashMap::new();
        responses.insert(
            "ls".into(),
            StepRunOutput {
                rc: Some(0),
                output: "error.log".into(),
                timed_out: false,
            },
        );
        let runner = MockRunner {
            log: log.clone(),
            responses,
        };
        let classifier = SafetyClassifier::new();
        let exec = BatchExecutor::new(&runner, &classifier);

        let prog = parse_batch(
            "B:max=8,t=30s\n1 ls /var/log/nginx\n2 systemctl restart nginx\n3 rm -rf /tmp/x\nR",
        )
        .unwrap();

        let out = exec.execute(&prog).await.unwrap();
        assert_eq!(out.steps_executed, 1);
        assert_eq!(out.reason, ReturnReason::Return(Some("risk_R2".into())));
        assert_eq!(out.at_step, 2);
        let blocked = out.blocked_step.as_ref().unwrap();
        assert_eq!(blocked.step_num, 2);
        assert_eq!(blocked.risk, RiskLevel::R2);

        let ran = log.lock().unwrap();
        assert_eq!(ran.len(), 1);
        assert!(ran[0].starts_with("ls "));
    }

    #[tokio::test]
    async fn guard_jump_and_keep_formatting() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut responses = HashMap::new();
        responses.insert(
            "ls".into(),
            StepRunOutput {
                rc: Some(0),
                output: "error.log".into(),
                timed_out: false,
            },
        );
        responses.insert(
            "tail".into(),
            StepRunOutput {
                rc: Some(0),
                output: (1..=100)
                    .map(|i| format!("line {i} upstream_timeout upstream: \"10.0.0.5:8080\""))
                    .collect::<Vec<_>>()
                    .join("\n"),
                timed_out: false,
            },
        );
        responses.insert(
            "grep -c".into(),
            StepRunOutput {
                rc: Some(0),
                output: "100".into(),
                timed_out: false,
            },
        );
        responses.insert(
            "grep -oE".into(),
            StepRunOutput {
                rc: Some(0),
                output: "100 upstream: \"10.0.0.5:8080\"".into(),
                timed_out: false,
            },
        );

        let runner = MockRunner {
            log: log.clone(),
            responses,
        };
        let classifier = SafetyClassifier::new();
        let exec = BatchExecutor::new(&runner, &classifier);

        let prog = parse_batch(
            "B:max=8,t=30s\n\
             1 ls /var/log/nginx ?empty>R:no_logs\n\
             2 tail -n500 /var/log/nginx/error.log ?rc!=0>R\n\
             3 grep -c upstream_timeout @2 ?eq(0)>R:no_timeout ?gt(0)>4\n\
             4 grep -oE 'upstream: \"[^\"]+\"' @2 @keep\n\
             R",
        )
        .unwrap();

        let out = exec.execute(&prog).await.unwrap();
        assert_eq!(out.reason, ReturnReason::Done);
        assert_eq!(out.steps_executed, 4);
        assert_eq!(out.ok_steps, vec![1, 2, 3, 4]);

        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();
        let (_br, line) = finalize_batch_return(&out, &mut pool).unwrap();
        assert_eq!(
            line,
            r#"BR:done@4|ok:1-4|keep:4="100 upstream: \"10.0.0.5:8080\"""#
        );
    }

    #[tokio::test]
    async fn exec_wrapper_preserves_batch_safety_and_output() {
        let runner = LocalShellRunner;
        let classifier = SafetyClassifier::new();
        let exec = BatchExecutor::new(&runner, &classifier);
        for blocked in ["exec R2 echo review", "exec R0 unknown-command"] {
            let program = parse_batch(&format!(
                "B:max=2,t=5s\n1 exec R0 printf fixture @keep\n2 {blocked}\nR",
            ))
            .unwrap();
            let output = exec.execute(&program).await.unwrap();
            assert_eq!(output.steps_executed, 1);
            assert_eq!(output.keeps[0].raw_output, "fixture");
            assert_eq!(output.blocked_step.unwrap().risk, RiskLevel::R2);
        }
    }

    #[tokio::test]
    async fn batch_without_any_keep_auto_keeps_unreferenced_outputs() {
        let runner = LocalShellRunner;
        let classifier = SafetyClassifier::new();
        let exec = BatchExecutor::new(&runner, &classifier);

        // 1. Two unreferenced steps with no @keep -> auto-keeps both outputs.
        let prog_both = parse_batch("B:max=2,t=5s\n1 echo alpha\n2 echo beta\nR").unwrap();
        let out_both = exec.execute(&prog_both).await.unwrap();
        assert_eq!(out_both.keeps.len(), 2);
        assert_eq!(out_both.keeps[0].step, 1);
        assert_eq!(out_both.keeps[0].raw_output, "alpha");
        assert_eq!(out_both.keeps[1].step, 2);
        assert_eq!(out_both.keeps[1].raw_output, "beta");

        // 2. Step 2 references @1 and no @keep -> auto-keeps only step 2.
        let prog_ref = parse_batch("B:max=2,t=5s\n1 echo alpha\n2 cat @1\nR").unwrap();
        let out_ref = exec.execute(&prog_ref).await.unwrap();
        assert_eq!(out_ref.keeps.len(), 1);
        assert_eq!(out_ref.keeps[0].step, 2);
        assert_eq!(out_ref.keeps[0].raw_output, "alpha");

        // 3. Explicit @keep on step 1 -> keeps ONLY step 1.
        let prog_explicit = parse_batch("B:max=2,t=5s\n1 echo alpha @keep\n2 echo beta\nR").unwrap();
        let out_explicit = exec.execute(&prog_explicit).await.unwrap();
        assert_eq!(out_explicit.keeps.len(), 1);
        assert_eq!(out_explicit.keeps[0].step, 1);
        assert_eq!(out_explicit.keeps[0].raw_output, "alpha");
    }

    #[tokio::test]
    async fn local_runner_substitutes_at_ref_files() {
        let dir = tempfile::tempdir().unwrap();
        let log_file = dir.path().join("sample.log");
        std::fs::write(&log_file, "alpha\nneedle_one\nbeta\nneedle_two\n").unwrap();

        let dsl = format!(
            "B:max=4,t=10s\n1 cat {}\n2 grep -c needle @1 ?eq(0)>R:none\n3 grep needle @1 @keep\nR",
            log_file.display()
        );
        let prog = parse_batch(&dsl).unwrap();
        let runner = LocalShellRunner;
        let classifier = SafetyClassifier::new();
        let exec = BatchExecutor::new(&runner, &classifier);
        let out = exec.execute(&prog).await.unwrap();
        assert_eq!(out.reason, ReturnReason::Done);
        assert_eq!(out.steps_executed, 3);
        assert_eq!(out.keeps[0].raw_output, "needle_one\nneedle_two");
    }
}
