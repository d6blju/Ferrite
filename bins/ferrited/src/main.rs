use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use fe_code::{
    apply_patch, detect_check_command, find_in_workspace, outline_dir, parse_check_output,
    read_code, EditBlock, FileVersionTable,
};
use fe_browser::BrowserSession;
use fe_ctx::{default_system_prefix, ContextManager};
use fe_devices::{
    format_probe_card, probe_device, ConnMethod, CredentialVault, DeviceEntry, DeviceOs,
    DeviceRegistry, SecretCredential,
};
use fe_dsl::{parse_primitive, BatchProgram, PrimitiveCall, ReturnReason};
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

    let app = AppContext { state, llm };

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
                    fold_if_needed(&mut st.wal, ctx, &task_id, max_tok);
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
                    fold_if_needed(&mut st.wal, ctx, &task_id, max_tok);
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

        let call = match parse_primitive(&response_text) {
            Ok(c) => c,
            Err(e) => {
                let mut st = app.state.lock().await;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format!("E:PARSE_DSL:{e}"));
                }
                drop(st);
                fail_task(&app, &task_id, format!("turn {turn} invalid DSL: {e}")).await;
                return;
            }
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
                        fold_if_needed(&mut st.wal, ctx, &task_id, max_tok);
                    }
                }
            }
            PrimitiveCall::Outline { path, depth } => {
                execute_code_sync(&app, &task_id, RiskLevel::R0, format!("outline {path}"), |ws, vt, _pool| {
                    outline_dir(ws, &path, depth, vt).map(|text| (text, None))
                })
                .await;
            }
            PrimitiveCall::ReadCode { path, sym, range } => {
                let desc = PrimitiveCall::ReadCode {
                    path: path.clone(),
                    sym: sym.clone(),
                    range,
                }
                .to_dsl();
                execute_code_sync(&app, &task_id, RiskLevel::R0, desc, |ws, vt, _pool| {
                    read_code(ws, &path, sym.as_deref(), range, vt).map(|text| (text, None))
                })
                .await;
            }
            PrimitiveCall::FindCode { pattern, kind } => {
                execute_code_sync(&app, &task_id, RiskLevel::R0, format!("find {pattern} kind={kind}"), |ws, _vt, _pool| {
                    find_in_workspace(ws, &pattern, &kind).map(|text| (text, None))
                })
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
                    fold_if_needed(&mut st.wal, ctx, &task_id, max_tok);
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
                    fold_if_needed(&mut st.wal, ctx, &task_id, max_tok);
                }
            }
        }
    }

    fail_task(&app, &task_id, "exceeded max 64 turns".to_string()).await;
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
        let sections = ctx.render_sections();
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

    let mut cur_step = 0u32;
    let mut cur_goal = String::new();
    if let Some(task) = st.tasks.get_mut(task_id) {
        task.completed_turns.insert(turn);
        task.cached_responses.insert(turn, reply.text.clone());
        cur_step = task.next_step_seq.saturating_sub(1);
        cur_goal = task.goal.clone();
    }
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format!("A:{turn}:{}", reply.text.trim()));
        ctx.checkpoint_mut().registers.status = Some(format!(
            "Running|turn={turn}|step={cur_step}|goal=\"{cur_goal}\""
        ));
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

fn fold_if_needed(wal: &mut WalLog, ctx: &mut ContextManager, task_id: &str, max_tokens: usize) {
    if let Some(ckpt) = ctx.maybe_fold(max_tokens) {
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
                fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
            }
            return;
        }
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let (_br, return_line) = match finalize_batch_return(&exec_out, &mut st.pool) {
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

    let blocked_risk = exec_out.blocked_step.as_ref().map(|b| b.risk);
    let outcome = match exec_out.reason {
        ReturnReason::Timeout => StepOutcome::Timeout,
        ReturnReason::Err => StepOutcome::Error,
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
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc: Some(if outcome == StepOutcome::Ok { 0 } else { 1 }),
        handle: None,
        digest: return_line.clone(),
        outcome,
    });

    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            Some(if outcome == StepOutcome::Ok { 0 } else { 1 }),
            None,
            &return_line,
        ));
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
    }
}

async fn execute_code_sync<F>(
    app: &AppContext,
    task_id: &str,
    risk: RiskLevel,
    cmd_desc: String,
    op: F,
) where
    F: FnOnce(&std::path::Path, &mut FileVersionTable, &mut HandlePool) -> Result<(String, Option<String>), fe_code::CodeError>,
{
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
    let files_summary = vt.summary_entries();

    let (rc, digest, outcome, patched_rel) = match res {
        Ok((text, patched)) => {
            let (handle_opt, compact) = if text.len() > 2048 {
                ingest_output(&mut st.pool, &text)
            } else {
                (None, text)
            };
            if let Some(rel) = patched.as_deref() {
                if let Some(rec) = vt.get(rel) {
                    let _ = st.wal.append(WalRecord::FileVersion {
                        task_id: task_id.to_string(),
                        path: rec.path.clone(),
                        hash: rec.hash.clone(),
                        version: rec.version,
                        sent_ranges: rec.sent_ranges.clone(),
                    });
                }
            }
            (Some(0), compact, StepOutcome::Ok, handle_opt)
        }
        Err(err) => (Some(1), err.to_string(), StepOutcome::Error, None),
    };

    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: patched_rel.clone(),
        digest: digest.clone(),
        outcome,
    });

    let max_tok = st.max_event_tokens;
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.checkpoint_mut().registers.files = files_summary;
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            patched_rel.as_deref(),
            &digest,
        ));
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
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
                    fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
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

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(&resolved_cmd)
        .current_dir(&ws)
        .env("PAGER", "cat")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let (passed, combined, timed_out) = match command.spawn() {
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
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
    }
}

struct WorkspaceStepRunner {
    app: AppContext,
    task_id: String,
    fallback: LocalShellRunner,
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
                            read_code(&ws, &path, sym.as_deref(), range, vt)
                        }
                        PrimitiveCall::FindCode { pattern, kind } => {
                            find_in_workspace(&ws, &pattern, &kind)
                        }
                        _ => unreachable!(),
                    };
                    let files_summary = vt.summary_entries();
                    if let Some(ctx) = st.contexts.get_mut(&self.task_id) {
                        ctx.checkpoint_mut().registers.files = files_summary;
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
            ctx.checkpoint_mut().registers.files = files_summary;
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
                        Ok(parsed) => (
                            Some(if parsed.passed { 0 } else { 1 }),
                            format!("{patch_msg} | {}", parsed.compact_text),
                            parsed.handle,
                            if parsed.passed {
                                StepOutcome::Ok
                            } else {
                                StepOutcome::Error
                            },
                        ),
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
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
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
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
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
        fold_if_needed(&mut st.wal, ctx, task_id, max_tok);
    }
}
