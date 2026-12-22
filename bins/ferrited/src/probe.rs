//! Sandboxed read-only Python 3 probe runner for deterministic multi-step inspection.
use std::path::Path;
use std::time::Duration;

use fe_exec::process::run_program_with_stdin;
use fe_proto::{RiskLevel, StepOutcome, Target};
use fe_sandbox::PathGuard;
use fe_wal::WalRecord;

use crate::{fold_state_if_needed, format_step_event, ingest_output, observe, AppContext};

const MAX_PROBE_OUTPUT_BYTES: usize = 256 * 1024;
const PROBE_INLINE_LIMIT: usize = 4096;

const AUDIT_BOOTSTRAP: &str = r#"
import io, os, sys

_DENIED_PREFIXES = (
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/root/.ssh",
    "/proc/kcore",
    "/dev/mem",
    "/dev/kmem",
    "/sys/kernel/security",
)
_BLOCKED_EVENTS = frozenset((
    "os.remove",
    "os.unlink",
    "os.rmdir",
    "os.mkdir",
    "os.rename",
    "os.replace",
    "os.chmod",
    "os.chown",
    "os.link",
    "os.symlink",
    "os.truncate",
    "os.system",
    "os.posix_spawn",
    "os.fork",
    "os.exec",
    "subprocess.Popen",
    "shutil.rmtree",
    "shutil.copyfile",
    "shutil.move",
    "shutil.make_archive",
    "shutil.unpack_archive",
    "socket.connect",
    "socket.bind",
    "socket.sendto",
    "socket.sendmsg",
    "urllib.Request",
    "http.client.connect",
    "ftplib.connect",
    "smtplib.connect",
    "ctypes.dlopen",
    "ctypes.dlsym",
    "ctypes.call_function",
    "ctypes.call_cfunction",
))
_WRITE_FLAGS = (
    getattr(os, "O_WRONLY", 0)
    | getattr(os, "O_RDWR", 0)
    | getattr(os, "O_CREAT", 0)
    | getattr(os, "O_TRUNC", 0)
    | getattr(os, "O_APPEND", 0)
)

def _check_path(raw):
    if isinstance(raw, (bytes, bytearray)):
        path = raw.decode("utf-8", "replace")
    elif isinstance(raw, str):
        path = raw
    else:
        return
    norm = path.replace("\\", "/")
    for prefix in _DENIED_PREFIXES:
        if norm == prefix or norm.startswith(prefix + "/"):
            raise PermissionError(f"E:PATH_DENIED probe cannot access {norm}")

def _audit(event, args):
    if event == "open":
        path = args[0] if len(args) > 0 else None
        mode = args[1] if len(args) > 1 else None
        flags = args[2] if len(args) > 2 else 0
        if isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x", "+")):
            raise PermissionError("E:PROBE_READONLY write mode blocked in probe")
        if isinstance(flags, int) and (flags & _WRITE_FLAGS):
            raise PermissionError("E:PROBE_READONLY write flags blocked in probe")
        _check_path(path)
    elif event in _BLOCKED_EVENTS:
        raise PermissionError(f"E:PROBE_READONLY event {event} blocked in probe")

_script = sys.stdin.read()
sys.stdin = io.StringIO("")
sys.addaudithook(_audit)
exec(compile(_script, "<probe>", "exec"), {"__name__": "__main__"})
"#;

pub(crate) async fn run_readonly_python_probe(
    ws: &Path,
    script: &str,
    timeout: Duration,
) -> (Option<i32>, String, StepOutcome) {
    let audit = observe::begin("probe", &format!("probe python3 ({}B)", script.len()));
    if let Err(err) = PathGuard::default().check_command(script) {
        audit.skip("denied");
        return (Some(1), err.to_string(), StepOutcome::Error);
    }

    let env = [
        ("PATH", "/usr/bin:/bin"),
        ("LANG", "C.UTF-8"),
        ("PYTHONDONTWRITEBYTECODE", "1"),
        ("PYTHONNOUSERSITE", "1"),
        ("PYTHONIOENCODING", "utf-8"),
    ];
    let output = run_program_with_stdin(
        ws,
        "python3",
        &["-B", "-c", AUDIT_BOOTSTRAP],
        &env,
        script.as_bytes(),
        timeout,
        MAX_PROBE_OUTPUT_BYTES,
        || audit.spawned(),
    )
    .await;
    audit.finish(output.rc, &output.output, output.timed_out);
    let outcome = match output.rc {
        _ if output.timed_out => StepOutcome::Timeout,
        Some(0) => StepOutcome::Ok,
        Some(137) => StepOutcome::Oom,
        _ => StepOutcome::Error,
    };
    (output.rc, output.output, outcome)
}

pub(crate) async fn execute_probe_for_task(
    app: &AppContext,
    task_id: &str,
    script: String,
    timeout_s: Option<u64>,
) {
    let (step_seq, ws, timeout) = {
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let Some(task) = st.tasks.get_mut(task_id) else {
            return;
        };
        let step_seq = task.allocate_step_seq();
        let cmd_desc = format!("probe python3 ({}B)", script.len());
        let _ = st.wal.append(WalRecord::StepBegin {
            task_id: task_id.to_string(),
            step_seq,
            target: Target::Local,
            cmd: cmd_desc,
            risk: RiskLevel::R0,
            idem_key: format!("{task_id}:{step_seq}:probe"),
        });
        let max_secs = st.cmd_timeout_secs.max(1);
        let secs = timeout_s
            .unwrap_or_else(|| max_secs.min(30))
            .clamp(1, max_secs);
        (step_seq, st.workspace.clone(), Duration::from_secs(secs))
    };

    let (rc, raw_out, outcome) = run_readonly_python_probe(&ws, &script, timeout).await;

    let mut guard = app.state.lock().await;
    let st = &mut *guard;
    let (handle, digest) = if raw_out.len() > PROBE_INLINE_LIMIT {
        ingest_output(&mut st.pool, &raw_out)
    } else {
        (None, raw_out)
    };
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
