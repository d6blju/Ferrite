//! Local process supervision. A timeout retains the bytes already read.
use crate::executor::StepRunOutput;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::{AsyncRead, AsyncReadExt}, process::Command};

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

pub async fn run_observed_in(
    dir: Option<&Path>,
    cmd: &str,
    timeout: Duration,
    on_spawn: impl FnOnce(),
) -> StepRunOutput {
    let error = |e| StepRunOutput { rc: None, output: format!("E:IO:{e}"), timed_out: false };
    let mut command = Command::new("sh");
    command.arg("-c").arg(cmd).env("PAGER", "cat").env("CARGO_TERM_COLOR", "never")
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
}
