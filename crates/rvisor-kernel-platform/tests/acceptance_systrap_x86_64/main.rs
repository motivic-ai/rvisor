//! Acceptance and regression tests for the Linux x86-64 `SeccompTrapPlatform`
//! (`SECCOMP_RET_TRAP`) backend.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod exec;
mod harness;
mod multithread;
mod quiesce;
mod reset_and_pool;
mod security;
mod signals_and_lifecycle;
mod usertrap;
