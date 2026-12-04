#![forbid(unsafe_code)]

//! Integration tests for the transport-neutral Vivid guest agent core and `rvisor-vivid-agent`.

#![cfg(target_os = "linux")]

mod binary;
mod cancellation;
mod exec;
mod harness;
mod poison;
mod protocol;
