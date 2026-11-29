#![forbid(unsafe_code)]

//! Warden control listening socket protocol, lifecycle handling, atomic exit
//! journal, and monotonic lease fence helper.
//!
//! A warden binds one listening Unix domain socket (`--control-socket <path>`)
//! and **never** connects out; the worker connects to it and speaks framed
//! [`WardenControlMessage`] frames using [`FrameHeader`].

pub mod error;
pub mod frame;
pub mod journal;
pub mod lease;
pub mod server;

pub use error::{ControlError, FrameError, error_codes};
pub use frame::{DEFAULT_MAX_FRAME_PAYLOAD_LEN, read_frame, write_frame};
pub use journal::ExitJournal;
pub use lease::LeaseFence;
pub use rvisor_protocol::{
    ExitReason, ExitRecord, FrameHeader, WardenControlMessage, WardenSnapshot,
    WardenSnapshotCommitted, WardenStartColdBoot, WardenStartFromManifest, WardenStatus,
    WardenTerminate, WireError,
};
pub use server::{ControlCommand, ControlHandle, WardenControlConfig, WardenControlServer};
