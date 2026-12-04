//! Unified background and streaming `ExecHandle` client (`#2894`).

pub mod client;
pub mod types;

pub use client::{ExecEventStream, ExecHandle};
pub use types::{
    ExecKillResponse, ExecOutputRequest, ExecOutputResponse, ExecStartRequest, ExecStartedResponse,
    ExecStateKind, ExecStatusResponse, ExecStreamEvent, ExecStreamKind, MAX_EXEC_BUFFER_BYTES,
    validate_exec_signal,
};
