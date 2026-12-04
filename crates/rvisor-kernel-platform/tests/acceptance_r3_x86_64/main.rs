//! Acceptance tests for Linux x86-64 `PtracePlatform`.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod exec;
mod harness;
mod lifecycle;
mod mm;
