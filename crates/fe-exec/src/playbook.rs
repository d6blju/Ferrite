use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use fe_dsl::BatchProgram;
use serde::{Deserialize, Serialize};

use crate::ExecError;

/// Adaptive `max_steps` policy based on historical batch prediction hit rates.
pub struct AdaptiveBatchPolicy;

impl AdaptiveBatchPolicy {
    pub fn recommended_max(history_hit_rates: &[u8]) -> u32 {
        if history_hit_rates.is_empty() {
            return 8;
        }
        let recent = if history_hit_rates.len() > 10 {
            &history_hit_rates[history_hit_rates.len() - 10..]
        } else {
            history_hit_rates
        };
        let sum: u32 = recent.iter().map(|&x| x as u32).sum();
        let avg = sum / (recent.len() as u32);
        if avg >= 70 {
            8
        } else if avg >= 40 {
            5
        } else {
            3
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookEntry {
    pub name: String,
    pub program: BatchProgram,
    pub successes: u32,
    pub solidified: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PlaybookFile {
    entries: HashMap<String, PlaybookEntry>,
}

/// Persistent store for solidified batch playbooks (`N:run <name> [target]`).
pub struct PlaybookStore {
    path: PathBuf,
    data: PlaybookFile,
}

impl PlaybookStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ExecError> {
        let path = path.as_ref().to_path_buf();
        let data = if path.exists() {
            let bytes = fs::read(&path)?;
            serde_json::from_slice(&bytes)?
        } else {
            PlaybookFile::default()
        };
        Ok(Self { path, data })
    }

    /// Record a successful batch run; after 2+ successes with identical program,
    /// mark it as solidified.
    pub fn record_success(&mut self, name: &str, program: BatchProgram) -> Result<bool, ExecError> {
        let entry = self
            .data
            .entries
            .entry(name.to_string())
            .or_insert_with(|| PlaybookEntry {
                name: name.to_string(),
                program: program.clone(),
                successes: 0,
                solidified: false,
            });
        if entry.program == program {
            entry.successes += 1;
        } else {
            entry.program = program;
            entry.successes = 1;
            entry.solidified = false;
        }
        if entry.successes >= 2 {
            entry.solidified = true;
        }
        let solidified = entry.solidified;
        self.save()?;
        Ok(solidified)
    }

    pub fn get(&self, name: &str) -> Option<&BatchProgram> {
        self.data
            .entries
            .get(name)
            .filter(|e| e.solidified)
            .map(|e| &e.program)
    }

    pub fn list_solidified(&self) -> Vec<&PlaybookEntry> {
        self.data
            .entries
            .values()
            .filter(|e| e.solidified)
            .collect()
    }

    fn save(&self) -> Result<(), ExecError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let bytes = serde_json::to_vec_pretty(&self.data)?;
        fs::write(&self.path, bytes)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fe_dsl::parse_batch;

    #[test]
    fn adaptive_max_adjusts_by_hit_rate() {
        assert_eq!(AdaptiveBatchPolicy::recommended_max(&[]), 8);
        assert_eq!(AdaptiveBatchPolicy::recommended_max(&[90, 80, 75]), 8);
        assert_eq!(AdaptiveBatchPolicy::recommended_max(&[50, 45, 55]), 5);
        assert_eq!(AdaptiveBatchPolicy::recommended_max(&[20, 30, 10]), 3);
    }

    #[test]
    fn playbook_solidifies_after_two_successes_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let pb_path = dir.path().join("playbooks.json");
        let prog = parse_batch("B:max=4,t=10s\n1 ls /tmp\nR").unwrap();

        {
            let mut store = PlaybookStore::open(&pb_path).unwrap();
            assert!(!store.record_success("diag_tmp", prog.clone()).unwrap());
            assert!(store.get("diag_tmp").is_none());
            assert!(store.record_success("diag_tmp", prog.clone()).unwrap());
            assert!(store.get("diag_tmp").is_some());
        }

        let reopened = PlaybookStore::open(&pb_path).unwrap();
        assert_eq!(reopened.get("diag_tmp"), Some(&prog));
    }
}
