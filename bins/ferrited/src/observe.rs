//! Per-task local command audit. Raw commands and output never enter this log.
use sha2::{Digest, Sha256};
use std::{fs, io::{self, Read, Write}, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Instant};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

tokio::task_local! { pub static CURRENT: Arc<Monitor>; }

pub struct Monitor {
    root: PathBuf,
    data: PathBuf,
    key: [u8;32],
    log: Mutex<fs::File>,
    streak: Mutex<Option<Run>>,
}

struct Run {
    family: String,
    result: String,
    after: String,
    commands: std::collections::HashSet<String>,
    count: u32,
}

impl Monitor {
    pub fn new(root: &Path, data: &Path, id: &str) -> io::Result<Self> {
        let mut key = [0;32];
        fs::File::open("/dev/urandom")?.read_exact(&mut key)?;
        let log = fs::OpenOptions::new().append(true).create(true).mode(0o600)
            .open(data.join(format!("{id}.commands.jsonl")))?;
        Ok(Self { root: root.canonicalize()?, data: data.canonicalize()?, key,
            log: Mutex::new(log), streak: Mutex::new(None) })
    }

    fn hash(&self, bytes: &[u8]) -> String {
        hex::encode(Sha256::new().chain_update(self.key).chain_update(bytes).finalize())
    }

    // Bound the scan. Skip VCS/build artifact dirs and hash the most recently
    // changed entries when a repository exceeds SNAPSHOT_LIMIT.
    fn snapshot(&self) -> Option<String> {
        const SNAPSHOT_LIMIT: usize = 4096;
        const MAX_WALK_ENTRIES: usize = 65_536;
        // Build output directories are skipped only at the workspace root, so a
        // source directory that happens to be named `target` is still observed.
        const ROOT_ONLY_SKIP_DIRS: &[&str] = &["target"];
        const SKIP_DIRS: &[&str] = &[
            ".git",
            "node_modules",
            ".venv",
            "__pycache__",
            ".tox",
            ".mypy_cache",
            ".pytest_cache",
        ];
        let mut pending = vec![self.root.clone()];
        let mut rows = Vec::new();
        let mut total_seen = 0usize;
        while let Some(dir) = pending.pop() {
            let at_root = dir == self.root;
            for entry in fs::read_dir(&dir).ok()? {
                let entry = entry.ok()?;
                let path = entry.path();
                if path == self.data { continue; }
                let m = entry.metadata().ok()?;
                if m.is_dir() {
                    let skip = entry.file_name().to_str().is_some_and(|n| {
                        SKIP_DIRS.contains(&n) || (at_root && ROOT_ONLY_SKIP_DIRS.contains(&n))
                    });
                    if skip {
                        continue;
                    }
                    pending.push(path.clone());
                }
                total_seen += 1;
                if total_seen > MAX_WALK_ENTRIES {
                    return None;
                }
                rows.push((path, m.ino(), m.len(), m.ctime(), m.ctime_nsec()));
            }
        }
        if rows.len() > SNAPSHOT_LIMIT {
            rows.sort_unstable_by(|a, b| {
                (b.3, b.4).cmp(&(a.3, a.4)).then_with(|| a.0.cmp(&b.0))
            });
            rows.truncate(SNAPSHOT_LIMIT);
        }
        rows.sort_unstable();
        Some(self.hash(format!("{total_seen}:{rows:?}").as_bytes()))
    }
}

pub fn streak() -> u32 {
    CURRENT.with(|m| m.streak.lock().unwrap().as_ref()
        .filter(|s| s.commands.len()>1).map_or(0,|s| s.count))
}

pub fn reset() {
    CURRENT.with(|m| *m.streak.lock().unwrap() = None);
}

use super::RiskLevel;

#[derive(Clone, Copy)]
pub struct Dispatch {
    pub declared: Option<RiskLevel>,
    pub classified: Option<RiskLevel>,
    pub effective: RiskLevel,
    pub policy: &'static str,
    pub grace: u64,
}

impl Dispatch {
    pub fn ticket(self, cmd: &str) -> Ticket {
        let mut t = begin("exec", cmd);
        t.dispatch = Some(self);
        t
    }
}

pub struct Ticket {
    dispatch: Option<Dispatch>,
    monitor: Arc<Monitor>,
    kind: &'static str,
    family: String,
    cmd: String,
    before: Option<String>,
    start: Instant,
    finished: bool,
}

pub fn begin(kind: &'static str, command: &str) -> Ticket {
    CURRENT.with(|m| Ticket {
        monitor: m.clone(),
        dispatch: None,
        kind,
        family: command.split_whitespace().next().unwrap_or("").to_owned(),
        cmd: m.hash(command.as_bytes()),
        before: m.snapshot(),
        start: Instant::now(),
        finished: false,
    })
}

impl Ticket {
    fn record(&self,status:&str,rc:Option<i32>,after:Option<&str>,result:&str) {
        let changed = match (self.before.as_deref(),after) {
            (Some(a),Some(b)) => (a != b).to_string(),
            _ => "null".into()
        };
        let mut details = String::new();
        if let Some(d) = self.dispatch {
            let risk = |r: Option<RiskLevel>| r.map_or("null".into(), |v| format!(r#""{v:?}""#));
            let reason = match status {
                "deferred" => "pending_job",
                "denied" => "path_guard",
                "repeated" => "repeat_limit",
                "retry_skipped" => "prior_timeout",
                "background" => "grace_elapsed",
                "uncertain" => "no_replay",
                _ => d.policy,
            };
            details = format!(
                r#","declared":{},"classified":{},"effective":"{:?}","policy":"{}","reason":"{}","grace_s":{}"#,
                risk(d.declared), risk(d.classified), d.effective, d.policy, reason, d.grace
            );
        }
        if let Err(e) = writeln!(self.monitor.log.lock().unwrap(),
            r#"{{"kind":"{}","command":"{}","status":"{}","rc":{},"ms":{},"changed":{},"before":"{}","after":"{}","result":{}{details}}}"#,
            self.kind,self.cmd,status,rc.map_or("null".into(),|r|r.to_string()),self.start.elapsed().as_millis(),
            changed,self.before.as_deref().unwrap_or(""),after.unwrap_or(""),result) {
            eprintln!("command audit write failed: {e}");
        }
    }

    pub fn spawned(&self) {
        self.record("spawned", None, None, "null");
    }

    pub fn skip(mut self,reason:&'static str) {
        self.record(reason,None,None,"null");
        self.finished=true;
    }

    pub fn finish(mut self, rc: Option<i32>, out: &str, timeout: bool) {
        let status = match (timeout, rc) {
            (true, _) => "timeout",
            (_, Some(0)) => "ok",
            _ => "error",
        };
        let after = self.monitor.snapshot();
        let digest = self.monitor.hash(out.as_bytes());
        self.record(status, rc, after.as_deref(), &format!("\"{digest}\""));
        self.finished = true;
        if self.kind != "exec" {
            return;
        }
        let mut state = self.monitor.streak.lock().unwrap();
        let Some(after) = after.filter(|a| self.before.as_ref() == Some(a)) else {
            *state = None;
            return;
        };
        let result = format!("{status}:{rc:?}:{digest}");
        if let Some(s) = state.as_mut().filter(|s| {
            s.family == self.family && s.result == result && s.after == after
        }) {
            s.commands.insert(self.cmd.clone());
            s.count += 1;
        } else {
            *state = Some(Run {
                family: self.family.clone(),
                result,
                after,
                commands: [self.cmd.clone()].into(),
                count: 1,
            });
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.finished {self.record("interrupted",None,None,"null");}
    }
}

#[derive(Clone)]
pub struct Sample {
    pub path: PathBuf,
    pub program: PathBuf,
    pub data: PathBuf,
}

impl Sample {
    pub fn read(&self,root:&Path) -> io::Result<Vec<u8>> {
        const LIMIT:u64=8*1024*1024;
        let path=root.canonicalize()?.join(&self.path);
        if path.canonicalize()?!=path || !path.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut buf=Vec::new();
        fs::File::open(path)?.take(LIMIT+1).read_to_end(&mut buf)?;
        if buf.is_empty() || buf.len() as u64>LIMIT {return Err(io::ErrorKind::InvalidData.into());}
        Ok(buf)
    }

    pub fn save(&self,id:&str,bytes:&[u8]) -> io::Result<()> {
        let digest=hex::encode(Sha256::digest(bytes));
        let path=self.data.join(format!("{id}.{digest}.candidate"));
        match fs::OpenOptions::new().write(true).mode(0o600).create_new(true).open(&path) {
            Ok(mut f) => { f.write_all(bytes)?; f.sync_all() }
            Err(e) if e.kind()==io::ErrorKind::AlreadyExists && fs::symlink_metadata(&path)?.is_file()
                && fs::read(&path)?==bytes => Ok(()),
            Err(e)=>Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "ferrite-observe-test-{}-{}-{n}",
                tag,
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn snapshot_skips_git_and_handles_large_repos() {
        let ws = TestDir::new("git-ws");
        let data = TestDir::new("git-data");
        let git_dir = ws.path().join(".git").join("objects");
        fs::create_dir_all(&git_dir).unwrap();
        for i in 0..4100 {
            fs::write(git_dir.join(format!("obj-{i}")), "g").unwrap();
        }
        let m = Monitor::new(ws.path(), data.path(), "snap-git").unwrap();
        assert!(m.snapshot().is_some(), ".git should be skipped");

        let src = ws.path().join("src");
        fs::create_dir_all(&src).unwrap();
        for i in 0..4200 {
            fs::write(src.join(format!("f-{i}.rs")), "fn f() {}\n").unwrap();
        }
        let h1 = m.snapshot().expect("large repo snapshot should succeed");
        let h2 = m.snapshot().expect("unchanged large repo snapshot should succeed");
        assert_eq!(h1, h2);

        fs::write(src.join("f-0.rs"), "fn f() { let _ = 1; }\n").unwrap();
        let h3 = m.snapshot().expect("modified large repo snapshot should succeed");
        assert_ne!(h1, h3);
    }

    #[test]
    fn snapshot_skips_root_target_but_observes_nested_target() {
        let ws = TestDir::new("target-ws");
        let data = TestDir::new("target-data");
        fs::create_dir_all(ws.path().join("target")).unwrap();
        fs::create_dir_all(ws.path().join("src").join("target")).unwrap();
        let m = Monitor::new(ws.path(), data.path(), "snap-target").unwrap();

        let h0 = m.snapshot().unwrap();
        fs::write(ws.path().join("target").join("build.o"), "x").unwrap();
        assert_eq!(h0, m.snapshot().unwrap(), "root target/ is build output");

        fs::write(ws.path().join("src").join("target").join("mod.rs"), "x").unwrap();
        assert_ne!(h0, m.snapshot().unwrap(), "nested target/ is source");
    }

    #[tokio::test]
    async fn probe_ticket_does_not_reset_exec_streak() {
        let ws = TestDir::new("streak-ws");
        let data = TestDir::new("streak-data");
        let monitor = Arc::new(Monitor::new(ws.path(), data.path(), "streak-probe").unwrap());
        CURRENT
            .scope(monitor, async {
                let t1 = begin("exec", "grep foo a.txt");
                t1.finish(Some(1), "no match", false);
                assert_eq!(streak(), 0);

                let tp = begin("probe", "probe python3 (10B)");
                tp.finish(Some(0), "ok", false);

                let t2 = begin("exec", "grep bar a.txt");
                t2.finish(Some(1), "no match", false);
                assert_eq!(streak(), 2);
            })
            .await;
    }

    #[tokio::test]
    async fn large_10k_repo_triggers_no_progress_and_measures_snapshot_latency() {
        let ws = TestDir::new("10k-ws");
        let data = TestDir::new("10k-data");
        for d in 0..100 {
            let sub = ws.path().join(format!("d{d:02}"));
            fs::create_dir_all(&sub).unwrap();
            for f in 0..100 {
                fs::write(sub.join(format!("f{f:02}.txt")), "seed\n").unwrap();
            }
        }
        let m = Monitor::new(ws.path(), data.path(), "snap-10k").unwrap();
        let t0 = Instant::now();
        let snap = m.snapshot();
        let elapsed = t0.elapsed();
        eprintln!("10k-file snapshot took {}ms", elapsed.as_millis());
        assert!(snap.is_some(), "10k-file repo snapshot must succeed");
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "10k-file snapshot too slow: {elapsed:?}"
        );

        let monitor = Arc::new(m);
        CURRENT
            .scope(monitor, async {
                let t1 = begin("exec", "grep foo d00/f00.txt");
                t1.finish(Some(1), "no match", false);
                assert_eq!(streak(), 0);

                let t2 = begin("exec", "grep bar d00/f00.txt");
                t2.finish(Some(1), "no match", false);
                assert_eq!(streak(), 2);

                fs::write(ws.path().join("d00").join("f00.txt"), "changed\n").unwrap();
                let t3 = begin("exec", "grep baz d00/f00.txt");
                t3.finish(Some(1), "no match", false);
                assert_eq!(streak(), 0);
            })
            .await;
    }
}
