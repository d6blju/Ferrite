use std::fs;
use std::path::{Path, PathBuf};

use fe_proto::PersistPolicy;

use crate::SandboxError;

/// Task working-layer manager supporting `none`, `checkpoint`, and `disk` policies.
#[derive(Debug, Clone)]
pub struct WorkLayer {
    task_id: String,
    policy: PersistPolicy,
    work_dir: PathBuf,
    snapshot_root: PathBuf,
}

impl WorkLayer {
    pub fn prepare(
        data_dir: impl AsRef<Path>,
        task_id: &str,
        policy: PersistPolicy,
    ) -> Result<Self, SandboxError> {
        let data_dir = data_dir.as_ref();
        let snapshot_root = data_dir.join("snapshots").join(task_id);
        let work_dir = match policy {
            PersistPolicy::None => std::env::temp_dir().join(format!("ferrite-wl-{task_id}")),
            PersistPolicy::Checkpoint | PersistPolicy::Disk => data_dir.join("work").join(task_id),
        };
        fs::create_dir_all(&work_dir)?;
        if policy == PersistPolicy::Checkpoint {
            fs::create_dir_all(&snapshot_root)?;
        }
        Ok(Self {
            task_id: task_id.to_string(),
            policy,
            work_dir,
            snapshot_root,
        })
    }

    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    pub fn policy(&self) -> PersistPolicy {
        self.policy
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Snapshot current working layer for `PersistPolicy::Checkpoint`.
    pub fn snapshot_checkpoint(&self, seq: u64) -> Result<Option<PathBuf>, SandboxError> {
        if self.policy != PersistPolicy::Checkpoint {
            return Ok(None);
        }
        let dst = self.snapshot_root.join(format!("ckpt_{seq:06}"));
        if dst.exists() {
            fs::remove_dir_all(&dst)?;
        }
        copy_dir_recursive(&self.work_dir, &dst)?;
        Ok(Some(dst))
    }

    /// Restore latest checkpoint snapshot into `work_dir` after restart.
    pub fn restore_latest_checkpoint(&self) -> Result<bool, SandboxError> {
        if self.policy != PersistPolicy::Checkpoint || !self.snapshot_root.exists() {
            return Ok(false);
        }
        let mut snaps: Vec<PathBuf> = fs::read_dir(&self.snapshot_root)?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        snaps.sort();
        let Some(latest) = snaps.last() else {
            return Ok(false);
        };

        if self.work_dir.exists() {
            fs::remove_dir_all(&self.work_dir)?;
        }
        copy_dir_recursive(latest, &self.work_dir)?;
        Ok(true)
    }

    /// Clean up ephemeral layer (`PersistPolicy::None`); preserve `Disk` / `Checkpoint` snapshots.
    pub fn cleanup(&self) -> Result<(), SandboxError> {
        if self.policy == PersistPolicy::None && self.work_dir.exists() {
            fs::remove_dir_all(&self.work_dir)?;
        }
        Ok(())
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), SandboxError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let s = entry.path();
        let d = dst.join(entry.file_name());
        if s.is_dir() {
            copy_dir_recursive(&s, &d)?;
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persist_policies_none_checkpoint_disk() {
        let dir = tempfile::tempdir().unwrap();

        // None removes work_dir on cleanup.
        let wl_none = WorkLayer::prepare(dir.path(), "t-none", PersistPolicy::None).unwrap();
        fs::write(wl_none.work_dir().join("tmp.txt"), "ephemeral").unwrap();
        wl_none.cleanup().unwrap();
        assert!(!wl_none.work_dir().exists());

        // Checkpoint snapshots and restores after simulated wipe.
        let wl_ckpt =
            WorkLayer::prepare(dir.path(), "t-ckpt", PersistPolicy::Checkpoint).unwrap();
        fs::write(wl_ckpt.work_dir().join("state.txt"), "v1").unwrap();
        wl_ckpt.snapshot_checkpoint(10).unwrap();
        fs::write(wl_ckpt.work_dir().join("state.txt"), "corrupted").unwrap();
        assert!(wl_ckpt.restore_latest_checkpoint().unwrap());
        assert_eq!(
            fs::read_to_string(wl_ckpt.work_dir().join("state.txt")).unwrap(),
            "v1"
        );

        // Disk persists across cleanup.
        let wl_disk = WorkLayer::prepare(dir.path(), "t-disk", PersistPolicy::Disk).unwrap();
        fs::write(wl_disk.work_dir().join("code.rs"), "fn main() {}").unwrap();
        wl_disk.cleanup().unwrap();
        assert!(wl_disk.work_dir().join("code.rs").exists());
    }
}
