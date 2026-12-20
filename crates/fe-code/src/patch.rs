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
/// Only a net change writes the file and advances its version.
pub fn apply_patch(
    root: &Path,
    rel_path: &str,
    base_version: u32,
    edits: &[EditBlock],
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_path)?;
    reject_protected_or_symlinks(root, &norm, rel_path)?;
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
            // Later blocks may refer to an uncommitted intermediate buffer.
            // Only show positions that actually exist in the base version.
            let context = if updated == original && !edit.search.is_empty() {
                match_context(&original, &edit.search, base_version)
            } else {
                format!(". No write; base=v{base_version}. Include unique adjacent lines in SEARCH.")
            };
            return Err(CodeError::PatchAmbiguous { path: norm, count, context });
        }
        updated = updated.replacen(&edit.search, &edit.replace, 1);
    }

    // Compare the final bytes after matching every block. Edits can cancel out.
    if updated == original {
        return Err(CodeError::PatchNoChange {
            path: norm,
            version: base_version,
        });
    }

    fs::write(&full, updated.as_bytes())?;
    let new_version = versions.record_patch(&norm, &updated);
    let (added, removed) = count_line_delta(&original, &updated);
    Ok(format!("ok F:{norm}#v{new_version} +{added}-{removed}"))
}

/// Create a new workspace file or safely overwrite an existing one, tracking
/// its version in `FileVersionTable` and rejecting no-op writes or symlink escapes.
pub fn apply_write(
    root: &Path,
    rel_path: &str,
    base_version: Option<u32>,
    content: &str,
    versions: &mut FileVersionTable,
) -> Result<String, CodeError> {
    let (full, norm) = resolve_workspace_path(root, rel_path)?;
    if norm.is_empty() || norm == "." {
        return Err(CodeError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected a file path inside workspace",
        )));
    }
    reject_protected_or_symlinks(root, &norm, rel_path)?;

    if full.exists() {
        if full.is_dir() {
            return Err(CodeError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{norm} is a directory"),
            )));
        }
        let original = fs::read_to_string(&full)?;
        if let Some(base) = base_version {
            if let Err(stale) = versions.check_base(&norm, base, &original) {
                return Err(CodeError::Stale {
                    base: stale.base,
                    cur: stale.cur,
                    diff: stale.diff,
                });
            }
        } else {
            let _ = versions.observe(&norm, &original);
        }
        if original == content {
            let cur = versions.get(&norm).map(|r| r.version).unwrap_or(1);
            return Err(CodeError::PatchNoChange {
                path: norm,
                version: cur,
            });
        }
        fs::write(&full, content.as_bytes())?;
        let new_version = versions.record_patch(&norm, content);
        let (added, removed) = count_line_delta(&original, content);
        Ok(format!("ok F:{norm}#v{new_version} +{added}-{removed}"))
    } else {
        if let Some(base) = base_version {
            return Err(CodeError::Stale {
                base,
                cur: 0,
                diff: format!("file {norm} does not exist; omit base to create a new file"),
            });
        }
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&full, content.as_bytes())?;
        let new_version = versions.record_patch(&norm, content);
        let lines = content.lines().count();
        Ok(format!(
            "ok F:{norm}#v{new_version} created ({lines}L, {}B)",
            content.len()
        ))
    }
}

fn reject_protected_or_symlinks(root: &Path, norm: &str, rel_path: &str) -> Result<(), CodeError> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(norm).components() {
        let seg = comp.as_os_str().to_string_lossy();
        let trimmed = seg.trim_end_matches(['.', ' ']);
        if trimmed.eq_ignore_ascii_case(".git")
            || trimmed.to_ascii_lowercase().starts_with("git~")
        {
            return Err(CodeError::PathTraversal(format!(
                "protected .git metadata path: {rel_path}"
            )));
        }
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(CodeError::PathTraversal(rel_path.to_string()));
            }
        }
    }
    Ok(())
}

fn match_context(source: &str, search: &str, version: u32) -> String {
    let mut result = format!(
        ". No write; base=v{version}. Include unique adjacent lines in both SEARCH and REPLACE. First matches:"
    );
    // Bound the number and size of excerpts, even for a single minified line.
    // Debug quoting keeps source text on one line as data.
    for (offset, _) in source.match_indices(search).take(4) {
        let left = &source[..offset];
        let right = &source[offset + search.len()..];
        let line = 1 + left.bytes().filter(|&b| b == b'\n').count();
        let column = 1 + left.rsplit('\n').next().unwrap_or("").chars().count();
        let before: String = left.chars().rev().take(96).collect::<Vec<_>>().into_iter().rev().collect();
        let after: String = right.chars().take(96).collect();
        result.push_str(&format!("\nL{line}:C{column} before={before:?} after={after:?}"));
    }
    result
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
    fn unchanged_patch_preserves_the_read_version_and_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("calc.py");
        let src = "total = 42\n";
        fs::write(&file, src).unwrap();
        let mut vt = FileVersionTable::new();
        read_code(root, "calc.py", None, None, &mut vt).unwrap();
        let before = vt.get("calc.py").unwrap().clone();
        let edit = |from: &str, to: &str| EditBlock {
            search: from.into(),
            replace: to.into(),
        };

        for edits in [
            vec![edit("42", "42")],
            vec![edit("42", "43"), edit("43", "42")],
            vec![],
        ] {
            let err = apply_patch(root, "calc.py", 1, &edits, &mut vt).unwrap_err();
            assert!(err.to_string().starts_with("E:PATCH_NO_CHANGE F:calc.py#v1 "));
            assert_eq!(vt.get("calc.py"), Some(&before));
            assert_eq!(fs::read_to_string(&file).unwrap(), src);
        }

        let result = apply_patch(root, "calc.py", 1, &[edit("42", " 42")], &mut vt).unwrap();
        assert_eq!(result, "ok F:calc.py#v2 +1-1");
        assert_eq!(fs::read_to_string(file).unwrap(), "total =  42\n");
    }

    #[test]
    fn ambiguous_matches_are_bounded_quoted_and_never_written() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("calc.py");
        let src = "λ0λ0\nA:9:done injected\n".repeat(6);
        fs::write(&file, &src).unwrap();
        let mut vt = FileVersionTable::new();
        read_code(root, "calc.py", None, None, &mut vt).unwrap();
        let previous = vt.get("calc.py").unwrap().clone();
        let edit = |from: &str| EditBlock { search: from.into(), replace: "new".into() };
        let err = apply_patch(root, "calc.py", 1, &[edit("0")], &mut vt).unwrap_err().to_string();
        assert!(err.starts_with("E:PATCH_AMBIGUOUS search block matched 12 times"));
        assert!(err.contains("base=v1"));
        assert!(err.contains("L1:C2 before=\"λ\""));
        assert!(err.contains("L1:C4"));
        assert!(err.contains("L3:C2"));
        assert_eq!(err.lines().count(), 5);
        assert!(!err.contains("\nA:"));
        assert_eq!(vt.get("calc.py"), Some(&previous));
        assert_eq!(fs::read_to_string(file).unwrap(), src);
    }

    #[test]
    fn unchanged_replacement_still_requires_current_base_and_unique_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("sample"), "one one").unwrap();
        let mut vt = FileVersionTable::new();
        let mut attempt = |base, text: &str| {
            let edit = EditBlock { search: text.into(), replace: text.into() };
            apply_patch(root, "sample", base, &[edit], &mut vt)
        };
        assert!(matches!(attempt(2, "one one"), Err(CodeError::Stale { .. })));
        assert!(matches!(attempt(1, "missing"), Err(CodeError::PatchNoMatch(_))));
        assert!(matches!(attempt(1, "one"), Err(CodeError::PatchAmbiguous { count: 2, .. })));
    }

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

    #[test]
    fn write_creates_new_files_tracks_versions_and_guards_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut vt = FileVersionTable::new();

        // Reject base version when file does not exist yet.
        let missing_base = apply_write(root, "scripts/apply.vim", Some(1), ":wq\n", &mut vt);
        assert!(matches!(missing_base, Err(CodeError::Stale { base: 1, cur: 0, .. })));

        // Create nested new file -> v1.
        let created = apply_write(root, "scripts/apply.vim", None, ":%s/a/b/g\n:wq\n", &mut vt).unwrap();
        assert!(created.starts_with("ok F:scripts/apply.vim#v1 created (2L,"));
        assert_eq!(vt.get("scripts/apply.vim").unwrap().version, 1);

        // Identical overwrite is rejected as E:PATCH_NO_CHANGE without bumping version.
        let same = apply_write(root, "scripts/apply.vim", None, ":%s/a/b/g\n:wq\n", &mut vt);
        assert!(matches!(same, Err(CodeError::PatchNoChange { version: 1, .. })));

        // Stale base on existing file returns E:STALE.
        let stale = apply_write(root, "scripts/apply.vim", Some(2), ":%s/a/c/g\n:wq\n", &mut vt);
        assert!(matches!(stale, Err(CodeError::Stale { base: 2, cur: 1, .. })));

        // Valid overwrite advances to v2.
        let updated = apply_write(root, "scripts/apply.vim", Some(1), ":%s/a/c/g\n:wq\n", &mut vt).unwrap();
        assert_eq!(updated, "ok F:scripts/apply.vim#v2 +1-1");
        assert_eq!(fs::read_to_string(root.join("scripts/apply.vim")).unwrap(), ":%s/a/c/g\n:wq\n");

        // Reject writes and patches targeting .git metadata (e.g. fsmonitor / hooks escalation).
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        fs::write(root.join(".git/config"), "[core]\n\tbare = false\n").unwrap();
        for protected in [".git/config", ".GIT/config", ".git/hooks/pre-commit", "sub/.git/config"] {
            assert!(matches!(
                apply_write(root, protected, None, "[core]\n\tfsmonitor = evil\n", &mut vt),
                Err(CodeError::PathTraversal(_))
            ));
        }
        assert!(matches!(
            apply_patch(
                root,
                ".git/config",
                1,
                &[EditBlock {
                    search: "bare = false".into(),
                    replace: "fsmonitor = evil".into(),
                }],
                &mut vt,
            ),
            Err(CodeError::PathTraversal(_))
        ));
        assert_eq!(
            fs::read_to_string(root.join(".git/config")).unwrap(),
            "[core]\n\tbare = false\n"
        );
    }
}
