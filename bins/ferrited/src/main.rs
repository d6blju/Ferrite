#[cfg(test)]
mod read_delivery_tests;
mod deepseek_dsml;
mod python_check;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use fe_code::symbols::{prepare_read_code, resolve_workspace_path, LangKind, ReadReceipt};
use fe_code::{
    apply_patch, detect_check_command, find_in_workspace, outline_dir, parse_check_output,
    EditBlock, FileVersionTable,
};
use fe_browser::BrowserSession;
use fe_ctx::{default_system_prefix, ContextManager};
use fe_devices::{
    format_probe_card, probe_device, ConnMethod, CredentialVault, DeviceEntry, DeviceOs,
    DeviceRegistry, SecretCredential,
};
use fe_dsl::{
    parse_batch_return, parse_primitive, BatchProgram, KeepValue, PrimitiveCall, ReturnReason,
};
use fe_exec::{
    finalize_batch_return, BatchExecutor, BoxFuture, LocalShellRunner, PlaybookStore,
    SafetyClassifier, StepRunOutput, StepRunner,
};
use fe_io::{HandlePool, IngestResult};
use fe_llm::{AnthropicClient, LlmClient, MockClient, OpenAiClient};
use fe_proto::{
    decode_frame, encode_frame, DaemonRequest, DaemonResponse, RiskLevel, StepOutcome, Target,
    TaskStatus, TimelineEvent, PROTOCOL_VERSION,
};
use fe_sandbox::{apply_daemon_self_limit, PathGuard, WorkLayer, DAEMON_DEFAULT_MEM_BYTES};
use fe_ssh::{SshError, SshPool};
use fe_task::TaskState;
use fe_wal::{IncompleteStep, RecoveryAction, WalEntry, WalLog, WalRecord};
use fe_win::{
    default_windows_dialog_tree, sanitize_pwsh_output, wrap_pwsh_command, UiaSession, WinError,
    WinRmClient,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;
use tokio::sync::Mutex;

#[derive(Debug, Clone, ValueEnum)]
enum LlmBackend {
    Mock,
    Anthropic,
    Openai,
    Deepseek,
}

#[derive(Debug, Parser)]
#[command(name = "ferrited", about = "Ferrite runtime daemon")]
struct Cli {
    #[arg(long, default_value = "/tmp/ferrite.sock")]
    socket: PathBuf,

    #[arg(long, default_value = "/tmp/ferrite-data")]
    data_dir: PathBuf,

    #[arg(long, value_enum, default_value_t = LlmBackend::Mock)]
    llm: LlmBackend,

    #[arg(long)]
    mock_script: Option<PathBuf>,

    #[arg(long)]
    model: Option<String>,

    #[arg(long)]
    base_url: Option<String>,

    #[arg(long, default_value_t = 6000)]
    max_event_tokens: usize,

    #[arg(long, default_value_t = 60)]
    cmd_timeout_secs: u64,

    #[arg(long, value_parser = clap::value_parser!(u32).range(2..))]
    repeat_limit: Option<u32>,

    #[arg(long, default_value = ".")]
    workspace: PathBuf,
}

struct RuntimeState {
    data_dir: PathBuf,
    wal: WalLog,
    pool: HandlePool,
    tasks: HashMap<String, TaskState>,
    contexts: HashMap<String, ContextManager>,
    classifier: SafetyClassifier,
    playbooks: PlaybookStore,
    devices: DeviceRegistry,
    ssh_pool: SshPool,
    winrm: WinRmClient,
    work_layers: HashMap<String, WorkLayer>,
    uia_sessions: HashMap<String, UiaSession>,
    workspace: PathBuf,
    file_versions: HashMap<String, FileVersionTable>,
    next_task_num: u64,
    max_event_tokens: usize,
    cmd_timeout_secs: u64,
}

#[derive(Clone)]
struct AppContext {
    state: Arc<Mutex<RuntimeState>>,
    llm: Arc<dyn LlmClient>,
    repeat_limit: Option<u32>,
    allow_dsml: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("ferrited fatal error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let _daemon_cg = apply_daemon_self_limit(DAEMON_DEFAULT_MEM_BYTES);

    std::fs::create_dir_all(&cli.data_dir)?;
    let wal_path = cli.data_dir.join("ferrite.wal");
    let handles_dir = cli.data_dir.join("handles");
    let playbooks_path = cli.data_dir.join("playbooks.json");
    let global_devices = cli.data_dir.join("devices.toml");
    let project_devices = cli.workspace.join(".ferrite/devices.toml");
    let ssh_mux_dir = cli.data_dir.join("ssh-mux");

    let mut wal = WalLog::open(&wal_path)?;
    let pool = HandlePool::open(&handles_dir)?;
    let playbooks = PlaybookStore::open(&playbooks_path)?;
    let devices = DeviceRegistry::load(&global_devices, Some(&project_devices))?;
    let ssh_pool = SshPool::new(&ssh_mux_dir)?;
    let winrm = WinRmClient::new();
    let classifier = SafetyClassifier::new();
    let (entries, replay_stats) = wal.replay()?;

    if replay_stats.truncated_tail_bytes > 0 {
        eprintln!(
            "ferrited: truncated {} tail bytes during WAL recovery",
            replay_stats.truncated_tail_bytes
        );
    }

    let (tasks, contexts, next_task_num, total_completed_turns, unstarted_turns) =
        recover_all_tasks(&entries);

    let llm: Arc<dyn LlmClient> = build_llm_client(&cli, total_completed_turns)?;

    let to_resume: Vec<(String, Option<u32>)> = tasks
        .iter()
        .filter(|(_, t)| t.status == TaskStatus::Running)
        .map(|(id, _t)| {
            let unstarted = unstarted_turns.get(id).copied();
            (id.clone(), unstarted)
        })
        .collect();

    let dev_summary = devices.summary_lines();
    let mut contexts = contexts;
    for ctx in contexts.values_mut() {
        ctx.checkpoint_mut().devices = dev_summary.clone();
    }

    let state = Arc::new(Mutex::new(RuntimeState {
        data_dir: cli.data_dir.clone(),
        wal,
        pool,
        tasks,
        contexts,
        classifier,
        playbooks,
        devices,
        ssh_pool,
        winrm,
        work_layers: HashMap::new(),
        uia_sessions: HashMap::new(),
        workspace: cli.workspace.clone(),
        file_versions: HashMap::new(),
        next_task_num,
        max_event_tokens: cli.max_event_tokens,
        cmd_timeout_secs: cli.cmd_timeout_secs,
    }));

    let app = AppContext {
        state,
        llm,
        repeat_limit: cli.repeat_limit,
        allow_dsml: matches!(cli.llm, LlmBackend::Deepseek),
    };

    for (task_id, unstarted_turn) in to_resume {
        eprintln!("ferrited: resuming recovered task {task_id}");
        let app_clone = app.clone();
        tokio::spawn(async move {
            drive_task(app_clone, task_id, unstarted_turn).await;
        });
    }

    if cli.socket.exists() {
        let _ = std::fs::remove_file(&cli.socket);
    }
    if let Some(parent) = cli.socket.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let listener = UnixListener::bind(&cli.socket)?;
    eprintln!(
        "ferrited listening on {} (pid={})",
        cli.socket.display(),
        std::process::id()
    );

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let app_clone = app.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(app_clone, stream).await {
                                eprintln!("ferrited client error: {e}");
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("ferrited accept error: {e}");
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                eprintln!("ferrited shutting down on SIGINT");
                break;
            }
        }
    }

    let mut st = app.state.lock().await;
    let _ = st.wal.sync();
    Ok(())
}

fn build_llm_client(
    cli: &Cli,
    completed_turns: usize,
) -> Result<Arc<dyn LlmClient>, Box<dyn std::error::Error>> {
    match cli.llm {
        LlmBackend::Mock => {
            let mock = if let Some(path) = &cli.mock_script {
                MockClient::from_file(path)?
            } else {
                MockClient::from_replies(vec![
                    "exec R0 uname -a".to_string(),
                    "done local probe completed".to_string(),
                ])
            };
            mock.skip_completed_turns(completed_turns);
            Ok(Arc::new(mock))
        }
        LlmBackend::Anthropic => {
            let api_key = std::env::var("ANTHROPIC_API_KEY")
                .map_err(|_| "ANTHROPIC_API_KEY env var is required")?;
            let model = cli
                .model
                .clone()
                .unwrap_or_else(|| "claude-sonnet-4-5".to_string());
            let mut client = AnthropicClient::new(api_key, model);
            if let Some(url) = &cli.base_url {
                client = client.with_base_url(url);
            }
            Ok(Arc::new(client))
        }
        LlmBackend::Openai => {
            let api_key = std::env::var("OPENAI_API_KEY")
                .map_err(|_| "OPENAI_API_KEY env var is required")?;
            let model = cli.model.clone().unwrap_or_else(|| "gpt-4o".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            Ok(Arc::new(OpenAiClient::new(api_key, model, base_url)))
        }
        LlmBackend::Deepseek => {
            let api_key = std::env::var("DEEPSEEK_API_KEY")
                .or_else(|_| std::env::var("OPENAI_API_KEY"))
                .map_err(|_| "DEEPSEEK_API_KEY or OPENAI_API_KEY env var is required")?;
            let model = cli
                .model
                .clone()
                .unwrap_or_else(|| "deepseek-chat".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.deepseek.com/v1".to_string());
            Ok(Arc::new(OpenAiClient::new(api_key, model, base_url)))
        }
    }
}

fn recover_all_tasks(
    entries: &[WalEntry],
) -> (
    HashMap<String, TaskState>,
    HashMap<String, ContextManager>,
    u64,
    usize,
    HashMap<String, u32>,
) {
    let mut task_ids = BTreeSet::new();
    let mut max_num = 0u64;
    let mut total_completed_turns = 0usize;
    let mut last_event_per_task: HashMap<String, &WalRecord> = HashMap::new();

    for e in entries {
        match &e.record {
            WalRecord::TaskCreated { task_id, .. } => {
                task_ids.insert(task_id.clone());
                if let Some(n) = task_id.strip_prefix("t-").and_then(|s| s.parse::<u64>().ok()) {
                    max_num = max_num.max(n);
                }
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            WalRecord::LlmResponse { task_id, .. } => {
                total_completed_turns += 1;
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            WalRecord::StepBegin { task_id, .. }
            | WalRecord::StepEnd { task_id, .. }
            | WalRecord::TaskFinished { task_id, .. } => {
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            _ => {}
        }
    }

    let mut tasks = HashMap::new();
    let mut contexts = HashMap::new();
    let mut unstarted_turns = HashMap::new();

    for tid in task_ids {
        if let Some(state) = TaskState::recover_from_wal(entries, &tid) {
            if let Some(WalRecord::LlmResponse { turn, .. }) = last_event_per_task.get(&tid) {
                unstarted_turns.insert(tid.clone(), *turn);
            }
            let ctx = ContextManager::rebuild_from_wal(default_system_prefix(), entries, &tid);
            tasks.insert(tid.clone(), state);
            contexts.insert(tid, ctx);
        }
    }

    (
        tasks,
        contexts,
        max_num + 1,
        total_completed_turns,
        unstarted_turns,
    )
}

async fn handle_client(
    app: AppContext,
    mut stream: UnixStream,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);

        while buf.len() >= 4 {
            let expected_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if buf.len() < 4 + expected_len {
                break;
            }
            let (req, used): (DaemonRequest, usize) = decode_frame(&buf)?;
            buf.drain(..used);

            let resp = process_request(&app, req).await;
            let frame = encode_frame(&resp)?;
            stream.write_all(&frame).await?;
        }
    }
    Ok(())
}

async fn process_request(app: &AppContext, req: DaemonRequest) -> DaemonResponse {
    match req {
        DaemonRequest::Ping => DaemonResponse::Pong {
            version: PROTOCOL_VERSION,
            pid: std::process::id(),
        },
        DaemonRequest::SubmitTask { goal, persist } => {
            let task_id = {
                let mut st = app.state.lock().await;
                let task_id = format!("t-{}", st.next_task_num);
                st.next_task_num += 1;

                if let Err(e) = st.wal.append(WalRecord::TaskCreated {
                    task_id: task_id.clone(),
                    goal: goal.clone(),
                }) {
                    return DaemonResponse::Error {
                        code: "E:WAL".into(),
                        message: e.to_string(),
                    };
                }

                let mut task = TaskState::new(&task_id, &goal);
                let _ = task.transition(TaskStatus::Running);
                let mut ctx = ContextManager::new(default_system_prefix(), &goal);
                let _ = st.devices.reload();
                ctx.checkpoint_mut().devices = st.devices.summary_lines();
                if let Ok(wl) = WorkLayer::prepare(&st.data_dir, &task_id, persist) {
                    st.work_layers.insert(task_id.clone(), wl);
                }
                st.tasks.insert(task_id.clone(), task);
                st.contexts.insert(task_id.clone(), ctx);
                task_id
            };

            let app_clone = app.clone();
            let tid_clone = task_id.clone();
            tokio::spawn(async move {
                drive_task(app_clone, tid_clone, None).await;
            });

            DaemonResponse::TaskSubmitted { task_id }
        }
        DaemonRequest::GetStatus { task_id } => {
            let st = app.state.lock().await;
            match st.tasks.get(&task_id) {
                Some(t) => DaemonResponse::TaskState {
                    task_id: t.task_id.clone(),
                    status: t.status,
                    turns: t.turns,
                    steps: t.next_step_seq.saturating_sub(1),
                    summary: t.summary.clone(),
                },
                None => DaemonResponse::Error {
                    code: "E:NOT_FOUND".into(),
                    message: format!("task {task_id} not found"),
                },
            }
        }
        DaemonRequest::GetTimeline { task_id } => {
            let mut st = app.state.lock().await;
            let Ok((entries, _)) = st.wal.replay() else {
                return DaemonResponse::Error {
                    code: "E:WAL".into(),
                    message: "failed to replay WAL".into(),
                };
            };
            let events = build_timeline(&entries, &task_id);
            DaemonResponse::Timeline { task_id, events }
        }
        DaemonRequest::ApproveStep {
            task_id,
            step_seq,
            approved,
            approver,
        } => {
            let should_resume = {
                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                if !st.tasks.contains_key(&task_id) {
                    return DaemonResponse::Error {
                        code: "E:NOT_FOUND".into(),
                        message: format!("task {task_id} not found"),
                    };
                }
                let _ = st.wal.append(WalRecord::ApprovalState {
                    task_id: task_id.clone(),
                    step_seq,
                    approved,
                    approver: approver.clone(),
                });

                if !approved {
                    if let Some(task) = st.tasks.get_mut(&task_id) {
                        let _ = task.transition(TaskStatus::Failed);
                        task.summary = Some(format!("rejected by {approver}"));
                    }
                    let _ = st.wal.append(WalRecord::TaskFinished {
                        task_id: task_id.clone(),
                        status: TaskStatus::Failed,
                        summary: format!("rejected by {approver}"),
                    });
                    let _ = st.wal.sync();
                    false
                } else {
                    let entries = st.wal.replay().map(|(e, _)| e).unwrap_or_default();
                    let pending_step = entries.iter().rev().find_map(|e| match &e.record {
                        WalRecord::StepBegin {
                            task_id: tid,
                            step_seq: seq,
                            target,
                            cmd,
                            risk,
                            idem_key,
                        } if tid == &task_id && *seq == step_seq => Some(IncompleteStep {
                            step_seq: *seq,
                            target: target.clone(),
                            cmd: cmd.clone(),
                            risk: *risk,
                            idem_key: idem_key.clone(),
                            action: RecoveryAction::Retry,
                        }),
                        _ => None,
                    });
                    if let Some(task) = st.tasks.get_mut(&task_id) {
                        let _ = task.transition(TaskStatus::Running);
                        if let Some(ps) = pending_step {
                            task.pending_recovery.push(ps);
                        }
                    }
                    true
                }
            };

            if should_resume {
                let app_clone = app.clone();
                let tid_clone = task_id.clone();
                tokio::spawn(async move {
                    drive_task(app_clone, tid_clone, None).await;
                });
            }

            DaemonResponse::ApprovalRecorded {
                task_id,
                step_seq,
                approved,
            }
        }
    }
}

fn build_timeline(entries: &[WalEntry], task_id: &str) -> Vec<TimelineEvent> {
    let mut out = Vec::new();
    for e in entries {
        let item = match &e.record {
            WalRecord::TaskCreated { task_id: tid, goal } if tid == task_id => {
                Some(("TaskCreated", format!("goal={goal}")))
            }
            WalRecord::LlmRequest {
                task_id: tid,
                turn,
                input_tokens,
                cached_tokens,
                ..
            } if tid == task_id => Some((
                "LlmRequest",
                format!("turn={turn} in={input_tokens} cached={cached_tokens}"),
            )),
            WalRecord::LlmResponse {
                task_id: tid,
                turn,
                response_text,
                output_tokens,
            } if tid == task_id => Some((
                "LlmResponse",
                format!("turn={turn} out={output_tokens} text={response_text}"),
            )),
            WalRecord::StepBegin {
                task_id: tid,
                step_seq,
                risk,
                cmd,
                ..
            } if tid == task_id => Some(("StepBegin", format!("seq={step_seq} risk={risk} cmd={cmd}"))),
            WalRecord::StepEnd {
                task_id: tid,
                step_seq,
                rc,
                handle,
                outcome,
                digest,
            } if tid == task_id => Some((
                "StepEnd",
                format!(
                    "seq={step_seq} outcome={outcome} rc={:?} handle={:?} digest={digest}",
                    rc, handle
                ),
            )),
            WalRecord::Checkpoint {
                task_id: tid,
                up_to_seq,
                ..
            } if tid == task_id => Some(("Checkpoint", format!("up_to_seq={up_to_seq}"))),
            WalRecord::TaskFinished {
                task_id: tid,
                status,
                summary,
            } if tid == task_id => Some(("TaskFinished", format!("status={status} {summary}"))),
            WalRecord::BatchExecuted {
                task_id: tid,
                step_seq,
                steps_planned,
                steps_executed,
                hit_rate_pct,
                return_line,
                blocked_risk,
            } if tid == task_id => Some((
                "BatchExecuted",
                format!(
                    "seq={step_seq} executed={steps_executed}/{steps_planned} hit_rate={hit_rate_pct}% blocked={blocked_risk:?} {return_line}"
                ),
            )),
            WalRecord::ApprovalState {
                task_id: tid,
                step_seq,
                approved,
                approver,
            } if tid == task_id => Some((
                "ApprovalState",
                format!("seq={step_seq} approved={approved} approver={approver}"),
            )),
            _ => None,
        };
        if let Some((kind, detail)) = item {
            out.push(TimelineEvent {
                seq: e.seq,
                ts_ms: e.ts_ms,
                kind: kind.to_string(),
                detail,
            });
        }
    }
    out
}

async fn drive_task(app: AppContext, task_id: String, mut pending_cached_turn: Option<u32>) {
    // 1. Handle any incomplete steps left in WAL before entering the LLM turn loop.
    let recovery_steps = {
        let mut st = app.state.lock().await;
        let Some(task) = st.tasks.get_mut(&task_id) else {
            return;
        };
        if task.status == TaskStatus::Poisoned {
            let err = task
                .last_error
                .clone()
                .unwrap_or_else(|| "E:POISON".to_string());
            let _ = st.wal.append(WalRecord::TaskFinished {
                task_id: task_id.clone(),
                status: TaskStatus::Poisoned,
                summary: err,
            });
            return;
        }
        std::mem::take(&mut task.pending_recovery)
    };

    for inc in recovery_steps {
        match inc.action {
            RecoveryAction::Retry => {
                let cmd_timeout = { app.state.lock().await.cmd_timeout_secs };
                let (rc, raw_out, outcome) = execute_local_shell(&inc.cmd, cmd_timeout).await;
                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                let (handle, digest) = ingest_output(&mut st.pool, &raw_out);
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.clone(),
                    step_seq: inc.step_seq,
                    rc,
                    handle: handle.clone(),
                    digest: digest.clone(),
                    outcome,
                });
                let max_tok = st.max_event_tokens;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(inc.step_seq, outcome, rc, handle.as_deref(), &digest));
                    fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                }
            }
            RecoveryAction::ProbeUncertain => {
                let probe_detail = match &inc.target {
                    Target::Device(alias) => {
                        let (devices_snap, addr_opt) = {
                            let mut st = app.state.lock().await;
                            let _ = st.devices.reload();
                            let addr = st.devices.resolve(alias).map(|(_, e)| e.addr.clone());
                            (st.devices.clone(), addr)
                        };
                        let probe_addr = addr_opt.unwrap_or_else(|| alias.clone());
                        let report =
                            probe_device(&probe_addr, &devices_snap, Duration::from_millis(800))
                                .await;
                        format!(
                            "E:UNCERTAIN (R2 step state unknown after crash; probed {} ports={:?})",
                            report.addr, report.open_ports
                        )
                    }
                    Target::Local => {
                        "E:UNCERTAIN (R2 step state unknown after crash)".to_string()
                    }
                };

                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.clone(),
                    step_seq: inc.step_seq,
                    rc: None,
                    handle: None,
                    digest: probe_detail.clone(),
                    outcome: StepOutcome::Uncertain,
                });
                let max_tok = st.max_event_tokens;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(
                        inc.step_seq,
                        StepOutcome::Uncertain,
                        None,
                        None,
                        &probe_detail,
                    ));
                    fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                }
            }
            RecoveryAction::SuspendForApproval => {
                let mut st = app.state.lock().await;
                if let Some(task) = st.tasks.get_mut(&task_id) {
                    let _ = task.transition(TaskStatus::WaitingApproval);
                    task.summary = Some(format!("awaiting approval for R3 step {}", inc.step_seq));
                }
                return;
            }
        }
    }

    // 2. Main loop: reuse unexecuted cached turn if crashed between LlmResponse and StepBegin,
    //    otherwise invoke LLM.
    let mut consecutive_parse_errors = 0u32;
    for _ in 0..64 {
        let (turn, response_text) = if let Some(cached_turn) = pending_cached_turn.take() {
            let st = app.state.lock().await;
            let Some(task) = st.tasks.get(&task_id) else {
                return;
            };
            if let Some(txt) = task.cached_responses.get(&cached_turn) {
                (cached_turn, txt.clone())
            } else {
                drop(st);
                match invoke_llm_turn(&app, &task_id).await {
                    Ok(v) => v,
                    Err(e) => {
                        fail_task(&app, &task_id, e).await;
                        return;
                    }
                }
            }
        } else {
            match invoke_llm_turn(&app, &task_id).await {
                Ok(v) => v,
                Err(e) => {
                    fail_task(&app, &task_id, e).await;
                    return;
                }
            }
        };

        let call = match parse_model_action(&response_text, app.allow_dsml) {
            Ok(c) => {
                consecutive_parse_errors = 0;
                c
            }
            Err(e) => {
                consecutive_parse_errors += 1;
                {
                    let mut guard = app.state.lock().await;
                    let st = &mut *guard;
                    let max_tok = st.max_event_tokens;
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        ctx.append_event(format!("E:PARSE_DSL:{e}"));
                        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                    }
                }
                if consecutive_parse_errors > 3 {
                    fail_task(&app, &task_id, format!("turn {turn} invalid DSL: {e}")).await;
                    return;
                }
                continue;
            }
        };

        if let Some(limit) = app.repeat_limit {
            let repeated = if matches!(&call, PrimitiveCall::Done { .. }) {
                false
            } else {
                let st = app.state.lock().await;
                st.tasks.get(&task_id).is_some_and(|task| {
                    reached_repeat_limit(&task.cached_responses, turn, &call, limit, app.allow_dsml)
                })
            };
            if repeated {
                fail_task(
                    &app,
                    &task_id,
                    format!("E:REPEATED_ACTION stopped before consecutive occurrence {limit}"),
                )
                .await;
                return;
            }
        }

        // Keep repeat counting independent of which paths currently exist.
        let call = {
            let st = app.state.lock().await;
            versioned_source_inspection(&st.workspace, st.cmd_timeout_secs, &call).unwrap_or(call)
        };
        match call {
            PrimitiveCall::Batch(prog) => {
                execute_batch_for_task(&app, &task_id, prog).await;
            }
            PrimitiveCall::RunPlaybook { name, target } => {
                let maybe_prog = {
                    let st = app.state.lock().await;
                    st.playbooks.get(&name).cloned()
                };
                if let Some(mut prog) = maybe_prog {
                    if let Some(t) = target {
                        for step in &mut prog.steps {
                            step.target = Some(t.clone());
                        }
                    }
                    execute_batch_for_task(&app, &task_id, prog).await;
                } else {
                    let mut guard = app.state.lock().await;
                    let st = &mut *guard;
                    let max_tok = st.max_event_tokens;
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        ctx.append_event(format!("E:PLAYBOOK_NOT_FOUND:{name}"));
                        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                    }
                }
            }
            PrimitiveCall::Outline { path, depth } => {
                execute_code_sync(
                    &app,
                    &task_id,
                    RiskLevel::R0,
                    format!("outline {path}"),
                    2048,
                    |ws, vt, _pool| outline_dir(ws, &path, depth, vt).map(|text| (text, None)),
                )
                .await;
            }
            PrimitiveCall::ReadCode { path, sym, range } => {
                let desc = PrimitiveCall::ReadCode {
                    path: path.clone(),
                    sym: sym.clone(),
                    range,
                }
                .to_dsl();
                execute_code_sync(
                    &app,
                    &task_id,
                    RiskLevel::R0,
                    desc,
                    8192,
                    |ws, vt, _pool| {
                        prepare_read_code(ws, &path, sym.as_deref(), range, vt)
                    },
                )
                .await;
            }
            PrimitiveCall::FindCode { pattern, kind } => {
                execute_code_sync(
                    &app,
                    &task_id,
                    RiskLevel::R0,
                    format!("find {pattern} kind={kind}"),
                    2048,
                    |ws, _vt, _pool| find_in_workspace(ws, &pattern, &kind).map(|text| (text, None)),
                )
                .await;
            }
            PrimitiveCall::PatchCode {
                path,
                base,
                search,
                replace,
                check,
                check_cmd,
            } => {
                execute_patch_for_task(
                    &app,
                    &task_id,
                    path,
                    base,
                    search,
                    replace,
                    check.as_deref(),
                    check_cmd.as_deref(),
                )
                .await;
            }
            PrimitiveCall::CheckCode { kind, cmd } => {
                execute_check_for_task(&app, &task_id, &kind, cmd.as_deref()).await;
            }
            PrimitiveCall::Browse {
                action,
                target,
                value,
            } => {
                execute_browse_for_task(&app, &task_id, &action, &target, value.as_deref()).await;
            }
            PrimitiveCall::Gui {
                device,
                action,
                target,
                value,
            } => {
                execute_gui_for_task(&app, &task_id, &device, &action, &target, value.as_deref())
                    .await;
            }
            PrimitiveCall::Done { summary } => {
                let mut st = app.state.lock().await;
                if let Some(wl) = st.work_layers.remove(&task_id) {
                    let _ = wl.cleanup();
                }
                if let Some(task) = st.tasks.get_mut(&task_id) {
                    let _ = task.transition(TaskStatus::Completed);
                    task.summary = Some(summary.clone());
                }
                let _ = st.wal.append(WalRecord::TaskFinished {
                    task_id: task_id.clone(),
                    status: TaskStatus::Completed,
                    summary,
                });
                let _ = st.wal.sync();
                return;
            }
            PrimitiveCall::MemRead { handle, query } => {
                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                let step_seq = {
                    let Some(task) = st.tasks.get_mut(&task_id) else {
                        return;
                    };
                    task.allocate_step_seq()
                };
                let cmd_desc = PrimitiveCall::MemRead {
                    handle: handle.clone(),
                    query: query.clone(),
                }
                .to_dsl();
                let _ = st.wal.append(WalRecord::StepBegin {
                    task_id: task_id.clone(),
                    step_seq,
                    target: Target::Local,
                    cmd: cmd_desc.clone(),
                    risk: RiskLevel::R0,
                    idem_key: format!("{task_id}:{step_seq}"),
                });

                let (rc, digest, outcome) = match st.pool.mem_read(&handle, &query) {
                    Ok(text) => (Some(0), text, StepOutcome::Ok),
                    Err(e) => (Some(1), format!("E:MEM_READ:{e}"), StepOutcome::Error),
                };

                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.clone(),
                    step_seq,
                    rc,
                    handle: Some(handle),
                    digest: digest.clone(),
                    outcome,
                });

                let max_tok = st.max_event_tokens;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
                    fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                }
            }
            PrimitiveCall::Exec { target, cmd, risk } => {
                if risk == RiskLevel::R3 {
                    let mut st = app.state.lock().await;
                    let step_seq = {
                        let Some(task) = st.tasks.get_mut(&task_id) else {
                            return;
                        };
                        let seq = task.allocate_step_seq();
                        let _ = task.transition(TaskStatus::WaitingApproval);
                        task.summary = Some(format!("awaiting approval for R3 step {seq}: {cmd}"));
                        seq
                    };
                    let _ = st.wal.append(WalRecord::StepBegin {
                        task_id: task_id.clone(),
                        step_seq,
                        target,
                        cmd,
                        risk,
                        idem_key: format!("{task_id}:{step_seq}"),
                    });
                    return;
                }

                let (step_seq, cmd_timeout) = {
                    let mut st = app.state.lock().await;
                    let step_seq = {
                        let Some(task) = st.tasks.get_mut(&task_id) else {
                            return;
                        };
                        task.allocate_step_seq()
                    };
                    let _ = st.wal.append(WalRecord::StepBegin {
                        task_id: task_id.clone(),
                        step_seq,
                        target: target.clone(),
                        cmd: cmd.clone(),
                        risk,
                        idem_key: format!("{task_id}:{step_seq}"),
                    });
                    (step_seq, st.cmd_timeout_secs)
                };

                let (rc, raw_out, outcome, suspend_summary) = match target {
                    Target::Local => {
                        let (rc, out, outcome) = execute_local_shell(&cmd, cmd_timeout).await;
                        (rc, out, outcome, None)
                    }
                    Target::Device(alias) => {
                        execute_remote_step(&app, &alias, &cmd, risk, false).await
                    }
                };

                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                let (handle, digest) = ingest_output(&mut st.pool, &raw_out);
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.clone(),
                    step_seq,
                    rc,
                    handle: handle.clone(),
                    digest: digest.clone(),
                    outcome,
                });
                if let Some(summary) = suspend_summary {
                    if let Some(task) = st.tasks.get_mut(&task_id) {
                        let _ = task.transition(TaskStatus::WaitingApproval);
                        task.summary = Some(summary);
                    }
                    return;
                }
                if outcome == StepOutcome::Oom {
                    let poisoned_err = st
                        .tasks
                        .get_mut(&task_id)
                        .and_then(|task| task.record_crash_or_oom(&cmd, step_seq).err());
                    if let Some(err) = poisoned_err {
                        let code = err.to_string();
                        if let Some(task) = st.tasks.get_mut(&task_id) {
                            task.summary = Some(code.clone());
                        }
                        let _ = st.wal.append(WalRecord::TaskFinished {
                            task_id: task_id.clone(),
                            status: TaskStatus::Poisoned,
                            summary: code,
                        });
                        let _ = st.wal.sync();
                        return;
                    }
                }
                let max_tok = st.max_event_tokens;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(
                        step_seq,
                        outcome,
                        rc,
                        handle.as_deref(),
                        &digest,
                    ));
                    fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(&task_id), &task_id, max_tok);
                }
            }
        }
    }

    fail_task(&app, &task_id, "exceeded max 64 turns".to_string()).await;
}

fn reached_repeat_limit(
    cached_responses: &HashMap<u32, String>,
    turn: u32,
    action: &PrimitiveCall,
    limit: u32,
    allow_dsml: bool,
) -> bool {
    if turn < limit {
        return false;
    }
    (1..limit).all(|offset| {
        cached_responses
            .get(&(turn - offset))
            .and_then(|reply| parse_model_action(reply, allow_dsml).ok())
            .as_ref()
            == Some(action)
    })
}

async fn invoke_llm_turn(app: &AppContext, task_id: &str) -> Result<(u32, String), String> {
    let (turn, sections, prompt_hash) = {
        let mut st = app.state.lock().await;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return Err("task missing".into());
        };
        task.turns += 1;
        let turn = task.turns;
        let Some(ctx) = st.contexts.get(task_id) else {
            return Err("context missing".into());
        };
        let mut sections = ctx.render_sections();
        canonicalize_model_history(&mut sections.events, app.allow_dsml);
        render_inline_batch_source(&mut sections.events);
        let prompt_hash = sections.prompt_hash();
        (turn, sections, prompt_hash)
    };

    let reply = app
        .llm
        .complete(&sections)
        .await
        .map_err(|e| e.to_string())?;

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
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

    if let Some(task) = st.tasks.get_mut(task_id) {
        task.completed_turns.insert(turn);
        task.cached_responses.insert(turn, reply.text.clone());
    }
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format!("A:{turn}:{}", reply.text.trim()));
    }

    Ok((turn, reply.text))
}

async fn fail_task(app: &AppContext, task_id: &str, reason: String) {
    let mut st = app.state.lock().await;
    if let Some(task) = st.tasks.get_mut(task_id) {
        let _ = task.transition(TaskStatus::Failed);
        task.summary = Some(reason.clone());
    }
    let _ = st.wal.append(WalRecord::TaskFinished {
        task_id: task_id.to_string(),
        status: TaskStatus::Failed,
        summary: reason,
    });
    let _ = st.wal.sync();
}

async fn execute_local_shell(cmd: &str, timeout_secs: u64) -> (Option<i32>, String, StepOutcome) {
    if let Err(err) = PathGuard::default().check_command(cmd) {
        return (Some(1), err.to_string(), StepOutcome::Error);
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
        Err(e) => return (None, format!("spawn failed: {e}"), StepOutcome::Error),
    };

    match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let rc = output.status.code();
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            let err = String::from_utf8_lossy(&output.stderr);
            if !err.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err);
            }
            let outcome = if rc == Some(0) {
                StepOutcome::Ok
            } else if rc == Some(137) {
                StepOutcome::Oom
            } else {
                StepOutcome::Error
            };
            (rc, combined, outcome)
        }
        Ok(Err(e)) => (None, format!("wait failed: {e}"), StepOutcome::Error),
        Err(_) => (None, "E:TIMEOUT".to_string(), StepOutcome::Timeout),
    }
}

fn ingest_output(pool: &mut HandlePool, raw: &str) -> (Option<String>, String) {
    match pool.ingest(raw) {
        Ok(IngestResult::Inline(text)) => (None, text),
        Ok(IngestResult::Paged(preview)) => (Some(preview.handle.clone()), preview.format_compact()),
        Err(e) => (None, format!("E:IO:{e}")),
    }
}

fn format_step_event(
    step_seq: u32,
    outcome: StepOutcome,
    rc: Option<i32>,
    handle: Option<&str>,
    digest: &str,
) -> String {
    let h = handle.map(|id| format!(" {id}")).unwrap_or_default();
    let rc_s = rc
        .map(|c| format!("rc={c}"))
        .unwrap_or_else(|| "rc=-".to_string());
    let out_s = match outcome {
        StepOutcome::Ok => "ok".to_string(),
        other => other.to_string(),
    };
    format!("O:{step_seq}:{out_s}({rc_s}){h} {digest}")
}

fn fold_if_needed(
    wal: &mut WalLog,
    ctx: &mut ContextManager,
    versions: Option<&mut FileVersionTable>,
    task_id: &str,
    max_tokens: usize,
) {
    if let Some(ckpt) = ctx.maybe_fold(max_tokens) {
        if let Some(vt) = versions {
            vt.clear_sent_ranges();
        }
        let up_to_seq = wal.last_seq();
        let _ = wal.append(WalRecord::Checkpoint {
            task_id: task_id.to_string(),
            up_to_seq,
            snapshot: ckpt.serialize_json(),
        });
    }
}

async fn execute_batch_for_task(app: &AppContext, task_id: &str, prog: BatchProgram) {
    let (step_seq, classifier) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: prog.to_dsl(),
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{step_seq}"),
        });
        (step_seq, st.classifier.clone())
    };

    let runner = WorkspaceStepRunner {
        app: app.clone(),
        task_id: task_id.to_string(),
        fallback: LocalShellRunner,
        pending: std::sync::Mutex::new(HashMap::new()),
    };
    let exec = BatchExecutor::new(&runner, &classifier);
    let exec_out = match exec.execute(&prog).await {
        Ok(o) => o,
        Err(e) => {
            let mut guard = app.state.lock().await;
            let st = &mut *guard;
            let digest = format!("E:BATCH:{e}");
            let _ = st.wal.append(WalRecord::StepEnd {
                task_id: task_id.to_string(),
                step_seq,
                rc: Some(1),
                handle: None,
                digest: digest.clone(),
                outcome: StepOutcome::Error,
            });
            let max_tok = st.max_event_tokens;
            if let Some(ctx) = st.contexts.get_mut(task_id) {
                ctx.append_event(format_step_event(
                    step_seq,
                    StepOutcome::Error,
                    Some(1),
                    None,
                    &digest,
                ));
                fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
            }
            return;
        }
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let (br, return_line) = match finalize_batch_return(&exec_out, &mut st.pool) {
        Ok(v) => v,
        Err(e) => {
            let digest = format!("E:IO:{e}");
            let _ = st.wal.append(WalRecord::StepEnd {
                task_id: task_id.to_string(),
                step_seq,
                rc: Some(1),
                handle: None,
                digest: digest.clone(),
                outcome: StepOutcome::Error,
            });
            return;
        }
    };

    // Only retained, exact inline source was delivered. A handle, a derived shell
    // result, a skipped step or an unkept read must not silence the next read.
    if let Some(vt) = st.file_versions.get_mut(task_id) {
        let mut pending = runner.pending.into_inner().expect("batch receipt lock");
        for entry in &br.keep {
            if let KeepValue::Inline(text) = &entry.value {
                if let Some(receipt) = pending.remove(text) {
                    receipt.delivered(vt);
                }
            }
        }
        let files = vt.summary_entries();
        if let Some(ctx) = st.contexts.get_mut(task_id) {
            ctx.set_current_files(files);
        }
    }

    let blocked_risk = exec_out.blocked_step.as_ref().map(|b| b.risk);
    let outcome = match (blocked_risk, &exec_out.reason) {
        (Some(_), _) | (_, ReturnReason::Err) => StepOutcome::Error,
        (_, ReturnReason::Timeout) => StepOutcome::Timeout,
        _ => StepOutcome::Ok,
    };

    let _ = st.wal.append(WalRecord::BatchExecuted {
        task_id: task_id.to_string(),
        step_seq,
        steps_planned: exec_out.steps_planned,
        steps_executed: exec_out.steps_executed,
        hit_rate_pct: exec_out.hit_rate_pct,
        return_line: return_line.clone(),
        blocked_risk,
    });
    let digest = if exec_out
        .blocked_step
        .as_ref()
        .is_some_and(|step| python_check::is_python_step(&step.cmd))
    {
        format!("{return_line}\nRun Python verification as a standalone check test cmd=python3 ..., outside the batch.")
    } else {
        return_line
    };
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc: Some(if outcome == StepOutcome::Ok { 0 } else { 1 }),
        handle: None,
        digest: digest.clone(),
        outcome,
    });

    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            Some(if outcome == StepOutcome::Ok { 0 } else { 1 }),
            None,
            &digest,
        ));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}

async fn execute_code_sync<F>(
    app: &AppContext,
    task_id: &str,
    risk: RiskLevel,
    cmd_desc: String,
    inline_limit: usize,
    op: F,
) where
    F: FnOnce(&std::path::Path, &mut FileVersionTable, &mut HandlePool) -> Result<(String, Option<ReadReceipt>), fe_code::CodeError>,
{
    let mut guard = app.state.lock().await;
    run_code_sync_step(&mut guard, task_id, risk, cmd_desc, inline_limit, op);
}

fn run_code_sync_step<F>(
    st: &mut RuntimeState,
    task_id: &str,
    risk: RiskLevel,
    cmd_desc: String,
    inline_limit: usize,
    op: F,
) where
    F: FnOnce(&std::path::Path, &mut FileVersionTable, &mut HandlePool) -> Result<(String, Option<ReadReceipt>), fe_code::CodeError>,
{
    let Some(task) = st.tasks.get_mut(task_id) else {
        return;
    };
    let step_seq = task.allocate_step_seq();
    let _ = st.wal.append(WalRecord::StepBegin {
        task_id: task_id.to_string(),
        step_seq,
        target: Target::Local,
        cmd: cmd_desc,
        risk,
        idem_key: format!("{task_id}:{step_seq}"),
    });

    let ws = st.workspace.clone();
    let vt = st
        .file_versions
        .entry(task_id.to_string())
        .or_insert_with(FileVersionTable::new);
    let res = op(&ws, vt, &mut st.pool);
    let (rc, digest, outcome, handle) = match res {
        Ok((text, receipt)) if text.len() <= inline_limit => {
            if let Some(receipt) = receipt {
                receipt.delivered(vt);
            }
            (Some(0), text, StepOutcome::Ok, None)
        }
        Ok((text, receipt)) => match st.pool.ingest(&text) {
            Ok(IngestResult::Inline(compact)) => {
                if compact == text {
                    if let Some(receipt) = receipt {
                        receipt.delivered(vt);
                    }
                }
                (Some(0), compact, StepOutcome::Ok, None)
            }
            Ok(IngestResult::Paged(preview)) => {
                (Some(0), preview.format_compact(), StepOutcome::Ok, Some(preview.handle))
            }
            Err(err) => (Some(1), format!("E:IO:{err}"), StepOutcome::Error, None),
        },
        Err(err) => (Some(1), err.to_string(), StepOutcome::Error, None),
    };
    let files_summary = vt.summary_entries();

    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });

    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.set_current_files(files_summary);
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}

async fn execute_check_for_task(
    app: &AppContext,
    task_id: &str,
    kind: &str,
    cmd_override: Option<&str>,
) {
    let (step_seq, ws, resolved_cmd, timeout_secs) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let ws = st.workspace.clone();
        let cmd = match cmd_override {
            Some(c) if !c.trim().is_empty() => Ok(c.to_string()),
            _ => detect_check_command(&ws, kind),
        };
        let cmd_str = match cmd {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                let _ = st.wal.append(WalRecord::StepBegin {
                    task_id: task_id.to_string(),
                    step_seq,
                    target: Target::Local,
                    cmd: format!("check {kind}"),
                    risk: RiskLevel::R0,
                    idem_key: format!("{task_id}:{step_seq}"),
                });
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.to_string(),
                    step_seq,
                    rc: Some(1),
                    handle: None,
                    digest: msg.clone(),
                    outcome: StepOutcome::Error,
                });
                let max_tok = st.max_event_tokens;
                if let Some(ctx) = st.contexts.get_mut(task_id) {
                    ctx.append_event(format_step_event(
                        step_seq,
                        StepOutcome::Error,
                        Some(1),
                        None,
                        &msg,
                    ));
                    fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
                }
                return;
            }
        };

        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: format!("check {kind}: {cmd_str}"),
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{step_seq}"),
        });
        (step_seq, ws, cmd_str, st.cmd_timeout_secs)
    };

    let (passed, combined, timed_out) = match resolved_cmd
        .contains('\n')
        .then(|| PathGuard::default().check_command(&resolved_cmd))
    {
        Some(Err(err)) => (false, err.to_string(), false),
        _ => run_shell_in_dir(&ws, &resolved_cmd, timeout_secs).await,
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;

    let (rc, digest, handle, outcome) = if timed_out {
        (None, "E:TIMEOUT".to_string(), None, StepOutcome::Timeout)
    } else {
        match parse_check_output(&combined, passed, &mut st.pool) {
            Ok(parsed) => (
                Some(if parsed.passed { 0 } else { 1 }),
                parsed.compact_text,
                parsed.handle,
                if parsed.passed {
                    StepOutcome::Ok
                } else {
                    StepOutcome::Error
                },
            ),
            Err(e) => (Some(1), e.to_string(), None, StepOutcome::Error),
        }
    };

    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}

struct WorkspaceStepRunner {
    app: AppContext,
    task_id: String,
    fallback: LocalShellRunner,
    // Bounded by one inline return per distinct actual batch read. Use the exact
    // content as the key: an output modified by sanitization is not full source.
    pending: std::sync::Mutex<HashMap<String, ReadReceipt>>,
}

impl StepRunner for WorkspaceStepRunner {
    fn run<'a>(
        &'a self,
        target: Option<&'a str>,
        cmd: &'a str,
        timeout: Duration,
    ) -> BoxFuture<'a, StepRunOutput> {
        Box::pin(async move {
            if let Some(alias) = target {
                let (rc, output, _outcome, _suspend) =
                    execute_remote_step(&self.app, alias, cmd, RiskLevel::R0, true).await;
                return StepRunOutput {
                    rc,
                    output,
                    timed_out: false,
                };
            }

            if target.is_none()
                && (cmd.starts_with("outline ")
                    || cmd.starts_with("read ")
                    || (cmd.starts_with("find ") && cmd.contains("kind=")))
            {
                if let Ok(call) = parse_primitive(cmd) {
                    let mut guard = self.app.state.lock().await;
                    let st = &mut *guard;
                    let ws = st.workspace.clone();
                    let vt = st
                        .file_versions
                        .entry(self.task_id.clone())
                        .or_insert_with(FileVersionTable::new);

                    let res = match call {
                        PrimitiveCall::Outline { path, depth } => outline_dir(&ws, &path, depth, vt),
                        PrimitiveCall::ReadCode { path, sym, range } => {
                            prepare_read_code(&ws, &path, sym.as_deref(), range, vt)
                                .map(|(text, receipt)| {
                                    if text.len() <= fe_io::pool::INLINE_THRESHOLD_BYTES {
                                        if let Some(receipt) = receipt {
                                            self.pending.lock().expect("batch receipt lock")
                                                .insert(text.clone(), receipt);
                                        }
                                    }
                                    text
                                })
                        }
                        PrimitiveCall::FindCode { pattern, kind } => {
                            find_in_workspace(&ws, &pattern, &kind)
                        }
                        _ => unreachable!(),
                    };
                    let files_summary = vt.summary_entries();
                    if let Some(ctx) = st.contexts.get_mut(&self.task_id) {
                        ctx.set_current_files(files_summary);
                    }
                    return match res {
                        Ok(output) => StepRunOutput {
                            rc: Some(0),
                            output,
                            timed_out: false,
                        },
                        Err(err) => StepRunOutput {
                            rc: Some(1),
                            output: err.to_string(),
                            timed_out: false,
                        },
                    };
                }
            }

            if let Err(err) = PathGuard::default().check_command(cmd) {
                return StepRunOutput {
                    rc: Some(1),
                    output: err.to_string(),
                    timed_out: false,
                };
            }

            self.fallback.run(target, cmd, timeout).await
        })
    }
}

async fn execute_patch_for_task(
    app: &AppContext,
    task_id: &str,
    path: String,
    base: u32,
    search: String,
    replace: String,
    check_kind: Option<&str>,
    check_cmd: Option<&str>,
) {
    let (step_seq, ws, timeout_secs, patch_res, resolved_check_cmd) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: format!("patch {path} base=v{base}"),
            risk: RiskLevel::R1,
            idem_key: format!("{task_id}:{step_seq}"),
        });

        let ws = st.workspace.clone();
        let timeout_secs = st.cmd_timeout_secs;
        let vt = st
            .file_versions
            .entry(task_id.to_string())
            .or_insert_with(FileVersionTable::new);

        let patch_res = apply_patch(&ws, &path, base, &[EditBlock { search, replace }], vt);
        let files_summary = vt.summary_entries();

        if patch_res.is_ok() {
            if let Some(rec) = vt.get(&path) {
                let _ = st.wal.append(WalRecord::FileVersion {
                    task_id: task_id.to_string(),
                    path: rec.path.clone(),
                    hash: rec.hash.clone(),
                    version: rec.version,
                    sent_ranges: rec.sent_ranges.clone(),
                });
            }
        }
        if let Some(ctx) = st.contexts.get_mut(task_id) {
            ctx.set_current_files(files_summary);
        }

        let resolved_check_cmd = if patch_res.is_ok() {
            match check_kind {
                Some(k) => match check_cmd {
                    Some(c) if !c.trim().is_empty() => Some(Ok(c.to_string())),
                    _ => Some(detect_check_command(&ws, k)),
                },
                None => None,
            }
        } else {
            None
        };

        (step_seq, ws, timeout_secs, patch_res, resolved_check_cmd)
    };

    let (rc, digest, handle, outcome) = match patch_res {
        Err(err) => (Some(1), err.to_string(), None, StepOutcome::Error),
        Ok(patch_msg) => match resolved_check_cmd {
            None => (Some(0), patch_msg, None, StepOutcome::Ok),
            Some(Err(e)) => (
                Some(1),
                format!("{patch_msg} | {e}"),
                None,
                StepOutcome::Error,
            ),
            Some(Ok(cmd_str)) => {
                let (passed, combined, timed_out) =
                    run_shell_in_dir(&ws, &cmd_str, timeout_secs).await;
                let mut guard = app.state.lock().await;
                let st = &mut *guard;
                if timed_out {
                    (
                        None,
                        format!("{patch_msg} | E:TIMEOUT"),
                        None,
                        StepOutcome::Timeout,
                    )
                } else {
                    match parse_check_output(&combined, passed, &mut st.pool) {
                        Ok(parsed) => {
                            let mut digest = format!("{patch_msg} | {}", parsed.compact_text);
                            let (rc, outcome) = if parsed.passed {
                                (0, StepOutcome::Ok)
                            } else {
                                digest.push_str("\nPatch saved before verification. Prior reads of unchanged files remain valid.");
                                (1, StepOutcome::Error)
                            };
                            (Some(rc), digest, parsed.handle, outcome)
                        }
                        Err(e) => (
                            Some(1),
                            format!("{patch_msg} | {e}"),
                            None,
                            StepOutcome::Error,
                        ),
                    }
                }
            }
        },
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}

async fn run_shell_in_dir(
    dir: &std::path::Path,
    cmd: &str,
    timeout_secs: u64,
) -> (bool, String, bool) {
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .env("PAGER", "cat")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    match command.spawn() {
        Ok(child) => match tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(out)) => {
                let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                let err = String::from_utf8_lossy(&out.stderr);
                if !err.is_empty() {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str(&err);
                }
                (out.status.success(), text, false)
            }
            Ok(Err(e)) => (false, format!("wait failed: {e}"), false),
            Err(_) => (false, "E:TIMEOUT".to_string(), true),
        },
        Err(e) => (false, format!("spawn failed: {e}"), false),
    }
}

async fn execute_remote_step(
    app: &AppContext,
    alias: &str,
    cmd: &str,
    declared_risk: RiskLevel,
    in_batch: bool,
) -> (Option<i32>, String, StepOutcome, Option<String>) {
    let (devices_snap, resolved, cred, ssh_pool, winrm) = {
        let mut st = app.state.lock().await;
        let _ = st.devices.reload();
        let entry_opt: Option<DeviceEntry> =
            st.devices.resolve(alias).map(|(_, e)| e.clone());
        let cred_opt: Option<SecretCredential> = entry_opt
            .as_ref()
            .and_then(|e| e.cred.as_deref())
            .and_then(|cred_ref| {
                CredentialVault::open(&st.data_dir)
                    .ok()
                    .and_then(|v| v.get(cred_ref).cloned())
            });
        (
            st.devices.clone(),
            entry_opt,
            cred_opt,
            st.ssh_pool.clone(),
            st.winrm.clone(),
        )
    };

    let Some(entry) = resolved else {
        let addr = alias.trim_start_matches('@');
        let report = probe_device(addr, &devices_snap, Duration::from_millis(1200)).await;
        let card = format_probe_card(&report);
        return (Some(1), card.clone(), StepOutcome::Error, Some(card));
    };

    let effective_risk = declared_risk.max(entry.risk);
    if in_batch && effective_risk >= RiskLevel::R2 {
        return (
            Some(1),
            format!("E:DEVICE_RISK_{effective_risk} @{alias}"),
            StepOutcome::Error,
            None,
        );
    }
    if effective_risk >= RiskLevel::R3 {
        let msg = format!("awaiting approval for R3 command on @{alias}: {cmd}");
        return (Some(1), msg.clone(), StepOutcome::Error, Some(msg));
    }

    let is_windows = entry.os == DeviceOs::Windows || entry.shell == "pwsh";
    let mut last_err: Option<(String, StepOutcome)> = None;

    for method in &entry.method {
        match method {
            ConnMethod::Ssh => {
                let port = entry.port.unwrap_or(22);
                let run_cmd = if is_windows {
                    wrap_pwsh_command(cmd)
                } else {
                    cmd.to_string()
                };
                match ssh_pool
                    .run(
                        &entry.addr,
                        port,
                        &entry.user,
                        cred.as_ref(),
                        entry.jump.as_deref(),
                        &run_cmd,
                        !is_windows,
                    )
                    .await
                {
                    Ok(res) => {
                        let out = if is_windows {
                            sanitize_pwsh_output(&res.output)
                        } else {
                            res.output
                        };
                        let outcome = if res.rc == Some(0) {
                            StepOutcome::Ok
                        } else {
                            StepOutcome::Error
                        };
                        return (res.rc, out, outcome, None);
                    }
                    Err(ref e @ SshError::IdleTimeout { .. }) => {
                        last_err = Some((e.to_string(), StepOutcome::IdleTimeout));
                    }
                    Err(ref e @ SshError::ConnectTimeout { .. }) => {
                        last_err = Some((e.to_string(), StepOutcome::Timeout));
                    }
                    Err(e) => {
                        last_err = Some((e.to_string(), StepOutcome::Error));
                    }
                }
            }
            ConnMethod::WinRm => {
                let port = entry.port.unwrap_or(5985);
                let endpoint = format!("http://{}:{}/wsman", entry.addr, port);
                let run_cmd = if is_windows {
                    wrap_pwsh_command(cmd)
                } else {
                    cmd.to_string()
                };
                let pw = cred.as_ref().and_then(|c| c.password.as_deref());
                match winrm.execute(&endpoint, &entry.user, pw, &run_cmd).await {
                    Ok(res) => {
                        let out = if is_windows {
                            sanitize_pwsh_output(&res.output)
                        } else {
                            res.output
                        };
                        let outcome = if res.rc == Some(0) {
                            StepOutcome::Ok
                        } else {
                            StepOutcome::Error
                        };
                        return (res.rc, out, outcome, None);
                    }
                    Err(ref e @ WinError::IdleTimeout { .. }) => {
                        last_err = Some((e.to_string(), StepOutcome::IdleTimeout));
                    }
                    Err(ref e @ WinError::ConnectTimeout { .. }) => {
                        last_err = Some((e.to_string(), StepOutcome::Timeout));
                    }
                    Err(e) => {
                        last_err = Some((e.to_string(), StepOutcome::Error));
                    }
                }
            }
            ConnMethod::Rdp => {
                last_err = Some((
                    "E:RDP_UNSUPPORTED_BEFORE_P6".to_string(),
                    StepOutcome::Error,
                ));
            }
        }
    }

    let (msg, outcome) = last_err.unwrap_or_else(|| {
        (
            format!("no usable connection method for @{alias}"),
            StepOutcome::Error,
        )
    });
    (Some(1), msg, outcome, None)
}

async fn execute_browse_for_task(
    app: &AppContext,
    task_id: &str,
    action: &str,
    target: &str,
    value: Option<&str>,
) {
    let (step_seq, state_path) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: format!("browse {action} {target}"),
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{step_seq}"),
        });
        (step_seq, st.data_dir.join("browser_state.json"))
    };

    let res = match BrowserSession::open_store(&state_path) {
        Err(e) => Err(e.to_string()),
        Ok(mut sess) => match action {
            "open" => sess.open_url(target).await.map_err(|e| e.to_string()),
            "type" => sess
                .type_text(target, value.unwrap_or(""))
                .map_err(|e| e.to_string()),
            "select" => sess
                .select_option(target, value.unwrap_or(""))
                .map_err(|e| e.to_string()),
            "click" => sess.click(target).map_err(|e| e.to_string()),
            "dump" => Ok(sess.dump()),
            other => Err(format!("E:UNSUPPORTED_BROWSE_ACTION {other}")),
        },
    };

    let (rc, digest, outcome) = match res {
        Ok(text) => (Some(0), text, StepOutcome::Ok),
        Err(e) => (Some(1), e, StepOutcome::Error),
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: None,
        digest: digest.clone(),
        outcome,
    });
    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}

fn parse_model_action(raw: &str, allow_dsml: bool) -> Result<PrimitiveCall, fe_dsl::DslError> {
    let reply = normalize_llm_reply(raw);
    if is_tool_result_reply(&reply) {
        Err(fe_dsl::DslError::InvalidPrimitive(
            "tool-result blocks are observations. Return one bare DSL action using evidence already shown".into(),
        ))
    } else if allow_dsml && deepseek_dsml::is_envelope(&reply) {
        deepseek_dsml::parse(&reply)
    } else if let Some(check) = python_check::parse(&reply) {
        check
    } else if let Some(read) = parse_standalone_read_with_keep(&reply) {
        Ok(read)
    } else {
        let action = parse_primitive(&reply);
        if action.is_err()
            && reply.starts_with("B:")
            && reply.lines().any(|line| line.trim() == "<<<SEARCH")
            && reply.lines().skip(1).any(|line| {
                let mut words = line.split_whitespace();
                words.next().is_some_and(|num| num.parse::<u32>().is_ok())
                    && words.next() == Some("patch")
            })
        {
            return Err(fe_dsl::DslError::InvalidPrimitive(
                "Send one standalone patch outside B:. Wait for its result before sending the next patch. Attach verification to the final patch.".into(),
            ));
        }
        action
    }
}

fn source_path_lookup(call: &PrimitiveCall) -> Option<&str> {
    let path = match call {
        PrimitiveCall::FindCode { pattern, kind } if kind == "def" => pattern,
        PrimitiveCall::Exec {
            target: Target::Local,
            cmd,
            risk: RiskLevel::R0,
        } => {
            let mut words = cmd.split_ascii_whitespace();
            let (Some("find"), Some(path)) = (words.next(), words.next()) else {
                return None;
            };
            if !matches!(words.next(), None | Some("kind=def")) || words.next().is_some() {
                return None;
            }
            path
        }
        _ => return None,
    };
    is_literal_source_path(path).then_some(path)
}

fn is_literal_source_path(path: &str) -> bool {
    !path.starts_with(['-', '/'])
        && path.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
        && LangKind::from_path(Path::new(path)).is_some()
}

fn prefer_versioned_source_read(workspace: &Path, path: &str) -> Option<PrimitiveCall> {
    let (full, path) = resolve_workspace_path(workspace, path).ok()?;
    let resolved = full.canonicalize().ok()?;
    if !resolved.starts_with(workspace.canonicalize().ok()?) || !resolved.is_file() {
        return None;
    }
    Some(PrimitiveCall::ReadCode { path, sym: None, range: None })
}

fn versioned_source_inspection(
    workspace: &Path,
    timeout_secs: u64,
    call: &PrimitiveCall,
) -> Option<PrimitiveCall> {
    if let Some(path) = source_path_lookup(call) {
        return prefer_versioned_source_read(workspace, path);
    }
    let PrimitiveCall::Exec {
        target: Target::Local,
        cmd,
        risk: RiskLevel::R0,
    } = call else {
        return None;
    };

    // Only literal source reads, optionally preceded by a workspace listing.
    let (listing, cats) = match cmd.split_once("&&") {
        Some((head, tail)) if head.trim() == "ls -la" => (Some("ls -la"), tail),
        _ => (None, cmd.as_str()),
    };
    PathGuard::default().check_command(cmd).ok()?;
    let mut reads = Vec::new();
    for segment in cats.split("&&") {
        let mut words = segment.split_ascii_whitespace();
        if words.next()? != "cat" {
            return None;
        }
        let first = words.next()?;
        for path in std::iter::once(first).chain(words) {
            if !is_literal_source_path(path) {
                return None;
            }
            reads.push(prefer_versioned_source_read(workspace, path)?);
        }
    }
    if reads.len() == 1 && listing.is_none() {
        return reads.pop();
    }

    let step_count = reads.len() + listing.iter().count();
    let commands = listing
        .into_iter()
        .map(str::to_owned)
        .chain(reads.iter().map(PrimitiveCall::to_dsl));
    let mut batch = format!("B:max={step_count},t={timeout_secs}s\n");
    for (index, command) in commands.enumerate() {
        batch.push_str(&format!("{} {command} @keep\n", index + 1));
    }
    batch.push('R');
    parse_primitive(&batch).ok()
}

fn is_tool_result_reply(reply: &str) -> bool {
    reply.strip_prefix("<tool_result").is_some_and(|tail| {
        tail.starts_with('>') || tail.starts_with("/>") || tail.starts_with(char::is_whitespace)
    })
}

fn parse_standalone_read_with_keep(reply: &str) -> Option<PrimitiveCall> {
    if reply.contains(['\r', '\n']) {
        return None;
    }
    let (command, "@keep") = reply.rsplit_once(char::is_whitespace)? else {
        return None;
    };
    let command = command.trim_end();
    let ("read", _) = command.split_once(char::is_whitespace)? else {
        return None;
    };
    parse_primitive(command).ok()
}

fn canonicalize_model_history(events: &mut [String], allow_dsml: bool) {
    for event in events {
        let Some((turn, raw)) = event.strip_prefix("A:").and_then(|tail| tail.split_once(':')) else {
            continue;
        };
        let dsml = allow_dsml && raw.contains("｜｜DSML｜｜");
        if !dsml && !raw.contains('\n') && !is_tool_result_reply(raw) && !raw.ends_with("@keep") {
            continue;
        }
        let reply = normalize_llm_reply(raw);
        if is_tool_result_reply(&reply) {
            // Keep the raw reply in the WAL, but avoid replaying its payload as an action.
            *event = format!("A:{turn}:[Rejected tool-result markup]");
            continue;
        }
        let canonical = if dsml {
            deepseek_dsml::parse(&reply).ok()
        } else {
            parse_standalone_read_with_keep(&reply)
                .or_else(|| python_check::parse(&reply).and_then(Result::ok))
        };
        if let Some(call) = canonical {
            *event = format!("A:{turn}:{}", call.to_dsl());
        }
    }
}

fn render_inline_batch_source(events: &mut [String]) {
    for i in 1..events.len() {
        let (earlier, later) = events.split_at_mut(i);
        let action = &mut earlier[i - 1];
        let observation = &mut later[0];
        let Some((status, output)) = observation.split_once(' ') else {
            continue;
        };
        if !status.starts_with("O:")
            || !status.ends_with(":ok(rc=0)")
            || !output.starts_with("BR:done@")
        {
            continue;
        }
        let Some((turn, reply)) = action.strip_prefix("A:").and_then(|s| s.split_once(':')) else {
            continue;
        };
        let Ok(PrimitiveCall::Batch(program)) = parse_primitive(&normalize_llm_reply(reply)) else {
            continue;
        };
        let Ok(result) = parse_batch_return(output) else {
            continue;
        };
        if result.keep.is_empty() || result.keep.len() != program.steps.len() {
            continue;
        }
        let inline_reads = program.steps.iter().zip(&result.keep).all(|(step, entry)| {
            step.num == entry.step
                && step.target.is_none()
                && step.guards.is_empty()
                && matches!(parse_primitive(&step.command), Ok(PrimitiveCall::ReadCode { .. }))
                && matches!(&entry.value, KeepValue::Inline(text) if text.starts_with("F:")
                    && text.lines().next().is_some_and(|header| header.contains(" L"))
                    && text.lines().nth(1).is_some())
        });
        if inline_reads {
            let Some((summary, _)) = observation.split_once("|keep:") else {
                continue;
            };
            let mut rendered = format!("{summary}\nInline source ranges and versions:\n");
            for entry in &result.keep {
                if let KeepValue::Inline(text) = &entry.value {
                    rendered.push_str(text);
                    rendered.push_str("\n\n");
                }
            }
            rendered.push_str("The inline source above already contains the numbered lines for each shown version and interval.");
            // Keep the action role and turn position while removing the completed DSL from the model view.
            *action = format!(
                "A:{turn}:Versioned source reads completed ({}). The result contains the source lines and versions.",
                result.keep.len(),
            );
            *observation = rendered;
        }
    }
}

/// Strip outer whitespace and optional markdown code fences from an LLM reply.
fn normalize_llm_reply(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        let body = match after_open.find('\n') {
            Some(idx) => &after_open[idx + 1..],
            None => after_open,
        };
        let without_close = body.trim_end();
        let cleaned = without_close
            .strip_suffix("```")
            .unwrap_or(without_close)
            .trim();
        return cleaned.to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        canonicalize_model_history, default_system_prefix, fold_if_needed, normalize_llm_reply,
        parse_model_action, parse_primitive, prepare_read_code, reached_repeat_limit,
        render_inline_batch_source, run_code_sync_step, source_path_lookup, ContextManager,
        DeviceRegistry, FileVersionTable, HandlePool, HashMap, PlaybookStore, PrimitiveCall,
        RiskLevel, RuntimeState, SafetyClassifier, SshPool, TaskState, WalLog, WinRmClient,
    };

    use fe_code::read_code;

    #[test]
    fn invalid_batched_patch_reports_standalone_action() {
        let patch = "patch one.py base=v1\n<<<SEARCH\nold\n===REPLACE\nnew\n>>>END";
        let batch = format!("B:max=2,t=20s\n1 {patch}\n2 {patch}\nR");
        assert!(parse_primitive(&batch).is_err());
        let error = parse_model_action(&batch, true).unwrap_err().to_string();
        assert!(error.contains("Send one standalone patch outside B:"));
        assert_eq!(parse_model_action(patch, true), parse_primitive(patch));

        let shell_batch = "B:max=1,t=20s\n1 patch --version @keep\nR";
        assert_eq!(parse_model_action(shell_batch, true), parse_primitive(shell_batch));
    }

    #[test]
    fn completed_batch_reads_use_summary_and_inline_sources_in_model_history() {
        let action = "A:1:B:max=1,t=20s\n1 read module.py @keep\nR".to_string();
        let output = "O:1:ok(rc=0) BR:done@1|ok:1|keep:1=\"F:module.py#v1 L1-1\n1:s = \\\"a\\\"\"";
        let mut events = [action.clone(), output.to_string()];
        render_inline_batch_source(&mut events);
        assert_eq!(
            events[0],
            "A:1:Versioned source reads completed (1). The result contains the source lines and versions."
        );
        assert!(events[1].starts_with("O:1:ok(rc=0) BR:done@1|ok:1\n"));
        assert!(events[1].contains("F:module.py#v1 L1-1\n1:s = \"a\""));
        assert!(events[1].contains("already contains the numbered lines"));

        for output in [
            "O:1:ok(rc=0) BR:done@1|ok:1|keep:1=H:m1(2L)",
            "O:1:ok(rc=0) BR:done@1|ok:1|keep:1=\"=same F:module.py#v1 L1-1\"",
            "O:1:E:ERROR(rc=1) BR:err@1|ok:none|keep:none",
        ] {
            let mut events = [action.clone(), output.to_string()];
            render_inline_batch_source(&mut events);
            assert_eq!(events[0], action);
            assert_eq!(events[1], output);
        }

        let shell = "A:1:B:max=1,t=20s\n1 cat module.py @keep\nR";
        let mut events = [shell.to_string(), output.to_string()];
        render_inline_batch_source(&mut events);
        assert_eq!(events, [shell.to_string(), output.to_string()]);
    }

    #[test]
    fn source_read_preference_is_limited_to_literal_local_file_lookups() {
        for command in [
            "exec R0 find catalog.py kind=def",
            "exec R0 find catalog.py",
            "find catalog.py kind=def",
        ] {
            let call = parse_model_action(command, true).unwrap();
            assert_eq!(source_path_lookup(&call), Some("catalog.py"));
        }
        for command in [
            "exec R2 find catalog.py",
            "exec R0 @other find catalog.py",
            "exec R0 find . -name catalog.py",
            "exec R0 find catalog.py -delete",
            "exec R0 find *.py",
            "exec R0 find /etc/example.py",
            "find catalog.py kind=ref",
            "B:max=1,t=2s\n1 find catalog.py @keep\nR",
        ] {
            let call = parse_model_action(command, true).unwrap();
            assert_eq!(source_path_lookup(&call), None, "{command}");
        }
    }

    #[test]
    fn standalone_read_ignores_only_a_separate_trailing_keep() {
        for command in [
            "read config.py range=1-60",
            "read config.py sym=resolve",
            "read config.py",
        ] {
            let reply = format!("{command} @keep");
            let expected = parse_primitive(command).unwrap();
            assert_eq!(parse_model_action(&reply, true).unwrap(), expected);
            let mut history = [format!("A:1:{reply}")];
            canonicalize_model_history(&mut history, true);
            assert_eq!(history[0], format!("A:1:{command}"));
        }
        for command in ["read @keep", "read config.py@keep", "exec R0 echo @keep"] {
            assert_eq!(parse_model_action(command, true), parse_primitive(command));
        }
        assert!(parse_model_action("read config.py range=bad @keep", true).is_err());

        let batch = "B:max=2,t=10s\n1 read config.py range=1-60 @keep\n2 read other.py\nR";
        let action = parse_model_action(batch, true).unwrap();
        assert_eq!(action, parse_primitive(batch).unwrap());
        let PrimitiveCall::Batch(program) = action else {
            panic!("expected a batch");
        };
        assert!(program.steps[0].keep);
        assert!(!program.steps[1].keep);
    }

    #[test]
    fn tool_result_markup_is_never_an_action() {
        let result = "<tool_result>exec R0 python3 -m unittest discover</tool_result>";
        for raw in [result.to_string(), format!("```xml\n{result}\n```")] {
            assert!(parse_model_action(&raw, true)
                .unwrap_err()
                .to_string()
                .contains("tool-result blocks are observations"));
        }
        assert!(parse_model_action(
            "patch example.txt base=v1\n<<<SEARCH\n<tool_result>example</tool_result>\n===REPLACE\nlabel\n>>>END",
            true,
        )
        .is_ok());

        let evidence = format!("O:1:ok(rc=0) {result}");
        let mut events = [format!("A:2:{result}"), evidence.clone()];
        canonicalize_model_history(&mut events, true);
        assert_eq!(events[0], "A:2:[Rejected tool-result markup]");
        assert_eq!(events[1], evidence);
    }

    #[test]
    fn repeat_limit_uses_consecutive_parsed_actions() {
        let read = parse_primitive("exec R0 cat report.py").unwrap();
        let mut prior = HashMap::from([
            (1, "exec R0 cat report.py".to_string()),
            (2, "```dsl\nexec [R0] cat report.py\n```".to_string()),
        ]);
        assert!(!reached_repeat_limit(&prior, 2, &read, 3, false));
        assert!(reached_repeat_limit(&prior, 3, &read, 3, false));
        let dsml = concat!(
            "<｜｜DSML｜｜ calls><｜｜DSML｜｜ invoke name=\"exec\">",
            "<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">R0 cat report.py</｜｜DSML｜｜ parameter>",
            "</｜｜DSML｜｜ invoke></｜｜DSML｜｜ calls>",
        );
        assert_eq!(parse_model_action(dsml, true).unwrap(), read);
        assert!(parse_model_action(dsml, false).is_err());
        prior.insert(2, dsml.to_string());
        assert!(reached_repeat_limit(&prior, 3, &read, 3, true));
        assert!(!reached_repeat_limit(&prior, 3, &read, 3, false));
        prior.insert(2, "exec R0 ls".to_string());
        assert!(!reached_repeat_limit(&prior, 3, &read, 3, true));
        prior.insert(2, "not a primitive".to_string());
        assert!(!reached_repeat_limit(&prior, 3, &read, 3, true));
    }

    #[test]
    fn normalize_llm_reply_strips_optional_fences() {
        assert_eq!(normalize_llm_reply("  exec R0 ls -la \n"), "exec R0 ls -la");
        assert_eq!(
            normalize_llm_reply("```dsl\nB:max=4,t=10s\n1 ls\nR\n```"),
            "B:max=4,t=10s\n1 ls\nR"
        );
        assert_eq!(
            normalize_llm_reply("```\ndone finished checks\n```"),
            "done finished checks"
        );
    }

    #[test]
    fn fold_clears_sent_ranges_so_reread_returns_source_lines() {
        let dir = std::env::temp_dir().join(format!("fe-fold-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lib.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        let mut vt = FileVersionTable::new();
        let first = read_code(&dir, "lib.rs", None, Some((1, 2)), &mut vt).unwrap();
        assert!(first.contains("1:fn alpha()"));
        let repeat = read_code(&dir, "lib.rs", None, Some((1, 2)), &mut vt).unwrap();
        assert_eq!(repeat, "=same F:lib.rs#v1 L1-2");

        let mut wal = WalLog::open(&dir.join("test.wal")).unwrap();
        let mut ctx = ContextManager::new(default_system_prefix(), "test fold");
        ctx.set_current_files(vt.summary_entries());
        ctx.append_event(format!("O:1:ok(rc=0) {first}"));
        fold_if_needed(&mut wal, &mut ctx, Some(&mut vt), "t-1", 1);

        let after_fold = read_code(&dir, "lib.rs", None, Some((1, 2)), &mut vt).unwrap();
        assert!(after_fold.contains("F:lib.rs#v1 L1-2\n1:fn alpha()"));
        assert!(ctx
            .render_sections()
            .checkpoint
            .contains("lib.rs#v1@L1-2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paged_read_does_not_mark_sent_ranges_while_inline_read_dedups() {
        let dir = std::env::temp_dir().join(format!("fe-paged-read-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();

        // > 8192 bytes across 120 lines triggers handle paging on `read big.rs`.
        let big_body: String = (1..=120)
            .map(|i| format!("// line {i:03}: {}\n", "x".repeat(75)))
            .collect();
        std::fs::write(dir.join("big.rs"), &big_body).unwrap();
        std::fs::write(dir.join("small.rs"), "fn small() -> i32 {\n    42\n}\n").unwrap();

        let mut st = RuntimeState {
            data_dir: data_dir.clone(),
            wal: WalLog::open(&data_dir.join("wal.bin")).unwrap(),
            pool: HandlePool::open(&data_dir).unwrap(),
            tasks: HashMap::from([("t-1".into(), TaskState::new("t-1", "test"))]),
            contexts: HashMap::from([(
                "t-1".into(),
                ContextManager::new(default_system_prefix(), "test"),
            )]),
            classifier: SafetyClassifier::new(),
            playbooks: PlaybookStore::open(&data_dir.join("playbooks")).unwrap(),
            devices: DeviceRegistry::load(data_dir.join("devices.json"), None).unwrap(),
            ssh_pool: SshPool::new(data_dir.join("ssh_mux")).unwrap(),
            winrm: WinRmClient::default(),
            work_layers: HashMap::new(),
            uia_sessions: HashMap::new(),
            workspace: dir.clone(),
            file_versions: HashMap::new(),
            next_task_num: 2,
            max_event_tokens: 6000,
            cmd_timeout_secs: 60,
        };

        // 1. Paged read of big.rs (>8192B) must NOT mark L1-120 as sent.
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read big.rs".into(),
            8192,
            |ws, vt, _pool| prepare_read_code(ws, "big.rs", None, None, vt),
        );
        let vt = st.file_versions.get("t-1").unwrap();
        assert!(vt.sent_ranges("big.rs").is_empty());

        // Follow-up narrower read returns inline source lines (<=8192B), NOT `=same`.
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read big.rs range=1-10".into(),
            8192,
            |ws, vt, _pool| prepare_read_code(ws, "big.rs", None, Some((1, 10)), vt),
        );
        let evs = st.contexts.get("t-1").unwrap().events();
        assert!(evs.last().unwrap().contains("F:big.rs#v1 L1-10"));

        // 2. Inline read of small.rs marks sent_ranges so repeat read returns `=same`.
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read small.rs".into(),
            8192,
            |ws, vt, _pool| prepare_read_code(ws, "small.rs", None, None, vt),
        );
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read small.rs".into(),
            8192,
            |ws, vt, _pool| prepare_read_code(ws, "small.rs", None, None, vt),
        );
        let evs = st.contexts.get("t-1").unwrap().events();
        assert!(evs.last().unwrap().contains("=same F:small.rs#v1 L1-3"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

async fn execute_gui_for_task(
    app: &AppContext,
    task_id: &str,
    device: &str,
    action: &str,
    target: &str,
    value: Option<&str>,
) {
    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let Some(task) = st.tasks.get_mut(task_id) else {
        return;
    };
    let step_seq = task.allocate_step_seq();
    let _ = st.wal.append(WalRecord::StepBegin {
        task_id: task_id.to_string(),
        step_seq,
        target: Target::Device(device.to_string()),
        cmd: format!("gui @{device} {action} {target}"),
        risk: RiskLevel::R1,
        idem_key: format!("{task_id}:{step_seq}"),
    });

    let sess_key = format!("{task_id}:{device}");
    let sess = st
        .uia_sessions
        .entry(sess_key)
        .or_insert_with(|| UiaSession::from_tree(&default_windows_dialog_tree()));

    let res = match action {
        "dump" => Ok(sess.dump()),
        "type" => sess.type_text(target, value.unwrap_or("")),
        "click" => sess.click(target),
        other => Err(format!("E:UNSUPPORTED_GUI_ACTION {other}")),
    };

    let (rc, digest, outcome) = match res {
        Ok(text) => (Some(0), text, StepOutcome::Ok),
        Err(e) => (Some(1), e, StepOutcome::Error),
    };

    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: None,
        digest: digest.clone(),
        outcome,
    });
    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
        fold_if_needed(&mut st.wal, ctx, st.file_versions.get_mut(task_id), task_id, max_tok);
    }
}
