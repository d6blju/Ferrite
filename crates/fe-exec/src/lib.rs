//! Speculative batch executor, guard evaluator, R0-R3 safety classifier,
//! adaptive batch sizing, and playbook persistence.

pub mod classify;
pub mod executor;
pub mod guard;
pub mod playbook;
pub mod process;

use thiserror::Error;

pub use classify::{CustomRule, SafetyClassifier};
pub use executor::{
    finalize_batch_return, BatchExecOutput, BatchExecutor, BlockedStep, BoxFuture,
    LocalShellRunner, RawKeepEntry, StepRunOutput, StepRunner,
};
pub use guard::eval_guard;
pub use playbook::{AdaptiveBatchPolicy, PlaybookEntry, PlaybookStore};

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("handle pool error: {0}")]
    Pool(#[from] fe_io::IoError),
    #[error("empty batch program")]
    EmptyBatch,
}
