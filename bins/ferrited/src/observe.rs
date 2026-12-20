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

    // Bound the scan. An incomplete observation must never count against the task.
    fn snapshot(&self) -> Option<String> {
        let mut pending = vec![self.root.clone()];
        let mut rows = Vec::new();
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).ok()? {
                let entry = entry.ok()?;
                let path = entry.path();
                if path == self.data { continue; }
                if rows.len() >= 4096 { return None; }
                let m = entry.metadata().ok()?;
                if m.is_dir() { pending.push(path.clone()); }
                rows.push((path,m.ino(),m.len(),m.ctime(),m.ctime_nsec()));
            }
        }
        rows.sort_unstable();
        Some(self.hash(format!("{rows:?}").as_bytes()))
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
        let mut state = self.monitor.streak.lock().unwrap();
        let Some(after) = after.filter(|a| {
            self.kind == "exec" && self.before.as_ref() == Some(a)
        }) else {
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
