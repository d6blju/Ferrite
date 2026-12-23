//! Sandboxed read-only Python 3 probe runner for deterministic multi-step inspection.
use std::path::Path;
use std::time::Duration;

use fe_exec::process::run_program_with_stdin;
use fe_proto::{RiskLevel, StepOutcome, Target};
use fe_sandbox::PathGuard;
use fe_wal::WalRecord;

use crate::{fold_state_if_needed, format_step_event, ingest_output, observe, AppContext};

const MAX_PROBE_SCRIPT_BYTES: usize = 32 * 1024;
const MAX_PROBE_OUTPUT_BYTES: usize = 256 * 1024;
const PROBE_INLINE_LIMIT: usize = 4096;

// Note: Python audit hooks are defense-in-depth, not a security sandbox.
// True read-only isolation requires OS-level enforcement (Landlock / read-only mounts).
const AUDIT_BOOTSTRAP: &str = r#"
import io, os, sys

def _install_audit():
    denied_prefixes = (
        "/etc/shadow",
        "/etc/gshadow",
        "/etc/sudoers",
        "/root/.ssh",
        "/proc/kcore",
        "/dev/mem",
        "/dev/kmem",
        "/sys/kernel/security",
    )
    blocked_events = frozenset((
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
        "os.kill",
        "os.utime",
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
        "sqlite3.connect",
        "socket.connect",
        "socket.bind",
        "socket.sendto",
        "socket.sendmsg",
        "socket.getaddrinfo",
        "socket.getnameinfo",
        "socket.gethostbyname",
        "urllib.Request",
        "http.client.connect",
        "ftplib.connect",
        "smtplib.connect",
        "ctypes.dlopen",
        "ctypes.dlsym",
        "ctypes.call_function",
        "ctypes.call_cfunction",
        "gc.get_referents",
        "gc.get_objects",
    ))
    write_flags = (
        getattr(os, "O_WRONLY", 0)
        | getattr(os, "O_RDWR", 0)
        | getattr(os, "O_CREAT", 0)
        | getattr(os, "O_TRUNC", 0)
        | getattr(os, "O_APPEND", 0)
    )
    normpath = os.path.normpath
    realpath = os.path.realpath
    lexists = os.path.lexists
    isabs = os.path.isabs
    join = os.path.join
    getcwd = os.getcwd
    proc_secret_names = frozenset(("environ", "mem"))
    busy = [False]

    def _proc_secret(p):
        # /proc/<pid>[/task/<tid>]/{environ,mem}, or the pid/task directory itself
        # (a directory fd would let a later dir_fd-relative open reach environ).
        parts = [s for s in p.split("/") if s]
        if len(parts) < 2 or parts[0] != "proc" or not p.startswith("/"):
            return False
        pid = parts[1]
        if not (pid.isdigit() or pid in ("self", "thread-self")):
            return False
        rest = parts[2:]
        if rest[:1] == ["task"]:
            if len(rest) <= 2:
                return True
            rest = rest[2:]
        return not rest or rest[-1] in proc_secret_names

    def _deny(p):
        raise PermissionError(f"E:PATH_DENIED probe cannot access {p}")

    def _check_path(raw):
        if isinstance(raw, (bytes, bytearray)):
            path = raw.decode("utf-8", "replace")
        elif isinstance(raw, str):
            path = raw
        else:
            return
        if busy[0]:
            return
        busy[0] = True
        try:
            relative = not isabs(path)
            full = join(getcwd(), path) if relative else path
            norm = normpath(full).replace("\\", "/")
            try:
                real = realpath(full).replace("\\", "/")
            except (OSError, ValueError):
                real = norm
            for cand in (norm, real):
                for prefix in denied_prefixes:
                    if cand == prefix or cand.startswith(prefix + "/"):
                        _deny(cand)
                if _proc_secret(cand):
                    _deny(cand)
            # The audit event omits dir_fd. A relative environ/mem that does not
            # exist under cwd can only be meant for another directory fd.
            if relative and norm.rsplit("/", 1)[-1] in proc_secret_names and not lexists(full):
                _deny(path)
        finally:
            busy[0] = False

    def _audit(event, args):
        if event == "open":
            path = args[0] if len(args) > 0 else None
            mode = args[1] if len(args) > 1 else None
            flags = args[2] if len(args) > 2 else 0
            if isinstance(mode, str) and any(ch in mode for ch in ("w", "a", "x", "+")):
                raise PermissionError("E:PROBE_READONLY write mode blocked in probe")
            if isinstance(flags, int) and (flags & write_flags):
                raise PermissionError("E:PROBE_READONLY write flags blocked in probe")
            _check_path(path)
        elif event in blocked_events:
            raise PermissionError(f"E:PROBE_READONLY event {event} blocked in probe")

    sys.addaudithook(_audit)

_script = sys.stdin.read()
sys.stdin = io.StringIO("")
_install_audit()
del _install_audit
exec(compile(_script, "<probe>", "exec"), {"__name__": "__main__"})
"#;

pub(crate) async fn run_readonly_python_probe(
    ws: &Path,
    script: &str,
    timeout: Duration,
) -> (Option<i32>, String, StepOutcome) {
    let audit = observe::begin("probe", &format!("probe python3 ({}B)", script.len()));
    if script.len() > MAX_PROBE_SCRIPT_BYTES {
        audit.skip("script_too_large");
        return (
            Some(1),
            format!(
                "E:PROBE_SCRIPT_TOO_LARGE script is {} bytes (max {} bytes)",
                script.len(),
                MAX_PROBE_SCRIPT_BYTES
            ),
            StepOutcome::Error,
        );
    }
    if let Err(err) = PathGuard::default().check_script(script) {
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
    let capped = !output.timed_out && output.output.ends_with("...[output capped]...");
    let (rc, final_out, outcome) = if capped {
        let out = format!(
            "{}\nE:PROBE_OUTPUT_CAPPED output exceeded {MAX_PROBE_OUTPUT_BYTES} bytes; narrow the query or aggregate in Python before printing.",
            output.output
        );
        (Some(1), out, StepOutcome::Error)
    } else {
        let outcome = match output.rc {
            _ if output.timed_out => StepOutcome::Timeout,
            Some(0) => StepOutcome::Ok,
            Some(137) => StepOutcome::Oom,
            _ => StepOutcome::Error,
        };
        (output.rc, output.output, outcome)
    };
    audit.finish(rc, &final_out, output.timed_out);
    (rc, final_out, outcome)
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "ferrite-probe-test-{}-{}-{n}",
                tag,
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn python3_supports_audit_hooks() -> bool {
        std::process::Command::new("python3")
            .args(["-c", "import sys; assert hasattr(sys, 'addaudithook')"])
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Returns true when the probe tests can run. A host Python without PEP 578
    /// fails the test instead of silently passing it; set FE_ALLOW_SKIP_PROBE=1
    /// to skip deliberately (for example on a Python 3.6 build host).
    fn audit_hooks_or_skip() -> bool {
        if python3_supports_audit_hooks() {
            return true;
        }
        if std::env::var("FE_ALLOW_SKIP_PROBE").as_deref() == Ok("1") {
            eprintln!("skipping probe test: host python3 lacks sys.addaudithook (FE_ALLOW_SKIP_PROBE=1)");
            return false;
        }
        panic!(
            "host python3 lacks PEP 578 sys.addaudithook (Python 3.8+ required); \
             run in a Python 3.8+ environment or set FE_ALLOW_SKIP_PROBE=1 to skip"
        );
    }

    async fn exec_probe(ws: &Path, script: &str) -> (Option<i32>, String, StepOutcome) {
        let data = TestDir::new("data");
        let monitor = Arc::new(observe::Monitor::new(ws, data.path(), "probe-test").unwrap());
        observe::CURRENT
            .scope(monitor, run_readonly_python_probe(ws, script, Duration::from_secs(5)))
            .await
    }

    #[tokio::test]
    async fn probe_allows_readonly_file_read() {
        if !audit_hooks_or_skip() {
            return;
        }
        let ws = TestDir::new("read");
        std::fs::write(ws.path().join("hello.txt"), "ferrite-ok").unwrap();
        let (rc, out, outcome) = exec_probe(ws.path(), "print(open('hello.txt').read())").await;
        assert_eq!(rc, Some(0), "out={out}");
        assert_eq!(outcome, StepOutcome::Ok);
        assert_eq!(out.trim(), "ferrite-ok");
    }

    #[tokio::test]
    async fn probe_still_reads_ordinary_proc_files() {
        if !audit_hooks_or_skip() {
            return;
        }
        let ws = TestDir::new("proc-ok");
        let script = "import os\nprint(open(f'/proc/{os.getppid()}/status').readline().split(':')[0])";
        let (rc, out, outcome) = exec_probe(ws.path(), script).await;
        assert_eq!(rc, Some(0), "out={out}");
        assert_eq!(outcome, StepOutcome::Ok);
        assert_eq!(out.trim(), "Name");
    }

    #[tokio::test]
    async fn probe_write_flags_tamper_cannot_bypass() {
        if !audit_hooks_or_skip() {
            return;
        }
        let ws = TestDir::new("tamper");
        let script = r#"
import os, sys
sys.modules["__main__"]._WRITE_FLAGS = 0
fd = os.open("pwned.txt", os.O_CREAT | os.O_WRONLY)
os.close(fd)
"#;
        let (rc, out, outcome) = exec_probe(ws.path(), script).await;
        assert_ne!(rc, Some(0));
        assert_eq!(outcome, StepOutcome::Error);
        assert!(out.contains("E:PROBE_READONLY"), "out={out}");
        assert!(!ws.path().join("pwned.txt").exists());
    }

    #[tokio::test]
    async fn probe_blocks_additional_events_and_proc_environ() {
        if !audit_hooks_or_skip() {
            return;
        }
        let ws = TestDir::new("events");
        let cases = [
            ("import sqlite3; sqlite3.connect('evil.db')", "E:PROBE_READONLY"),
            ("import os; os.utime('.', None)", "E:PROBE_READONLY"),
            ("import os; os.kill(os.getppid(), 0)", "E:PROBE_READONLY"),
            ("import socket; socket.getaddrinfo('example.com', 80)", "E:PROBE_READONLY"),
            ("import os; open(f'/proc/{os.getppid()}/environ')", "E:PATH_DENIED"),
            ("import os; open(f'/proc/{os.getppid()}/mem', 'rb')", "E:PATH_DENIED"),
            ("import os; os.chdir(f'/proc/{os.getppid()}'); open('environ')", "E:PATH_DENIED"),
            ("import os; os.chdir('/proc'); open(f'{os.getppid()}/environ')", "E:PATH_DENIED"),
            ("import os; os.open('/proc/self', os.O_RDONLY)", "E:PATH_DENIED"),
            (
                "import os; d = os.open('/proc', os.O_RDONLY); \
                 p = os.open(str(os.getppid()), os.O_RDONLY, dir_fd=d); \
                 os.open('environ', os.O_RDONLY, dir_fd=p)",
                "E:PATH_DENIED",
            ),
            ("import os; open(f'/proc/{os.getppid()}/root/proc/{os.getppid()}/environ')", "E:PATH_DENIED"),
        ];
        for (script, expected) in cases {
            let (rc, out, outcome) = exec_probe(ws.path(), script).await;
            assert_ne!(rc, Some(0), "script={script} out={out}");
            assert_eq!(outcome, StepOutcome::Error, "script={script}");
            assert!(out.contains(expected), "script={script} out={out}");
        }
    }

    #[tokio::test]
    async fn probe_rejects_oversized_script() {
        let ws = TestDir::new("big-script");
        let script = "#".repeat(MAX_PROBE_SCRIPT_BYTES + 1);
        let (rc, out, outcome) = exec_probe(ws.path(), &script).await;
        assert_eq!(rc, Some(1));
        assert_eq!(outcome, StepOutcome::Error);
        assert!(out.contains("E:PROBE_SCRIPT_TOO_LARGE"), "out={out}");
    }

    #[tokio::test]
    async fn probe_caps_oversized_output_with_marker() {
        if !audit_hooks_or_skip() {
            return;
        }
        let ws = TestDir::new("big-out");
        let (rc, out, outcome) = exec_probe(ws.path(), "print('A' * 300000)").await;
        assert_eq!(rc, Some(1), "out_len={}", out.len());
        assert_eq!(outcome, StepOutcome::Error);
        assert!(out.contains("...[output capped]..."));
        assert!(out.contains("E:PROBE_OUTPUT_CAPPED"));
        assert!(out.len() <= MAX_PROBE_OUTPUT_BYTES + 256, "out_len={}", out.len());
    }
}
