#![forbid(unsafe_code)]

//! Lightweight shared utilities used across rvisor crates.
//!
//! Contains pure-Rust, zero-proc-macro building blocks:
//! - [`hex`]: lowercase/uppercase hex encoding and fixed-array decoding.
//! - [`base64`]: standard and URL-safe no-padding base64 codecs.
//! - [`crc32c`]: hardware-accelerated CRC32C checksums.
//! - [`clock`]: injectable `Clock` trait with `SystemClock` and `ManualClock`.
//! - [`bin`]: bounds-checked little-endian binary reader/writer.
//! - [`fs`]: crash-safe atomic file writes and address-file helper.
//! - [`json`]: bounded RFC 8259 JSON parsing and ergonomic object accessors.
//! - [`http1`]: strict blocking HTTP/1.1 framing, query parsing, and percent-encoding.
//! - [`id`]: canonical `#2906` opaque resource IDs (20-char Crockford base32) and `Idempotency-Key` validation.
//! - [`cli`]: uniform daemon CLI parsing helpers built on `lexopt`.
//! - [`worker_config`]: zero-dependency `/etc/rvisor/worker.toml` parser, defaults, and renderer.

pub mod base64;
pub mod bin;
pub mod cli;
pub mod clock;
pub mod crc32c;
pub mod fs;
pub mod hex;
pub mod http1;
pub mod id;
pub mod json;
pub mod worker_config;
