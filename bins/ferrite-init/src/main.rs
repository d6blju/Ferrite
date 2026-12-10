//! Minimal zero-dependency PID 1 / supervisor for `ferrited`.
//! Never exits on child crashes; restarts `ferrited` in < 1s so WAL recovery can resume tasks.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitConfig {
    ferrited: PathBuf,
    restart_delay_ms: u64,
    max_rapid_restarts: u32,
    status_file: Option<PathBuf>,
    stop_file: Option<PathBuf>,
    daemon_args: Vec<String>,
}

impl Default for InitConfig {
    fn default() -> Self {
        Self {
            ferrited: PathBuf::from("ferrited"),
            restart_delay_ms: 200,
            max_rapid_restarts: 20,
            status_file: None,
            stop_file: None,
            daemon_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitStatus {
    init_pid: u32,
    child_pid: Option<u32>,
    restarts: u64,
    last_restart_ms: u64,
}

impl InitStatus {
    fn to_json(&self) -> String {
        let child = match self.child_pid {
            Some(p) => p.to_string(),
            None => "null".to_string(),
        };
        format!(
            "{{\"init_pid\":{},\"child_pid\":{},\"restarts\":{},\"last_restart_ms\":{}}}\n",
            self.init_pid, child, self.restarts, self.last_restart_ms
        )
    }
}

fn parse_args(args: &[String]) -> Result<InitConfig, String> {
    let mut cfg = InitConfig::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            cfg.daemon_args.extend_from_slice(&args[i + 1..]);
            break;
        } else if arg == "--ferrited" {
            i += 1;
            let v = args.get(i).ok_or("--ferrited requires a path")?;
            cfg.ferrited = PathBuf::from(v);
        } else if arg == "--restart-delay-ms" {
            i += 1;
            let v = args.get(i).ok_or("--restart-delay-ms requires a number")?;
            cfg.restart_delay_ms = v
                .parse()
                .map_err(|_| format!("invalid --restart-delay-ms: {v}"))?;
        } else if arg == "--max-rapid-restarts" {
            i += 1;
            let v = args.get(i).ok_or("--max-rapid-restarts requires a number")?;
            cfg.max_rapid_restarts = v
                .parse()
                .map_err(|_| format!("invalid --max-rapid-restarts: {v}"))?;
        } else if arg == "--status-file" {
            i += 1;
            let v = args.get(i).ok_or("--status-file requires a path")?;
            cfg.status_file = Some(PathBuf::from(v));
        } else if arg == "--stop-file" {
            i += 1;
            let v = args.get(i).ok_or("--stop-file requires a path")?;
            cfg.stop_file = Some(PathBuf::from(v));
        } else if arg == "--help" || arg == "-h" {
            return Err("Usage: ferrite-init [--ferrited PATH] [--restart-delay-ms MS] [--max-rapid-restarts N] [--status-file PATH] [--stop-file PATH] [-- FERRITED_ARGS...]".to_string());
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
        i += 1;
    }
    Ok(cfg)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn write_status(path: Option<&Path>, status: &InitStatus) {
    let Some(p) = path else {
        return;
    };
    if let Some(parent) = p.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let tmp = p.with_extension("tmp");
    if fs::write(&tmp, status.to_json()).is_ok() {
        let _ = fs::rename(&tmp, p);
    }
}

fn spawn_ferrited(cfg: &InitConfig) -> std::io::Result<Child> {
    Command::new(&cfg.ferrited)
        .args(&cfg.daemon_args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cfg = match parse_args(&raw_args) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(2);
        }
    };

    let init_pid = std::process::id();
    let mut restarts: u64 = 0;
    let mut rapid_count: u32 = 0;
    let mut window_start = Instant::now();

    loop {
        if cfg.stop_file.as_ref().is_some_and(|p| p.exists()) {
            eprintln!("ferrite-init: stop file detected, exiting cleanly");
            break;
        }

        let mut child = match spawn_ferrited(&cfg) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("ferrite-init: failed to spawn {:?}: {e}", cfg.ferrited);
                thread::sleep(Duration::from_millis(cfg.restart_delay_ms.max(200)));
                continue;
            }
        };

        let status = InitStatus {
            init_pid,
            child_pid: Some(child.id()),
            restarts,
            last_restart_ms: now_ms(),
        };
        write_status(cfg.status_file.as_deref(), &status);

        // Wait for child exit while polling optional stop_file every 100ms.
        let exit_status = loop {
            if cfg.stop_file.as_ref().is_some_and(|p| p.exists()) {
                let _ = child.kill();
                let _ = child.wait();
                write_status(
                    cfg.status_file.as_deref(),
                    &InitStatus {
                        init_pid,
                        child_pid: None,
                        restarts,
                        last_restart_ms: now_ms(),
                    },
                );
                return;
            }
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => thread::sleep(Duration::from_millis(100)),
                Err(e) => {
                    eprintln!("ferrite-init: try_wait error: {e}");
                    break None;
                }
            }
        };

        eprintln!(
            "ferrite-init: ferrited exited ({:?}), restarting...",
            exit_status.and_then(|s| s.code())
        );

        restarts += 1;
        if window_start.elapsed() > Duration::from_secs(10) {
            window_start = Instant::now();
            rapid_count = 1;
        } else {
            rapid_count += 1;
        }

        let delay = if rapid_count > cfg.max_rapid_restarts {
            1000
        } else {
            cfg.restart_delay_ms
        };
        thread::sleep(Duration::from_millis(delay));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_and_passthrough() {
        let args: Vec<String> = vec![
            "--ferrited",
            "/usr/local/bin/ferrited",
            "--restart-delay-ms",
            "150",
            "--max-rapid-restarts",
            "10",
            "--status-file",
            "/tmp/init.json",
            "--",
            "--socket",
            "/tmp/f.sock",
            "--data-dir",
            "/data",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let cfg = parse_args(&args).unwrap();
        assert_eq!(cfg.ferrited, PathBuf::from("/usr/local/bin/ferrited"));
        assert_eq!(cfg.restart_delay_ms, 150);
        assert_eq!(cfg.max_rapid_restarts, 10);
        assert_eq!(cfg.status_file, Some(PathBuf::from("/tmp/init.json")));
        assert_eq!(
            cfg.daemon_args,
            vec!["--socket", "/tmp/f.sock", "--data-dir", "/data"]
        );
    }

    #[test]
    fn status_serializes_valid_json() {
        let s = InitStatus {
            init_pid: 1,
            child_pid: Some(42),
            restarts: 3,
            last_restart_ms: 1700000,
        };
        let j = s.to_json();
        assert!(j.contains("\"init_pid\":1"));
        assert!(j.contains("\"child_pid\":42"));
        assert!(j.contains("\"restarts\":3"));
    }
}
