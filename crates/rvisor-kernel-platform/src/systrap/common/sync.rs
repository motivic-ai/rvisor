//! Arch-neutral synchronization, sharded ID map, and shared-memory mapping
//! primitives shared across systrap backends.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::mm::{MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_core::PlatformError;

use super::{SPIN_MAX_LEVEL, errno_to_platform_error};
use crate::host::OwnedFd;
use crate::sys;

/// Adaptive spin backoff owned by warden memory (unforgeable by the guest).
///
/// Tracks consecutive timed-out spins (`level`), remaining skipped waits (`skip`),
/// and the architecture counter timestamp (`done_ticks`) of the previous wait
/// completion so the stub spins only when the warden's turnaround fits within the
/// spin window.
#[derive(Default)]
pub(crate) struct SpinBackoff {
    skip: AtomicU32,
    level: AtomicU32,
    done_ticks: AtomicU64,
}

impl SpinBackoff {
    /// Record the end of a wait (the start of the warden's turnaround).
    #[inline]
    pub(crate) fn done(&self, now_ticks: u64) {
        self.done_ticks.store(now_ticks, Ordering::Relaxed);
    }

    /// Whether the stub should spin for the request that follows this one.
    #[inline]
    pub(crate) fn peer_spins(&self, now_ticks: u64, spin_ticks: u64) -> bool {
        self.skip.load(Ordering::Relaxed) == 0
            && now_ticks.wrapping_sub(self.done_ticks.load(Ordering::Relaxed)) < spin_ticks
    }

    /// Whether this wait spins; a wait that does not counts down `skip`.
    #[inline]
    pub(crate) fn try_spin(&self) -> bool {
        let skip = self.skip.load(Ordering::Relaxed);
        if skip == 0 {
            return true;
        }
        self.skip.store(skip - 1, Ordering::Relaxed);
        false
    }

    #[inline]
    pub(crate) fn hit(&self) {
        if self.level.load(Ordering::Relaxed) != 0 {
            self.level.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn miss(&self) {
        let level = (self.level.load(Ordering::Relaxed) + 1).min(SPIN_MAX_LEVEL);
        self.level.store(level, Ordering::Relaxed);
        self.skip.store((1 << level) - 1, Ordering::Relaxed);
    }
}

/// RW `MAP_SHARED` warden-side mapping of a memfd, unmapped on drop.
pub(crate) struct SharedMapping {
    pub(crate) addr: usize,
    pub(crate) len: usize,
}

impl SharedMapping {
    pub(crate) fn new(fd: &OwnedFd, len: usize) -> Result<Self, PlatformError> {
        // SAFETY: Fresh shared mapping of a live memfd of at least `len` bytes.
        let addr = unsafe {
            sys::mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;
        Ok(Self { addr, len })
    }
}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        // SAFETY: `addr..addr + len` came from a successful `mmap` owned by `self`.
        let _ = unsafe { sys::munmap(self.addr, self.len) };
    }
}

/// Per-vCPU kick latch and active slot pointer protected by `kick_mu`.
pub(crate) struct VcpuKickState<S> {
    /// True if a kick is pending (either pre-latched before `run()` or fired during `run()`).
    pub(crate) pending: bool,
    /// Raw pointer to the slot currently executing this vCPU. Populated ONLY after
    /// acquiring `slot.run` from a live `&S` owned by `Platform::run`, and ALWAYS
    /// cleared under `kick_mu` before `run_in_slot` returns (`ActiveGuard`).
    pub(crate) active: Option<*const S>,
}

// SAFETY: `active` is only dereferenced while holding `VcpuState::kick_mu`, and
// `ActiveGuard` guarantees it is cleared under `kick_mu` before the backing `Arc<S>`
// owned by `Platform::run` can be dropped. `S: Sync` permits sharing `&S` across
// threads while `kick_mu` is held.
unsafe impl<S: Sync> Send for VcpuKickState<S> {}

const MAP_SHARDS: usize = 64;

#[repr(align(128))]
pub(crate) struct MapShard<K, V>(pub(crate) RwLock<Vec<(K, Arc<V>)>>);

/// Cache-line-padded 64-shard map keyed by integer ID (`SpaceId` / `VcpuId`).
/// Eliminates SipHash overhead and cross-vCPU `RwLock` cache-line bouncing on `Platform::run`.
pub(crate) struct ShardedMap<K, V> {
    pub(crate) shards: Box<[MapShard<K, V>]>,
}

impl<K: Copy + Eq, V> ShardedMap<K, V> {
    pub(crate) fn new() -> Self {
        let mut shards = Vec::with_capacity(MAP_SHARDS);
        for _ in 0..MAP_SHARDS {
            shards.push(MapShard(RwLock::new(Vec::new())));
        }
        Self {
            shards: shards.into_boxed_slice(),
        }
    }

    #[inline]
    pub(crate) fn get(&self, key: K, idx: usize) -> Option<Arc<V>> {
        let guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in guard.iter() {
            if *k == key {
                return Some(Arc::clone(v));
            }
        }
        None
    }

    pub(crate) fn insert(&self, key: K, idx: usize, val: Arc<V>) {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (k, v) in guard.iter_mut() {
            if *k == key {
                *v = val;
                return;
            }
        }
        guard.push((key, val));
    }

    pub(crate) fn insert_if_absent(&self, key: K, idx: usize, val: Arc<V>) -> bool {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.iter().any(|(k, _)| *k == key) {
            return false;
        }
        guard.push((key, val));
        true
    }

    pub(crate) fn remove(&self, key: K, idx: usize) -> Option<Arc<V>> {
        let mut guard = self.shards[idx & (MAP_SHARDS - 1)]
            .0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pos = guard.iter().position(|(k, _)| *k == key)?;
        Some(guard.swap_remove(pos).1)
    }

    pub(crate) fn drain_values(&self) -> Vec<Arc<V>> {
        let mut out = Vec::new();
        for shard in self.shards.iter() {
            let mut guard = shard
                .0
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            out.extend(guard.drain(..).map(|(_, v)| v));
        }
        out
    }
}
