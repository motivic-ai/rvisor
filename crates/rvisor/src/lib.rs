#![forbid(unsafe_code)]

//! `rvisor` CLI, in-process Issue #4 simulator, and local stack orchestrator (Package I2).

pub mod cli;
pub mod dashboard;
pub mod local;
pub mod machines;
#[cfg(unix)]
mod shell;
pub mod sim;
