//! OpenSSH connection-pool execution with 5s connect timeout, 10s idle-output
//! circuit breaker (`E:IDLE_TIMEOUT`), and detached long-running command helpers.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use fe_devices::SecretCredential;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::Command;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum SshError {
    #[error("E:CONNECT_TIMEOUT connecting to {addr}: {reason}")]
    ConnectTimeout { addr: String, reason: String },
    #[error("E:IDLE_TIMEOUT on {host} (no output for {secs}s)\n{tail}")]
    IdleTimeout {
        host: String,
        secs: u64,
        tail: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshExecResult {
    pub rc: Option<i32>,
    pub output: String,
}

/// Pooled OpenSSH client using ControlMaster multiplexing and dual-layer timeouts.
#[derive(Debug, Clone)]
pub struct SshPool {
    mux_dir: PathBuf,
    connect_timeout: Duration,
    idle_timeout: Duration,
}

impl SshPool {
    pub fn new(mux_dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let mux_dir = mux_dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&mux_dir)?;
        Ok(Self {
            mux_dir,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        })
    }

    pub fn with_timeouts(mut self, connect_timeout: Duration, idle_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self.idle_timeout = idle_timeout;
        self
    }

    /// Execute a command on a remote host via pooled SSH (no PTY).
    pub async fn run(
        &self,
        addr: &str,
        port: u16,
        user: &str,
        cred: Option<&SecretCredential>,
        jump: Option<&str>,
        cmd: &str,
        is_posix_shell: bool,
    ) -> Result<SshExecResult, SshError> {
        // 1. Fast TCP reachability check within `connect_timeout` (default 5s).
        let sock_addr = format!("{addr}:{port}");
        match tokio::time::timeout(self.connect_timeout, TcpStream::connect(&sock_addr)).await {
            Ok(Ok(_stream)) => {}
            Ok(Err(e)) => {
                return Err(SshError::ConnectTimeout {
                    addr: sock_addr,
                    reason: e.to_string(),
                });
            }
            Err(_) => {
                return Err(SshError::ConnectTimeout {
                    addr: sock_addr,
                    reason: format!("timed out after {}s", self.connect_timeout.as_secs()),
                });
            }
        }

        // 2. Build pooled non-interactive OpenSSH invocation.
        let mut command = Command::new("ssh");
        let control_path = self.mux_dir.join("%r@%h-%p");
        let connect_secs = self.connect_timeout.as_secs().max(1);

        command
            .arg("-T")
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg(format!("ConnectTimeout={connect_secs}"))
            .arg("-o")
            .arg("ControlMaster=auto")
            .arg("-o")
            .arg(format!("ControlPath={}", control_path.display()))
            .arg("-o")
            .arg("ControlPersist=120")
            .arg("-p")
            .arg(port.to_string());

        if let Some(c) = cred {
            if let Some(key_path) = &c.private_key_path {
                command
                    .arg("-i")
                    .arg(key_path)
                    .arg("-o")
                    .arg("IdentitiesOnly=yes");
            }
        }
        if let Some(j) = jump {
            command.arg("-J").arg(j);
        }

        let remote_cmd = if is_posix_shell {
            format!("PAGER=cat DEBIAN_FRONTEND=noninteractive GIT_TERMINAL_PROMPT=0 {cmd}")
        } else {
            cmd.to_string()
        };

        command
            .arg(format!("{user}@{addr}"))
            .arg(remote_cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn()?;
        let mut stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");

        let mut collected = Vec::<u8>::new();
        let mut buf_out = [0u8; 4096];
        let mut buf_err = [0u8; 4096];
        let mut out_eof = false;
        let mut err_eof = false;

        let sleep = tokio::time::sleep(self.idle_timeout);
        tokio::pin!(sleep);

        while !out_eof || !err_eof {
            tokio::select! {
                res = stdout.read(&mut buf_out), if !out_eof => {
                    match res {
                        Ok(0) => out_eof = true,
                        Ok(n) => {
                            collected.extend_from_slice(&buf_out[..n]);
                            sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                        }
                        Err(e) => return Err(SshError::Io(e)),
                    }
                }
                res = stderr.read(&mut buf_err), if !err_eof => {
                    match res {
                        Ok(0) => err_eof = true,
                        Ok(n) => {
                            collected.extend_from_slice(&buf_err[..n]);
                            sleep.as_mut().reset(tokio::time::Instant::now() + self.idle_timeout);
                        }
                        Err(e) => return Err(SshError::Io(e)),
                    }
                }
                () = &mut sleep => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let text = String::from_utf8_lossy(&collected);
                    let tail = last_n_lines(&text, 10);
                    return Err(SshError::IdleTimeout {
                        host: addr.to_string(),
                        secs: self.idle_timeout.as_secs(),
                        tail,
                    });
                }
            }
        }

        let status = child.wait().await?;
        let output = String::from_utf8_lossy(&collected).into_owned();
        if status.code() == Some(255)
            && (output.contains("Connection refused")
                || output.contains("Connection timed out")
                || output.contains("Operation timed out"))
        {
            return Err(SshError::ConnectTimeout {
                addr: sock_addr,
                reason: output.trim().to_string(),
            });
        }
        Ok(SshExecResult {
            rc: status.code(),
            output,
        })
    }
}

/// Monitor any `tokio::process::Command` with an idle-output watchdog (used for
/// local/mock/SSH silence circuit breaking tests).
pub async fn run_command_with_idle_timeout(
    mut command: Command,
    idle_timeout: Duration,
    host_label: &str,
) -> Result<SshExecResult, SshError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn()?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let mut collected = Vec::<u8>::new();
    let mut buf_out = [0u8; 4096];
    let mut buf_err = [0u8; 4096];
    let mut out_eof = false;
    let mut err_eof = false;

    let sleep = tokio::time::sleep(idle_timeout);
    tokio::pin!(sleep);

    while !out_eof || !err_eof {
        tokio::select! {
            res = stdout.read(&mut buf_out), if !out_eof => {
                match res {
                    Ok(0) => out_eof = true,
                    Ok(n) => {
                        collected.extend_from_slice(&buf_out[..n]);
                        sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    }
                    Err(e) => return Err(SshError::Io(e)),
                }
            }
            res = stderr.read(&mut buf_err), if !err_eof => {
                match res {
                    Ok(0) => err_eof = true,
                    Ok(n) => {
                        collected.extend_from_slice(&buf_err[..n]);
                        sleep.as_mut().reset(tokio::time::Instant::now() + idle_timeout);
                    }
                    Err(e) => return Err(SshError::Io(e)),
                }
            }
            () = &mut sleep => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                let text = String::from_utf8_lossy(&collected);
                return Err(SshError::IdleTimeout {
                    host: host_label.to_string(),
                    secs: idle_timeout.as_secs(),
                    tail: last_n_lines(&text, 10),
                });
            }
        }
    }

    let status = child.wait().await?;
    Ok(SshExecResult {
        rc: status.code(),
        output: String::from_utf8_lossy(&collected).into_owned(),
    })
}

pub fn last_n_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Wrap a long-running Linux command so it survives SSH/daemon disconnection.
pub fn wrap_detached_linux(id: &str, cmd: &str) -> String {
    let escaped = cmd.replace('\'', "'\\''");
    format!(
        "mkdir -p /tmp/fe && setsid nohup sh -c '{escaped}; echo $? > /tmp/fe/{id}.rc' > /tmp/fe/{id}.log 2>&1 < /dev/null & echo DETACHED:fe-{id}"
    )
}

/// Poll status and output of a detached Linux command created by `wrap_detached_linux`.
pub fn poll_detached_linux_cmd(id: &str) -> String {
    format!(
        "if [ -f /tmp/fe/{id}.rc ]; then echo RC=$(cat /tmp/fe/{id}.rc); cat /tmp/fe/{id}.log 2>/dev/null; else echo RUNNING; tail -n 20 /tmp/fe/{id}.log 2>/dev/null; fi"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_timeout_triggers_quickly_on_unreachable_port() {
        let dir = tempfile::tempdir().unwrap();
        let pool = SshPool::new(dir.path())
            .unwrap()
            .with_timeouts(Duration::from_millis(300), Duration::from_millis(300));

        // 1. Test real timeout against RFC 5737 TEST-NET-1 blackhole (within ~300ms).
        let err_timeout = pool
            .run("192.0.2.1", 22, "root", None, None, "echo hi", true)
            .await
            .unwrap_err();
        assert!(err_timeout.to_string().starts_with("E:CONNECT_TIMEOUT"));

        // 2. Test closed local port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        tokio::task::yield_now().await;

        let err = pool
            .run("127.0.0.1", port, "root", None, None, "echo hi", true)
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("E:CONNECT_TIMEOUT"));
    }

    #[tokio::test]
    async fn idle_timeout_breaks_hung_command_with_tail() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("echo line1; echo line2; sleep 10");
        let err = run_command_with_idle_timeout(cmd, Duration::from_millis(300), "test-host")
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("E:IDLE_TIMEOUT"));
        assert!(msg.contains("line1"));
        assert!(msg.contains("line2"));
    }

    #[test]
    fn detached_linux_wrappers_format_correctly() {
        let w = wrap_detached_linux("job1", "echo 'hello'");
        assert!(w.contains("/tmp/fe/job1.rc"));
        assert!(w.contains("setsid nohup"));
        let p = poll_detached_linux_cmd("job1");
        assert!(p.contains("/tmp/fe/job1.rc"));
    }
}
