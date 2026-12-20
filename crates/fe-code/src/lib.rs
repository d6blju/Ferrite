//! Code-intelligence primitives for Ferrite:
//! tree-sitter symbol outlines, symbol/range reading with version deduplication,
//! definition/reference search, base-version-guarded patching, and compiler/test parsing.

pub mod check;
pub mod find;
pub mod patch;
pub mod symbols;
pub mod versions;

use thiserror::Error;

pub use check::{detect_check_command, parse_check_output, run_check, CheckOutcome};
pub use find::{find_in_workspace, find_in_workspace_scoped};
pub use patch::{apply_patch, apply_write, EditBlock};
pub use symbols::{extract_symbols, outline_dir, outline_file, read_code, SymbolInfo};
pub use versions::{FileRecord, FileVersionTable, ObserveOutcome, StaleInfo};

#[derive(Debug, Error)]
pub enum CodeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("handle pool error: {0}")]
    Pool(#[from] fe_io::IoError),
    #[error("E:PATH_TRAVERSAL path escapes workspace: {0}")]
    PathTraversal(String),
    #[error("E:SYMBOL_NOT_FOUND symbol '{sym}' in {path}")]
    SymbolNotFound { path: String, sym: String },
    #[error("E:AMBIGUOUS symbol '{sym}' matched {count} definitions in {path}; specify Class.method or range: {candidates}")]
    SymbolAmbiguous {
        path: String,
        sym: String,
        count: usize,
        candidates: String,
    },
    #[error("E:STALE base=v{base} cur=v{cur}\n{diff}")]
    Stale {
        base: u32,
        cur: u32,
        diff: String,
    },
    #[error("E:PATCH_NO_MATCH search block not found in {0}")]
    PatchNoMatch(String),
    #[error("E:PATCH_AMBIGUOUS search block matched {count} times in {path}{context}")]
    PatchAmbiguous { path: String, count: usize, context: String },
    #[error("E:PATCH_NO_CHANGE F:{path}#v{version} unchanged. Use a different REPLACE block or a standalone check.")]
    PatchNoChange { path: String, version: u32 },
    #[error("E:UNSUPPORTED_CHECK unable to detect toolchain in {0}")]
    UnsupportedCheck(String),
}

#[cfg(test)]
mod invariant_tests {
    use super::*;

    #[test]
    fn sliding_fold_preserves_visible_inline_ranges_and_prevents_reread_amnesia_loop() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("sympy/core")).unwrap();
        std::fs::write(
            ws.join("sympy/core/old.py"),
            "def old_helper():\n    return 1\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("sympy/core/numbers.py"),
            "class Zero:\n    def _eval_power(self, expt):\n        return 0\n\nclass One:\n    def _eval_power(self, expt):\n        return 1\n",
        )
        .unwrap();

        let mut vt = FileVersionTable::new();
        let old_read = read_code(ws, "sympy/core/old.py", None, None, &mut vt).unwrap();
        // Unqualified _eval_power returns E:AMBIGUOUS with qualified candidates.
        let ambig = read_code(ws, "sympy/core/numbers.py", Some("_eval_power"), None, &mut vt)
            .unwrap_err()
            .to_string();
        assert!(ambig.starts_with("E:AMBIGUOUS"), "got: {ambig}");
        assert!(ambig.contains("Zero._eval_power@L2-3"));
        assert!(ambig.contains("One._eval_power@L6-7"));

        // Qualified Class.method succeeds directly.
        let recent_read = read_code(
            ws,
            "sympy/core/numbers.py",
            Some("Zero._eval_power"),
            None,
            &mut vt,
        )
        .unwrap();
        assert!(recent_read.contains("F:sympy/core/numbers.py#v1 L2-3"));

        // Simulate sliding-window fold: old_read was folded into checkpoint, recent_read remains in Section 3 events.
        let _folded = format!("O:1:ok(rc=0) {old_read}");
        let retained_events = vec![
            "A:2:FC:{\"id\":\"c2\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}".to_string(),
            format!("O:2:ok(rc=0) {recent_read}"),
        ];
        vt.clear_sent_ranges();
        vt.retain_ranges_from_events(&retained_events);

        // Visible inline source in retained events stays deduplicated (`=same`), whereas folded-out file re-reads cleanly.
        let repeat_recent = read_code(
            ws,
            "sympy/core/numbers.py",
            Some("Zero._eval_power"),
            None,
            &mut vt,
        )
        .unwrap();
        assert_eq!(repeat_recent, "=same F:sympy/core/numbers.py#v1 L2-3");

        let reread_old = read_code(ws, "sympy/core/old.py", None, None, &mut vt).unwrap();
        assert!(reread_old.contains("1:def old_helper():"));

        // Multiline script creation via apply_write + WAL version restoration.
        let w1 = apply_write(ws, "scripts/transform.vim", None, ":%s/0/None/g\n:wq\n", &mut vt).unwrap();
        assert!(w1.contains("#v1"));
        let w2 = apply_write(ws, "scripts/transform.vim", Some(1), ":g/^$/d\n:wq\n", &mut vt).unwrap();
        assert!(w2.contains("#v2"));

        let rec = vt.get("scripts/transform.vim").unwrap().clone();
        let mut recovered_vt = FileVersionTable::new();
        let disk = std::fs::read_to_string(ws.join("scripts/transform.vim")).ok();
        recovered_vt.restore_from_wal(&rec.path, &rec.hash, rec.version, Vec::new(), disk);
        assert_eq!(recovered_vt.get("scripts/transform.vim").unwrap().version, 2);
        assert!(apply_write(ws, "scripts/transform.vim", Some(1), "stale\n", &mut recovered_vt).is_err());
    }
}
