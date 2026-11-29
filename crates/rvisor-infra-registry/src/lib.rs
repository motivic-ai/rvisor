#![forbid(unsafe_code)]

//! Live manifest registry, U8 template schema-upgrade mapping, and dedupe-safe blob
//! garbage collector (`C7`, `U8`).
//!
//! # Safety Guarantees
//! - **Envelope-only traversal:** GC marks reachable blobs strictly by reading
//!   [`IndexEnvelope::parse_refs`](rvisor_blob::IndexEnvelope::parse_refs) on
//!   `BlobClass::Index` blobs without ever parsing opaque payloads.
//! - **Dedupe-safe collection (`A:F12`):** Enforces `G > F + max_commit + clock_slack`,
//!   freshness-checked existence caching, versioned conditional deletes (`VersionMismatch`
//!   safe skip), and per-blob stripe-serialized reservations for unversioned stores.
//! - **Fail-closed roots (`A:F18.1`, `B:F13`):** Live job roots and live volume roots
//!   (tree roots + unflushed log tail) are pulled at mark time; any provider error aborts
//!   the sweep and deletes zero blobs.

pub mod clock;
pub mod error;
pub mod gc;
pub mod http;
pub mod registry;
pub mod roots;
pub mod state;
pub mod uploader;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::{DanglingReason, DanglingRef, RegistryError};
pub use gc::{GarbageCollector, GcConfig, GcReport, MarkResult, verify_reachable_closure};
pub use http::{HttpRequest, HttpResponse, RegistryHttpHandler, RegistryHttpServer};
pub use registry::{ManifestRegistry, MarkLease};
pub use roots::{
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource, VolumeRootSource, VolumeRoots,
};
pub use state::{
    BuildEntry, ManifestMetadata, RegistryState, ReservationEntry, ReservationId, STATE_FILE_NAME,
    STATE_MAGIC, STATE_VERSION, SnapshotEntry, TemplateEntry,
};
pub use uploader::{
    FreshnessExistenceCache, UploadOutcome, upload_data_with_dedupe, upload_index_with_dedupe,
    upload_with_dedupe,
};
