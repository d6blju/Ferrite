use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::TextDiff;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub path: String,
    pub hash: String,
    pub version: u32,
    pub sent_ranges: Vec<(u32, u32)>,
    #[serde(skip)]
    pub snapshot: String,
    #[serde(skip)]
    pub history: HashMap<u32, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObserveOutcome {
    Fresh { version: u32 },
    Unchanged { version: u32 },
    Changed { prev_version: u32, new_version: u32, diff: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleInfo {
    pub base: u32,
    pub cur: u32,
    pub diff: String,
}

/// Per-session file version table enabling zero-content repeat reads and stale-patch detection.
#[derive(Debug, Clone, Default)]
pub struct FileVersionTable {
    records: HashMap<String, FileRecord>,
}

impl FileVersionTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, rel_path: &str) -> Option<&FileRecord> {
        self.records.get(&normalize_rel(rel_path))
    }

    pub fn observe(&mut self, rel_path: &str, content: &str) -> ObserveOutcome {
        let key = normalize_rel(rel_path);
        let hash = sha256_hex(content);

        if let Some(rec) = self.records.get_mut(&key) {
            if rec.hash == hash {
                return ObserveOutcome::Unchanged {
                    version: rec.version,
                };
            }
            let prev_version = rec.version;
            let new_version = prev_version + 1;
            let diff = unified_diff(&rec.snapshot, content, &key, prev_version, new_version);
            rec.hash = hash;
            rec.version = new_version;
            rec.snapshot = content.to_string();
            rec.history.insert(new_version, rec.snapshot.clone());
            rec.sent_ranges.clear();
            ObserveOutcome::Changed {
                prev_version,
                new_version,
                diff,
            }
        } else {
            let mut history = HashMap::new();
            history.insert(1, content.to_string());
            self.records.insert(
                key.clone(),
                FileRecord {
                    path: key,
                    hash,
                    version: 1,
                    sent_ranges: Vec::new(),
                    snapshot: content.to_string(),
                    history,
                },
            );
            ObserveOutcome::Fresh { version: 1 }
        }
    }

    pub fn is_range_covered(&self, rel_path: &str, start: u32, end: u32) -> bool {
        let key = normalize_rel(rel_path);
        let Some(rec) = self.records.get(&key) else {
            return false;
        };
        rec.sent_ranges
            .iter()
            .any(|&(s, e)| s <= start && end <= e)
    }

    pub fn mark_range_sent(&mut self, rel_path: &str, start: u32, end: u32) {
        let key = normalize_rel(rel_path);
        let Some(rec) = self.records.get_mut(&key) else {
            return;
        };
        merge_range(&mut rec.sent_ranges, start, end);
    }

    pub fn check_base(
        &mut self,
        rel_path: &str,
        base_version: u32,
        current_content: &str,
    ) -> Result<(), StaleInfo> {
        let key = normalize_rel(rel_path);
        let _ = self.observe(&key, current_content);
        let rec = self.records.get(&key).expect("record inserted by observe");
        if rec.version == base_version {
            return Ok(());
        }
        let base_snap = rec
            .history
            .get(&base_version)
            .map(String::as_str)
            .unwrap_or("");
        let diff = unified_diff(base_snap, &rec.snapshot, &key, base_version, rec.version);
        Err(StaleInfo {
            base: base_version,
            cur: rec.version,
            diff,
        })
    }

    pub fn record_patch(&mut self, rel_path: &str, new_content: &str) -> u32 {
        let key = normalize_rel(rel_path);
        let hash = sha256_hex(new_content);
        if let Some(rec) = self.records.get_mut(&key) {
            rec.version += 1;
            rec.hash = hash;
            rec.snapshot = new_content.to_string();
            rec.history.insert(rec.version, rec.snapshot.clone());
            rec.sent_ranges.clear();
            rec.version
        } else {
            let mut history = HashMap::new();
            history.insert(1, new_content.to_string());
            self.records.insert(
                key.clone(),
                FileRecord {
                    path: key,
                    hash,
                    version: 1,
                    sent_ranges: Vec::new(),
                    snapshot: new_content.to_string(),
                    history,
                },
            );
            1
        }
    }

    pub fn sent_ranges(&self, rel_path: &str) -> Vec<(u32, u32)> {
        self.records
            .get(&normalize_rel(rel_path))
            .map(|rec| rec.sent_ranges.clone())
            .unwrap_or_default()
    }

    pub fn restore_sent_ranges(&mut self, rel_path: &str, ranges: Vec<(u32, u32)>) {
        if let Some(rec) = self.records.get_mut(&normalize_rel(rel_path)) {
            rec.sent_ranges = ranges;
        }
    }

    pub fn clear_sent_ranges_for(&mut self, rel_path: &str) {
        if let Some(rec) = self.records.get_mut(&normalize_rel(rel_path)) {
            rec.sent_ranges.clear();
        }
    }

    pub fn clear_sent_ranges(&mut self) {
        for rec in self.records.values_mut() {
            rec.sent_ranges.clear();
        }
    }

    /// Re-mark inline source intervals that remain visible in retained Section ③ events
    /// after a sliding-window fold.
    pub fn retain_ranges_from_events(&mut self, events: &[String]) {
        for ev in events {
            if !ev.starts_with("O:") || !ev.contains('\n') {
                continue;
            }
            let first_line = ev.lines().next().unwrap_or("");
            let Some((_, f_tail)) = first_line.split_once(" F:") else {
                continue;
            };
            let Some((path_ver, range_part)) = f_tail.split_once(" L") else {
                continue;
            };
            let Some((path, ver_s)) = path_ver.rsplit_once("#v") else {
                continue;
            };
            let Ok(ver) = ver_s.parse::<u32>() else {
                continue;
            };
            let range_tok = range_part.split_whitespace().next().unwrap_or("");
            let Some((start_s, end_s)) = range_tok.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(end)) = (start_s.parse::<u32>(), end_s.parse::<u32>()) else {
                continue;
            };
            let key = normalize_rel(path);
            if self.records.get(&key).is_some_and(|rec| rec.version == ver) {
                self.mark_range_sent(&key, start, end);
            }
        }
    }

    /// Restore a `FileVersion` record during WAL replay so daemon restarts keep
    /// accurate file versions instead of resetting back to `v1`.
    pub fn restore_from_wal(
        &mut self,
        rel_path: &str,
        hash: &str,
        version: u32,
        sent_ranges: Vec<(u32, u32)>,
        disk_content: Option<String>,
    ) {
        let key = normalize_rel(rel_path);
        let snapshot = disk_content
            .filter(|c| sha256_hex(c) == hash)
            .unwrap_or_default();
        let entry = self.records.entry(key.clone()).or_insert_with(|| FileRecord {
            path: key,
            hash: hash.to_string(),
            version,
            sent_ranges: Vec::new(),
            snapshot: String::new(),
            history: HashMap::new(),
        });
        entry.hash = hash.to_string();
        entry.version = version;
        entry.sent_ranges = sent_ranges;
        if !snapshot.is_empty() {
            entry.snapshot = snapshot.clone();
            entry.history.insert(version, snapshot);
        }
    }

    /// Compact summary entries for Context Section ② `F:` register.
    pub fn summary_entries(&self) -> Vec<String> {
        let mut keys: Vec<&String> = self.records.keys().collect();
        keys.sort();
        keys.into_iter()
            .map(|k| {
                let rec = &self.records[k];
                if rec.sent_ranges.is_empty() {
                    format!("{}#v{}", rec.path, rec.version)
                } else {
                    let rs = rec
                        .sent_ranges
                        .iter()
                        .map(|(a, b)| format!("L{a}-{b}"))
                        .collect::<Vec<_>>()
                        .join("+");
                    format!("{}#v{}@{rs}", rec.path, rec.version)
                }
            })
            .collect()
    }
}

pub(crate) fn merge_range(ranges: &mut Vec<(u32, u32)>, start: u32, end: u32) {
    ranges.push((start.min(end), start.max(end)));
    ranges.sort_unstable();
    ranges.dedup_by(|next, prev| {
        if next.0 <= prev.1.saturating_add(1) {
            prev.1 = prev.1.max(next.1);
            true
        } else {
            false
        }
    });
}

pub fn normalize_rel(p: &str) -> String {
    let s = p.replace('\\', "/");
    let s = s.strip_prefix("./").unwrap_or(&s);
    s.trim_start_matches('/').to_string()
}

pub fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn unified_diff(old: &str, new: &str, path: &str, v_old: u32, v_new: u32) -> String {
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(2)
        .header(&format!("{path}#v{v_old}"), &format!("{path}#v{v_new}"))
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_sent_ranges_forces_reread_without_losing_version() {
        let mut vt = FileVersionTable::new();
        let src = "fn a() {}\nfn b() {}\n";
        assert_eq!(vt.observe("lib.rs", src), ObserveOutcome::Fresh { version: 1 });
        vt.mark_range_sent("lib.rs", 1, 2);
        assert!(vt.is_range_covered("lib.rs", 1, 2));

        vt.clear_sent_ranges();
        assert!(!vt.is_range_covered("lib.rs", 1, 2));
        assert_eq!(vt.observe("lib.rs", src), ObserveOutcome::Unchanged { version: 1 });
        assert!(vt.check_base("lib.rs", 1, src).is_ok());

        vt.mark_range_sent("lib.rs", 1, 1);
        let saved = vt.sent_ranges("lib.rs");
        vt.mark_range_sent("lib.rs", 1, 2);
        assert!(vt.is_range_covered("lib.rs", 1, 2));
        vt.restore_sent_ranges("lib.rs", saved);
        assert!(vt.is_range_covered("lib.rs", 1, 1));
        assert!(!vt.is_range_covered("lib.rs", 1, 2));
        vt.clear_sent_ranges_for("lib.rs");
        assert!(!vt.is_range_covered("lib.rs", 1, 1));
    }
}
