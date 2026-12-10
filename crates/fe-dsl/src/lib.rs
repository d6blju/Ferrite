//! Ferrite DSL parsers, validators, and serializers for batch programs,
//! batch returns, state registers, and Phase 1 primitive calls.

pub mod batch;
pub mod status;

use thiserror::Error;

pub use batch::{
    format_batch_return, parse_batch, parse_batch_return, BatchProgram, BatchReturn, BatchStep,
    Guard, GuardAction, GuardCond, KeepEntry, KeepValue, OkRange, ReturnReason,
};
pub use status::{parse_primitive, MemReadQuery, PrimitiveCall, StateRegister};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DslError {
    #[error("empty input")]
    EmptyInput,
    #[error("missing or invalid batch header: {0}")]
    InvalidHeader(String),
    #[error("missing terminating 'R' line")]
    MissingTerminator,
    #[error("invalid step line: {0}")]
    InvalidStep(String),
    #[error("step number {found} is not strictly greater than previous {prev}")]
    NonIncreasingStep { prev: u32, found: u32 },
    #[error("step {step} references invalid or future output @{ref_step}")]
    InvalidOutputRef { step: u32, ref_step: u32 },
    #[error("step {step} has invalid jump target >{target}")]
    InvalidJumpTarget { step: u32, target: u32 },
    #[error("invalid guard '{0}'")]
    InvalidGuard(String),
    #[error("invalid batch return '{0}'")]
    InvalidBatchReturn(String),
    #[error("invalid state register line '{0}'")]
    InvalidRegister(String),
    #[error("invalid primitive call '{0}'")]
    InvalidPrimitive(String),
}
