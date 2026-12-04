//! Shared canonical wire constants for cross-crate rvisor binary protocols.
//!
//! Keeping magic bytes, version numbers, header sizes, flag bitmasks, opcodes, and status codes
//! here ensures producers and consumers cannot silently drift out of sync.

pub mod rvdr;
pub mod rvdt;
pub mod rvtn;
pub mod rvvm;
