use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::SandboxError;

#[derive(Debug, Clone)]
pub struct WarmSlot {
    pub id: usize,
    pub dir: PathBuf,
    pub created_at_ms: u64,
}

/// Pre-warmed pool of 2..4 generic sandbox slots enabling sub-30ms task startup.
pub struct WarmPool {
    root: PathBuf,
    capacity: usize,
    next_id: usize,
    ready: VecDeque<WarmSlot>,
}

impl WarmPool {
    pub fn new(root: impl AsRef<Path>, capacity: usize) -> Result<Self, SandboxError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root)?;
        let cap = capacity.clamp(2, 4);
        let mut pool = Self {
            root,
            capacity: cap,
            next_id: 1,
            ready: VecDeque::with_capacity(cap),
        };
        pool.refill()?;
        Ok(pool)
    }

    pub fn ready_count(&self) -> usize {
        self.ready.len()
    }

    pub fn acquire(&mut self) -> Result<WarmSlot, SandboxError> {
        if let Some(slot) = self.ready.pop_front() {
            return Ok(slot);
        }
        self.create_slot()
    }

    pub fn release(&mut self, slot: WarmSlot) -> Result<(), SandboxError> {
        if slot.dir.exists() {
            let _ = fs::remove_dir_all(&slot.dir);
        }
        self.refill()
    }

    fn refill(&mut self) -> Result<(), SandboxError> {
        while self.ready.len() < self.capacity {
            let slot = self.create_slot()?;
            self.ready.push_back(slot);
        }
        Ok(())
    }

    fn create_slot(&mut self) -> Result<WarmSlot, SandboxError> {
        let id = self.next_id;
        self.next_id += 1;
        let dir = self.root.join(format!("slot_{id}"));
        fs::create_dir_all(&dir)?;
        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Ok(WarmSlot {
            id,
            dir,
            created_at_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn warm_pool_acquires_under_30ms_and_refills() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = WarmPool::new(dir.path(), 3).unwrap();
        assert_eq!(pool.ready_count(), 3);

        let t0 = Instant::now();
        let slot = pool.acquire().unwrap();
        let dt = t0.elapsed();
        assert!(dt.as_millis() < 30, "acquire took {}ms", dt.as_millis());
        assert!(slot.dir.exists());
        assert_eq!(pool.ready_count(), 2);

        pool.release(slot).unwrap();
        assert_eq!(pool.ready_count(), 3);
    }
}
