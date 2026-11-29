#![forbid(unsafe_code)]

//! Warden control listening socket protocol and lifecycle handling.
//!
//! Re-exports the framed control-socket messages from `rvisor-protocol`.

pub use rvisor_protocol::{
    WardenControlMessage, WardenStartColdBoot, WardenStatus, WardenTerminate,
};
