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
pub use find::find_in_workspace;
pub use patch::{apply_patch, EditBlock};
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
    #[error("E:STALE base=v{base} cur=v{cur}\n{diff}")]
    Stale {
        base: u32,
        cur: u32,
        diff: String,
    },
    #[error("E:PATCH_NO_MATCH search block not found in {0}")]
    PatchNoMatch(String),
    #[error("E:PATCH_AMBIGUOUS search block matched {count} times in {path}")]
    PatchAmbiguous { path: String, count: usize },
    #[error("E:UNSUPPORTED_CHECK unable to detect toolchain in {0}")]
    UnsupportedCheck(String),
}
