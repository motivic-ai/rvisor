//! Open file descriptions (`Table<FileDescription>`) with cache-line-padded hot
//! pin counts (Spike 1: 181.9x faster on disjoint FD lookup+pin) and atomic
//! external-vs-inflight pin accounting for `SCM_RIGHTS` cycle collection (Issue #13,
//! Hazard O:D11.4).
//!
//! # Pin Word Packing (`AtomicU64`)
//! `external_pins`, `inflight_count` and `poll_pins` (plus `FILE_DESC_DEAD`) live in a
//! **single** `AtomicU64` (`pin_word`) inside `CachePadded<FileDescHot>`:
//! - Bits `0..31`: `external_pins` (FD table entries + active syscall/blocker pins,
//!   including tasks blocked in `recvmsg` — Hazard O:D11.4).
//! - Bit `31`: `FILE_DESC_DEAD` (set atomically by the drop that leaves no external pin and
//!   nothing in flight, with or without poll pins held, or when the `SCM_RIGHTS` collector
//!   confirms an unreachable cycle with `external_pins == 0`). With a poll pin held the
//!   last poll unpin releases; no poll pin is taken once the bit is set.
//! - Bits `32..52`: `inflight_count` (references queued inside `AF_UNIX` `SCM_RIGHTS`
//!   receive queues or accept queues).
//! - Bits `52..64`: `poll_pins` (momentary pins of an `epoll` readiness check, taken through
//!   a registration that holds a bare handle and no pin).
//!
//! Packing the counts in one `AtomicU64` eliminates refcount-teardown races between
//! concurrent drops and provides exact simultaneous snapshots to the `SCM_RIGHTS` cycle
//! collector.
//!
//! A poll pin keeps the description's row and backend alive for the duration of one
//! readiness check and nothing else. It is not an external pin: a descriptor lookup
//! ([`FileDescriptionTable::try_pin_external_nonzero`]) and the collector's reachability
//! read do not see it, dropping it never makes a description a collection candidate, and
//! it is the only pin that is taken from zero external pins while tasks run. So a lookup
//! that read a slot before a concurrent `close` cleared it can never pin a description
//! whose queues a collection has emptied.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Dentry, FileDescription, Inode, Mount};
use rvisor_kernel_table::{
    AtomicColumn, CachePadded, FrozenColumn, Handle, OnlinePin, RegisteredThread, Table,
    TableConfig, TableSet, TableStats, define_atomic_row, define_plain,
};

use crate::abi::{OpenFlags, SETFL_MASK};
use crate::mount::MountTable;
use crate::ops::{FileKind, FileOpContext, FileOpsRegistry};

const EXT_PIN_MASK: u64 = 0x7FFF_FFFF;
const FILE_DESC_DEAD_BIT: u64 = 1u64 << 31;
const INFLIGHT_SHIFT: u32 = 32;
const INFLIGHT_ONE: u64 = 1u64 << INFLIGHT_SHIFT;
const INFLIGHT_BITS: u32 = 20;
const INFLIGHT_MAX: u64 = (1u64 << INFLIGHT_BITS) - 1;
const POLL_SHIFT: u32 = INFLIGHT_SHIFT + INFLIGHT_BITS;
const POLL_ONE: u64 = 1u64 << POLL_SHIFT;
const POLL_MAX: u64 = (1u64 << (64 - POLL_SHIFT)) - 1;

#[inline]
const fn inflight_of(word: u64) -> u64 {
    (word >> INFLIGHT_SHIFT) & INFLIGHT_MAX
}

#[inline]
const fn poll_of(word: u64) -> u64 {
    word >> POLL_SHIFT
}

define_atomic_row! {
    /// Hot per-open-file-description atomic row (wrapped in `CachePadded` per Spike 1).
    #[derive(Debug)]
    pub struct FileDescHot {
        /// Packed `(external_pins: u31, dead: bool, inflight_count: u20, poll_pins: u12)`.
        pub pin_word: AtomicU64,
        /// Current seek offset (bytes) or directory cursor.
        pub offset: AtomicU64,
        /// Persistent open status flags (`O_RDONLY`/`O_WRONLY`/`O_RDWR`/`O_APPEND`/`O_NONBLOCK`).
        pub status_flags: AtomicU32,
        /// Subsystem-specific atomic state flags.
        pub state_flags: AtomicU32,
    }
}

define_plain! {
    /// Immutable open file description metadata stored in `FrozenColumn<FileDescription, FileDescMeta>`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct FileDescMeta {
        /// Owning mount (`Handle::INVALID` for mountless files such as sockets/pipes/eventfd).
        pub mount: Handle<Mount>,
        /// Owning dentry (`Handle::INVALID` for mountless files).
        pub dentry: Handle<Dentry>,
        /// Owning inode (`Handle::INVALID` for mountless files).
        pub inode: Handle<Inode>,
        /// Subsystem backend identifier (e.g., `UnixEndpoint` `EndpointId`, `AttrOpenId`, pipe ID).
        pub backend_id: u64,
        /// Optional secondary subsystem identifier (e.g., attr node ID or socket family).
        pub backend_aux: u64,
        /// [`FileKind`] dispatch tag selecting the [`crate::ops::FileOps`] table entry.
        pub kind: u16,
        /// Original access mode (`O_RDONLY`/`O_WRONLY`/`O_RDWR`, or `3` for `O_PATH`).
        pub access_mode: u16,
        pub _pad: u32,
    }
}

const _: () = {
    assert!(core::mem::size_of::<FileDescMeta>() == 48);
};

/// Simultaneous atomic snapshot of a `FileDescription`'s external, in-flight and poll pin
/// counts (Issue #13 `SCM_RIGHTS` cycle-collector seam).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FileDescPins {
    /// Active FD-table references + syscall/blocker pins (e.g. task blocked in `recvmsg`).
    pub external_pins: u32,
    /// References currently queued in-flight inside `AF_UNIX` `SCM_RIGHTS` queues.
    pub inflight_count: u32,
    /// Momentary pins held by `epoll` readiness checks. Not a root for the collector.
    pub poll_pins: u32,
    /// Whether this `FileDescription` has been marked dead for teardown.
    pub dead: bool,
}

impl FileDescPins {
    /// Total references (`external_pins + inflight_count + poll_pins`).
    #[inline]
    pub const fn total(self) -> u64 {
        self.external_pins as u64 + self.inflight_count as u64 + self.poll_pins as u64
    }

    /// Returns `true` if held by any FD table entry or active/blocked syscall
    /// (live external root for `SCM_RIGHTS` GC — Hazard O:D11.4!).
    #[inline]
    pub const fn is_externally_rooted(self) -> bool {
        self.external_pins > 0
    }

    /// Returns `true` if zero external pins remain and references exist ONLY in-flight
    /// inside socket queues (candidate for `SCM_RIGHTS` cycle collection).
    #[inline]
    pub const fn is_gc_candidate(self) -> bool {
        !self.dead && self.external_pins == 0 && self.inflight_count > 0
    }
}

/// Outcome of decrementing a `FileDescription` pin count.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FileDescDropAction {
    /// Still externally rooted (or still has remaining refs without becoming a new GC candidate).
    Alive,
    /// `external_pins` just dropped to `0` while `inflight_count > 0`: now a GC candidate!
    BecameGcCandidate,
    /// The last reference was dropped with no poll pin held, or the last poll pin of a dead
    /// description was, and `FILE_DESC_DEAD` is set:
    /// caller MUST invoke [`FileDescriptionTable::finish_release`] outside all locks!
    ReleaseNow,
}

/// Outcome of [`FileDescriptionTable::try_pin_external_nonzero`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExternalPin {
    /// One external pin is held.
    Pinned,
    /// The external pin count is at its maximum (2^31 - 1).
    Full,
    /// No external pin is left, the description is dead, or the handle is stale.
    Gone,
}

/// Outcome of [`FileDescriptionTable::try_pin_poll`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PollPin {
    /// One poll pin is held; drop it with [`FileDescriptionTable::unpin_poll_and_release`].
    Pinned,
    /// The poll pin field is full. Poll pins are momentary: try again.
    Full,
    /// The description is dead or the handle is stale.
    Gone,
}

/// Outcome of [`FileDescriptionTable::try_gc_kill`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GcKill {
    /// An external pin exists, or the description is already dead or stale. Nothing changed.
    Refused,
    /// Killed with no poll pin held: the caller MUST invoke
    /// [`FileDescriptionTable::finish_release`] outside all locks.
    ReleaseNow,
    /// Killed while an `epoll` readiness check holds a poll pin: the last
    /// [`FileDescriptionTable::unpin_poll_and_release`] releases it. The caller must not.
    ReleaseAtLastPollUnpin,
}

/// Pinned open file description handle (`+1` external pin).
///
/// Must be released via [`FileDescriptionTable::unpin_and_release`] (or `Vfs::unpin_file`)
/// outside all `FdTable` locks.
#[must_use = "PinnedFile holds a live external pin on FileDescription"]
#[derive(Debug, Eq, PartialEq)]
pub struct PinnedFile(pub Handle<FileDescription>);

impl PinnedFile {
    #[inline]
    pub const fn handle(&self) -> Handle<FileDescription> {
        self.0
    }
}

/// Creation specification for allocating a new [`FileDescription`].
#[derive(Copy, Clone, Debug)]
pub struct FileDescSpec {
    pub kind: FileKind,
    pub flags: OpenFlags,
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub inode: Handle<Inode>,
    pub backend_id: u64,
    pub backend_aux: u64,
}

/// Hook invoked during [`FileDescriptionTable::finish_release`] strictly outside
/// all locks when an open [`FileDescription`]'s final reference drops (used by
/// `epoll` to auto-remove closed file descriptions).
pub trait FileReleaseHook: Send + Sync {
    fn on_file_release(&self, thread: &RegisteredThread, file: Handle<FileDescription>);
}

/// Hook invoked by [`FileDescriptionTable::unpin_and_release`] strictly outside
/// all locks when an open [`FileDescription`]'s `external_pins` reaches `0` while
/// `inflight_count > 0` ([`FileDescDropAction::BecameGcCandidate`]).
pub trait GcCandidateHook: Send + Sync {
    fn on_gc_candidate(&self, thread: &RegisteredThread, file: Handle<FileDescription>);
}

/// Core table of open file descriptions (`Table<FileDescription>`).
pub struct FileDescriptionTable {
    table: Table<FileDescription>,
    hot: AtomicColumn<FileDescription, CachePadded<FileDescHot>>,
    meta: FrozenColumn<FileDescription, FileDescMeta>,
    release_hooks: RwLock<Vec<Arc<dyn FileReleaseHook>>>,
    gc_candidate_hooks: RwLock<Vec<Arc<dyn GcCandidateHook>>>,
}

impl FileDescriptionTable {
    /// Create a new [`FileDescriptionTable`] inside `table_set`.
    pub fn new(table_set: &TableSet) -> Result<Self, HostError> {
        let table = table_set.create_table::<FileDescription>(TableConfig::default());
        let hot = table.add_atomic_column::<CachePadded<FileDescHot>>()?;
        let meta = table.add_frozen_column::<FileDescMeta>()?;
        Ok(Self {
            table,
            hot,
            meta,
            release_hooks: RwLock::new(Vec::new()),
            gc_candidate_hooks: RwLock::new(Vec::new()),
        })
    }

    /// Register a release hook invoked when any [`FileDescription`] undergoes final teardown.
    pub fn register_release_hook(&self, hook: Arc<dyn FileReleaseHook>) {
        self.release_hooks.write().unwrap().push(hook);
    }

    /// Register a hook invoked outside all locks when any [`FileDescription`] transitions to
    /// [`FileDescDropAction::BecameGcCandidate`] (`external_pins == 0 && inflight_count > 0`).
    pub fn register_gc_candidate_hook(&self, hook: Arc<dyn GcCandidateHook>) {
        self.gc_candidate_hooks.write().unwrap().push(hook);
    }

    /// Allocate and publish a new [`FileDescription`] with `external_pins = 1, inflight_count = 0`.
    ///
    /// Note: if `spec.mount` and `spec.dentry` are valid, the caller transfers its existing
    /// pin on `(mount, dentry)` into the newly created `FileDescription` (which will unpin
    /// them when released).
    pub fn alloc(
        &self,
        thread: &RegisteredThread,
        spec: FileDescSpec,
    ) -> Result<Handle<FileDescription>, Errno> {
        let mut draft = self
            .table
            .alloc_draft(thread)
            .map_err(HostError::to_errno)?;
        let access_mode = if spec.flags.contains(OpenFlags::PATH) {
            3u16
        } else {
            spec.flags.access_mode() as u16
        };
        self.hot.init(&draft, |h| {
            h.pin_word.store(1, Ordering::Relaxed);
            h.offset.store(0, Ordering::Relaxed);
            h.status_flags
                .store(spec.flags.status_bits(), Ordering::Relaxed);
            h.state_flags.store(0, Ordering::Relaxed);
        });
        self.meta.init(
            &mut draft,
            FileDescMeta {
                mount: spec.mount,
                dentry: spec.dentry,
                inode: spec.inode,
                backend_id: spec.backend_id,
                backend_aux: spec.backend_aux,
                kind: spec.kind.raw(),
                access_mode,
                _pad: 0,
            },
        );
        Ok(draft.publish())
    }

    /// Lock-free read of immutable [`FileDescMeta`].
    #[inline]
    pub fn meta_lockfree(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> Option<FileDescMeta> {
        self.meta.get(pin, &self.table, file).copied()
    }

    /// Lock-free read of current status flags.
    #[inline]
    pub fn status_flags(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> Option<OpenFlags> {
        self.hot
            .get(pin, &self.table, file)
            .map(|h| OpenFlags::from_bits(h.status_flags.load(Ordering::Acquire)))
    }

    /// Update mutable status flags (`fcntl(F_SETFL)` — `O_APPEND | O_NONBLOCK`).
    pub fn set_status_flags(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
        new_flags: OpenFlags,
    ) -> Result<(), Errno> {
        let h = self.hot.get(pin, &self.table, file).ok_or(Errno::EBADF)?;
        let masked = new_flags.bits() & SETFL_MASK;
        let mut cur = h.status_flags.load(Ordering::Acquire);
        loop {
            let next = (cur & !SETFL_MASK) | masked;
            match h.status_flags.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => cur = actual,
            }
        }
    }

    /// Lock-free access to the atomic seek offset for a live `FileDescription`.
    #[inline]
    pub fn offset_atomic<'a>(
        &'a self,
        pin: &'a OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> Option<&'a AtomicU64> {
        self.hot.get(pin, &self.table, file).map(|h| &h.offset)
    }

    /// Current seek offset snapshot.
    #[inline]
    pub fn offset(&self, pin: &OnlinePin<'_>, file: Handle<FileDescription>) -> Option<u64> {
        self.offset_atomic(pin, file)
            .map(|a| a.load(Ordering::Acquire))
    }

    // -----------------------------------------------------------------------
    // External pin vs In-flight pin hooks (Issue #13 SCM_RIGHTS GC seam)
    // -----------------------------------------------------------------------

    /// Atomically take an external pin (FD table entry, `dup`, `fork`, or syscall/blocker
    /// pin such as a task blocked in `recvmsg`). Succeeds even if `external_pins == 0`,
    /// for callers that hold a counted reference of another kind or run with the world
    /// stopped (`MSG_PEEK` of a queued right under the collector's lock, restore). An `epoll`
    /// readiness check uses [`Self::try_pin_poll`] instead. Fails (`false`) if dead or stale,
    /// or if the count is at its maximum (2^31 - 1).
    #[inline]
    pub fn try_pin_external(&self, pin: &OnlinePin<'_>, file: Handle<FileDescription>) -> bool {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return false;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            if (cur & FILE_DESC_DEAD_BIT) != 0 || (cur & EXT_PIN_MASK) == EXT_PIN_MASK {
                return false;
            }
            match hot.pin_word.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Atomically take an external pin **only** when `external_pins > 0` and the
    /// description is not dead (Linux `atomic_long_inc_not_zero` / `fget` semantics).
    ///
    /// Used by `FdTable` lookups (`get_and_pin`, `dup`, `fork`) so a lock-free slot
    /// read can never resurrect a closed description that is only alive in flight
    /// (`external_pins == 0`).
    #[inline]
    pub fn try_pin_external_nonzero(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> ExternalPin {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return ExternalPin::Gone;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            let ext = cur & EXT_PIN_MASK;
            if (cur & FILE_DESC_DEAD_BIT) != 0 || ext == 0 {
                return ExternalPin::Gone;
            }
            if ext == EXT_PIN_MASK {
                return ExternalPin::Full;
            }
            match hot.pin_word.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return ExternalPin::Pinned,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Overwrite the external pin count of `file`, for single-threaded tests of the count at
    /// its maximum.
    #[doc(hidden)]
    pub fn set_external_pins_for_test(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
        external_pins: u32,
    ) {
        if let Some(hot) = self.hot.get(pin, &self.table, file) {
            let rest = hot.pin_word.load(Ordering::Acquire) & !EXT_PIN_MASK;
            hot.pin_word.store(
                rest | (external_pins as u64 & EXT_PIN_MASK),
                Ordering::Release,
            );
        }
    }

    /// Decrement `external_pins` atomically. When both `external_pins` and `inflight_count`
    /// hit zero this call transitions `FILE_DESC_DEAD` from `0 -> 1`, so no poll pin lands
    /// afterwards, and returns [`FileDescDropAction::ReleaseNow`] **at most once**, unless a
    /// poll pin is held: then the last poll unpin releases. Returns
    /// [`FileDescDropAction::BecameGcCandidate`] if `!dead && external_pins == 0 && inflight_count > 0`.
    pub fn unpin_external(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> FileDescDropAction {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return FileDescDropAction::Alive;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            let ext = cur & EXT_PIN_MASK;
            debug_assert!(ext > 0, "unpin_external underflow on {file:?}");
            if ext == 0 {
                return FileDescDropAction::Alive;
            }
            let was_dead = (cur & FILE_DESC_DEAD_BIT) != 0;
            let new_ext = ext - 1;
            let inflight = inflight_of(cur);
            let last = !was_dead && new_ext == 0 && inflight == 0;
            let claim_release = last && poll_of(cur) == 0;
            let next = if last {
                (cur - 1) | FILE_DESC_DEAD_BIT
            } else {
                cur - 1
            };
            match hot
                .pin_word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if claim_release {
                        return FileDescDropAction::ReleaseNow;
                    }
                    if !was_dead && new_ext == 0 && inflight > 0 {
                        return FileDescDropAction::BecameGcCandidate;
                    }
                    return FileDescDropAction::Alive;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Increment `inflight_count` when placing `file` into an `AF_UNIX` `SCM_RIGHTS`
    /// receive queue or accept queue (Issue #13). Fails (`false`) if dead or stale, or if
    /// the count is at its maximum (2^20 - 1 references of one description in flight).
    pub fn add_inflight(&self, pin: &OnlinePin<'_>, file: Handle<FileDescription>) -> bool {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return false;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            if (cur & FILE_DESC_DEAD_BIT) != 0 {
                return false;
            }
            if inflight_of(cur) >= INFLIGHT_MAX {
                return false;
            }
            let next = cur + INFLIGHT_ONE;
            match hot
                .pin_word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Decrement `inflight_count` (e.g., when dropping a queued `SCM_RIGHTS` message).
    /// When `FILE_DESC_DEAD` was not already set (e.g. by [`Self::try_gc_kill`]) and both
    /// counts hit zero, sets it and returns [`FileDescDropAction::ReleaseNow`] **at most
    /// once**, unless a poll pin is held: then the last poll unpin releases.
    pub fn remove_inflight(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> FileDescDropAction {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return FileDescDropAction::Alive;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            let inflight = inflight_of(cur);
            debug_assert!(inflight > 0, "remove_inflight underflow on {file:?}");
            if inflight == 0 {
                return FileDescDropAction::Alive;
            }
            let was_dead = (cur & FILE_DESC_DEAD_BIT) != 0;
            let new_inflight = inflight - 1;
            let ext = cur & EXT_PIN_MASK;
            let last = !was_dead && ext == 0 && new_inflight == 0;
            let claim_release = last && poll_of(cur) == 0;
            let next = if last {
                (cur - INFLIGHT_ONE) | FILE_DESC_DEAD_BIT
            } else {
                cur - INFLIGHT_ONE
            };
            match hot
                .pin_word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if claim_release {
                        return FileDescDropAction::ReleaseNow;
                    }
                    return FileDescDropAction::Alive;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Atomically transfer one in-flight reference into an external pin (`inflight -= 1`,
    /// `external += 1`) when `recvmsg` installs a received `SCM_RIGHTS` descriptor.
    pub fn transfer_inflight_to_external(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> bool {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return false;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            if (cur & FILE_DESC_DEAD_BIT) != 0 {
                return false;
            }
            let inflight = inflight_of(cur);
            let ext = cur & EXT_PIN_MASK;
            if inflight == 0 || ext >= EXT_PIN_MASK {
                return false;
            }
            let next = (cur - INFLIGHT_ONE) + 1;
            match hot
                .pin_word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Atomically snapshot `(external_pins, inflight_count, poll_pins, dead)` for `file`
    /// (used by `rvisor-kernel-net`'s `SCM_RIGHTS` cycle collector — Issue #13).
    #[inline]
    pub fn pin_counts(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> Option<FileDescPins> {
        let w = self
            .hot
            .get(pin, &self.table, file)?
            .pin_word
            .load(Ordering::Acquire);
        Some(FileDescPins {
            external_pins: (w & EXT_PIN_MASK) as u32,
            inflight_count: inflight_of(w) as u32,
            poll_pins: poll_of(w) as u32,
            dead: (w & FILE_DESC_DEAD_BIT) != 0,
        })
    }

    /// Take a poll pin for one `epoll` readiness check. Succeeds from zero external pins
    /// (a registered description that is only in flight still reports events, as on Linux)
    /// and fails only on a dead or stale description, or momentarily when the field is full.
    #[inline]
    pub fn try_pin_poll(&self, pin: &OnlinePin<'_>, file: Handle<FileDescription>) -> PollPin {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return PollPin::Gone;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            if (cur & FILE_DESC_DEAD_BIT) != 0 {
                return PollPin::Gone;
            }
            if poll_of(cur) >= POLL_MAX {
                return PollPin::Full;
            }
            match hot.pin_word.compare_exchange_weak(
                cur,
                cur + POLL_ONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return PollPin::Pinned,
                Err(actual) => cur = actual,
            }
        }
    }

    /// Drop a poll pin. Returns [`FileDescDropAction::ReleaseNow`] **at most once**: when
    /// it is the last poll pin of a dead description, one whose last reference was dropped
    /// or which the collector killed while it was being polled. Never
    /// [`FileDescDropAction::BecameGcCandidate`]: a poll pin was never a root.
    pub fn unpin_poll(
        &self,
        pin: &OnlinePin<'_>,
        file: Handle<FileDescription>,
    ) -> FileDescDropAction {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return FileDescDropAction::Alive;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            let poll = poll_of(cur);
            debug_assert!(poll > 0, "unpin_poll underflow on {file:?}");
            if poll == 0 {
                return FileDescDropAction::Alive;
            }
            // A dead description with a poll pin was left for its pollers to release, by
            // the drop of its last reference or by `try_gc_kill`. No poll pin is taken once
            // the bit is set, so the count only falls from here.
            let claim_release = poll == 1 && (cur & FILE_DESC_DEAD_BIT) != 0;
            match hot.pin_word.compare_exchange_weak(
                cur,
                cur - POLL_ONE,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if claim_release {
                        return FileDescDropAction::ReleaseNow;
                    }
                    return FileDescDropAction::Alive;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Mark an unreachable GC-cycle candidate `FILE_DESC_DEAD` atomically, refusing if
    /// ANY external pin (including a task blocked in `recvmsg` — Hazard O:D11.4!) exists.
    /// Poll pins do not refuse the kill; they decide who releases (see [`GcKill`]), so
    /// `finish_release` never runs under a readiness check.
    pub fn try_gc_kill(&self, pin: &OnlinePin<'_>, file: Handle<FileDescription>) -> GcKill {
        let Some(hot) = self.hot.get(pin, &self.table, file) else {
            return GcKill::Refused;
        };
        let mut cur = hot.pin_word.load(Ordering::Acquire);
        loop {
            if (cur & FILE_DESC_DEAD_BIT) != 0 || (cur & EXT_PIN_MASK) != 0 {
                return GcKill::Refused;
            }
            let next = cur | FILE_DESC_DEAD_BIT;
            match hot
                .pin_word
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    return if poll_of(cur) == 0 {
                        GcKill::ReleaseNow
                    } else {
                        GcKill::ReleaseAtLastPollUnpin
                    };
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Complete final teardown of a `FileDescription` whose pin word transitioned to
    /// `FILE_DESC_DEAD` (invokes `FileOps::release`, unpins `(mount, dentry)`, and frees row).
    ///
    /// MUST be called strictly outside all `FdTable` and subsystem locks.
    pub fn finish_release(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ops_registry: &FileOpsRegistry,
        file: Handle<FileDescription>,
    ) {
        let (meta, status_flags, offset_val, fs) = {
            let pin = thread.pin();
            let Some(m) = self.meta.get(&pin, &self.table, file).copied() else {
                return;
            };
            let (sf, off) =
                self.hot
                    .get(&pin, &self.table, file)
                    .map_or((OpenFlags::RDONLY, 0), |h| {
                        (
                            OpenFlags::from_bits(h.status_flags.load(Ordering::Acquire)),
                            h.offset.load(Ordering::Acquire),
                        )
                    });
            let fs = if m.mount.is_valid() {
                mounts.get_fs_for_thread(thread, m.mount)
            } else {
                None
            };
            (m, sf, off, fs)
        };

        let hooks: Vec<Arc<dyn FileReleaseHook>> = self.release_hooks.read().unwrap().clone();
        for hook in hooks {
            hook.on_file_release(thread, file);
        }

        // `O_PATH` descriptions never went through `on_open` (or PTY/device open),
        // so skip `FileOps::release` just as Linux skips `f_op->release` for `O_PATH`.
        // Also run `ops.release` with no epoch pin held so device teardown never
        // pins reclamation.
        let kind = FileKind::from_raw(meta.kind);
        if !status_flags.contains(OpenFlags::PATH)
            && let Some(ops) = ops_registry.get(kind)
        {
            let offset = AtomicU64::new(offset_val);
            let ctx = FileOpContext {
                thread,
                file,
                kind,
                flags: status_flags,
                mount: meta.mount,
                dentry: meta.dentry,
                inode: meta.inode,
                backend_id: meta.backend_id,
                backend_aux: meta.backend_aux,
                offset: &offset,
                fs: fs.as_ref(),
            };
            ops.release(&ctx);
        }

        if meta.mount.is_valid() && meta.dentry.is_valid() {
            if let Some(fs_arc) = fs {
                fs_arc.unpin_dentry(thread, meta.dentry);
            }
            mounts.unpin_mount(meta.mount);
        }

        let _ = self.table.free(thread, file);
    }

    /// Unpin one external reference on `file` and perform teardown if total pins reach zero.
    /// Invokes registered [`GcCandidateHook`]s outside all locks if `file` transitions to
    /// [`FileDescDropAction::BecameGcCandidate`].
    /// Returns the resulting [`FileDescDropAction`].
    pub fn unpin_and_release(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ops_registry: &FileOpsRegistry,
        file: Handle<FileDescription>,
    ) -> FileDescDropAction {
        let action = {
            let pin = thread.pin();
            self.unpin_external(&pin, file)
        };
        match action {
            FileDescDropAction::ReleaseNow => {
                self.finish_release(thread, mounts, ops_registry, file);
            }
            FileDescDropAction::BecameGcCandidate => {
                let hooks: Vec<Arc<dyn GcCandidateHook>> =
                    self.gc_candidate_hooks.read().unwrap().clone();
                for hook in hooks {
                    hook.on_gc_candidate(thread, file);
                }
            }
            FileDescDropAction::Alive => {}
        }
        action
    }

    /// Drop one poll pin on `file` and perform teardown if it was the last reference.
    /// Fires no [`GcCandidateHook`].
    pub fn unpin_poll_and_release(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ops_registry: &FileOpsRegistry,
        file: Handle<FileDescription>,
    ) {
        let action = {
            let pin = thread.pin();
            self.unpin_poll(&pin, file)
        };
        if action == FileDescDropAction::ReleaseNow {
            self.finish_release(thread, mounts, ops_registry, file);
        }
    }

    /// Invoke `FileOps::flush` on `file` (called on `close(2)` outside all locks;
    /// skipped for `O_PATH` descriptions as on Linux).
    pub fn flush(
        &self,
        thread: &RegisteredThread,
        mounts: &MountTable,
        ops_registry: &FileOpsRegistry,
        file: Handle<FileDescription>,
    ) -> Result<(), Errno> {
        let (meta, flags, offset_val, fs) = {
            let pin = thread.pin();
            let m = *self.meta.get(&pin, &self.table, file).ok_or(Errno::EBADF)?;
            let (sf, off) =
                self.hot
                    .get(&pin, &self.table, file)
                    .map_or((OpenFlags::RDONLY, 0), |h| {
                        (
                            OpenFlags::from_bits(h.status_flags.load(Ordering::Acquire)),
                            h.offset.load(Ordering::Acquire),
                        )
                    });
            let fs = if m.mount.is_valid() {
                mounts.get_fs_for_thread(thread, m.mount)
            } else {
                None
            };
            (m, sf, off, fs)
        };

        if flags.contains(OpenFlags::PATH) {
            return Ok(());
        }

        let kind = FileKind::from_raw(meta.kind);
        if let Some(ops) = ops_registry.get(kind) {
            let offset = AtomicU64::new(offset_val);
            let ctx = FileOpContext {
                thread,
                file,
                kind,
                flags,
                mount: meta.mount,
                dentry: meta.dentry,
                inode: meta.inode,
                backend_id: meta.backend_id,
                backend_aux: meta.backend_aux,
                offset: &offset,
                fs: fs.as_ref(),
            };
            ops.flush(&ctx)?;
        }
        Ok(())
    }

    pub fn stats(&self) -> TableStats {
        self.table.stats()
    }

    pub fn poll_reclaim(&self) {
        self.table.poll_reclaim();
    }
}
