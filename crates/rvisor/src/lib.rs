#![forbid(unsafe_code)]

//! `rvisor` CLI, in-process simulator, local stack launcher, and dashboard proxy.

pub mod cli;
pub mod dashboard;
pub mod fleet;
#[doc(hidden)]
pub mod json;
pub mod local;
pub mod machines;
pub mod release;
#[cfg(unix)]
mod shell;
pub mod sim;
pub(crate) mod util;
pub mod worker_join;
