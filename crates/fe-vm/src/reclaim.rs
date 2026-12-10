use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{VmBackend, VmSpec};
use crate::VmError;

const HOLE_CHUNK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostMetrics {
    pub ts_ms: u64,
    pub backend: String,
    pub vm_rss_kb: u64,
    pub vdisk_logical_bytes: u64,
    pub vdisk_actual_bytes: u64,
    pub reclaimed_bytes: u64,
}

/// Create an empty sparse virtual disk image of `logical_bytes` using minimal host blocks.
pub fn create_sparse_file(path: impl AsRef<Path>, logical_bytes: u64) -> Result<(), VmError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    f.set_len(logical_bytes)?;
    f.sync_data()?;
    Ok(())
}

/// Return `(logical_bytes, actual_host_bytes)`.
pub fn measure_sparse_file(path: impl AsRef<Path>) -> Result<(u64, u64), VmError> {
    let path = path.as_ref();
    if !path.exists() {
        return Err(VmError::NotFound(path.display().to_string()));
    }
    let meta = fs::metadata(path)?;
    let logical = meta.len();
    #[cfg(unix)]
    let actual = {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    };
    #[cfg(not(unix))]
    let actual = logical;
    Ok((logical, actual))
}

/// Compact a sparse virtual disk file by punching/skipping all-zero chunks so host
/// block allocation drops back toward zero bloat, and append `HostMetrics` to `host_metrics.jsonl`.
pub fn compact_sparse_file(
    path: impl AsRef<Path>,
    metrics_dir: Option<&Path>,
    backend: VmBackend,
) -> Result<HostMetrics, VmError> {
    let path = path.as_ref();
    let (logical, actual_before) = measure_sparse_file(path)?;

    // First try OS-native `fallocate -d` on Unix if available.
    let fallocate_ok = Command::new("fallocate")
        .arg("-d")
        .arg(path)
        .status()
        .is_ok_and(|s| s.success());

    let (_, actual_mid) = measure_sparse_file(path)?;
    // If fallocate didn't reduce allocation (or isn't installed/supported), perform
    // a safe pure-Rust sparse copy-and-rename punching all-zero 64KB chunks.
    if !fallocate_ok || actual_mid >= actual_before {
        sparse_rewrite_in_place(path, logical)?;
    }

    let (logical_after, actual_after) = measure_sparse_file(path)?;
    let reclaimed_bytes = actual_before.saturating_sub(actual_after);
    let metrics = HostMetrics {
        ts_ms: now_ms(),
        backend: backend.as_str().to_string(),
        vm_rss_kb: read_proc_rss_kb(),
        vdisk_logical_bytes: logical_after,
        vdisk_actual_bytes: actual_after,
        reclaimed_bytes,
    };

    if let Some(dir) = metrics_dir {
        fs::create_dir_all(dir)?;
        let log_path = dir.join("host_metrics.jsonl");
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        let line = serde_json::to_string(&metrics)?;
        writeln!(f, "{line}")?;
    }

    Ok(metrics)
}

fn sparse_rewrite_in_place(path: &Path, logical_len: u64) -> Result<(), VmError> {
    let tmp_path = path.with_extension("compact.tmp");
    {
        let mut src = File::open(path)?;
        let mut dst = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;

        let mut buf = vec![0u8; HOLE_CHUNK_SIZE];
        let mut pending_hole: u64 = 0;

        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let slice = &buf[..n];
            if slice.iter().all(|&b| b == 0) {
                pending_hole += n as u64;
            } else {
                if pending_hole > 0 {
                    dst.seek(SeekFrom::Current(pending_hole as i64))?;
                    pending_hole = 0;
                }
                dst.write_all(slice)?;
            }
        }
        dst.set_len(logical_len)?;
        dst.sync_data()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

pub fn read_recent_metrics(metrics_dir: &Path, limit: usize) -> Result<Vec<HostMetrics>, VmError> {
    let log_path = metrics_dir.join("host_metrics.jsonl");
    if !log_path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(log_path)?;
    let reader = BufReader::new(file);
    let mut items = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(m) = serde_json::from_str::<HostMetrics>(trimmed) {
            items.push(m);
        }
    }
    if items.len() > limit {
        let start = items.len() - limit;
        items.drain(0..start);
    }
    Ok(items)
}

pub fn render_compact_plan(spec: &VmSpec) -> Vec<String> {
    let disk = spec.data_disk_path.display();
    match spec.backend {
        VmBackend::Wsl2 => vec![
            format!("wsl -d {} -- fstrim -av", spec.name),
            "wsl --shutdown".to_string(),
            format!("Optimize-VHD -Path \"{}\" -Mode Full", disk),
        ],
        VmBackend::HyperV => vec![
            format!("Stop-VM -Name {}", spec.name),
            format!("Optimize-VHD -Path \"{}\" -Mode Full", disk),
            format!("Start-VM -Name {}", spec.name),
        ],
        VmBackend::MacVz => vec![
            "fstrim -av".to_string(),
            format!("ferctl vm compact --data-disk \"{}\"", disk),
        ],
        VmBackend::LinuxLocal => vec![
            format!("ferctl vm compact --data-disk \"{}\"", disk),
        ],
    }
}

fn read_proc_rss_kb() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = fs::read_to_string("/proc/self/statm") {
            if let Some(pages) = statm.split_whitespace().nth(1).and_then(|s| s.parse::<u64>().ok()) {
                return pages * 4;
            }
        }
    }
    0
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
    fn sparse_compact_reclaims_zeroed_blocks_and_logs_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("disk.img");
        let metrics_dir = dir.path().join("metrics");

        let size = 4 * 1024 * 1024;
        create_sparse_file(&img, size).unwrap();

        // Write 1MB non-zero data at offset 0, then overwrite with zeros to simulate freed blocks.
        {
            let mut f = OpenOptions::new().write(true).open(&img).unwrap();
            let ones = vec![0xABu8; 1024 * 1024];
            f.write_all(&ones).unwrap();
            f.sync_data().unwrap();
        }
        let (_, used_with_data) = measure_sparse_file(&img).unwrap();

        {
            let mut f = OpenOptions::new().write(true).open(&img).unwrap();
            let zeros = vec![0u8; 1024 * 1024];
            f.write_all(&zeros).unwrap();
            f.sync_data().unwrap();
        }

        let m = compact_sparse_file(&img, Some(&metrics_dir), VmBackend::LinuxLocal).unwrap();
        assert_eq!(m.vdisk_logical_bytes, size);
        #[cfg(unix)]
        {
            assert!(used_with_data >= 512 * 1024);
            assert!(
                m.vdisk_actual_bytes < used_with_data,
                "actual_after={} should be < used_with_data={}",
                m.vdisk_actual_bytes,
                used_with_data
            );
            assert!(m.reclaimed_bytes > 0);
        }

        let hist = read_recent_metrics(&metrics_dir, 10).unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].vdisk_logical_bytes, size);
    }
}
