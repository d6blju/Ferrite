use std::fs;
use std::path::Path;

use similar::{ChangeTag, TextDiff};

use crate::symbols::resolve_workspace_path;
use crate::versions::FileVersionTable;
use crate::CodeError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditBlock {
    pub search: String,
    pub replace: String,
}

/// Apply search/replace edits gated on `base_version`.
/// Returns `ok F:<path>#v<next> +<added>-<removed>` or `CodeError::Stale` with unified diff.
pub fn apply_patch(
    root: &Path,
    rel_path: &str,
    base_version: u32,
    edits: &[EditBlock],
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_path)?;
    let original = fs::read_to_string(&full)?;

    if let Err(stale) = versions.check_base(&norm, base_version, &original) {
        return Err(CodeError::Stale {
            base: stale.base,
            cur: stale.cur,
            diff: stale.diff,
        });
    }

    let mut updated = original.clone();
    for edit in edits {
        let count = updated.matches(&edit.search).count();
        if count == 0 {
            return Err(CodeError::PatchNoMatch(norm));
        }
        if count > 1 {
            return Err(CodeError::PatchAmbiguous { path: norm, count });
        }
        updated = updated.replacen(&edit.search, &edit.replace, 1);
    }

    fs::write(&full, updated.as_bytes())?;
    let new_version = versions.record_patch(&norm, &updated);
    let (added, removed) = count_line_delta(&original, &updated);
    Ok(format!("ok F:{norm}#v{new_version} +{added}-{removed}"))
}

fn count_line_delta(old: &str, new: &str) -> (usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    let mut added = 0usize;
    let mut removed = 0usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::read_code;

    #[test]
    fn patch_succeeds_and_rejects_stale_base() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("calc.rs");
        fs::write(&file, "fn mul(a: i32, b: i32) -> i32 {\n    a + b\n}\n").unwrap();

        let mut vt = FileVersionTable::new();
        let _ = read_code(dir.path(), "calc.rs", Some("mul"), None, &mut vt).unwrap();

        // External modification bumps file from v1 -> v2.
        fs::write(&file, "fn mul(a: i32, b: i32) -> i32 {\n    a - b\n}\n").unwrap();

        let stale = apply_patch(
            dir.path(),
            "calc.rs",
            1,
            &[EditBlock {
                search: "a + b".into(),
                replace: "a * b".into(),
            }],
            &mut vt,
        )
        .unwrap_err();
        assert!(matches!(stale, CodeError::Stale { base: 1, cur: 2, .. }));
        assert!(stale.to_string().contains("E:STALE base=v1 cur=v2"));

        // Retry using cur=v2 succeeds and bumps to v3 without echoing file.
        let ok = apply_patch(
            dir.path(),
            "calc.rs",
            2,
            &[EditBlock {
                search: "a - b".into(),
                replace: "a * b".into(),
            }],
            &mut vt,
        )
        .unwrap();
        assert_eq!(ok, "ok F:calc.rs#v3 +1-1");
        assert!(fs::read_to_string(&file).unwrap().contains("a * b"));
    }
}
