//! Acceptance tests for Linux x86-64 `KvmPlatform` (K1).
//!
//! All tests are non-ignored and run on Linux x86-64 hosts with `/dev/kvm`.
//! On hosts without `/dev/kvm` (e.g. standard CI runners), `KvmPlatform::new()`
//! returns `Err(PlatformError::Unsupported)` and each test skips cleanly.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod dirty;
mod exec;
mod harness;
mod huge_pages;
mod mm;
mod reset;
mod segments;
mod xsave_and_edge;
