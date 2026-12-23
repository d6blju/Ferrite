//! Local process supervision. A timeout retains the bytes already read.
use crate::executor::StepRunOutput;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWriteExt}, process::Command};

#[cfg(unix)]
struct Group(Option<u32>);

#[cfg(unix)]
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.0.filter(|id| *id > 1) {
            // SAFETY: the child created a new group with its own PID.
            unsafe { libc::kill(-(id as i32), libc::SIGKILL); }
        }
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, dst: &mut Vec<u8>) -> std::io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 { return Ok(()); }
        dst.extend_from_slice(&buf[..n]);
    }
}

pub async fn run_local(cmd: &str, timeout: Duration) -> StepRunOutput {
    run_observed_in(None, cmd, timeout, || {}).await
}

pub async fn run_observed(cmd: &str, timeout: Duration, on_spawn: impl FnOnce()) -> StepRunOutput {
    run_observed_in(None, cmd, timeout, on_spawn).await
}

const ALLOWED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "PWD",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUST_BACKTRACE",
    "GOPATH",
    "GOROOT",
    "GOMODCACHE",
    "GOCACHE",
    "VIRTUAL_ENV",
    "PYTHONPATH",
    "PYTHONHOME",
    "NODE_PATH",
    "NVM_DIR",
    "JAVA_HOME",
    "CC",
    "CXX",
    "PKG_CONFIG_PATH",
    "LD_LIBRARY_PATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
];

fn is_allowed_env_key(key: &str) -> bool {
    ALLOWED_ENV_VARS.contains(&key)
        || key.starts_with("LC_")
        || key.starts_with("CONDA_")
}

fn sanitized_child_env() -> Vec<(String, String)> {
    let mut vars: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| is_allowed_env_key(k))
        .collect();
    #[cfg(unix)]
    if !vars.iter().any(|(k, _)| k == "PATH") {
        vars.push((
            "PATH".to_string(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        ));
    }
    vars
}

pub async fn run_observed_in(
    dir: Option<&Path>,
    cmd: &str,
    timeout: Duration,
    on_spawn: impl FnOnce(),
) -> StepRunOutput {
    let error = |e| StepRunOutput { rc: None, output: format!("E:IO:{e}"), timed_out: false };
    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd)
        .env_clear()
        .envs(sanitized_child_env())
        .env("PAGER", "cat").env("CARGO_TERM_COLOR", "never")
        .env("DEBIAN_FRONTEND", "noninteractive").env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(d) = dir {
        command.current_dir(d);
    }
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return error(e),
    };
    #[cfg(unix)]
    let mut group = Group(child.id());
    on_spawn();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let result = tokio::time::timeout(timeout, async {
        // Keep the group leader unreaped while a descendant holds the pipes.
        tokio::try_join!(drain(stdout, &mut out), drain(stderr, &mut err))?;
        child.wait().await
    }).await;
    let mut output = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') { output.push('\n'); }
        output.push_str(&String::from_utf8_lossy(&err));
    }
    let rc = match result {
        Ok(Ok(status)) => {
            #[cfg(unix)]
            { group.0 = None; }
            status.code()
        }
        Ok(Err(e)) => return error(e),
        Err(_) => {
            #[cfg(unix)]
            drop(group);
            let _ = child.kill().await;
            return StepRunOutput { rc: None, output: format!("E:TIMEOUT partial output:\n{output}"), timed_out: true };
        }
    };
    StepRunOutput { rc, output, timed_out: false }
}

async fn drain_capped(
    mut pipe: impl AsyncRead + Unpin,
    dst: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<bool> {
    let mut buf = [0u8; 16384];
    let mut truncated = false;
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(truncated);
        }
        if dst.len() < cap {
            let take = (cap - dst.len()).min(n);
            dst.extend_from_slice(&buf[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
}

/// Run an explicit program (no shell) with a clean environment, piped stdin,
/// process-group timeout termination, and capped stdout/stderr capture.
#[allow(clippy::too_many_arguments)]
pub async fn run_program_with_stdin(
    dir: &Path,
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    stdin_bytes: &[u8],
    timeout: Duration,
    max_output_bytes: usize,
    on_spawn: impl FnOnce(),
) -> StepRunOutput {
    let error = |e| StepRunOutput { rc: None, output: format!("E:IO:{e}"), timed_out: false };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return error(e),
    };
    #[cfg(unix)]
    let mut group = Group(child.id());
    on_spawn();

    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (mut out, mut err) = (Vec::new(), Vec::new());

    let result = tokio::time::timeout(timeout, async {
        let write_stdin = async {
            if let Some(mut pipe) = stdin.take() {
                let _ = pipe.write_all(stdin_bytes).await;
                let _ = pipe.shutdown().await;
            }
            Ok::<(), std::io::Error>(())
        };
        let (_, out_res, err_res) = tokio::join!(
            write_stdin,
            drain_capped(stdout, &mut out, max_output_bytes),
            drain_capped(stderr, &mut err, max_output_bytes),
        );
        let out_trunc = out_res?;
        let err_trunc = err_res?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, out_trunc || err_trunc))
    })
    .await;

    let mut output = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&String::from_utf8_lossy(&err));
    }

    match result {
        Ok(Ok((status, truncated))) => {
            #[cfg(unix)]
            {
                group.0 = None;
            }
            if truncated {
                if !output.is_empty() && !output.ends_with('\n') {
                    output.push('\n');
                }
                output.push_str("...[output capped]...");
            }
            StepRunOutput {
                rc: status.code(),
                output,
                timed_out: false,
            }
        }
        Ok(Err(e)) => error(e),
        Err(_) => {
            #[cfg(unix)]
            drop(group);
            let _ = child.kill().await;
            StepRunOutput {
                rc: None,
                output: format!("E:TIMEOUT partial output:\n{output}"),
                timed_out: true,
            }
        }
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn allowlist_permits_runtime_vars_and_drops_secrets() {
        assert!(is_allowed_env_key("PATH"));
        assert!(is_allowed_env_key("HOME"));
        assert!(is_allowed_env_key("LC_ALL"));
        assert!(is_allowed_env_key("CONDA_PREFIX"));
        assert!(!is_allowed_env_key("DEEPSEEK_API_KEY"));
        assert!(!is_allowed_env_key("OPENAI_API_KEY"));
        assert!(!is_allowed_env_key("ANTHROPIC_API_KEY"));
        assert!(!is_allowed_env_key("AWS_SECRET_ACCESS_KEY"));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn timeout_keeps_output_and_stops_descendants() {
        let d = tempfile::tempdir().unwrap();
        let flag = d.path().join("late");
        let cmd = format!("echo started; echo warning >&2; (sleep 0.45; touch '{}') & wait", flag.display());
        let o = run_local(&cmd, Duration::from_millis(180)).await;
        assert!(o.timed_out && o.output.contains("started") && o.output.contains("warning"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!flag.exists());
    }

    #[tokio::test]
    async fn run_observed_in_uses_requested_working_directory() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("marker.txt"), "in-ws").unwrap();
        let o = run_observed_in(Some(d.path()), "cat marker.txt", Duration::from_secs(2), || {}).await;
        assert_eq!(o.rc, Some(0));
        assert_eq!(o.output.trim(), "in-ws");
    }

    #[tokio::test]
    async fn run_observed_in_clears_secret_env_vars() {
        let key = "DEEPSEEK_API_KEY";
        let prev = std::env::var_os(key);
        std::env::set_var(key, "sk-test-secret-should-not-leak");
        let o = run_observed_in(None, "env", Duration::from_secs(2), || {}).await;
        match prev {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        assert_eq!(o.rc, Some(0));
        assert!(!o.output.contains("DEEPSEEK_API_KEY"));
        assert!(!o.output.contains("sk-test-secret-should-not-leak"));
        assert!(o.output.contains("PAGER=cat"));
        assert!(o.output.contains("PATH="));
    }
}
