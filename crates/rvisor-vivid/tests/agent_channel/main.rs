//! Integration and device tests for the x86-64 Vivid guest agent channel (`/dev/hvc1`).

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod helpers;
mod io;
mod lifecycle;
