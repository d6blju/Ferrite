use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

use crate::SandboxError;

const DEFAULT_DENIED_PATHS: &[&str] = &[
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/sudoers",
    "/root/.ssh",
    "/proc/kcore",
    "/dev/mem",
    "/dev/kmem",
    "/sys/kernel/security",
];

/// Landlock-style path guard preventing sensitive host reads and workspace traversal.
#[derive(Debug, Clone)]
pub struct PathGuard {
    allowed_roots: Vec<PathBuf>,
    denied_prefixes: Vec<String>,
}

impl Default for PathGuard {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// Per-process files under `/proc` that expose another process's secrets.
const PROC_SECRET_NAMES: &[&str] = &["environ", "mem"];

fn is_denied_proc_environ(s: &str) -> bool {
    let norm = s.replace('\\', "/");
    let Some(idx) = norm.find("/proc/") else {
        return false;
    };
    let tail = &norm[idx + "/proc/".len()..];
    tail.split('/').skip(1).any(|seg| {
        let seg = seg.trim_end_matches([')', ',', ';', '\'', '"', '}', '`']);
        PROC_SECRET_NAMES.iter().any(|name| glob_may_match(seg, name))
    })
}

/// Conservative shell-glob test: could `pat` (with `*`, `?`, `[...]`) expand to `name`?
/// A bracket class is treated as any single character.
fn glob_may_match(pat: &str, name: &str) -> bool {
    let mut p: Vec<Option<char>> = Vec::new(); // None = `?` / class, Some('*') handled below
    let mut stars: Vec<bool> = Vec::new();
    let mut chars = pat.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => {
                p.push(None);
                stars.push(true);
            }
            '?' => {
                p.push(None);
                stars.push(false);
            }
            '[' => {
                for c2 in chars.by_ref() {
                    if c2 == ']' {
                        break;
                    }
                }
                p.push(None);
                stars.push(false);
            }
            other => {
                p.push(Some(other));
                stars.push(false);
            }
        }
    }
    let n: Vec<char> = name.chars().collect();
    // dp[i][j]: p[..i] matches n[..j]
    let mut dp = vec![vec![false; n.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        for j in 0..=n.len() {
            dp[i][j] = if stars[i - 1] {
                dp[i - 1][j] || (j > 0 && dp[i][j - 1])
            } else {
                j > 0 && dp[i - 1][j - 1] && p[i - 1].is_none_or(|c| c == n[j - 1])
            };
        }
    }
    dp[p.len()][n.len()]
}

impl PathGuard {
    pub fn new(allowed_roots: Vec<PathBuf>) -> Self {
        Self {
            allowed_roots,
            denied_prefixes: DEFAULT_DENIED_PATHS.iter().map(|s| s.to_string()).collect(),
        }
    }

    pub fn check_path(&self, path: &Path) -> Result<(), SandboxError> {
        let s = path.to_string_lossy().replace('\\', "/");
        for denied in &self.denied_prefixes {
            if s == *denied || s.starts_with(&format!("{denied}/")) {
                return Err(SandboxError::PathDenied(s));
            }
        }
        if is_denied_proc_environ(&s) {
            return Err(SandboxError::PathDenied(s));
        }
        if !self.allowed_roots.is_empty() && path.is_absolute() {
            let allowed = self.allowed_roots.iter().any(|root| path.starts_with(root));
            if !allowed {
                return Err(SandboxError::PathDenied(s));
            }
        }
        Ok(())
    }

    /// Scan shell command tokens for denied sensitive paths or parent directory escapes.
    pub fn check_command(&self, cmd: &str) -> Result<(), SandboxError> {
        self.check_tokens(cmd, true)
    }

    /// Token scan for non-shell source text (a `probe` script). Skips the
    /// shell-only bare-name rule, which would flag ordinary identifiers such
    /// as `mem`; the probe's own audit hook resolves real paths instead.
    pub fn check_script(&self, script: &str) -> Result<(), SandboxError> {
        self.check_tokens(script, false)
    }

    fn check_tokens(&self, cmd: &str, shell: bool) -> Result<(), SandboxError> {
        // Shell quoting splices words (`envir""on`, `/proc/1/env\iron`), so
        // compare tokens with quotes and backslashes removed.
        let unquoted = cmd.replace(['\'', '"', '\\'], "");
        let mentions_proc = shell && unquoted.contains("/proc");
        for raw_tok in cmd.split_whitespace() {
            let tok = raw_tok.trim_matches(|c| {
                matches!(c, '\'' | '"' | ';' | '(' | ')' | ',' | '[' | ']')
            });
            if tok.is_empty() {
                continue;
            }
            let tok_norm = tok.replace(['\'', '"', '\\'], "");
            // `cd /proc/1 && cat environ`, `find /proc -name 'env*'`: a bare
            // secret name in a command that touches /proc.
            if mentions_proc {
                let last = tok_norm
                    .rsplit(['/', '=', '<', '>', '|', '&', ';', '(', ')'])
                    .find(|s| !s.is_empty())
                    .unwrap_or("");
                if !last.is_empty()
                    && last != "*"
                    && PROC_SECRET_NAMES.iter().any(|name| glob_may_match(last, name))
                {
                    return Err(SandboxError::PathDenied(tok.to_string()));
                }
            }
            for denied in &self.denied_prefixes {
                if tok_norm == *denied
                    || tok_norm.starts_with(&format!("{denied}/"))
                    || tok_norm.contains(denied)
                {
                    return Err(SandboxError::PathDenied(tok.to_string()));
                }
            }
            if is_denied_proc_environ(&tok_norm) {
                return Err(SandboxError::PathDenied(tok.to_string()));
            }
            if tok_norm.contains("../..") {
                return Err(SandboxError::PathDenied(tok.to_string()));
            }
        }
        Ok(())
    }
}

/// Seccomp syscall filter specification for isolated child processes.
#[derive(Debug, Clone)]
pub struct SeccompPolicy {
    pub blocked_syscalls: Vec<&'static str>,
}

impl Default for SeccompPolicy {
    fn default() -> Self {
        Self {
            blocked_syscalls: vec![
                "ptrace",
                "kexec_load",
                "init_module",
                "finit_module",
                "mount",
                "umount2",
                "reboot",
                "bpf",
                "setns",
                "unshare",
            ],
        }
    }
}

impl SeccompPolicy {
    pub fn is_allowed_syscall(&self, name: &str) -> bool {
        !self.blocked_syscalls.contains(&name)
    }

    pub fn render_profile_json(&self) -> String {
        serde_json::json!({
            "defaultAction": "SCMP_ACT_ALLOW",
            "blocked": self.blocked_syscalls,
        })
        .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EgressAuditEntry {
    pub ts_ms: u64,
    pub host: String,
    pub port: u16,
    pub allowed: bool,
}

/// Local allowlist-enforcing HTTP/CONNECT egress proxy with JSONL audit logging.
pub struct EgressProxy {
    addr: SocketAddr,
    allowed_hosts: Vec<String>,
    audit_path: Option<PathBuf>,
}

impl EgressProxy {
    pub async fn start(
        allowed_hosts: Vec<String>,
        audit_path: Option<PathBuf>,
    ) -> Result<(Self, tokio::task::JoinHandle<()>), SandboxError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let proxy = Self {
            addr,
            allowed_hosts,
            audit_path: audit_path.clone(),
        };

        let hosts = Arc::new(proxy.allowed_hosts.clone());
        let audit_lock = Arc::new(Mutex::new(audit_path));

        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let h = hosts.clone();
                let al = audit_lock.clone();
                tokio::spawn(async move {
                    let _ = handle_proxy_conn(stream, &h, &al).await;
                });
            }
        });

        Ok((proxy, handle))
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn audit_path(&self) -> Option<&Path> {
        self.audit_path.as_deref()
    }

    pub fn is_host_allowed(allowed_hosts: &[String], host: &str) -> bool {
        let host_l = host.to_ascii_lowercase();
        allowed_hosts.iter().any(|rule| {
            let r = rule.to_ascii_lowercase();
            if let Some(suffix) = r.strip_prefix("*.") {
                host_l == suffix || host_l.ends_with(&format!(".{suffix}"))
            } else {
                host_l == r
            }
        })
    }
}

async fn handle_proxy_conn(
    mut client: TcpStream,
    allowed_hosts: &[String],
    audit_path: &Arc<Mutex<Option<PathBuf>>>,
) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    let n = client.read(&mut buf).await?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let (is_connect, host, port) = parse_proxy_target(&req);
    let allowed = !host.is_empty() && EgressProxy::is_host_allowed(allowed_hosts, &host);

    if let Some(path) = audit_path.lock().await.as_ref() {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let entry = EgressAuditEntry {
                ts_ms: now_ms(),
                host: host.clone(),
                port,
                allowed,
            };
            if let Ok(line) = serde_json::to_string(&entry) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    if !allowed {
        let body = "E:EGRESS_DENIED";
        let resp = format!(
            "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        client.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let mut upstream = TcpStream::connect(format!("{host}:{port}")).await?;
    if is_connect {
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
    } else {
        upstream.write_all(&buf[..n]).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

fn parse_proxy_target(req: &str) -> (bool, String, u16) {
    let first_line = req.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");

    if method.eq_ignore_ascii_case("CONNECT") {
        let (h, p) = split_host_port(target, 443);
        return (true, h, p);
    }

    if let Some(rest) = target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))
    {
        let authority = rest.split('/').next().unwrap_or("");
        let default_port = if target.starts_with("https://") { 443 } else { 80 };
        let (h, p) = split_host_port(authority, default_port);
        return (false, h, p);
    }

    for line in req.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("host") {
                let (h, p) = split_host_port(v.trim(), 80);
                return (false, h, p);
            }
        }
    }

    (false, String::new(), 80)
}

fn split_host_port(authority: &str, default_port: u16) -> (String, u16) {
    if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.to_string(), port);
        }
    }
    (authority.to_string(), default_port)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_guard_blocks_sensitive_paths_and_traversal() {
        let g = PathGuard::new(vec![PathBuf::from("/tmp/ws")]);
        assert!(matches!(
            g.check_command("cat /etc/shadow"),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(matches!(
            g.check_command("cat /root/.ssh/id_ed25519"),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(matches!(
            g.check_command("cat ../../etc/passwd"),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(matches!(
            g.check_path(Path::new("/proc/self/environ")),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(matches!(
            g.check_path(Path::new("/proc/1234/environ")),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(matches!(
            g.check_command("cat /proc/1/environ"),
            Err(SandboxError::PathDenied(_))
        ));
        assert!(g.check_command("ls /tmp/ws").is_ok());

        let sc = SeccompPolicy::default();
        assert!(!sc.is_allowed_syscall("ptrace"));
        assert!(sc.is_allowed_syscall("read"));
    }

    #[test]
    fn path_guard_blocks_proc_secret_evasions() {
        let g = PathGuard::default();
        for cmd in [
            "cat /proc/1/env*",
            "cat /proc/1/e?viron",
            "cat /proc/1/[e]nviron",
            "cat /proc/self/mem",
            "cat /proc/1/task/1/environ",
            "cat /proc/1/envir\"\"on",
            "cat /proc/1/env\\iron",
            "cd /proc/1 && cat environ",
            "cd /proc/1; tr '\\0' '\\n' < environ",
            "find /proc -name 'env*'",
            "cat</proc/1/environ",
        ] {
            assert!(
                matches!(g.check_command(cmd), Err(SandboxError::PathDenied(_))),
                "should deny: {cmd}"
            );
        }
        for cmd in [
            "cat /proc/meminfo",
            "cat /proc/1/status",
            "ls /proc/*/",
            "grep -c processor /proc/cpuinfo",
            "cat environ",
            "free -m",
        ] {
            assert!(g.check_command(cmd).is_ok(), "should allow: {cmd}");
        }
        // probe scripts skip the shell bare-name rule but keep path checks.
        assert!(g
            .check_script("mem = open('/proc/meminfo').read()\nprint(mem)")
            .is_ok());
        assert!(matches!(
            g.check_script("open(f'/proc/{pid}/environ')"),
            Err(SandboxError::PathDenied(_))
        ));
    }

    #[test]
    fn glob_may_match_is_conservative() {
        assert!(glob_may_match("environ", "environ"));
        assert!(glob_may_match("*", "environ"));
        assert!(glob_may_match("e*n", "environ"));
        assert!(glob_may_match("[a-z]nviron", "environ"));
        assert!(!glob_may_match("meminfo", "mem"));
        assert!(!glob_may_match("status", "environ"));
    }

    #[test]
    fn seccomp_defaults_still_hold() {
        let sc = SeccompPolicy::default();
        assert!(!sc.is_allowed_syscall("ptrace"));
        assert!(sc.is_allowed_syscall("read"));
    }

    #[tokio::test]
    async fn egress_proxy_allows_whitelisted_and_blocks_others_with_audit() {
        let dir = tempfile::tempdir().unwrap();
        let audit = dir.path().join("egress_audit.jsonl");

        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = upstream.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = upstream.accept().await {
                let mut b = [0u8; 512];
                let _ = s.read(&mut b).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
                    .await;
            }
        });

        let (proxy, handle) = EgressProxy::start(
            vec!["127.0.0.1".into()],
            Some(audit.clone()),
        )
        .await
        .unwrap();

        // 1. Disallowed host gets 403 E:EGRESS_DENIED.
        let mut c1 = TcpStream::connect(proxy.addr()).await.unwrap();
        c1.write_all(b"GET http://evil.example.com/steal HTTP/1.1\r\nHost: evil.example.com\r\n\r\n")
            .await
            .unwrap();
        let mut r1 = String::new();
        c1.read_to_string(&mut r1).await.unwrap();
        assert!(r1.contains("403 Forbidden"));
        assert!(r1.contains("E:EGRESS_DENIED"));

        // 2. Allowed host 127.0.0.1 succeeds.
        let mut c2 = TcpStream::connect(proxy.addr()).await.unwrap();
        let req2 = format!(
            "GET http://127.0.0.1:{up_port}/ok HTTP/1.1\r\nHost: 127.0.0.1:{up_port}\r\n\r\n"
        );
        c2.write_all(req2.as_bytes()).await.unwrap();
        let mut r2 = String::new();
        c2.read_to_string(&mut r2).await.unwrap();
        assert!(r2.contains("200 OK"));

        let log_txt = std::fs::read_to_string(&audit).unwrap();
        assert!(log_txt.contains("evil.example.com"));
        assert!(log_txt.contains("\"allowed\":false"));
        assert!(log_txt.contains("\"allowed\":true"));
        handle.abort();
    }
}
