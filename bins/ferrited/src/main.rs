mod deepseek_dsml;
mod explore;
mod python_check;
mod jobs;
mod observe;
mod probe;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use fe_code::symbols::{read_code_with_inline_limit, resolve_workspace_path, BatchReads, LangKind};
use fe_code::{
    apply_patch, apply_write, detect_check_command, find_in_workspace_scoped, outline_dir,
    parse_check_output, EditBlock, FileVersionTable,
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
    finalize_batch_return, BatchExecutor, BoxFuture, PlaybookStore,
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
use fe_task::{TaskState, Verification};
use fe_wal::{RecoveryAction, WalEntry, WalLog, WalRecord};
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

#[derive(Debug, Clone, Copy, ValueEnum, PartialEq)]
enum ToolMode {
    Native,
    Dsl,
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

    /// OpenAI-compatible clients default to native tools. Use dsl for legacy runs.
    #[arg(long, value_enum)]
    tool_mode: Option<ToolMode>,

    #[arg(long)]
    mock_script: Option<PathBuf>,

    #[arg(long)]
    model: Option<String>,

    /// Optional cheaper/separate model for read-only `explore` subagents.
    #[arg(long)]
    explore_model: Option<String>,

    #[arg(long)]
    base_url: Option<String>,

    #[arg(long, default_value_t = 6000)]
    max_event_tokens: usize,

    #[arg(long, default_value_t = 60)]
    cmd_timeout_secs: u64,

    #[arg(long, value_parser = clap::value_parser!(u32).range(2..))]
    repeat_limit: Option<u32>,

    /// Keep eligible local exec calls in the foreground for scheduling comparisons.
    #[arg(long)]
    sync_exec: bool,

    /// Supervise already-authorized standalone local R2 jobs without parallel model actions.
    #[arg(long, conflicts_with = "sync_exec")]
    supervise_r2: bool,

    /// Override the foreground grace period for a controlled async experiment.
    #[arg(long, conflicts_with = "sync_exec", value_parser = clap::value_parser!(u64).range(1..))]
    background_after_secs: Option<u64>,

    #[arg(long, default_value = ".")]
    workspace: PathBuf,

    /// Trusted executable outside the workspace. Exit zero to accept a task at done.
    #[arg(long)]
    acceptance_program: Option<PathBuf>,

    /// Trusted small-sample verifier run before full acceptance.
    #[arg(long, requires_all = ["candidate_path", "acceptance_program"])]
    sample_program: Option<PathBuf>,
    #[arg(long, requires = "sample_program")]
    candidate_path: Option<PathBuf>,

    /// Bug-fix tasks only. Exit 1 for the known defect before work and 0 after repair.
    #[arg(long, requires = "acceptance_program")]
    reproduction_program: Option<PathBuf>,

    /// Read the LLM API key from this file instead of the environment. Keys
    /// passed by environment stay visible in /proc/<pid>/environ for the
    /// daemon's lifetime; a 0600 key file does not.
    #[arg(long)]
    api_key_file: Option<PathBuf>,

    /// On the first repeated action, skip it and tell the model instead of failing
    /// the task. A second repeat in a row still fails. Off by default (A/B switch).
    #[arg(long)]
    repeat_warn: bool,

    /// Before accepting the first `done`, ask once for a requirement-by-requirement
    /// re-check. Costs one turn per task. Off by default (A/B switch).
    #[arg(long)]
    done_checklist: bool,
}

const REPEAT_WARNING: &str = "E:REPEATED_ACTION_WARNING This action repeats earlier turns and was not run. Repeating it again ends the task. Change the approach: use different input, a different tool, or send done with what you know.";
const DONE_CHECKLIST: &str = "N:REVIEW_BEFORE_DONE Before finishing, list every requirement in the task, including exclusions, units, ties and edge cases. Confirm each one with evidence you produced in this task. Verify any unconfirmed item with a check or probe, then send done again with the final answer.";

/// Environment variables that may carry LLM credentials. They are removed
/// from the daemon's environment once clients are built.
const SECRET_ENV_VARS: &[&str] = &["DEEPSEEK_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"];

fn read_api_key(cli: &Cli, vars: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    if let Some(path) = &cli.api_key_file {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("--api-key-file {}: {e}", path.display()))?;
        let key = raw.trim();
        if key.is_empty() {
            return Err(format!("--api-key-file {} is empty", path.display()).into());
        }
        return Ok(key.to_string());
    }
    vars.iter()
        .find_map(|v| std::env::var(v).ok().filter(|k| !k.is_empty()))
        .ok_or_else(|| format!("{} env var or --api-key-file is required", vars.join(" or ")).into())
}

/// Drop credential variables from this process and make /proc/<pid>/{environ,mem}
/// unreadable by other processes of the same non-root user.
fn harden_daemon_secrets() {
    for var in SECRET_ENV_VARS {
        std::env::remove_var(var);
    }
    #[cfg(target_os = "linux")]
    // SAFETY: prctl(PR_SET_DUMPABLE, 0) only changes this process's dumpable flag.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

pub(crate) struct RuntimeState {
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
    turn_wal_seqs: HashMap<String, HashMap<u32, u64>>,
    next_task_num: u64,
    max_event_tokens: usize,
    cmd_timeout_secs: u64,
}

#[derive(Clone)]
pub(crate) struct AppContext {
    repeat_warn: bool,
    done_checklist: bool,
    sample: Option<observe::Sample>,
    supervise_r2: bool,
    background_after_secs: Option<u64>,
    sync_exec: bool,
    state: Arc<Mutex<RuntimeState>>,
    llm: Arc<dyn LlmClient>,
    explore_llm: Arc<dyn LlmClient>,
    repeat_limit: Option<u32>,
    allow_dsml: bool,
    native_tools: bool,
    acceptance_program: Option<PathBuf>,
    reproduction: Option<Reproduction>,
}

#[derive(Clone)]
struct Reproduction {
    program: PathBuf,
    regression: PathBuf,
    policy_hash: String,
}

impl Reproduction {
    fn fingerprint(&self) -> Result<String, std::io::Error> {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for path in [&self.program, &self.regression] {
            hash.update(Sha256::digest(path.as_os_str().as_encoded_bytes()));
            hash.update(Sha256::digest(std::fs::read(path)?));
        }
        Ok(hex::encode(hash.finalize()))
    }

    fn unchanged(&self) -> Result<(), String> {
        if self.fingerprint().ok().as_ref() != Some(&self.policy_hash) {
            return Err("E:VERIFIER_CHANGED".into());
        }
        Ok(())
    }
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
    if cli.tool_mode == Some(ToolMode::Dsl) {
        return Err("DSL tool mode (--tool-mode dsl) is disabled on this branch; use native tool calling.".into());
    }
    let supports_native = matches!(cli.llm, LlmBackend::Openai | LlmBackend::Deepseek);
    let native_tools = cli.tool_mode.map_or(supports_native, |m| m == ToolMode::Native);
    if native_tools && !supports_native {
        return Err("--tool-mode native requires --llm openai or deepseek".into());
    }
    let acceptance_program = cli.acceptance_program.as_ref()
        .map(std::fs::canonicalize)
        .transpose()?;
    if let Some(path) = &acceptance_program {
        if !path.is_file() || path.starts_with(cli.workspace.canonicalize()?) {
            return Err("--acceptance-program must be a file outside the workspace".into());
        }
    }

    let sample = if let Some(p) = &cli.sample_program {
        let path = cli.candidate_path.clone().ok_or("missing candidate")?;
        let program = p.canonicalize()?;
        let root = cli.workspace.canonicalize()?;
        if !program.is_file() || program.starts_with(&root) || Some(&program) == acceptance_program.as_ref()
            || !path.components().all(|c| matches!(c, std::path::Component::Normal(_))) || path.as_os_str().is_empty() {
            return Err("use a relative candidate and a separate external sample program".into());
        }
        std::fs::create_dir_all(&cli.data_dir)?;
        let data = cli.data_dir.canonicalize()?;
        if data.starts_with(root) { return Err("candidate storage requires external --data-dir".into()); }
        Some(observe::Sample { path, program, data })
    } else { None };

    let reproduction = if let Some(path) = &cli.reproduction_program {
        let program = path.canonicalize()?;
        let regression = acceptance_program.clone().ok_or("missing --acceptance-program")?;
        if !program.is_file() || program.starts_with(cli.workspace.canonicalize()?) || program == regression {
            return Err("use a separate --reproduction-program outside the workspace".into());
        }
        let mut proof = Reproduction { program, regression, policy_hash: String::new() };
        proof.policy_hash = proof.fingerprint()?;
        Some(proof)
    } else {
        None
    };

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

    let (
        tasks,
        contexts,
        file_versions,
        turn_wal_seqs,
        next_task_num,
        total_completed_turns,
        unstarted_turns,
    ) = recover_all_tasks(&entries, &cli.workspace, native_tools);

    let llm: Arc<dyn LlmClient> = build_llm_client(&cli, total_completed_turns, native_tools)?;
    let explore_llm: Arc<dyn LlmClient> = build_explore_llm(&cli, native_tools, &llm)?;
    harden_daemon_secrets();

    let to_resume: Vec<(String, Option<u32>)> = tasks
        .iter()
        .filter(|(_, t)| t.status == TaskStatus::Running)
        .map(|(id, _t)| {
            let unstarted = unstarted_turns.get(id).copied();
            (id.clone(), unstarted)
        })
        .collect();

    for (id, _) in &to_resume {
        let recorded = entries.iter().rev().find_map(|entry| match &entry.record {
            WalRecord::BugReproduced { task_id, policy_hash } if task_id == id => Some(policy_hash),
            _ => None,
        });
        if recorded != reproduction.as_ref().map(|p| &p.policy_hash) {
            return Err("cannot resume with changed or missing reproduction policy".into());
        }
    }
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
        file_versions,
        turn_wal_seqs,
        next_task_num,
        max_event_tokens: cli.max_event_tokens,
        cmd_timeout_secs: cli.cmd_timeout_secs,
    }));

    let app = AppContext {
        state,
        llm,
        explore_llm,
        repeat_limit: cli.repeat_limit,
        repeat_warn: cli.repeat_warn,
        done_checklist: cli.done_checklist,
        sync_exec: cli.sync_exec,
        supervise_r2: cli.supervise_r2,
        background_after_secs: cli.background_after_secs,
        allow_dsml: !native_tools && matches!(cli.llm, LlmBackend::Deepseek),
        native_tools,
        acceptance_program,
        sample,
        reproduction,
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
    native_tools: bool,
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
            let api_key = read_api_key(cli, &["ANTHROPIC_API_KEY"])?;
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
            let api_key = read_api_key(cli, &["OPENAI_API_KEY"])?;
            let model = cli.model.clone().unwrap_or_else(|| "gpt-4o".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            Ok(Arc::new(OpenAiClient::new(api_key, model, base_url).with_native_tools(native_tools)))
        }
        LlmBackend::Deepseek => {
            let api_key = read_api_key(cli, &["DEEPSEEK_API_KEY", "OPENAI_API_KEY"])?;
            let model = cli
                .model
                .clone()
                .unwrap_or_else(|| "deepseek-chat".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.deepseek.com/v1".to_string());
            Ok(Arc::new(OpenAiClient::new(api_key, model, base_url)
                .with_native_tools(native_tools).with_thinking_disabled(true)))
        }
    }
}

fn build_explore_llm(
    cli: &Cli,
    native_tools: bool,
    fallback: &Arc<dyn LlmClient>,
) -> Result<Arc<dyn LlmClient>, Box<dyn std::error::Error>> {
    match cli.llm {
        LlmBackend::Openai => {
            let api_key = read_api_key(cli, &["OPENAI_API_KEY"])?;
            let model = cli
                .explore_model
                .clone()
                .or_else(|| cli.model.clone())
                .unwrap_or_else(|| "gpt-4o".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            Ok(Arc::new(
                OpenAiClient::new(api_key, model, base_url)
                    .with_native_tools(native_tools)
                    .with_explore_mode(native_tools),
            ))
        }
        LlmBackend::Deepseek => {
            let api_key = read_api_key(cli, &["DEEPSEEK_API_KEY", "OPENAI_API_KEY"])?;
            let model = cli
                .explore_model
                .clone()
                .or_else(|| cli.model.clone())
                .unwrap_or_else(|| "deepseek-chat".to_string());
            let base_url = cli
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.deepseek.com/v1".to_string());
            Ok(Arc::new(
                OpenAiClient::new(api_key, model, base_url)
                    .with_native_tools(native_tools)
                    .with_explore_mode(native_tools)
                    .with_thinking_disabled(true),
            ))
        }
        LlmBackend::Mock | LlmBackend::Anthropic => Ok(Arc::clone(fallback)),
    }
}

fn recover_all_tasks(
    entries: &[WalEntry],
    workspace: &Path,
    native_tools: bool,
) -> (
    HashMap<String, TaskState>,
    HashMap<String, ContextManager>,
    HashMap<String, FileVersionTable>,
    HashMap<String, HashMap<u32, u64>>,
    u64,
    usize,
    HashMap<String, u32>,
) {
    let mut task_ids = BTreeSet::new();
    let mut max_num = 0u64;
    let mut total_completed_turns = 0usize;
    let mut last_event_per_task: HashMap<String, &WalRecord> = HashMap::new();
    let mut turn_wal_seqs: HashMap<String, HashMap<u32, u64>> = HashMap::new();
    let mut last_ckpt_seqs: HashMap<String, u64> = HashMap::new();

    for e in entries {
        match &e.record {
            // Reserve this ID even if the process died before TaskCreated.
            WalRecord::BugReproduced { task_id, .. } => {
                if let Some(n) = task_id.strip_prefix("t-").and_then(|s| s.parse::<u64>().ok()) {
                    max_num = max_num.max(n);
                }
            }
            WalRecord::TaskCreated { task_id, .. } => {
                task_ids.insert(task_id.clone());
                if let Some(n) = task_id.strip_prefix("t-").and_then(|s| s.parse::<u64>().ok()) {
                    max_num = max_num.max(n);
                }
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            WalRecord::LlmResponse { task_id, turn, .. } => {
                total_completed_turns += 1;
                turn_wal_seqs
                    .entry(task_id.clone())
                    .or_default()
                    .insert(*turn, e.seq);
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            WalRecord::Checkpoint {
                task_id,
                up_to_seq,
                snapshot,
            } => {
                if fe_ctx::CheckpointSnapshot::deserialize_json(snapshot).is_some() {
                    last_ckpt_seqs.insert(task_id.clone(), *up_to_seq);
                }
            }
            WalRecord::StepBegin { task_id, .. }
            | WalRecord::StepEnd { task_id, .. }
            | WalRecord::CompletionReview { task_id, error: Some(_), .. }
            | WalRecord::TaskFinished { task_id, .. } => {
                last_event_per_task.insert(task_id.clone(), &e.record);
            }
            _ => {}
        }
    }

    let sys_prefix = if native_tools {
        fe_llm::native_system_prefix()
    } else {
        default_system_prefix()
    };
    let mut tasks = HashMap::new();
    let mut contexts = HashMap::new();
    let mut file_versions = HashMap::new();
    let mut unstarted_turns = HashMap::new();

    for tid in task_ids {
        if let Some(state) = TaskState::recover_from_wal(entries, &tid) {
            if let Some(WalRecord::LlmResponse { turn, .. }) = last_event_per_task.get(&tid) {
                unstarted_turns.insert(tid.clone(), *turn);
            }
            let ctx = ContextManager::rebuild_from_wal(sys_prefix, entries, &tid);
            let ckpt_seq = last_ckpt_seqs.get(&tid).copied().unwrap_or(0);
            let mut vt = FileVersionTable::new();
            let mut has_files = false;
            for entry in entries {
                if let WalRecord::FileVersion {
                    task_id,
                    path,
                    hash,
                    version,
                    sent_ranges,
                } = &entry.record
                {
                    if task_id == &tid {
                        has_files = true;
                        let disk = resolve_workspace_path(workspace, path)
                            .ok()
                            .and_then(|(full, _)| std::fs::read_to_string(full).ok());
                        let ranges = if entry.seq <= ckpt_seq {
                            Vec::new()
                        } else {
                            sent_ranges.clone()
                        };
                        vt.restore_from_wal(path, hash, *version, ranges, disk);
                    }
                }
            }
            for item in ctx.current_files() {
                if let Some((path, ver_tail)) = item.split_once("#v") {
                    if (ver_tail == "1" || ver_tail.starts_with("1@")) && vt.get(path).is_none() {
                        if let Ok((full, rel)) = resolve_workspace_path(workspace, path) {
                            if let Ok(disk) = std::fs::read_to_string(full) {
                                vt.observe(&rel, &disk);
                                has_files = true;
                            }
                        }
                    }
                }
            }
            for ev in ctx.events() {
                if let Some((_, f_tail)) = ev.lines().next().unwrap_or("").split_once(" F:") {
                    if let Some((path_ver, _)) = f_tail.split_once(" L") {
                        if let Some((path, "1")) = path_ver.rsplit_once("#v") {
                            if vt.get(path).is_none() {
                                if let Ok((full, rel)) = resolve_workspace_path(workspace, path) {
                                    if let Ok(disk) = std::fs::read_to_string(full) {
                                        vt.observe(&rel, &disk);
                                        has_files = true;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            vt.retain_ranges_from_events(ctx.events());
            if has_files || !vt.summary_entries().is_empty() {
                file_versions.insert(tid.clone(), vt);
            }
            tasks.insert(tid.clone(), state);
            contexts.insert(tid, ctx);
        }
    }

    (
        tasks,
        contexts,
        file_versions,
        turn_wal_seqs,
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

                if let Some(proof) = &app.reproduction {
                    if st.tasks.values().any(|t| t.status == TaskStatus::Running) {
                        return DaemonResponse::Error { code: "E:BUSY".into(), message: "bug-fix worker busy".into() };
                    }
                    let timeout = Duration::from_secs(st.cmd_timeout_secs);
                    let check = async {
                        proof.unchanged()?;
                        let status = verifier_exit(&proof.program, &st.workspace, timeout).await?;
                        match status {
                            Some(1) => Ok(()),
                            Some(0) => Err("defect did not reproduce".into()),
                            _ => Err("reproducer did not return an expected result".into()),
                        }
                    }.await;
                    if let Err(message) = check {
                        return DaemonResponse::Error { code: "E:REPRODUCTION".into(), message };
                    }
                    if let Err(e) = st.wal.append(WalRecord::BugReproduced {
                        task_id: task_id.clone(), policy_hash: proof.policy_hash.clone(),
                    }).and_then(|_| st.wal.sync()) {
                        return DaemonResponse::Error { code: "E:WAL".into(), message: e.to_string() };
                    }
                }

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
                let sys_prefix = if app.native_tools {
                    fe_llm::native_system_prefix()
                } else {
                    default_system_prefix()
                };
                let mut ctx = ContextManager::new(sys_prefix, &goal);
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
                let entries = st.wal.replay().map(|(e, _)| e).unwrap_or_default();
                let pending_step = fe_wal::analyze_recovery(&entries, &task_id).incomplete_steps
                    .into_iter().find(|step| step.step_seq == step_seq
                        && step.action == RecoveryAction::SuspendForApproval);
                if st.tasks[&task_id].status != TaskStatus::WaitingApproval || pending_step.is_none() {
                    return DaemonResponse::Error {
                        code: "E:NOT_PENDING".into(),
                        message: "no matching pending approval".into(),
                    };
                }
                if let Err(e) = st.wal.append(WalRecord::ApprovalState {
                    task_id: task_id.clone(),
                    step_seq,
                    approved,
                    approver: approver.clone(),
                }) {
                    return DaemonResponse::Error { code: "E:WAL".into(), message: e.to_string() };
                }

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
                    if let Some(task) = st.tasks.get_mut(&task_id) {
                        let _ = task.transition(TaskStatus::Running);
                        task.pending_recovery.retain(|s| s.step_seq != step_seq);
                        if let Some(mut step) = pending_step {
                            step.action = RecoveryAction::Retry;
                            task.pending_recovery.push(step);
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
            WalRecord::BugReproduced { task_id: tid, .. } if tid == task_id => {
                Some(("BugReproduced", "trusted reproducer exited 1".to_string()))
            }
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
            WalRecord::CompletionReview { task_id: tid, turn, error } if tid == task_id => {
                Some(("CompletionReview", format!("turn={turn} {}", error.as_deref().unwrap_or("ok"))))
            }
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
            WalRecord::ExploreLlmRequest {
                task_id: tid,
                parent_step_seq,
                sub_turn,
                input_tokens,
                cached_tokens,
                ..
            } if tid == task_id => Some((
                "ExploreLlmRequest",
                format!("parent_seq={parent_step_seq} sub_turn={sub_turn} in={input_tokens} cached={cached_tokens}"),
            )),
            WalRecord::ExploreLlmResponse {
                task_id: tid,
                parent_step_seq,
                sub_turn,
                response_text,
                output_tokens,
            } if tid == task_id => Some((
                "ExploreLlmResponse",
                format!("parent_seq={parent_step_seq} sub_turn={sub_turn} out={output_tokens} text={response_text}"),
            )),
            WalRecord::ExploreStep {
                task_id: tid,
                parent_step_seq,
                sub_step_seq,
                rc,
                outcome,
                cmd,
                ..
            } if tid == task_id => Some((
                "ExploreStep",
                format!("parent_seq={parent_step_seq} sub_seq={sub_step_seq} outcome={outcome} rc={rc:?} cmd={cmd}"),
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

const MAX_TASK_TURNS: u32 = 64;

fn should_stop_turn_loop(turns: u32, has_pending_cached_turn: bool, loop_iters: u32) -> bool {
    if loop_iters >= MAX_TASK_TURNS * 4 {
        return true;
    }
    !has_pending_cached_turn && turns >= MAX_TASK_TURNS
}

async fn drive_task(app: AppContext, task_id: String, cached: Option<u32>) {
    let monitor = {
        let st = app.state.lock().await;
        observe::Monitor::new(&st.workspace, &st.data_dir, &task_id)
    };
    match monitor {
        Ok(m) => observe::CURRENT.scope(Arc::new(m), drive_inner(app, task_id, cached)).await,
        Err(e) => fail_task(&app, &task_id, format!("E:AUDIT {e}")).await,
    }
}

async fn drive_inner(app: AppContext, task_id: String, mut pending_cached_turn: Option<u32>) {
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
        let recovered = observe::Dispatch {
            declared: None, classified: None, effective: inc.risk, policy: "recovery", grace: 0,
        };
        match inc.action {
            RecoveryAction::Retry => {
                let (ws, cmd_timeout) = {
                    let st = app.state.lock().await;
                    (st.workspace.clone(), st.cmd_timeout_secs)
                };
                // Patch/check descriptions are not shell commands. A crash may have
                // occurred after the write but before the verifier returned.
                let (rc, raw_out, outcome) = if inc.idem_key.ends_with(":code")
                    || inc.idem_key.ends_with(":job")
                    || inc.idem_key.ends_with(":explore")
                    || inc.idem_key.ends_with(":probe")
                {
                    (None, "E:INTERRUPTED Inspect the current source and run check again.".into(), StepOutcome::Error)
                } else {
                    execute_local_shell(&ws, &inc.cmd, cmd_timeout, recovered).await
                };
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
                    fold_if_needed_with_seqs(
                        &mut st.wal,
                        ctx,
                        st.file_versions.get_mut(&task_id),
                        st.turn_wal_seqs.get(&task_id),
                        &task_id,
                        max_tok,
                    );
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
                        recovered.ticket(&inc.cmd).skip("uncertain");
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
                    fold_if_needed_with_seqs(
                        &mut st.wal,
                        ctx,
                        st.file_versions.get_mut(&task_id),
                        st.turn_wal_seqs.get(&task_id),
                        &task_id,
                        max_tok,
                    );
                }
                if inc.target == Target::Local && inc.idem_key.ends_with(":job") {
                    drop(guard);
                    fail_task(&app, &task_id,
                        "E:UNCERTAIN Inspect the interrupted R2 job before starting another task.".into()).await;
                    return;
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
    let mut pending_job: Option<jobs::Job> = None;
    let mut last_timeout: Option<String> = None;
    let mut consecutive_parse_errors = 0u32;
    let mut queried = false;
    let mut repeat_warned = false;
    let mut checklist_sent = false;
    let mut loop_iters = 0u32;
    loop {
        let turns = {
            let st = app.state.lock().await;
            st.tasks.get(&task_id).map(|t| t.turns)
        };
        if turns.is_some_and(|t| {
            should_stop_turn_loop(t, pending_cached_turn.is_some(), loop_iters)
        }) {
            break;
        }
        loop_iters += 1;
        if pending_job.as_ref().is_some_and(|job| queried || !job.running()) {
            last_timeout = pending_job.take().unwrap().collect(&app, &task_id, false).await;
        }
        queried = pending_job.is_some();
        if !queried {
            if let Some(limit) = app.repeat_limit.filter(|limit| *limit >= 2) {
                let count = observe::streak();
                if count > limit {
                    fail_task(&app, &task_id, format!("E:NO_PROGRESS {count} equivalent command outcomes")).await;
                    return;
                }
                if count == limit {
                    if let Some(ctx) = app.state.lock().await.contexts.get_mut(&task_id) {
                        ctx.append_event("E:NO_PROGRESS Changed arguments returned identical results without file changes. Switch strategy or inspect a small sample before retrying.");
                    }
                }
            }
        }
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

        let calls = match parse_runtime_actions(&response_text, app.allow_dsml, app.native_tools) {
            Ok(c) => {
                consecutive_parse_errors = 0;
                c
            }
            Err(e) => {
                consecutive_parse_errors += 1;
                {
                    let mut guard = app.state.lock().await;
                    let st = &mut *guard;
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        let raw_msg = match &e {
                            fe_dsl::DslError::InvalidPrimitive(m) => m.as_str(),
                            _ => "",
                        };
                        let err_line = if raw_msg.starts_with("E:OUTPUT_LIMIT") {
                            raw_msg.to_string()
                        } else {
                            let mode = if app.native_tools { "TOOL" } else { "DSL" };
                            format!("E:PARSE_{mode}:{e}")
                        };
                        ctx.append_event(err_line);
                    }
                    fold_state_if_needed(st, &task_id);
                }
                if consecutive_parse_errors > 3 {
                    fail_task(&app, &task_id, format!("turn {turn} invalid action: {e}")).await;
                    return;
                }
                continue;
            }
        };

        let all_readonly_lookups = calls.iter().all(|c| {
            matches!(
                c,
                PrimitiveCall::ReadCode { .. }
                    | PrimitiveCall::FindCode { .. }
                    | PrimitiveCall::Outline { .. }
                    | PrimitiveCall::MemRead { .. }
            )
        });

        let dispatch = if calls.len() == 1 {
            if let PrimitiveCall::Exec { target: Target::Local, cmd, risk } = &calls[0] {
                let st = app.state.lock().await;
                let classified = st.classifier.classify(cmd);
                let effective = (*risk).max(classified);
                let (policy, grace) = match effective {
                    RiskLevel::R3 => ("approval_required", 0),
                    _ if app.sync_exec => ("sync_requested", 0),
                    RiskLevel::R2 if !app.supervise_r2 => ("r2_foreground", 0),
                    _ => (
                        if effective == RiskLevel::R2 { "r2_supervised" } else { "async_eligible" },
                        app.background_after_secs.unwrap_or_else(|| {
                            jobs::foreground_grace(st.cmd_timeout_secs).as_secs()
                        }),
                    ),
                };
                Some(observe::Dispatch {
                    declared: Some(*risk),
                    classified: Some(classified),
                    effective,
                    policy,
                    grace,
                })
            } else {
                None
            }
        } else {
            None
        };

        // Only explicit read primitives may overlap. A stale mutation, new
        // batch or done is not dispatched until the model sees the result.
        if pending_job.is_some() && !all_readonly_lookups {
            if let [PrimitiveCall::Exec { target: Target::Local, cmd, .. }] = calls.as_slice() {
                dispatch.unwrap().ticket(cmd).skip("deferred");
            }
            last_timeout = pending_job.take().unwrap().collect(&app, &task_id, true).await;
            continue;
        }
        let is_local_exec = matches!(
            calls.as_slice(),
            [PrimitiveCall::Exec { target: Target::Local, .. }]
        );
        let is_readonly_only = all_readonly_lookups
            || matches!(
                calls.as_slice(),
                [PrimitiveCall::Probe { .. } | PrimitiveCall::Explore { .. }]
            );
        if !is_local_exec && !is_readonly_only {
            observe::reset();
        }
        if let Some(limit) = app.repeat_limit {
            let repeated = if matches!(calls.as_slice(), [PrimitiveCall::Done { .. }]) {
                false
            } else {
                let st = app.state.lock().await;
                st.tasks.get(&task_id).is_some_and(|task| {
                    repeated_actions(
                        &task.cached_responses,
                        turn,
                        &calls,
                        limit,
                        app.allow_dsml,
                        app.native_tools,
                    )
                })
            };
            if repeated {
                if let [PrimitiveCall::Exec { target: Target::Local, cmd, .. }] = calls.as_slice() {
                    dispatch.unwrap().ticket(cmd).skip("repeated");
                }
                if app.repeat_warn && !repeat_warned {
                    repeat_warned = true;
                    let mut guard = app.state.lock().await;
                    let st = &mut *guard;
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        ctx.append_event(REPEAT_WARNING);
                    }
                    fold_state_if_needed(st, &task_id);
                    continue;
                }
                fail_task(
                    &app,
                    &task_id,
                    format!("E:REPEATED_ACTION stopped before consecutive occurrence {limit}"),
                )
                .await;
                return;
            }
            repeat_warned = false;
        }

        if calls.len() > 1 {
            last_timeout = None;
            execute_parallel_readonly_lookups(&app, &task_id, calls).await;
            continue;
        }

        let call = calls.into_iter().next().unwrap();
        if let (Some(previous), PrimitiveCall::Exec { target: Target::Local, cmd, .. }) =
            (last_timeout.as_deref(), &call)
        {
            if jobs::same_command(previous, cmd) {
                dispatch.unwrap().ticket(cmd).skip("retry_skipped");
                let mut st = app.state.lock().await;
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event("E:RETRY_SKIPPED Previous attempt timed out. Inspect its partial output and saved files before retrying. No command ran.");
                }
                continue;
            }
        }
        last_timeout = None;
        // Legacy DSL-only rewrite; native tool calls execute directly as typed.
        let call = if app.native_tools {
            call
        } else {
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
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        ctx.append_event(format!("E:PLAYBOOK_NOT_FOUND:{name}"));
                    }
                    fold_state_if_needed(st, &task_id);
                }
            }
            PrimitiveCall::Outline { path, depth } => {
                execute_code_sync(
                    &app,
                    &task_id,
                    RiskLevel::R0,
                    format!("outline {path}"),
                    4096,
                    |ws, vt, _| outline_dir(ws, &path, depth, vt),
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
                    |ws, vt, limit| {
                        read_code_with_inline_limit(ws, &path, sym.as_deref(), range, vt, limit)
                    },
                )
                .await;
            }
            PrimitiveCall::FindCode { pattern, kind, path } => {
                let desc = PrimitiveCall::FindCode {
                    pattern: pattern.clone(),
                    kind: kind.clone(),
                    path: path.clone(),
                }
                .to_dsl();
                execute_code_sync(
                    &app,
                    &task_id,
                    RiskLevel::R0,
                    desc,
                    4096,
                    |ws, _, _| find_in_workspace_scoped(ws, &pattern, &kind, path.as_deref()),
                )
                .await;
            }
            PrimitiveCall::Probe { script, timeout_s } => {
                probe::execute_probe_for_task(&app, &task_id, script, timeout_s).await;
            }
            PrimitiveCall::Explore {
                goal,
                path,
                max_turns,
            } => {
                explore::execute_explore_for_task(&app, &task_id, goal, path, max_turns).await;
            }
            PrimitiveCall::WriteCode {
                path,
                base,
                content,
                check,
                check_cmd,
            } => {
                execute_write_for_task(
                    &app,
                    &task_id,
                    path,
                    base,
                    content,
                    check.as_deref(),
                    check_cmd.as_deref(),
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
                match review_completion(&app, &task_id, turn).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(reason) => {
                        fail_task(&app, &task_id, reason).await;
                        return;
                    }
                }
                if app.done_checklist && !checklist_sent {
                    checklist_sent = true;
                    let mut guard = app.state.lock().await;
                    let st = &mut *guard;
                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                        ctx.append_event(DONE_CHECKLIST);
                    }
                    fold_state_if_needed(st, &task_id);
                    continue;
                }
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

                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
                }
                fold_state_if_needed(st, &task_id);
            }
            PrimitiveCall::Exec { target, cmd, risk } => {
                let risk = dispatch.map_or(risk, |d| d.effective);
                let async_ok = dispatch.is_some_and(|d| d.grace > 0);
                if risk == RiskLevel::R3 {
                    if let Some(d) = dispatch { d.ticket(&cmd).skip("approval_required"); }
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

                let (step_seq, ws, cmd_timeout) = {
                    let mut st = app.state.lock().await;
                    let step_seq = {
                        let Some(task) = st.tasks.get_mut(&task_id) else {
                            return;
                        };
                        task.allocate_step_seq()
                    };
                    let intent = st.wal.append(WalRecord::StepBegin {
                        task_id: task_id.clone(),
                        step_seq,
                        target: target.clone(),
                        cmd: cmd.clone(),
                        risk,
                        idem_key: if async_ok { format!("{task_id}:{step_seq}:job") }
                                  else { format!("{task_id}:{step_seq}") },
                    });
                    if let Err(e) = intent {
                        drop(st);
                        if let Some(d) = dispatch { d.ticket(&cmd).skip("wal_failed"); }
                        fail_task(&app, &task_id, format!("E:WAL {e}")).await;
                        return;
                    }
                    (step_seq, st.workspace.clone(), st.cmd_timeout_secs)
                };

                let (rc, raw_out, outcome, suspend_summary) = match target {
                    Target::Local => {
                        let (rc, out, outcome) = if async_ok {
                            match jobs::Job::launch(ws.clone(), cmd.clone(), step_seq, cmd_timeout, dispatch.unwrap()).await {
                                Ok(result) => result,
                                Err(job) => {
                                    dispatch.unwrap().ticket(&cmd).skip("background");
                                    // A writer may leave intermediate files. Join it before any
                                    // speculative model call, even on the final allowed turn.
                                    if risk == RiskLevel::R2 {
                                        last_timeout = job.collect(&app, &task_id, false).await;
                                        continue;
                                    }
                                    pending_job = Some(job);
                                    let mut st = app.state.lock().await;
                                    let _ = st.wal.sync();
                                    if let Some(ctx) = st.contexts.get_mut(&task_id) {
                                        ctx.append_event(format!("O:JOB_RUNNING seq={step_seq}. Use read/find/outline while waiting or exec R0 wait. Other actions will only collect this job. Do not resubmit."));
                                    }
                                    continue;
                                }
                            }
                        } else {
                            execute_local_shell(&ws, &cmd, cmd_timeout, dispatch.unwrap()).await
                        };
                        if outcome == StepOutcome::Timeout { last_timeout = Some(cmd.clone()); }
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
                if let Some(ctx) = st.contexts.get_mut(&task_id) {
                    ctx.append_event(format_step_event(
                        step_seq,
                        outcome,
                        rc,
                        handle.as_deref(),
                        &digest,
                    ));
                }
                fold_state_if_needed(st, &task_id);
            }
        }
    }

    let turns = app.state.lock().await.tasks.get(&task_id).map_or(0, |t| t.turns);
    let reason = if turns >= MAX_TASK_TURNS {
        format!("exceeded max {MAX_TASK_TURNS} turns")
    } else {
        format!("E:LOOP_LIMIT {loop_iters} runtime iterations after {turns} model turns")
    };
    fail_task(&app, &task_id, reason).await;
}

pub(crate) fn parse_runtime_actions(
    raw: &str,
    allow_dsml: bool,
    native: bool,
) -> Result<Vec<PrimitiveCall>, fe_dsl::DslError> {
    if native {
        return fe_llm::native_actions(raw)
            .unwrap_or_else(|| Err("expected at least one native tool call".into()))
            .map_err(fe_dsl::DslError::InvalidPrimitive);
    }
    parse_model_action(raw, allow_dsml).map(|c| vec![c])
}

fn parse_runtime_action(raw: &str, allow_dsml: bool, native: bool) -> Result<PrimitiveCall, fe_dsl::DslError> {
    parse_runtime_actions(raw, allow_dsml, native).and_then(|mut actions| {
        if actions.len() == 1 {
            Ok(actions.remove(0))
        } else {
            Err(fe_dsl::DslError::InvalidPrimitive(
                "multiple actions in turn".into(),
            ))
        }
    })
}

#[cfg(test)]
fn reached_repeat_limit(
    cached: &HashMap<u32, String>, turn: u32, action: &PrimitiveCall, limit: u32, allow_dsml: bool,
) -> bool {
    repeated_actions(cached, turn, std::slice::from_ref(action), limit, allow_dsml, false)
}

fn same_cached_turn(a_reply: &str, b_reply: &str, allow_dsml: bool, native: bool) -> bool {
    match (
        parse_runtime_actions(a_reply, allow_dsml, native),
        parse_runtime_actions(b_reply, allow_dsml, native),
    ) {
        (Ok(a), Ok(b)) => {
            a.len() == b.len() && a.iter().zip(&b).all(|(x, y)| jobs::equivalent(x, y))
        }
        (Err(ea), Err(eb)) => ea.to_string() == eb.to_string(),
        _ => false,
    }
}

fn repeated_actions(
    cached_responses: &HashMap<u32, String>,
    turn: u32,
    actions: &[PrimitiveCall],
    limit: u32,
    allow_dsml: bool,
    native: bool,
) -> bool {
    if turn < limit {
        return false;
    }
    let matches_current = |t: u32| {
        cached_responses
            .get(&t)
            .and_then(|reply| parse_runtime_actions(reply, allow_dsml, native).ok())
            .is_some_and(|prev| {
                prev.len() == actions.len()
                    && prev
                        .iter()
                        .zip(actions)
                        .all(|(a, b)| jobs::equivalent(a, b))
            })
    };
    if (1..limit).all(|offset| matches_current(turn - offset)) {
        return true;
    }
    // Also catch short repeating cycles (period 2..=6), including repeated
    // parse-rejected turns inside the cycle (e.g. read -> exec -> reject -> exec).
    if limit >= 2 {
        for period in 2..=6u32 {
            if turn <= (limit - 1) * period {
                continue;
            }
            if !(1..limit).all(|r| matches_current(turn - r * period)) {
                continue;
            }
            let cycle_matched = (1..period).all(|k| {
                let Some(latest) = cached_responses.get(&(turn - k)) else {
                    return false;
                };
                (1..(limit - 1)).all(|r| {
                    cached_responses
                        .get(&(turn - k - r * period))
                        .is_some_and(|older| same_cached_turn(latest, older, allow_dsml, native))
                })
            });
            if cycle_matched {
                return true;
            }
        }
    }
    false
}

async fn invoke_llm_turn(app: &AppContext, task_id: &str) -> Result<(u32, String), String> {
    let (turn, sections, prompt_hash) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return Err("task missing".into());
        };
        task.turns += 1;
        let turn = task.turns;
        let verification = task.verification;
        let edit_turn = task.last_edit_turn;
        let check_turn = task.last_check_turn;
        let Some(ctx) = st.contexts.get(task_id) else {
            return Err("context missing".into());
        };
        let mut sections = ctx.render_sections();
        if let Some(gate) = &app.sample {
            sections.checkpoint.push_str(&format!("\nN:Save {} before expensive work. At done it is snapshotted and must pass sample then full validation.", gate.path.display()));
        }
        if app.native_tools {
            sections.prefix = fe_llm::native_system_prefix().to_owned();
        } else {
            canonicalize_model_history(&mut sections.events, app.allow_dsml);
            render_inline_batch_source(&mut sections.events);
            apply_legacy_dsl_hints(&task.goal, turn, edit_turn, check_turn, task.last_check_error.is_some(), &mut sections.checkpoint);
        }
        if ctx.checkpoint().folded_turns > 0 {
            if let Some(reason) = task.last_check_error.as_ref()
                .filter(|_| check_turn <= ctx.checkpoint().folded_turns)
            {
                // Keep diagnostics as a quoted observation. They never enter the action parser.
                sections.events.insert(0, format!(
                    "O:Earlier check failed on turn {check_turn}. Diagnostic data: {reason:?}"
                ));
                sections.checkpoint.push_str(
                    "\nN:Resume from the failed check. If a dependency is missing, run focused assertions for the requested change. Report any unverified checks."
                );
            }
            match verification {
                Verification::Passed => sections.checkpoint.push_str(&format!(
                    "\nN:Resume prior work. You saved the last edit on turn {edit_turn}. Latest check passed on turn {check_turn}. Do not restart. If requirements are covered, send done with your summary. Otherwise check only outstanding items."
                )),
                Verification::Required | Verification::Checking(_) => {
                    sections.checkpoint.push_str("\nN:Edits saved. Check after final edit before done.");
                }
                Verification::NoEdits => {}
            }
            // When a successful check itself triggers a fold, retain evidence
            // for the next decision. Only use confirmed actions, never stdout.
            if verification == Verification::Passed && sections.events.is_empty()
                && check_turn == turn - 1 && edit_turn > 0
            {
                let separate_check = (check_turn != edit_turn).then_some(check_turn);
                for n in std::iter::once(edit_turn).chain(separate_check) {
                    let Some(raw) = task.cached_responses.get(&n) else { continue };
                    if raw.len() > 16384 {
                        continue;
                    }
                    let Ok(action) = parse_runtime_action(raw, app.allow_dsml, app.native_tools) else { continue };
                    let outcome = match action {
                        PrimitiveCall::PatchCode { .. } | PrimitiveCall::WriteCode { .. }
                            if n == edit_turn && n == check_turn =>
                        {
                            "Patch applied and check passed."
                        }
                        PrimitiveCall::PatchCode { .. } | PrimitiveCall::WriteCode { .. }
                            if n == edit_turn =>
                        {
                            "Patch applied."
                        }
                        PrimitiveCall::CheckCode { .. } if n == check_turn => "Check passed.",
                        _ => continue,
                    };
                    let history = if app.native_tools { raw.clone() } else { action.to_dsl() };
                    sections.events.push(format!("A:{n}:{history}"));
                    sections.events.push(format!("O:{outcome}"));
                }
            }
        }
        // Use the actual gate state, never infer it from a tool result.
        if app.native_tools && verification.pending() && edit_turn == turn - 1 && edit_turn > 0 {
            sections.events.push(
                "N:Edit saved. Finish related edits, then call check(kind=test, cmd=...) before done. exec does not verify edits. Put multiline Python assertions in check.".into()
            );
        }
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
    let resp_entry = st.wal.append(WalRecord::LlmResponse {
        task_id: task_id.to_string(),
        turn,
        response_text: reply.text.clone(),
        output_tokens: reply.output_tokens,
    });
    if let Ok(entry) = resp_entry {
        st.turn_wal_seqs
            .entry(task_id.to_string())
            .or_default()
            .insert(turn, entry.seq);
    }

    if let Some(task) = st.tasks.get_mut(task_id) {
        task.completed_turns.insert(turn);
        task.cached_responses.insert(turn, reply.text.clone());
    }
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format!("A:{turn}:{}", reply.text.trim()));
    }

    Ok((turn, reply.text))
}

/// A project-owned verifier is invoked directly, without a shell or daemon credentials.
async fn verifier_exit(
    program: &Path,
    workspace: &Path,
    timeout: Duration,
) -> Result<Option<i32>, String> {
    let mut child = Command::new(program);
    child.current_dir(workspace)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let audit = observe::CURRENT.try_with(|_| observe::begin("verifier", &program.to_string_lossy())).ok();
    let mut process = child.spawn().map_err(|e| format!("E:ACCEPTANCE_PROGRAM {e}"))?;
    if let Some(ticket) = &audit { ticket.spawned(); }
    let result = tokio::time::timeout(timeout, process.wait()).await;
    if let Some(ticket) = audit {
        let rc = result.as_ref().ok().and_then(|r| r.as_ref().ok()).and_then(|s| s.code());
        ticket.finish(rc, "", result.is_err());
    }
    let status = result.map_err(|_| "E:ACCEPTANCE_TIMEOUT".to_string())?
        .map_err(|e| format!("E:ACCEPTANCE_PROGRAM {e}"))?;
    Ok(status.code())
}

async fn validate_candidate(
    sample: Option<&observe::Sample>,
    task_id: &str,
    program: &Path,
    workspace: &Path,
    duration: Duration,
) -> Result<Option<&'static str>, String> {
    let candidate = if let Some(gate) = sample {
        let Ok(bytes) = gate.read(workspace) else {
            return Ok(Some("E:CANDIDATE_REQUIRED Save a regular nonempty file up to 8 MiB."));
        };
        gate.save(task_id, &bytes).map_err(|e| format!("E:CANDIDATE_SAVE {e}"))?;
        if verifier_exit(&gate.program, workspace, duration).await? != Some(0) {
            return Ok(Some("E:SAMPLE_FAILED Candidate saved. Fix the small sample before full verification."));
        }
        if gate.read(workspace).ok().as_ref() != Some(&bytes) {
            return Ok(Some("E:CANDIDATE_CHANGED Resubmit the saved candidate."));
        }
        Some(bytes)
    } else {
        None
    };

    let passed = verifier_exit(program, workspace, duration).await? == Some(0);
    if sample.and_then(|gate| gate.read(workspace).ok()) != candidate {
        return Ok(Some("E:CANDIDATE_CHANGED Resubmit the saved candidate."));
    }
    Ok((!passed).then_some("E:ACCEPTANCE_FAILED Project verification failed. Recheck each requirement and boundary case before retrying."))
}

async fn review_completion(app: &AppContext, task_id: &str, turn: u32) -> Result<bool, String> {
    let (pending, workspace, timeout) = {
        let st = app.state.lock().await;
        let task = st.tasks.get(task_id).ok_or("task missing")?;
        (task.verification.pending(), st.workspace.clone(), st.cmd_timeout_secs)
    };
    let error = if pending {
        Some("E:CHECK_REQUIRED Run a passing check on the latest edits before done. Test boundary cases with assertions.")
    } else if let Some(program) = &app.acceptance_program {
        let duration = Duration::from_secs(timeout);
        let fixed = if let Some(proof) = &app.reproduction {
            proof.unchanged()?;
            match verifier_exit(&proof.program, &workspace, duration).await? {
                Some(0) => true,
                Some(1) => false,
                _ => return Err("E:REPRODUCER_ERROR".into()),
            }
        } else {
            true
        };
        if !fixed {
            Some("E:STILL_REPRODUCES The original defect still reproduces.")
        } else {
            validate_candidate(app.sample.as_ref(), task_id, program, &workspace, duration).await?
        }
    } else {
        return Ok(true);
    };

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    st.wal.append(WalRecord::CompletionReview {
        task_id: task_id.to_string(),
        turn,
        error: error.map(str::to_owned),
    }).map_err(|e| e.to_string())?;
    if let Some(error) = error {
        if let Some(ctx) = st.contexts.get_mut(task_id) {
            ctx.append_event(error);
        }
        fold_state_if_needed(st, task_id);
        return Ok(false);
    }
    Ok(true)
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

pub(crate) async fn execute_local_shell(ws: &Path, cmd: &str, timeout_secs: u64, dispatch: observe::Dispatch) -> (Option<i32>, String, StepOutcome) {
    let audit = dispatch.ticket(cmd);
    if let Err(err) = PathGuard::default().check_command(cmd) {
        audit.skip("denied");
        return (Some(1), err.to_string(), StepOutcome::Error);
    }

    let output = fe_exec::process::run_observed_in(Some(ws), cmd, Duration::from_secs(timeout_secs), || audit.spawned()).await;
    audit.finish(output.rc, &output.output, output.timed_out);
    let outcome = match output.rc {
        _ if output.timed_out => StepOutcome::Timeout,
        Some(0) => StepOutcome::Ok,
        Some(137) => StepOutcome::Oom,
        _ => StepOutcome::Error,
    };
    (output.rc, output.output, outcome)
}

pub(crate) fn ingest_output(pool: &mut HandlePool, raw: &str) -> (Option<String>, String) {
    match pool.ingest(raw) {
        Ok(IngestResult::Inline(text)) => (None, text),
        Ok(IngestResult::Paged(preview)) => (Some(preview.handle.clone()), preview.format_compact()),
        Err(e) => (None, format!("E:IO:{e}")),
    }
}

pub(crate) fn format_step_event(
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

pub(crate) fn fold_state_if_needed(st: &mut RuntimeState, task_id: &str) {
    let max_tokens = st.max_event_tokens;
    let Some(ctx) = st.contexts.get_mut(task_id) else {
        return;
    };
    let turn_seqs = st.turn_wal_seqs.get(task_id);
    fold_if_needed_with_seqs(
        &mut st.wal,
        ctx,
        st.file_versions.get_mut(task_id),
        turn_seqs,
        task_id,
        max_tokens,
    );
}

#[cfg(test)]
fn fold_if_needed(
    wal: &mut WalLog,
    ctx: &mut ContextManager,
    versions: Option<&mut FileVersionTable>,
    task_id: &str,
    max_tokens: usize,
) {
    fold_if_needed_with_seqs(wal, ctx, versions, None, task_id, max_tokens);
}

fn fold_if_needed_with_seqs(
    wal: &mut WalLog,
    ctx: &mut ContextManager,
    versions: Option<&mut FileVersionTable>,
    turn_seqs: Option<&HashMap<u32, u64>>,
    task_id: &str,
    max_tokens: usize,
) {
    if let Some(ckpt) = ctx.maybe_fold(max_tokens) {
        if let Some(vt) = versions {
            vt.clear_sent_ranges();
            vt.retain_ranges_from_events(ctx.events());
        }
        let up_to_seq = ctx
            .first_retained_turn()
            .and_then(|first_kept| turn_seqs.and_then(|m| m.get(&first_kept).copied()))
            .map(|seq| seq.saturating_sub(1))
            .unwrap_or_else(|| wal.last_seq());
        let _ = wal.append(WalRecord::Checkpoint {
            task_id: task_id.to_string(),
            up_to_seq,
            snapshot: ckpt.serialize_json(),
        });
    }
}

fn apply_legacy_dsl_hints(
    goal: &str,
    turn: u32,
    edit_turn: u32,
    check_turn: u32,
    has_check_error: bool,
    checkpoint: &mut String,
) {
    if turn == 1 {
        if let Some((name, path)) = named_source_target(goal) {
            checkpoint.push_str(&format!(
                "\nN:Start with read {path} sym={name} to get the function body and version. Include other named files in the same read-only batch."
            ));
        }
    }
    if edit_turn == 0 && has_check_error {
        checkpoint.push_str(
            "\nN:Before the first patch, mentally run EACH failing input through parsing, validation and fallback returns. Which inputs never reach your new check? Which later branch can undo it? Cover all affected paths in one contiguous edit per file. Include unchanged lines between fixes."
        );
    }
    if turn > 1
        && edit_turn == 0
        && check_turn == 0
        && goal.split_whitespace().any(|w| w.eq_ignore_ascii_case("reproduce"))
        && goal.contains(" -m unittest")
    {
        checkpoint.push_str(
            "\nN:Reproduce before editing. Send the requested unittest command as a single reply starting with check test cmd=. No B:, step number, pipes or trailing R. A blocked batch did not run the test."
        );
    }
}

async fn execute_parallel_readonly_lookups(
    app: &AppContext,
    task_id: &str,
    calls: Vec<PrimitiveCall>,
) {
    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    for call in calls {
        match call {
            PrimitiveCall::Outline { path, depth } => {
                run_code_sync_step_inner(
                    st,
                    task_id,
                    RiskLevel::R0,
                    format!("outline {path}"),
                    4096,
                    false,
                    |ws, vt, _| outline_dir(ws, &path, depth, vt),
                );
            }
            PrimitiveCall::ReadCode { path, sym, range } => {
                let desc = PrimitiveCall::ReadCode {
                    path: path.clone(),
                    sym: sym.clone(),
                    range,
                }
                .to_dsl();
                run_code_sync_step_inner(
                    st,
                    task_id,
                    RiskLevel::R0,
                    desc,
                    8192,
                    false,
                    |ws, vt, limit| {
                        read_code_with_inline_limit(ws, &path, sym.as_deref(), range, vt, limit)
                    },
                );
            }
            PrimitiveCall::FindCode { pattern, kind, path } => {
                let desc = PrimitiveCall::FindCode {
                    pattern: pattern.clone(),
                    kind: kind.clone(),
                    path: path.clone(),
                }
                .to_dsl();
                run_code_sync_step_inner(
                    st,
                    task_id,
                    RiskLevel::R0,
                    desc,
                    4096,
                    false,
                    |ws, _, _| find_in_workspace_scoped(ws, &pattern, &kind, path.as_deref()),
                );
            }
            PrimitiveCall::MemRead { handle, query } => {
                let Some(task) = st.tasks.get_mut(task_id) else {
                    return;
                };
                let step_seq = task.allocate_step_seq();
                let cmd_desc = PrimitiveCall::MemRead {
                    handle: handle.clone(),
                    query: query.clone(),
                }
                .to_dsl();
                let _ = st.wal.append(WalRecord::StepBegin {
                    task_id: task_id.to_string(),
                    step_seq,
                    target: Target::Local,
                    cmd: cmd_desc,
                    risk: RiskLevel::R0,
                    idem_key: format!("{task_id}:{step_seq}"),
                });
                let (rc, digest, outcome) = match st.pool.mem_read(&handle, &query) {
                    Ok(text) => (Some(0), text, StepOutcome::Ok),
                    Err(e) => (Some(1), format!("E:MEM_READ:{e}"), StepOutcome::Error),
                };
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.to_string(),
                    step_seq,
                    rc,
                    handle: Some(handle),
                    digest: digest.clone(),
                    outcome,
                });
                if let Some(ctx) = st.contexts.get_mut(task_id) {
                    ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
                }
            }
            _ => {}
        }
    }
    fold_state_if_needed(st, task_id);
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
        reads: Mutex::new(BatchReads::default()),
    };
    let exec = BatchExecutor::new(&runner, &classifier);
    let execution = exec.execute(&prog).await;
    let reads = runner.reads.into_inner();
    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let result = execution
        .map_err(|e| format!("E:BATCH:{e}"))
        .and_then(|out| {
            let (br, line) = finalize_batch_return(&out, &mut st.pool)
                .map_err(|e| format!("E:IO:{e}"))?;
            if let Some(vt) = st.file_versions.get_mut(task_id) {
                for entry in &br.keep {
                    if let KeepValue::Inline(text) = &entry.value {
                        reads.confirm_inline(vt, text);
                    }
                }
            }
            Ok((out, line))
        });
    if let (Some(vt), Some(ctx)) = (st.file_versions.get(task_id), st.contexts.get_mut(task_id)) {
        ctx.set_current_files(vt.summary_entries());
    }

    let (exec_out, return_line) = match result {
        Ok(result) => result,
        Err(digest) => {
            let _ = st.wal.append(WalRecord::StepEnd {
                task_id: task_id.to_string(),
                step_seq,
                rc: Some(1),
                handle: None,
                digest: digest.clone(),
                outcome: StepOutcome::Error,
            });
            if let Some(ctx) = st.contexts.get_mut(task_id) {
                ctx.append_event(format_step_event(
                    step_seq,
                    StepOutcome::Error,
                    Some(1),
                    None,
                    &digest,
                ));
            }
            fold_state_if_needed(st, task_id);
            return;
        }
    };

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
        .is_some_and(|step| python_check::is_blocked_python(&step.cmd))
    {
        format!("{return_line}\nBlocked. Python did NOT run. For a requested test, reply with only check test cmd=python3 ... outside the batch. No B:, step number, pipes or R.")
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

    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            Some(if outcome == StepOutcome::Ok { 0 } else { 1 }),
            None,
            &digest,
        ));
    }
    fold_state_if_needed(st, task_id);
}

async fn execute_code_sync<F>(
    app: &AppContext,
    task_id: &str,
    risk: RiskLevel,
    cmd_desc: String,
    inline_limit: usize,
    op: F,
) where
    F: FnOnce(&Path, &mut FileVersionTable, usize) -> Result<String, fe_code::CodeError>,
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
    F: FnOnce(&Path, &mut FileVersionTable, usize) -> Result<String, fe_code::CodeError>,
{
    run_code_sync_step_inner(st, task_id, risk, cmd_desc, inline_limit, true, op);
}

fn run_code_sync_step_inner<F>(
    st: &mut RuntimeState,
    task_id: &str,
    risk: RiskLevel,
    cmd_desc: String,
    inline_limit: usize,
    fold_after: bool,
    op: F,
) where
    F: FnOnce(&Path, &mut FileVersionTable, usize) -> Result<String, fe_code::CodeError>,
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
    let (rc, digest, outcome, handle) = match op(&ws, vt, inline_limit) {
        Ok(text) => {
            let (handle_opt, compact) = if text.len() > inline_limit {
                ingest_output(&mut st.pool, &text)
            } else {
                (None, text)
            };
            (Some(0), compact, StepOutcome::Ok, handle_opt)
        }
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

    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.set_current_files(files_summary);
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
    }
    if fold_after {
        fold_state_if_needed(st, task_id);
    }
}

// Tie evidence to an actual check step, never to text in a shell command or tool output.
fn begin_code_check(task: &mut TaskState, wal: &mut WalLog, step_seq: u32) {
    task.begin_check(step_seq);
    let _ = wal.append(WalRecord::CodeCheck {
        task_id: task.task_id.clone(),
        step_seq,
    });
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
                    idem_key: format!("{task_id}:{step_seq}:code"),
                });
                begin_code_check(task, &mut st.wal, step_seq);
                task.finish_check(step_seq, StepOutcome::Error, &msg);
                let _ = st.wal.append(WalRecord::StepEnd {
                    task_id: task_id.to_string(),
                    step_seq,
                    rc: Some(1),
                    handle: None,
                    digest: msg.clone(),
                    outcome: StepOutcome::Error,
                });
                if let Some(ctx) = st.contexts.get_mut(task_id) {
                    ctx.append_event(format_step_event(
                        step_seq,
                        StepOutcome::Error,
                        Some(1),
                        None,
                        &msg,
                    ));
                }
                fold_state_if_needed(st, task_id);
                return;
            }
        };

        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: format!("check {kind}: {cmd_str}"),
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{step_seq}:code"),
        });
        begin_code_check(task, &mut st.wal, step_seq);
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

    if let Some(task) = st.tasks.get_mut(task_id) {
        task.finish_check(step_seq, outcome, &digest);
    }
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
    }
    fold_state_if_needed(st, task_id);
}

struct WorkspaceStepRunner {
    app: AppContext,
    task_id: String,
    reads: Mutex<BatchReads>,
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
                            self.reads.lock().await.read(&ws, &path, sym.as_deref(), range, vt)
                        }
                        PrimitiveCall::FindCode { pattern, kind, path } => {
                            find_in_workspace_scoped(&ws, &pattern, &kind, path.as_deref())
                        }
                        _ => unreachable!(),
                    };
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
                observe::begin("batch", cmd).skip("denied");
                return StepRunOutput {
                    rc: Some(1),
                    output: err.to_string(),
                    timed_out: false,
                };
            }

            let ws = self.app.state.lock().await.workspace.clone();
            let audit = observe::begin("batch", cmd);
            let result = fe_exec::process::run_observed_in(Some(&ws), cmd, timeout, || audit.spawned()).await;
            audit.finish(result.rc, &result.output, result.timed_out);
            result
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
            idem_key: format!("{task_id}:{step_seq}:code"),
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
            task.record_edit();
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
            if check_kind.is_some() {
                begin_code_check(task, &mut st.wal, step_seq);
            }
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
    if let Some(task) = st.tasks.get_mut(task_id) {
        task.finish_check(step_seq, outcome, &digest);
    }
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
    }
    fold_state_if_needed(st, task_id);
}

async fn execute_write_for_task(
    app: &AppContext,
    task_id: &str,
    path: String,
    base: Option<u32>,
    content: String,
    check_kind: Option<&str>,
    check_cmd: Option<&str>,
) {
    let (step_seq, ws, timeout_secs, write_res, resolved_check_cmd) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let base_desc = base.map_or_else(String::new, |b| format!(" base=v{b}"));
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: format!("write {path}{base_desc}"),
            risk: RiskLevel::R1,
            idem_key: format!("{task_id}:{step_seq}:code"),
        });

        let ws = st.workspace.clone();
        let timeout_secs = st.cmd_timeout_secs;
        let vt = st
            .file_versions
            .entry(task_id.to_string())
            .or_insert_with(FileVersionTable::new);

        let write_res = apply_write(&ws, &path, base, &content, vt);
        let files_summary = vt.summary_entries();

        if write_res.is_ok() {
            task.record_edit();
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

        let resolved_check_cmd = if write_res.is_ok() {
            if check_kind.is_some() {
                begin_code_check(task, &mut st.wal, step_seq);
            }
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

        (step_seq, ws, timeout_secs, write_res, resolved_check_cmd)
    };

    let (rc, digest, handle, outcome) = match write_res {
        Err(err) => (Some(1), err.to_string(), None, StepOutcome::Error),
        Ok(write_msg) => match resolved_check_cmd {
            None => (Some(0), write_msg, None, StepOutcome::Ok),
            Some(Err(e)) => (
                Some(1),
                format!("{write_msg} | {e}"),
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
                        format!("{write_msg} | E:TIMEOUT"),
                        None,
                        StepOutcome::Timeout,
                    )
                } else {
                    match parse_check_output(&combined, passed, &mut st.pool) {
                        Ok(parsed) => {
                            let mut digest = format!("{write_msg} | {}", parsed.compact_text);
                            let (rc, outcome) = if parsed.passed {
                                (0, StepOutcome::Ok)
                            } else {
                                digest.push_str("\nFile saved before verification. Fix or re-check before done.");
                                (1, StepOutcome::Error)
                            };
                            (Some(rc), digest, parsed.handle, outcome)
                        }
                        Err(e) => (
                            Some(1),
                            format!("{write_msg} | {e}"),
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
    if let Some(task) = st.tasks.get_mut(task_id) {
        task.finish_check(step_seq, outcome, &digest);
    }
    let _ = st.wal.append(WalRecord::StepEnd {
        task_id: task_id.to_string(),
        step_seq,
        rc,
        handle: handle.clone(),
        digest: digest.clone(),
        outcome,
    });
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(
            step_seq,
            outcome,
            rc,
            handle.as_deref(),
            &digest,
        ));
    }
    fold_state_if_needed(st, task_id);
}

async fn run_shell_in_dir(
    dir: &std::path::Path,
    cmd: &str,
    timeout_secs: u64,
) -> (bool, String, bool) {
    let audit = observe::begin("check", cmd);
    let out = fe_exec::process::run_observed_in(
        Some(dir),
        cmd,
        Duration::from_secs(timeout_secs),
        || audit.spawned(),
    )
    .await;
    audit.finish(out.rc, &out.output, out.timed_out);
    if out.timed_out {
        (false, "E:TIMEOUT".to_string(), true)
    } else {
        (out.rc == Some(0), out.output, false)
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
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
    }
    fold_state_if_needed(st, task_id);
}

// DeepSeek sometimes introduces one complete DSL action with a short paragraph.
// Never search inside observations, quoted text, examples, or multiple actions.
fn after_explanation(reply: &str) -> Option<&str> {
    let (intro, rest) = reply.split_once('\n')?;
    let intro = intro.strip_suffix('\r').unwrap_or(intro);
    let action = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    if intro.len() > 768
        || !intro.starts_with(char::is_uppercase)
        || !intro.ends_with(['.', ':', '。', '：'])
        || intro.contains(['<', '>', '\r'])
        || (intro.split_whitespace().next()?.contains(':') && !intro.starts_with("Reproduced: "))
        || reply.contains("```")
        || reply.to_ascii_lowercase().contains("tool_result")
        || action.starts_with(char::is_whitespace)
    {
        return None;
    }
    let verb = action.split_whitespace().next()?;
    match verb {
        "read" | "find" | "outline" | "mem_read" | "done" if !action.contains(['\n', '\r']) => {}
        "check" if python_check::complete_test(action) => {}
        "check" | "exec" if matches!(python_check::parse(action), Some(Ok(_))) => {}
        "patch" if action.ends_with(">>>END") => {
            // Do not promote arbitrary shell fragments in patch check headers.
            if let Some((_, cmd)) = action.lines().next()?.split_once("cmd=") {
                if !python_check::complete_test(&format!("check test cmd={cmd}")) {
                    return None;
                }
            }
        }
        _ if action.starts_with("B:") && action.ends_with("\nR") => {}
        _ => return None,
    }
    Some(action)
}

fn parse_model_action(raw: &str, allow_dsml: bool) -> Result<PrimitiveCall, fe_dsl::DslError> {
    let reply = normalize_llm_reply(raw);
    if is_tool_result_reply(&reply) {
        Err(fe_dsl::DslError::InvalidPrimitive(
            "tool-result blocks are observations. Return one bare DSL action using evidence already shown".into(),
        ))
    } else if let Some(action) = allow_dsml.then(|| after_explanation(&reply)).flatten() {
        parse_model_action(action, false)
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
        PrimitiveCall::FindCode {
            pattern,
            kind,
            path: None,
        } if kind == "def" => pattern,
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

// Suggest a symbol read only for an explicit source target in the user's
// opening request. Never search tool output for paths or issue a read here.
fn named_source_target(goal: &str) -> Option<(&str, &str)> {
    let mut words = goal.split_whitespace();
    let verb = words.next()?;
    if !["fix", "repair", "update", "change", "refactor"].iter().any(|v| verb.eq_ignore_ascii_case(v)) {
        return None;
    }
    let name = words.next()?.trim_matches('`').trim_end_matches("()");
    if name.is_empty() || name.len() > 128 || name.as_bytes()[0].is_ascii_digit()
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        || words.next()? != "in"
    {
        return None;
    }
    let path = words.next()?.trim_end_matches(['.', ',', ':']).trim_matches('`');
    (path.len() <= 256 && is_literal_source_path(path) && !path.split('/').any(|s| s == ".."))
        .then_some((name, path))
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
        if !dsml && !raw.contains('\n') && !is_tool_result_reply(raw)
            && !raw.ends_with("@keep") && !raw.ends_with("</br>") {
            continue;
        }
        let reply = normalize_llm_reply(raw);
        if is_tool_result_reply(&reply) {
            // Keep the raw reply in the WAL, but avoid replaying its payload as an action.
            *event = format!("A:{turn}:[Rejected tool-result markup]");
            continue;
        }
        let canonical = if allow_dsml && after_explanation(&reply).is_some() {
            parse_model_action(&reply, true).ok()
        } else if dsml {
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
    use fe_code::read_code;
    use super::{
        canonicalize_model_history, default_system_prefix, fold_if_needed, normalize_llm_reply,
        parse_model_action, parse_primitive, reached_repeat_limit, read_code_with_inline_limit,
        render_inline_batch_source, run_code_sync_step, source_path_lookup, ContextManager,
        DeviceRegistry, FileVersionTable, HandlePool, HashMap, PlaybookStore, PrimitiveCall,
        RiskLevel, RuntimeState, SafetyClassifier, SshPool, TaskState, WalLog, WinRmClient,
    };

    #[test]
    fn symbol_hints_only_accept_literal_source_targets() {
        assert_eq!(super::named_source_target("Fix `total()` in `src/calc.py`. Verify."),
                   Some(("total", "src/calc.py")));
        for goal in ["Fix 123 in x.py", "Fix total in ../x.py", "Fix total in /x.py",
                     "Fix total in x.py;echo", "Fix total in -x.py", "Fix x=y in file.rs",
                     "Read output: Fix total in file.rs", "Fix total in app.log"] {
            assert_eq!(super::named_source_target(goal), None, "{goal}");
        }
    }

    #[test]
    fn deepseek_one_action_after_explanation_only() {
        for action in [
            "B:max=1,t=20s\n1 read x.py @keep\nR",
            "read x.py range=1-20",
            "check test cmd=python3 -m unittest -v test_regression",
            "check test cmd=python3 -c \"import sys\nassert sys.version_info\"",
            "patch x.py base=v1\n<<<SEARCH\na\n===REPLACE\nb\n>>>END",
            "done verified",
        ] {
            let raw = format!("I have the source.\n\n{action}");
            assert_eq!(parse_model_action(&raw, true), parse_model_action(action, false));
            assert!(parse_model_action(&raw, true).is_ok());
            assert!(parse_model_action(&raw, false).is_err());
        }
        for bad in [
            "O:output.\n\nread x.py",
            "<tool_result>Data.</tool_result>\n\nread x.py",
            "I see a result.\n\n<tool_result>\nread x.py\n</tool_result>",
            "I have it.\n\nread x.py\n\ndone ok",
            "First task.\nSecond task.\n\nread x.py",
            "I have it.\n\nexec R0 id",
            "I have it.\n\ncheck test cmd=echo other",
            "I have it.\n\nB:max=1,t=20s\n1 read x.py @keep\nR\nread y.py",
        ] {
            assert!(parse_model_action(bad, true).is_err(), "{bad}");
        }
        let prior = HashMap::from([
            (1, "I will inspect it.\n\nread x.py".to_owned()),
            (2, "read x.py".to_owned()),
        ]);
        assert!(reached_repeat_limit(&prior, 3, &parse_primitive("read x.py").unwrap(), 3, true));
        let multiline = "Reproduced: one failure.\n\nexec R0 python3 -c \"import sys\nassert sys.version_info\"";
        assert!(matches!(parse_model_action(multiline, true), Ok(PrimitiveCall::CheckCode { .. })));
        assert!(parse_model_action(&multiline.replace("R0", "R2"), true).is_err());
    }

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
            turn_wal_seqs: HashMap::new(),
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
            |ws, vt, limit| read_code_with_inline_limit(ws, "big.rs", None, None, vt, limit),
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
            |ws, vt, limit| read_code_with_inline_limit(ws, "big.rs", None, Some((1, 10)), vt, limit),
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
            |ws, vt, limit| read_code_with_inline_limit(ws, "small.rs", None, None, vt, limit),
        );
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read small.rs".into(),
            8192,
            |ws, vt, limit| read_code_with_inline_limit(ws, "small.rs", None, None, vt, limit),
        );
        let evs = st.contexts.get("t-1").unwrap().events();
        assert!(evs.last().unwrap().contains("=same F:small.rs#v1 L1-3"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sliding_fold_and_wal_recovery_restore_file_versions_and_retained_ranges() {
        use fe_wal::WalRecord;
        let dir = std::env::temp_dir().join(format!("fe-recover-inv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(dir.join("a.py"), "def a():\n    return 1\n").unwrap();
        std::fs::write(dir.join("b.py"), "def b():\n    return 2\n").unwrap();

        let mut st = RuntimeState {
            data_dir: data_dir.clone(),
            wal: WalLog::open(&data_dir.join("wal.bin")).unwrap(),
            pool: HandlePool::open(&data_dir).unwrap(),
            tasks: HashMap::from([("t-1".into(), TaskState::new("t-1", "fix b.py"))]),
            contexts: HashMap::from([(
                "t-1".into(),
                ContextManager::new(fe_llm::native_system_prefix(), "fix b.py"),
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
            turn_wal_seqs: HashMap::new(),
            next_task_num: 2,
            max_event_tokens: 200,
            cmd_timeout_secs: 60,
        };
        let _ = st.wal.append(WalRecord::TaskCreated {
            task_id: "t-1".into(),
            goal: "fix b.py".into(),
        });

        // Turn 1: read a.py (padded so turn 2 triggers sliding-window fold).
        let fc1 = format!(
            "FC:{{\"id\":\"c1\",\"type\":\"function\",\"function\":{{\"name\":\"read\",\"arguments\":\"{{\\\"path\\\":\\\"a.py\\\"}}\"}}}}"
        );
        let e1 = st
            .wal
            .append(WalRecord::LlmResponse {
                task_id: "t-1".into(),
                turn: 1,
                response_text: fc1.clone(),
                output_tokens: 20,
            })
            .unwrap();
        st.turn_wal_seqs.entry("t-1".into()).or_default().insert(1, e1.seq);
        st.contexts.get_mut("t-1").unwrap().append_event(format!("A:1:{fc1}"));
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read a.py".into(),
            8192,
            |ws, vt, limit| {
                let out = read_code_with_inline_limit(ws, "a.py", None, None, vt, limit)?;
                Ok(format!("{out}\n{}", "# pad\n".repeat(120)))
            },
        );

        // Turn 2: write new script c.vim (records FileVersion v1 in WAL) + read b.py (stays in sliding window).
        let fc2 = "FC:{\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"b.py\\\"}\"}}".to_string();
        let e2 = st
            .wal
            .append(WalRecord::LlmResponse {
                task_id: "t-1".into(),
                turn: 2,
                response_text: fc2.clone(),
                output_tokens: 20,
            })
            .unwrap();
        st.turn_wal_seqs.entry("t-1".into()).or_default().insert(2, e2.seq);
        st.contexts.get_mut("t-1").unwrap().append_event(format!("A:2:{fc2}"));
        {
            let vt = st.file_versions.entry("t-1".into()).or_default();
            fe_code::apply_write(&dir, "c.vim", None, ":wq\n", vt).unwrap();
            fe_code::apply_write(&dir, "c.vim", Some(1), ":%s/1/2/g\n:wq\n", vt).unwrap();
            let rec = vt.get("c.vim").unwrap().clone();
            let _ = st.wal.append(WalRecord::FileVersion {
                task_id: "t-1".into(),
                path: rec.path,
                hash: rec.hash,
                version: rec.version,
                sent_ranges: rec.sent_ranges,
            });
        }
        run_code_sync_step(
            &mut st,
            "t-1",
            RiskLevel::R0,
            "read b.py".into(),
            8192,
            |ws, vt, limit| read_code_with_inline_limit(ws, "b.py", None, None, vt, limit),
        );

        let live_sections = st.contexts.get("t-1").unwrap().render_sections();
        assert!(!live_sections.events.is_empty());

        let (entries, _) = st.wal.replay().unwrap();
        let (_, rec_contexts, rec_versions, _, _, _, _) =
            super::recover_all_tasks(&entries, &dir, true);
        let rebuilt_sections = rec_contexts.get("t-1").unwrap().render_sections();
        assert_eq!(live_sections.prompt_hash(), rebuilt_sections.prompt_hash());

        let rec_vt = rec_versions.get("t-1").unwrap();
        assert_eq!(rec_vt.get("c.vim").unwrap().version, 2);
        assert_eq!(rec_vt.sent_ranges("b.py"), vec![(1, 2)]);
        assert!(rec_vt.sent_ranges("a.py").is_empty());

        // Also check parse_runtime_actions for parallel native lookups vs single write.
        let par = "FC:{\"id\":\"k1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.py\\\"}\"},\"extra\":[{\"id\":\"k2\",\"type\":\"function\",\"function\":{\"name\":\"find\",\"arguments\":\"{\\\"pattern\\\":\\\"b\\\",\\\"path\\\":\\\".\\\"}\"}}]}";
        assert_eq!(super::parse_runtime_actions(par, false, true).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeat_limit_detects_short_cycles_including_parse_errors() {
        let fc_read = "FC:{\"id\":\"r\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.py\\\"}\"}}";
        let fc_exec1 = "FC:{\"id\":\"e1\",\"type\":\"function\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"echo 1\\\",\\\"risk\\\":\\\"R0\\\"}\"}}";
        let fc_reject = "FC:rejected:exec cmd must be one line (no newlines); use probe for multiline read-only Python scripts";
        let fc_exec2 = "FC:{\"id\":\"e2\",\"type\":\"function\",\"function\":{\"name\":\"exec\",\"arguments\":\"{\\\"cmd\\\":\\\"echo 2\\\",\\\"risk\\\":\\\"R0\\\"}\"}}";
        let read_act = super::parse_runtime_actions(fc_read, false, true).unwrap();
        let exec2_act = super::parse_runtime_actions(fc_exec2, false, true).unwrap();

        let mut cached = HashMap::new();
        cached.insert(1, fc_read.to_string());
        cached.insert(2, fc_exec1.to_string());
        cached.insert(3, fc_reject.to_string());
        cached.insert(4, fc_exec2.to_string());
        // 2nd occurrence of read at turn 5 must not stop yet for limit=3.
        assert!(!super::repeated_actions(&cached, 5, &read_act, 3, false, true));

        cached.insert(5, fc_read.to_string());
        cached.insert(6, fc_exec1.to_string());
        cached.insert(7, fc_reject.to_string());
        cached.insert(8, fc_exec2.to_string());
        // 3rd occurrence of read at turn 9 closes 2 full 4-turn cycles -> stop!
        assert!(super::repeated_actions(&cached, 9, &read_act, 3, false, true));
        // A different action at turn 9 must not trigger the cycle guard.
        assert!(!super::repeated_actions(&cached, 9, &exec2_act, 3, false, true));

        // Breaking one step inside the previous cycle must prevent triggering.
        cached.insert(7, fc_exec1.to_string());
        assert!(!super::repeated_actions(&cached, 9, &read_act, 3, false, true));
    }

    #[test]
    fn turn_loop_checks_actual_turns_not_loop_iters() {
        assert!(!super::should_stop_turn_loop(40, false, 70));
        assert!(super::should_stop_turn_loop(64, false, 0));
        assert!(!super::should_stop_turn_loop(64, true, 0));
        assert!(super::should_stop_turn_loop(10, false, super::MAX_TASK_TURNS * 4));
    }

    #[test]
    fn recover_ignores_explore_subagent_responses() {
        use super::{RiskLevel, Target, WalEntry, WalRecord};
        let entries = vec![
            WalEntry {
                seq: 1,
                ts_ms: 1,
                record: WalRecord::TaskCreated {
                    task_id: "t-1".into(),
                    goal: "fix bug".into(),
                },
            },
            WalEntry {
                seq: 2,
                ts_ms: 2,
                record: WalRecord::StepBegin {
                    task_id: "t-1".into(),
                    step_seq: 1,
                    target: Target::Local,
                    cmd: "explore find bug".into(),
                    risk: RiskLevel::R0,
                    idem_key: "t-1:1:explore".into(),
                },
            },
            WalEntry {
                seq: 3,
                ts_ms: 3,
                record: WalRecord::ExploreLlmResponse {
                    task_id: "t-1".into(),
                    parent_step_seq: 1,
                    sub_turn: 1,
                    response_text: "done subagent finished".into(),
                    output_tokens: 12,
                },
            },
        ];
        let ws = std::env::temp_dir().join(format!("ferrite-recover-exp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let (tasks, contexts, _, _, _, total_turns, unstarted) =
            super::recover_all_tasks(&entries, &ws, true);
        let _ = std::fs::remove_dir_all(&ws);
        let task = &tasks["t-1"];
        assert!(task.cached_responses.is_empty());
        // Sub-agent turns still count toward the parent's turn budget, as they do live.
        assert_eq!(task.turns, 1);
        assert_eq!(total_turns, 0);
        assert!(!unstarted.contains_key("t-1"));
        assert!(contexts["t-1"].events().is_empty());
    }

    #[test]
    fn holdout01_short_cycle_replay_stops_before_64_turns() {
        // Synthetic 3-turn repeating sequence modeled after the shape of
        // holdout_01 r=3 (read -> exec -> parse error), not the raw log.
        // Short-cycle detection at limit=3 must stop on turn 7 rather than burning all 64 turns.
        let fc_read = r#"FC:{"id":"r","type":"function","function":{"name":"read","arguments":"{\"path\":\"solver.py\"}"}}"#;
        let fc_exec = r#"FC:{"id":"e","type":"function","function":{"name":"exec","arguments":"{\"cmd\":\"python3 -m pytest\",\"risk\":\"R0\"}"}}"#;
        let fc_reject = "FC:rejected:exec cmd must be one line (no newlines); use probe for multiline read-only Python scripts";
        let pattern = [fc_read, fc_exec, fc_reject];

        let mut cached = HashMap::new();
        let mut stopped_turn = None;
        for turn in 1..=64u32 {
            let reply = pattern[((turn - 1) as usize) % pattern.len()];
            cached.insert(turn, reply.to_string());
            if let Ok(actions) = super::parse_runtime_actions(reply, false, true) {
                if super::repeated_actions(&cached, turn, &actions, 3, false, true) {
                    stopped_turn = Some(turn);
                    break;
                }
            }
        }
        assert_eq!(stopped_turn, Some(7), "expected short-cycle stop at turn 7");
    }

    #[test]
    fn recover_mid_explore_crash_preserves_turn_budget_without_polluting_parent() {
        use super::{RiskLevel, Target, WalEntry, WalRecord};
        let parent_explore = r#"FC:{"id":"p1","type":"function","function":{"name":"explore","arguments":"{\"goal\":\"find bug\",\"max_turns\":4}"}}"#;
        let entries = vec![
            WalEntry {
                seq: 1,
                ts_ms: 1,
                record: WalRecord::TaskCreated {
                    task_id: "t-1".into(),
                    goal: "fix bug".into(),
                },
            },
            WalEntry {
                seq: 2,
                ts_ms: 2,
                record: WalRecord::LlmResponse {
                    task_id: "t-1".into(),
                    turn: 1,
                    response_text: parent_explore.into(),
                    output_tokens: 15,
                },
            },
            WalEntry {
                seq: 3,
                ts_ms: 3,
                record: WalRecord::StepBegin {
                    task_id: "t-1".into(),
                    step_seq: 1,
                    target: Target::Local,
                    cmd: "explore find bug".into(),
                    risk: RiskLevel::R0,
                    idem_key: "t-1:1:explore".into(),
                },
            },
            WalEntry {
                seq: 4,
                ts_ms: 4,
                record: WalRecord::ExploreLlmResponse {
                    task_id: "t-1".into(),
                    parent_step_seq: 1,
                    sub_turn: 1,
                    response_text: "find needle".into(),
                    output_tokens: 10,
                },
            },
            WalEntry {
                seq: 5,
                ts_ms: 5,
                record: WalRecord::ExploreStep {
                    task_id: "t-1".into(),
                    parent_step_seq: 1,
                    sub_step_seq: 1,
                    cmd: "find needle".into(),
                    rc: Some(0),
                    handle: None,
                    digest: "solver.py:1".into(),
                    outcome: super::StepOutcome::Ok,
                },
            },
            WalEntry {
                seq: 6,
                ts_ms: 6,
                record: WalRecord::ExploreLlmResponse {
                    task_id: "t-1".into(),
                    parent_step_seq: 1,
                    sub_turn: 2,
                    response_text: "done subagent finished".into(),
                    output_tokens: 12,
                },
            },
        ];
        let ws = std::env::temp_dir().join(format!(
            "ferrite-recover-mid-explore-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&ws);
        std::fs::create_dir_all(&ws).unwrap();
        let (tasks, contexts, _, _, _, total_turns, unstarted) =
            super::recover_all_tasks(&entries, &ws, true);
        let _ = std::fs::remove_dir_all(&ws);

        let task = &tasks["t-1"];
        assert_eq!(task.turns, 3, "1 parent + 2 explore sub-turns");
        assert_eq!(task.cached_responses.len(), 1);
        assert_eq!(task.cached_responses[&1], parent_explore);
        assert_eq!(total_turns, 1);
        assert!(!unstarted.contains_key("t-1"));
        assert_eq!(task.pending_recovery.len(), 1);
        assert_eq!(task.pending_recovery[0].idem_key, "t-1:1:explore");
        assert_eq!(contexts["t-1"].events().len(), 1);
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
    if let Some(ctx) = st.contexts.get_mut(task_id) {
        ctx.append_event(format_step_event(step_seq, outcome, rc, None, &digest));
    }
    fold_state_if_needed(st, task_id);
}
