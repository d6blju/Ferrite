//! One supervised local process per task. No batch or remote dispatch here.
use super::*;
use tokio::task::JoinHandle;

type Output = (Option<i32>, String, StepOutcome);

pub(super) struct Job {
    seq: u32,
    cmd: String,
    handle: JoinHandle<Output>,
}

impl Drop for Job {
    fn drop(&mut self) { self.handle.abort(); }
}

impl Job {
    pub fn running(&self) -> bool { !self.handle.is_finished() }

    pub async fn launch(ws: PathBuf, cmd: String, seq: u32, secs: u64, dispatch: observe::Dispatch) -> Result<Output, Self> {
        let grace = Duration::from_secs(dispatch.grace);
        let mut job = Self {
            seq,
            cmd: cmd.clone(),
            handle: tokio::spawn(observe::CURRENT.scope(observe::CURRENT.with(Arc::clone), async move { execute_local_shell(&ws, &cmd, secs, dispatch).await })),
        };
        match tokio::time::timeout(grace, &mut job.handle).await {
            Ok(result) => Ok(result.unwrap_or_else(|_| interrupted())),
            Err(_) => Err(job),
        }
    }

    pub async fn collect(mut self, app: &AppContext, id: &str, deferred: bool) -> Option<String> {
        let (rc, raw, outcome) = (&mut self.handle).await.unwrap_or_else(|_| interrupted());
        let mut guard = app.state.lock().await;
        let st = &mut *guard;
        let (handle, digest) = ingest_output(&mut st.pool, &raw);
        let _ = st.wal.append(WalRecord::StepEnd {
            task_id: id.to_owned(), step_seq: self.seq, rc,
            handle: handle.clone(), digest: digest.clone(), outcome,
        });
        let _ = st.wal.sync();
        if let Some(ctx) = st.contexts.get_mut(id) {
            if deferred {
                ctx.append_event("O:Waited for pending job. No new action executed.".to_owned());
            }
            ctx.append_event(format_step_event(self.seq, outcome, rc, handle.as_deref(), &digest));
        }
        fold_state_if_needed(st, id);
        (outcome == StepOutcome::Timeout).then(|| self.cmd.clone())
    }
}

fn interrupted() -> Output {
    (None, "E:INTERRUPTED".to_owned(), StepOutcome::Error)
}

pub(super) fn foreground_grace(secs: u64) -> Duration {
    Duration::from_secs(if secs <= 10 { 2 } else { (secs / 4).clamp(10, 15) })
}

// Collapse only separators of simple commands. Never rewrite quoted arguments,
// redirects, expansions, pipelines or scripts. This key is never executed.
pub(super) fn equivalent(a: &PrimitiveCall, b: &PrimitiveCall) -> bool {
    if a == b { return true; }
    let (PrimitiveCall::Exec { target: Target::Local, cmd: x, risk: r },
         PrimitiveCall::Exec { target: Target::Local, cmd: y, risk: s }) = (a, b)
    else { return false };
    r == s && same_command(x, y)
}

pub(super) fn same_command(x: &str, y: &str) -> bool {
    if x == y { return true; }
    let plain = |cmd: &str| cmd.bytes().all(|b| b.is_ascii_alphanumeric() || b" \t_./:+-".contains(&b));
    plain(x) && plain(y) && x.split_ascii_whitespace().eq(y.split_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn match_simple_retries_only() {
        let cmd = |s: &str| PrimitiveCall::Exec { target: Target::Local, cmd: s.into(), risk: RiskLevel::R0 };
        assert!(equivalent(&cmd("cat  data"), &cmd("cat\tdata")));
        for (a,b) in [("cat a","cat b"), ("echo 'a b'","echo 'a  b'"), ("cat\na","cat a")] {
            assert!(!equivalent(&cmd(a), &cmd(b)));
        }
        assert_eq!(foreground_grace(4), Duration::from_secs(2));
        assert_eq!(foreground_grace(60), Duration::from_secs(15));
    }
}
