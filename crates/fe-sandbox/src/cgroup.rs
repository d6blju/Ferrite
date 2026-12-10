use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::SandboxError;

pub const DAEMON_DEFAULT_MEM_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupMode {
    V2,
    V1,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupLimits {
    pub memory_max_bytes: u64,
    pub pids_max: u32,
    pub cpu_quota_pct: Option<u32>,
}

impl Default for CgroupLimits {
    fn default() -> Self {
        Self {
            memory_max_bytes: 256 * 1024 * 1024,
            pids_max: 64,
            cpu_quota_pct: Some(100),
        }
    }
}

pub fn detect_cgroup_mode(root: &Path) -> CgroupMode {
    if root.join("cgroup.controllers").exists() {
        CgroupMode::V2
    } else if root.join("memory").is_dir() && root.join("pids").is_dir() {
        CgroupMode::V1
    } else {
        CgroupMode::Unavailable
    }
}

/// Manages a per-task cgroup (v2 or v1 fallback) with whole-group kill and cleanup.
#[derive(Debug, Clone)]
pub struct TaskCgroup {
    mode: CgroupMode,
    paths: Vec<PathBuf>,
}

impl TaskCgroup {
    pub fn create(
        root: impl AsRef<Path>,
        group_name: &str,
        limits: CgroupLimits,
    ) -> Result<Self, SandboxError> {
        let root = root.as_ref();
        let mode = detect_cgroup_mode(root);
        match mode {
            CgroupMode::V2 => {
                let dir = root.join(group_name);
                fs::create_dir_all(&dir)?;
                let _ = fs::write(dir.join("memory.max"), limits.memory_max_bytes.to_string());
                let _ = fs::write(dir.join("pids.max"), limits.pids_max.to_string());
                if let Some(pct) = limits.cpu_quota_pct {
                    let quota = (pct as u64) * 1_000;
                    let _ = fs::write(dir.join("cpu.max"), format!("{quota} 100000"));
                }
                Ok(Self {
                    mode,
                    paths: vec![dir],
                })
            }
            CgroupMode::V1 => {
                let mem_dir = root.join("memory").join(group_name);
                let pids_dir = root.join("pids").join(group_name);
                fs::create_dir_all(&mem_dir)?;
                fs::create_dir_all(&pids_dir)?;
                let _ = fs::write(
                    mem_dir.join("memory.limit_in_bytes"),
                    limits.memory_max_bytes.to_string(),
                );
                let _ = fs::write(pids_dir.join("pids.max"), limits.pids_max.to_string());

                let mut paths = vec![mem_dir, pids_dir];
                let cpu_root = root.join("cpu");
                if cpu_root.is_dir() {
                    let cpu_dir = cpu_root.join(group_name);
                    if fs::create_dir_all(&cpu_dir).is_ok() {
                        if let Some(pct) = limits.cpu_quota_pct {
                            let _ = fs::write(cpu_dir.join("cpu.cfs_period_us"), "100000");
                            let _ = fs::write(
                                cpu_dir.join("cpu.cfs_quota_us"),
                                ((pct as u64) * 1_000).to_string(),
                            );
                        }
                        paths.push(cpu_dir);
                    }
                }
                Ok(Self { mode, paths })
            }
            CgroupMode::Unavailable => Err(SandboxError::CgroupUnavailable),
        }
    }

    pub fn mode(&self) -> CgroupMode {
        self.mode
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn attach_pid(&self, pid: u32) -> Result<(), SandboxError> {
        let pid_s = pid.to_string();
        for dir in &self.paths {
            let procs = dir.join("cgroup.procs");
            if procs.exists() {
                fs::write(procs, &pid_s)?;
            }
        }
        Ok(())
    }

    /// Kill every remaining PID in the cgroup and remove all cgroup directories.
    pub fn kill_and_cleanup(&self) -> Result<usize, SandboxError> {
        let mut killed = 0usize;
        if self.mode == CgroupMode::V2 {
            for dir in &self.paths {
                let kill_file = dir.join("cgroup.kill");
                if kill_file.exists() {
                    let _ = fs::write(&kill_file, "1");
                }
            }
        }

        // Also explicitly SIGKILL any PIDs listed in `cgroup.procs` (handles cgroup v1 cleanly).
        for dir in &self.paths {
            let procs_file = dir.join("cgroup.procs");
            if let Ok(content) = fs::read_to_string(&procs_file) {
                for line in content.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if let Ok(pid) = line.parse::<u32>() {
                        if pid != std::process::id() {
                            let _ = Command::new("kill").arg("-9").arg(pid.to_string()).status();
                            killed += 1;
                        }
                    }
                }
            }
        }

        // Remove cgroup dirs: kernel cgroupfs only allows rmdir, while simulated tempdirs
        // contain regular files on disk.
        for dir in &self.paths {
            if dir.starts_with("/sys/fs/cgroup") {
                let _ = fs::remove_dir(dir);
            } else {
                let _ = fs::remove_dir_all(dir);
            }
        }
        Ok(killed)
    }
}

/// Best-effort apply a hard memory cap (default 64MB) to the `ferrited` process itself.
pub fn apply_daemon_self_limit(mem_bytes: u64) -> Option<TaskCgroup> {
    let root = Path::new("/sys/fs/cgroup");
    if detect_cgroup_mode(root) == CgroupMode::Unavailable {
        return None;
    }
    let group_name = format!("ferrited-{}", std::process::id());
    let limits = CgroupLimits {
        memory_max_bytes: mem_bytes,
        pids_max: 128,
        cpu_quota_pct: None,
    };
    let cg = TaskCgroup::create(root, &group_name, limits).ok()?;
    let _ = cg.attach_pid(std::process::id());
    Some(cg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgroup_v2_and_v1_create_attach_and_cleanup() {
        // Test simulated cgroup v2 layout.
        let v2_dir = tempfile::tempdir().unwrap();
        fs::write(v2_dir.path().join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        let cg2 = TaskCgroup::create(v2_dir.path(), "task-1", CgroupLimits::default()).unwrap();
        assert_eq!(cg2.mode(), CgroupMode::V2);
        assert_eq!(
            fs::read_to_string(v2_dir.path().join("task-1/pids.max")).unwrap(),
            "64"
        );
        cg2.kill_and_cleanup().unwrap();
        assert!(!v2_dir.path().join("task-1").exists());

        // Test simulated CentOS 7 cgroup v1 layout.
        let v1_dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(v1_dir.path().join("memory")).unwrap();
        fs::create_dir_all(v1_dir.path().join("pids")).unwrap();
        let cg1 = TaskCgroup::create(v1_dir.path(), "task-2", CgroupLimits::default()).unwrap();
        assert_eq!(cg1.mode(), CgroupMode::V1);
        assert!(v1_dir.path().join("memory/task-2/memory.limit_in_bytes").exists());
        cg1.kill_and_cleanup().unwrap();
        assert!(!v1_dir.path().join("memory/task-2").exists());
    }
}
