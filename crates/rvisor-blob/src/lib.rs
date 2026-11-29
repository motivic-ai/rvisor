#![forbid(unsafe_code)]

//! Content-addressed blob IDs, index envelope, splitting, hashing, and store backends.
//!
//! Re-exports the wire [`BlobId`], [`BlobTag`], [`BlobClass`], [`HashAlgorithm`],
//! and [`Digest`] types from `rvisor-protocol`.

pub use rvisor_protocol::{BlobClass, BlobId, BlobTag, Digest, HashAlgorithm};
