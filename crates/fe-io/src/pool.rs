use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use fe_dsl::MemReadQuery;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::sanitize::{sanitize_output, SanitizeConfig};
use crate::IoError;

pub const INLINE_THRESHOLD_BYTES: usize = 1536;
pub const DEFAULT_POOL_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PREVIEW_HEAD_LINES: usize = 15;
const PREVIEW_TAIL_LINES: usize = 15;
const MAX_PREVIEW_LINE_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PagedPreview {
    pub handle: String,
    pub head_lines: Vec<String>,
    pub tail_lines: Vec<String>,
    pub total_lines: usize,
    pub total_bytes: usize,
}

impl PagedPreview {
    /// Format a compact summary for model consumption (head 15 + tail 15 + handle ref).
    pub fn format_compact(&self) -> String {
        let mut out = format!(
            "{} ({}L, {}B)\n--- head {} ---\n",
            self.handle,
            self.total_lines,
            self.total_bytes,
            self.head_lines.len()
        );
        for l in &self.head_lines {
            out.push_str(l);
            out.push('\n');
        }
        if !self.tail_lines.is_empty() {
            out.push_str(&format!("--- tail {} ---\n", self.tail_lines.len()));
            for l in &self.tail_lines {
                out.push_str(l);
                out.push('\n');
            }
        }
        out.trim_end_matches('\n').to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestResult {
    Inline(String),
    Paged(PagedPreview),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandleMeta {
    id: String,
    bytes: u64,
    lines: usize,
    last_access: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PoolIndex {
    next_id: u64,
    access_clock: u64,
    entries: HashMap<String, HandleMeta>,
}

/// Persistent disk-backed handle pool with LRU eviction.
pub struct HandlePool {
    dir: PathBuf,
    max_bytes: u64,
    index: PoolIndex,
    sanitize_cfg: SanitizeConfig,
}

impl HandlePool {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, IoError> {
        Self::open_with_limit(dir, DEFAULT_POOL_MAX_BYTES)
    }

    pub fn open_with_limit(dir: impl AsRef<Path>, max_bytes: u64) -> Result<Self, IoError> {
        let dir = dir.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let index_path = dir.join("index.json");
        let index: PoolIndex = if index_path.exists() {
            let data = fs::read(&index_path)?;
            serde_json::from_slice(&data)?
        } else {
            PoolIndex {
                next_id: 1,
                access_clock: 1,
                entries: HashMap::new(),
            }
        };

        Ok(Self {
            dir,
            max_bytes,
            index,
            sanitize_cfg: SanitizeConfig::default(),
        })
    }

    pub fn with_sanitize_config(mut self, cfg: SanitizeConfig) -> Self {
        self.sanitize_cfg = cfg;
        self
    }

    pub fn total_bytes(&self) -> u64 {
        self.index.entries.values().map(|e| e.bytes).sum()
    }

    pub fn contains(&self, handle: &str) -> bool {
        let norm = normalize_handle(handle);
        self.index.entries.contains_key(&norm)
    }

    /// Sanitize `raw`. Returns `Inline` when <= 1536 bytes, otherwise stores on disk and returns `Paged`.
    pub fn ingest(&mut self, raw: &str) -> Result<IngestResult, IoError> {
        let cleaned = sanitize_output(raw, &self.sanitize_cfg);
        if cleaned.len() <= INLINE_THRESHOLD_BYTES {
            return Ok(IngestResult::Inline(cleaned));
        }

        let id_num = self.index.next_id;
        self.index.next_id += 1;
        let bare_id = format!("m{id_num}");
        let handle = format!("H:{bare_id}");

        let data_path = self.data_path(&handle);
        fs::write(&data_path, cleaned.as_bytes())?;

        let lines: Vec<&str> = cleaned.split('\n').collect();
        let total_lines = lines.len();
        let total_bytes = cleaned.len();

        let head_count = total_lines.min(PREVIEW_HEAD_LINES);
        let head_lines: Vec<String> = lines[..head_count]
            .iter()
            .map(|l| cap_line(l))
            .collect();

        let tail_start = total_lines.saturating_sub(PREVIEW_TAIL_LINES).max(head_count);
        let tail_lines: Vec<String> = lines[tail_start..]
            .iter()
            .map(|l| cap_line(l))
            .collect();

        self.index.access_clock += 1;
        let clock = self.index.access_clock;
        self.index.entries.insert(
            handle.clone(),
            HandleMeta {
                id: handle.clone(),
                bytes: total_bytes as u64,
                lines: total_lines,
                last_access: clock,
            },
        );

        self.evict_if_needed()?;
        self.save_index()?;

        Ok(IngestResult::Paged(PagedPreview {
            handle,
            head_lines,
            tail_lines,
            total_lines,
            total_bytes,
        }))
    }

    /// Execute a paged `mem_read` query against a stored handle.
    pub fn mem_read(&mut self, handle: &str, query: &MemReadQuery) -> Result<String, IoError> {
        let norm = normalize_handle(handle);
        if !self.index.entries.contains_key(&norm) {
            return Err(IoError::HandleNotFound(norm));
        }

        self.index.access_clock += 1;
        let clock = self.index.access_clock;
        if let Some(meta) = self.index.entries.get_mut(&norm) {
            meta.last_access = clock;
        }
        self.save_index()?;

        let path = self.data_path(&norm);
        let file = File::open(path)?;
        let reader = BufReader::new(file);

        match query {
            MemReadQuery::Range { start, end } => {
                let start = (*start).max(1);
                let end = (*end).max(start);
                let mut out = Vec::new();
                for (idx, line_res) in reader.lines().enumerate() {
                    let lineno = idx + 1;
                    if lineno > end {
                        break;
                    }
                    let line = line_res?;
                    if lineno >= start {
                        out.push(format!("{lineno}:{line}"));
                    }
                }
                Ok(out.join("\n"))
            }
            MemReadQuery::Grep {
                pattern,
                max_matches,
            } => {
                let re = Regex::new(pattern)?;
                let mut matches = Vec::new();
                let mut total_hits = 0usize;
                for (idx, line_res) in reader.lines().enumerate() {
                    let line = line_res?;
                    if re.is_match(&line) {
                        total_hits += 1;
                        if matches.len() < *max_matches {
                            matches.push(format!("{}:{line}", idx + 1));
                        }
                    }
                }
                if total_hits > matches.len() {
                    matches.push(format!(
                        "... ({} more matches)",
                        total_hits - matches.len()
                    ));
                }
                Ok(matches.join("\n"))
            }
            MemReadQuery::Count { pattern } => {
                let re = Regex::new(pattern)?;
                let mut count = 0usize;
                for line_res in reader.lines() {
                    let line = line_res?;
                    if re.is_match(&line) {
                        count += 1;
                    }
                }
                Ok(count.to_string())
            }
        }
    }

    fn data_path(&self, handle: &str) -> PathBuf {
        let bare = handle.strip_prefix("H:").unwrap_or(handle);
        self.dir.join(format!("{bare}.dat"))
    }

    fn save_index(&self) -> Result<(), IoError> {
        let tmp = self.dir.join("index.json.tmp");
        let dst = self.dir.join("index.json");
        let bytes = serde_json::to_vec(&self.index)?;
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, &dst)?;
        Ok(())
    }

    fn evict_if_needed(&mut self) -> Result<(), IoError> {
        while self.total_bytes() > self.max_bytes && self.index.entries.len() > 1 {
            let oldest = self
                .index
                .entries
                .values()
                .min_by_key(|m| m.last_access)
                .map(|m| m.id.clone());
            if let Some(id) = oldest {
                self.index.entries.remove(&id);
                let _ = fs::remove_file(self.data_path(&id));
            } else {
                break;
            }
        }
        Ok(())
    }
}

fn normalize_handle(h: &str) -> String {
    if h.starts_with("H:") {
        h.to_string()
    } else {
        format!("H:{h}")
    }
}

fn cap_line(line: &str) -> String {
    if line.chars().count() <= MAX_PREVIEW_LINE_CHARS {
        line.to_string()
    } else {
        let truncated: String = line.chars().take(MAX_PREVIEW_LINE_CHARS).collect();
        format!("{truncated}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_vs_paged_10mb_log_and_mem_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open(dir.path()).unwrap();

        let small = pool.ingest("ok\n").unwrap();
        assert_eq!(small, IngestResult::Inline("ok".into()));

        // Synthesize a ~10MB log with unique line numbers so repeat collapse does not shrink it.
        let mut big_log = String::with_capacity(10_500_000);
        for i in 1..=160_000 {
            if i == 80_000 {
                big_log.push_str("line=80000 LEVEL=FATAL reason=upstream_pool_exhausted\n");
            } else {
                big_log.push_str(&format!(
                    "line={i} LEVEL=INFO req_id={i:06} status=200 latency_ms=3\n"
                ));
            }
        }
        assert!(big_log.len() > 9 * 1024 * 1024);

        let res = pool.ingest(&big_log).unwrap();
        let preview = match res {
            IngestResult::Paged(p) => p,
            IngestResult::Inline(_) => panic!("expected paged handle for 10MB log"),
        };
        let compact = preview.format_compact();
        // Compact representation must easily stay under 2KB (~500 tokens).
        assert!(compact.len() < 2048, "compact len was {}", compact.len());
        assert_eq!(preview.head_lines.len(), 15);
        assert_eq!(preview.tail_lines.len(), 15);

        let found = pool
            .mem_read(
                &preview.handle,
                &MemReadQuery::Grep {
                    pattern: "FATAL".into(),
                    max_matches: 5,
                },
            )
            .unwrap();
        assert!(found.contains("80000:line=80000 LEVEL=FATAL"));

        let count = pool
            .mem_read(
                &preview.handle,
                &MemReadQuery::Count {
                    pattern: "LEVEL=FATAL".into(),
                },
            )
            .unwrap();
        assert_eq!(count, "1");

        let range = pool
            .mem_read(
                &preview.handle,
                &MemReadQuery::Range {
                    start: 79_999,
                    end: 80_001,
                },
            )
            .unwrap();
        assert!(range.contains("80000:line=80000 LEVEL=FATAL"));

        // Reopen from disk after simulated restart; handle must still work.
        let mut reopened = HandlePool::open(dir.path()).unwrap();
        assert!(reopened.contains(&preview.handle));
        let count_after = reopened
            .mem_read(
                &preview.handle,
                &MemReadQuery::Count {
                    pattern: "FATAL".into(),
                },
            )
            .unwrap();
        assert_eq!(count_after, "1");
    }

    #[test]
    fn lru_eviction_respects_max_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let mut pool = HandlePool::open_with_limit(dir.path(), 5000).unwrap();

        let mk = |tag: char| -> String {
            (0..80)
                .map(|i| format!("{tag}-row-{i:04}-payload-data"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let h1 = match pool.ingest(&mk('a')).unwrap() {
            IngestResult::Paged(p) => p.handle,
            _ => panic!("expected paged"),
        };
        let h2 = match pool.ingest(&mk('b')).unwrap() {
            IngestResult::Paged(p) => p.handle,
            _ => panic!("expected paged"),
        };
        // Access h1 so h2 becomes least-recently-used.
        let _ = pool
            .mem_read(&h1, &MemReadQuery::Range { start: 1, end: 2 })
            .unwrap();

        let h3 = match pool.ingest(&mk('c')).unwrap() {
            IngestResult::Paged(p) => p.handle,
            _ => panic!("expected paged"),
        };

        assert!(pool.contains(&h1));
        assert!(!pool.contains(&h2));
        assert!(pool.contains(&h3));
        assert!(pool.total_bytes() <= 5000);
    }
}
