//! Per-VFS filesystem mutation watch subsystem.
//!
//! Provides zero-overhead fast-path mutation hooks (`active_count == 0` does a
//! single relaxed atomic load) and bounded, condvar-backed subscriber queues
//! with overflow coalescing and automatic RAII cleanup on drop.

mod event;
mod registry;

pub use event::{
    FsWatchEvent, FsWatchEventKind, join_watch_path, normalize_watch_path, path_matches_watch,
};
pub use registry::{
    DEFAULT_WATCH_CAPACITY, FsWatchRegistry, FsWatchSubscription, MAX_WATCH_CAPACITY,
    MIN_WATCH_CAPACITY, WatchRecvError,
};

#[cfg(test)]
mod tests;
