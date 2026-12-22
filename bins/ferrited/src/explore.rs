//! Ephemeral read-only exploration subagent keeping noisy search traces out of the main context.
use std::path::{Path, PathBuf};
use std::time::Duration;

use fe_code::symbols::read_code_with_inline_limit;
use fe_code::{find_in_workspace_scoped, outline_dir, FileVersionTable};
use fe_ctx::ContextManager;
use fe_dsl::PrimitiveCall;
use fe_io::HandlePool;
use fe_proto::{RiskLevel, StepOutcome, Target};
use fe_sandbox::PathGuard;
use fe_wal::WalRecord;

use crate::{
    execute_local_shell, fold_state_if_needed, format_step_event, ingest_output, observe,
    parse_runtime_actions, probe, AppContext,
};

const MAX_PARENT_TURNS: u32 = 64;
const EXPLORE_INLINE_LIMIT: usize = 4096;
const EXPLORE_EVENT_FOLD_TOKENS: usize = 6000;
const EXPLORE_DEFAULT_TURNS: u8 = 8;
const EXPLORE_MAX_TURNS: u8 = 10;
const EXPLORE_REJECT_MSG: &str = "E:EXPLORE_READONLY Only read-only inspection tools (read, find, outline, mem_read, probe, R0 exec) and done are allowed inside explore.";

struct TempPoolDir {
    path: PathBuf,
}

impl TempPoolDir {
    fn create(base: &Path, task_id: &str, step_seq: u32) -> Result<Self, String> {
        let path = base.join(format!("explore-{task_id}-{step_seq}"));
        if path.exists() {
            let _ = std::fs::remove_dir_all(&path);
        }
        std::fs::create_dir_all(&path).map_err(|e| format!("E:IO:{e}"))?;
        Ok(Self { path })
    }
}

impl Drop for TempPoolDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn compact_goal_preview(goal: &str) -> String {
    let single = goal.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in single.chars().take(120) {
        out.push(ch);
    }
    out
}

pub(crate) async fn execute_explore_for_task(
    app: &AppContext,
    task_id: &str,
    goal: String,
    path: Option<String>,
    max_turns: Option<u8>,
) {
    let (parent_step_seq, ws, data_dir, cmd_timeout_secs, classifier) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let parent_step_seq = task.allocate_step_seq();
        let scope_desc = path
            .as_deref()
            .map(|p| format!(" path={p}"))
            .unwrap_or_default();
        let goal_preview = compact_goal_preview(&goal);
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq: parent_step_seq,
            target: Target::Local,
            cmd: format!("explore{scope_desc} {goal_preview}"),
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{parent_step_seq}:explore"),
        });
        (
            parent_step_seq,
            st.workspace.clone(),
            st.data_dir.clone(),
            st.cmd_timeout_secs,
            st.classifier.clone(),
        )
    };

    let turn_budget = max_turns
        .unwrap_or(EXPLORE_DEFAULT_TURNS)
        .clamp(1, EXPLORE_MAX_TURNS);
    let scoped_goal = match path.as_deref() {
        Some(scope) => format!("Scope: {scope}\nGoal: {goal}"),
        None => goal.clone(),
    };

    let pool_dir = match TempPoolDir::create(&data_dir, task_id, parent_step_seq) {
        Ok(d) => d,
        Err(err) => {
            finish_parent_explore(app, task_id, parent_step_seq, Some(1), err, StepOutcome::Error)
                .await;
            return;
        }
    };
    let mut sub_pool = match HandlePool::open(&pool_dir.path) {
        Ok(p) => p,
        Err(e) => {
            finish_parent_explore(
                app,
                task_id,
                parent_step_seq,
                Some(1),
                format!("E:IO:{e}"),
                StepOutcome::Error,
            )
            .await;
            return;
        }
    };

    let mut sub_ctx = ContextManager::new(fe_llm::explore_system_prefix(), &scoped_goal);
    let mut sub_vt = FileVersionTable::new();
    let mut final_summary: Option<String> = None;
    let mut last_obs = String::new();
    let mut consecutive_parse_errors = 0u32;
    let mut last_err: Option<String> = None;

    for sub_idx in 0..turn_budget {
        let can_continue = {
            let st = app.state.lock().await;
            st.tasks
                .get(task_id)
                .is_some_and(|t| t.turns < MAX_PARENT_TURNS)
        };
        if !can_continue {
            last_err = Some("parent turn budget exhausted during explore".into());
            break;
        }

        if sub_idx + 1 == turn_budget {
            sub_ctx.append_event(
                "N:Final exploration turn. Call done(summary=...) now with exact file paths, line numbers, key verbatim snippets, and concise findings."
                    .to_string(),
            );
        }

        let sections = sub_ctx.render_sections();
        let prompt_hash = sections.prompt_hash();
        let reply = match app.explore_llm.complete(&sections).await {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(e.to_string());
                break;
            }
        };

        let turn = {
            let mut guard = app.state.lock().await;
            let st = &mut *guard;
            let Some(task) = st.tasks.get_mut(task_id) else {
                return;
            };
            task.turns += 1;
            let turn = task.turns;
            let _ = st.wal.append(WalRecord::LlmRequest {
                task_id: task_id.to_string(),
                turn,
                prompt_hash,
                input_tokens: reply.input_tokens,
                cached_tokens: reply.cached_tokens,
            });
            let _ = st.wal.append(WalRecord::LlmResponse {
                task_id: task_id.to_string(),
                turn,
                response_text: reply.text.clone(),
                output_tokens: reply.output_tokens,
            });
            turn
        };

        sub_ctx.append_event(format!("A:{turn}:{}", reply.text.trim()));

        let calls = match parse_runtime_actions(&reply.text, app.allow_dsml, app.native_tools) {
            Ok(c) => {
                consecutive_parse_errors = 0;
                c
            }
            Err(e) => {
                consecutive_parse_errors += 1;
                let msg = e.to_string();
                let line = if msg.starts_with("E:OUTPUT_LIMIT") {
                    msg
                } else {
                    format!("E:PARSE_TOOL:{msg}")
                };
                last_obs = line.clone();
                sub_ctx.append_event(line);
                if sub_ctx.maybe_fold(EXPLORE_EVENT_FOLD_TOKENS).is_some() {
                    sub_vt.clear_sent_ranges();
                    sub_vt.retain_ranges_from_events(sub_ctx.events());
                }
                if consecutive_parse_errors >= 3 {
                    last_err = Some(format!("explore stopped after repeated parse errors: {e}"));
                    break;
                }
                continue;
            }
        };

        if let [PrimitiveCall::Done { summary }] = calls.as_slice() {
            final_summary = Some(summary.clone());
            break;
        }

        let is_parallel = calls.len() > 1;
        for call in calls {
            let (cmd_desc, rc, raw_out, outcome, inline_limit) = match call {
                PrimitiveCall::Outline {
                    path: p,
                    depth,
                } => {
                    let desc = format!("outline {p}");
                    match outline_dir(&ws, &p, depth, &mut sub_vt) {
                        Ok(out) => (desc, Some(0), out, StepOutcome::Ok, 4096),
                        Err(e) => (desc, Some(1), e.to_string(), StepOutcome::Error, 4096),
                    }
                }
                PrimitiveCall::ReadCode {
                    path: p,
                    sym,
                    range,
                } => {
                    let desc = PrimitiveCall::ReadCode {
                        path: p.clone(),
                        sym: sym.clone(),
                        range,
                    }
                    .to_dsl();
                    match read_code_with_inline_limit(
                        &ws,
                        &p,
                        sym.as_deref(),
                        range,
                        &mut sub_vt,
                        8192,
                    ) {
                        Ok(out) => (desc, Some(0), out, StepOutcome::Ok, 8192),
                        Err(e) => (desc, Some(1), e.to_string(), StepOutcome::Error, 8192),
                    }
                }
                PrimitiveCall::FindCode {
                    pattern,
                    kind,
                    path: call_path,
                } => {
                    let eff_path = call_path.or_else(|| path.clone());
                    let desc = PrimitiveCall::FindCode {
                        pattern: pattern.clone(),
                        kind: kind.clone(),
                        path: eff_path.clone(),
                    }
                    .to_dsl();
                    match find_in_workspace_scoped(&ws, &pattern, &kind, eff_path.as_deref()) {
                        Ok(out) => (desc, Some(0), out, StepOutcome::Ok, 4096),
                        Err(e) => (desc, Some(1), e.to_string(), StepOutcome::Error, 4096),
                    }
                }
                PrimitiveCall::MemRead { handle, query } => {
                    let desc = PrimitiveCall::MemRead {
                        handle: handle.clone(),
                        query: query.clone(),
                    }
                    .to_dsl();
                    match sub_pool.mem_read(&handle, &query) {
                        Ok(out) => (desc, Some(0), out, StepOutcome::Ok, 4096),
                        Err(e) => (
                            desc,
                            Some(1),
                            format!("E:MEM_READ:{e}"),
                            StepOutcome::Error,
                            4096,
                        ),
                    }
                }
                PrimitiveCall::Probe { script, timeout_s } if !is_parallel => {
                    let desc = format!("probe python3 ({}B)", script.len());
                    let max_secs = cmd_timeout_secs.max(1);
                    let secs = timeout_s
                        .unwrap_or_else(|| max_secs.min(30))
                        .clamp(1, max_secs);
                    let (rc, out, outcome) =
                        probe::run_readonly_python_probe(&ws, &script, Duration::from_secs(secs))
                            .await;
                    (desc, rc, out, outcome, 4096)
                }
                PrimitiveCall::Exec {
                    target: Target::Local,
                    cmd,
                    risk,
                } if !is_parallel => {
                    let classified = classifier.classify(&cmd);
                    if risk != RiskLevel::R0 || classified != RiskLevel::R0 {
                        (
                            format!("explore-rejected-exec {cmd}"),
                            Some(1),
                            EXPLORE_REJECT_MSG.to_string(),
                            StepOutcome::Error,
                            4096,
                        )
                    } else if let Err(err) = PathGuard::default().check_command(&cmd) {
                        (
                            format!("explore-denied-exec {cmd}"),
                            Some(1),
                            err.to_string(),
                            StepOutcome::Error,
                            4096,
                        )
                    } else {
                        let dispatch = observe::Dispatch {
                            declared: Some(risk),
                            classified: Some(classified),
                            effective: RiskLevel::R0,
                            policy: "explore_readonly",
                            grace: 0,
                        };
                        let (rc, out, outcome) =
                            execute_local_shell(&ws, &cmd, cmd_timeout_secs, dispatch).await;
                        (cmd, rc, out, outcome, 4096)
                    }
                }
                _ => (
                    "explore-rejected".to_string(),
                    Some(1),
                    EXPLORE_REJECT_MSG.to_string(),
                    StepOutcome::Error,
                    4096,
                ),
            };

            let (handle_opt, compact) = if raw_out.len() > inline_limit {
                ingest_output(&mut sub_pool, &raw_out)
            } else {
                (None, raw_out)
            };

            let sub_step_seq = {
                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                let Some(task) = st.tasks.get_mut(task_id) else {
                    return;
                };
                let seq = task.allocate_step_seq();
                let _ = st.wal.append(WalRecord::StepBegin {
                    task_id: task_id.to_string(),
                    step_seq: seq,
                    target: Target::Local,
                    cmd: cmd_desc,
                    risk: RiskLevel::R0,
                    idem_key: format!("{task_id}:{seq}:explore-sub"),
                });
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.to_string(),
                    step_seq: seq,
                    rc,
                    handle: handle_opt.clone(),
                    digest: compact.clone(),
                    outcome,
                });
                seq
            };

            let ev = format_step_event(
                sub_step_seq,
                outcome,
                rc,
                handle_opt.as_deref(),
                &compact,
            );
            last_obs = compact;
            sub_ctx.set_current_files(sub_vt.summary_entries());
            sub_ctx.append_event(ev);
        }

        if sub_ctx.maybe_fold(EXPLORE_EVENT_FOLD_TOKENS).is_some() {
            sub_vt.clear_sent_ranges();
            sub_vt.retain_ranges_from_events(sub_ctx.events());
        }
    }

    let (report, rc, outcome) = match final_summary {
        Some(summary) => (summary, Some(0), StepOutcome::Ok),
        None => {
            let files = sub_vt.summary_entries();
            let files_str = if files.is_empty() {
                "none".to_string()
            } else {
                files.join(", ")
            };
            let tail: String = last_obs.chars().take(1200).collect();
            let err_note = last_err
                .as_deref()
                .map(|e| format!(" Reason: {e}."))
                .unwrap_or_default();
            let msg = if tail.is_empty() {
                format!(
                    "Explore turn limit reached before done.{err_note} Files inspected: {files_str}"
                )
            } else {
                format!(
                    "Explore turn limit reached before done.{err_note} Files inspected: {files_str}\nLast observation:\n{tail}"
                )
            };
            (msg, Some(0), StepOutcome::Ok)
        }
    };

    finish_parent_explore(app, task_id, parent_step_seq, rc, report, outcome).await;
}

async fn finish_parent_explore(
    app: &AppContext,
    task_id: &str,
    parent_step_seq: u32,
    rc: Option<i32>,
    raw_report: String,
    outcome: StepOutcome,
) {
    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let (handle, digest) = if raw_report.len() > EXPLORE_INLINE_LIMIT {
        ingest_output(&mut st.pool, &raw_report)
    } else {
        (None, raw_report)
    };
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq: parent_step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            parent_step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
    }
    fold_state_if_needed(st, task_id);
}
