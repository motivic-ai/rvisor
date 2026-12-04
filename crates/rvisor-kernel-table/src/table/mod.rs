//! Generation-header [`Table<K>`], [`ChunkDirEntry`], [`TableSet`], per-thread
//! allocation magazines, limbo reclamation, and snapshot safe-point flush.
//!
//! # Invariants
//! - [`Header`] holds **generation ONLY** (`AtomicU32`, 4 bytes). Locks,
//!   sequence counters, and pin counts live in separate columns so adjacent
//!   rows never false-share header pages and read-only paths never dirty
//!   header pages on privately mapped clones.
//! - **Odd generation = live; even generation = free.**
//! - **Saturation retirement:** `MAX_LIVE_GEN = u32::MAX - 2` (`0xFFFF_FFFD`).
//!   Freeing a row at `MAX_LIVE_GEN` bumps it to `RETIRED_GEN = u32::MAX - 1`
//!   (`0xFFFF_FFFE`, even) and permanently retires the slot so a stale handle
//!   can never resolve to a newly allocated row.
//! - **Scalable hot path:** Allocation and free run entirely out of per-thread
//!   magazines with a lock-free `AtomicPtr` column list snapshot — zero global
//!   mutex contention across threads on steady-state allocate/free.
//! - **Chunk directory & base-image reuse:** Releasing an empty chunk records
//!   `gen_floor >= max(header[i])` in the chunk directory and detaches the
//!   chunk's `HostRegion`s to be freed after quiescence. Re-allocating the
//!   chunk initializes all headers to `gen_floor`, and every slot allocation
//!   initializes every registered column cleanly (never exposing stale base
//!   bytes restored by `MADV_DONTNEED` on private mappings).

mod config;
mod core;
mod magazine;
mod restore;
mod slot;
mod snapshot;

pub(crate) use config::ColumnChunkOps;
pub use config::{
    ChunkDirEntry, ChunkState, Header, MAX_LIVE_GEN, RETIRED_GEN, TableConfig, TableId, TableSet,
    TableSetId, TableStats,
};
pub use core::Table;
pub use slot::{DraftSlot, LiveSlot};
