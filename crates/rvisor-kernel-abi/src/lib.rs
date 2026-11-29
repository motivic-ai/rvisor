#![forbid(unsafe_code)]

//! Linux ABI structs, constants, and errno definitions for rvisor.
//!
//! Architecture-neutral Linux UAPI types live in top-level modules (`errno`,
//! `signal`, `mm`, `time`, `elf`). Architecture-divergent ABI layouts sit in
//! per-architecture modules (starting with `arm64`).

pub mod elf;
pub mod errno;
pub mod mm;
pub mod signal;
pub mod time;
