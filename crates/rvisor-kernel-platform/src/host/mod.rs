//! Shared `Host` layer: [`BackingRegistry`], [`PortableHost`], and (on Linux) [`LinuxHost`].

#[cfg(target_os = "linux")]
pub mod linux;
pub mod portable;

#[cfg(target_os = "linux")]
pub use linux::{ExportedRegion, HUGE_PAGE_SIZE, HugepageAdvice, LinuxHost};
pub use portable::PortableHost;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

#[cfg(target_os = "linux")]
use rvisor_kernel_core::PlatformError;
use rvisor_kernel_core::RegionId;

/// Configurable console output sink used by [`LinuxHost`] and [`PortableHost`].
pub type ConsoleSink = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Kind of host backing registered in [`BackingRegistry`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RegionKind {
    /// Anonymous memory backed by a `memfd` mapped `MAP_SHARED` in the warden
    /// and mapped `MAP_SHARED` into stub processes so warden and guest share
    /// physical pages.
    SharedMemfd,
    /// Read-only file backing mapped `MAP_PRIVATE` (copy-on-write, never
    /// modifying the underlying file).
    PrivateFile,
    /// Private anonymous host memory (not fd-backed for cross-process sharing).
    PrivateAnon,
}

/// Descriptor stored in [`BackingRegistry`] for a host memory backing.
///
/// Shareable backings allocated by [`Host::alloc_backing`](rvisor_kernel_core::Host::alloc_backing)
/// and read-only file mappings/sources are registered under their [`RegionId`] so
/// `rvisor-kernel-frames` plugs directly into `Platform::map`
/// (`ExtentRun { region: region.id, .. }`). Private regions from
/// [`Host::alloc_region`](rvisor_kernel_core::Host::alloc_region) are not
/// shareable guest backings and are rejected by `Platform::map`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct BackingEntry {
    /// Underlying host file descriptor (`-1` when not fd-backed).
    pub fd: i32,
    /// Starting byte offset inside `fd` corresponding to offset 0 of this backing.
    pub fd_offset: u64,
    /// Warden host virtual address (`0` for unregistered-mapping read-only file sources).
    pub base: usize,
    /// Length in bytes of this backing.
    pub len: usize,
    /// Backing kind.
    pub kind: RegionKind,
}

#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct OwnedFd(std::os::fd::OwnedFd);

#[cfg(target_os = "linux")]
impl OwnedFd {
    /// Wrap a valid, newly-owned raw file descriptor.
    #[inline]
    pub(crate) fn new(fd: i32) -> Self {
        use std::os::fd::FromRawFd;

        assert!(fd >= 0, "OwnedFd::new called with negative fd {fd}");
        // SAFETY: Callers pass a fresh, valid, owned raw file descriptor.
        Self(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }

    #[inline]
    pub(crate) fn as_raw_fd(&self) -> i32 {
        use std::os::fd::AsRawFd;

        self.0.as_raw_fd()
    }
}

#[cfg(target_os = "linux")]
impl From<std::os::fd::OwnedFd> for OwnedFd {
    #[inline]
    fn from(fd: std::os::fd::OwnedFd) -> Self {
        Self(fd)
    }
}

#[derive(Clone, Debug)]
struct StoredBacking {
    entry: BackingEntry,
    #[cfg(target_os = "linux")]
    fd_guard: Option<Arc<OwnedFd>>,
}

/// Process-wide monotonic ID generator shared across all `Host` and
/// [`BackingRegistry`] instances so `RegionId`s and source IDs never collide
/// across parallel tests or host instances. Starts at `1` (`0` is reserved).
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Thread-safe registry mapping [`RegionId`]s to host backing descriptors.
///
/// Shared between [`LinuxHost`] (which registers shareable backings and read-only
/// file sources) and `Platform` backends (which look up the underlying file
/// descriptor during `Platform::map`).
#[derive(Debug, Default)]
pub struct BackingRegistry {
    entries: RwLock<HashMap<RegionId, StoredBacking>>,
    #[cfg(target_os = "linux")]
    devices: RwLock<DeviceTable>,
}

/// Host device descriptors named by `DeviceRange::device_id`.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
struct DeviceTable {
    last_id: u32,
    fds: HashMap<u32, Arc<OwnedFd>>,
}

impl BackingRegistry {
    /// Return the default process-wide [`BackingRegistry`] singleton.
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<BackingRegistry>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(|| Arc::new(Self::new())))
    }

    /// Create an isolated [`BackingRegistry`] instance.
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocate the next globally unique non-zero region/backing/source ID.
    #[inline]
    pub fn next_id() -> u64 {
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    }

    /// Ensure all subsequent [`Self::next_id`] allocations return values strictly
    /// greater than `id` (used when importing exact `RegionId`s during live handover).
    #[inline]
    pub fn reserve_id_up_to(id: u64) {
        let next = id.saturating_add(1);
        NEXT_ID.fetch_max(next, Ordering::Relaxed);
    }

    /// Register a backing descriptor under `id`.
    pub fn register(&self, id: RegionId, entry: BackingEntry) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            id,
            StoredBacking {
                entry,
                #[cfg(target_os = "linux")]
                fd_guard: None,
            },
        );
    }

    /// Register a backing descriptor alongside an `OwnedFd` refcount guard so
    /// concurrent `Platform::map` calls cannot race with fd closure.
    #[cfg(target_os = "linux")]
    pub(crate) fn register_owned(
        &self,
        id: RegionId,
        entry: BackingEntry,
        fd_guard: Option<Arc<OwnedFd>>,
    ) {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(id, StoredBacking { entry, fd_guard });
    }

    /// Atomically register a backing descriptor with an optional `OwnedFd` guard only
    /// if `id` is not already present. Returns `true` if inserted, `false` on collision.
    #[cfg(target_os = "linux")]
    pub(crate) fn try_register_owned(
        &self,
        id: RegionId,
        entry: BackingEntry,
        fd_guard: Option<Arc<OwnedFd>>,
    ) -> bool {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        if guard.contains_key(&id) {
            return false;
        }
        guard.insert(id, StoredBacking { entry, fd_guard });
        true
    }

    /// Remove and return the backing descriptor for `id`, if present.
    pub fn unregister(&self, id: RegionId) -> Option<BackingEntry> {
        let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(&id).map(|stored| stored.entry)
    }

    /// Look up the backing descriptor for `id`.
    pub fn get(&self, id: RegionId) -> Option<BackingEntry> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&id).map(|stored| stored.entry)
    }

    /// Look up a backing descriptor and clone its `OwnedFd` guard so the
    /// underlying fd stays open while a `Platform::map` syscall runs.
    #[cfg(target_os = "linux")]
    pub(crate) fn get_with_guard(
        &self,
        id: RegionId,
    ) -> Option<(BackingEntry, Option<Arc<OwnedFd>>)> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&id)
            .map(|stored| (stored.entry, stored.fd_guard.clone()))
    }

    /// Duplicate the underlying backing file descriptor for `region` with
    /// `F_DUPFD_CLOEXEC`, returning `(dup_fd, fd_offset)`.
    ///
    /// Returns `None` if `region` is not registered, is [`RegionKind::PrivateAnon`],
    /// has a negative file descriptor, or if `fcntl(F_DUPFD_CLOEXEC)` fails.
    /// The registry read lock is held across duplication so any `OwnedFd` guard
    /// remains alive while duplicating.
    #[cfg(target_os = "linux")]
    pub fn dup_backing_fd(&self, region: RegionId) -> Option<(std::os::fd::OwnedFd, u64)> {
        use std::os::fd::FromRawFd;

        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let stored = guard.get(&region)?;
        match stored.entry.kind {
            RegionKind::SharedMemfd | RegionKind::PrivateFile => {}
            RegionKind::PrivateAnon => return None,
        }
        if stored.entry.fd < 0 {
            return None;
        }
        let dup = crate::sys::fcntl_dupfd_cloexec(stored.entry.fd).ok()?;
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a fresh, valid, owned file descriptor
        // while `guard` kept `stored.fd_guard` alive across the duplication.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
        Some((owned, stored.entry.fd_offset))
    }

    /// Duplicate the underlying `memfd` descriptor for a [`RegionKind::SharedMemfd`]
    /// backing with `F_DUPFD_CLOEXEC`, returning `(dup_fd, len, fd_offset)`.
    ///
    /// Validates the kind and duplicates the descriptor under a single read lock
    /// so a concurrent `unregister` + `register` cannot swap the backing between
    /// inspection and duplication.
    #[cfg(target_os = "linux")]
    pub(crate) fn dup_shared_memfd(
        &self,
        region: RegionId,
    ) -> Result<(std::os::fd::OwnedFd, usize, u64), PlatformError> {
        use std::os::fd::FromRawFd;

        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let stored = guard
            .get(&region)
            .filter(|s| s.entry.kind == RegionKind::SharedMemfd && s.entry.fd >= 0)
            .ok_or(PlatformError::InvalidArgument)?;
        let dup =
            crate::sys::fcntl_dupfd_cloexec(stored.entry.fd).map_err(PlatformError::Backend)?;
        // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a fresh, valid, owned file descriptor
        // while `guard` kept `stored.fd_guard` alive across the duplication.
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) };
        Ok((owned, stored.entry.len, stored.entry.fd_offset))
    }

    /// Take ownership of a host character-device descriptor and return the
    /// non-zero `device_id` that names it in
    /// [`MapSource::Device`](rvisor_kernel_core::MapSource::Device).
    ///
    /// Anything that is not a character device is refused with
    /// [`std::io::ErrorKind::InvalidInput`]: the guest gets a shared, writable
    /// mapping of whatever is registered here, so a regular host file must
    /// never be.
    ///
    /// Backends only ever `mmap` the descriptor into a guest address space; no
    /// other call is issued on it. Keep the id registered while any guest
    /// mapping uses it: mappings already made stay valid after
    /// [`Self::unregister_device`] until they are unmapped, but an address
    /// space created later (a guest `fork`) can no longer be given them.
    #[cfg(target_os = "linux")]
    pub fn register_device(&self, fd: std::os::fd::OwnedFd) -> std::io::Result<u32> {
        use std::os::unix::fs::FileTypeExt;

        let file = std::fs::File::from(fd);
        if !file.metadata()?.file_type().is_char_device() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(self.insert_device(file.into()))
    }

    /// [`Self::register_device`] without the character-device check, for a
    /// stand-in device (a `memfd`) in this crate's tests and benchmarks. The
    /// guest can write to whatever this descriptor refers to.
    #[doc(hidden)]
    #[cfg(all(target_os = "linux", feature = "test-device"))]
    pub fn register_device_for_test(&self, fd: std::os::fd::OwnedFd) -> u32 {
        self.insert_device(fd)
    }

    #[cfg(target_os = "linux")]
    fn insert_device(&self, fd: std::os::fd::OwnedFd) -> u32 {
        let mut table = self.devices.write().unwrap_or_else(|e| e.into_inner());
        let mut id = table.last_id;
        loop {
            id = id.wrapping_add(1);
            if id != 0 && !table.fds.contains_key(&id) {
                break;
            }
        }
        table.last_id = id;
        table.fds.insert(id, Arc::new(OwnedFd::from(fd)));
        id
    }

    /// Forget `device_id` and close its descriptor once no `Platform::map` call
    /// is still using it. Returns `false` if the id was not registered.
    #[cfg(target_os = "linux")]
    pub fn unregister_device(&self, device_id: u32) -> bool {
        let mut table = self.devices.write().unwrap_or_else(|e| e.into_inner());
        let removed = table.fds.remove(&device_id);
        // The driver's `release` may be slow: close after the table is unlocked.
        drop(table);
        removed.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn device(&self, device_id: u32) -> Option<Arc<OwnedFd>> {
        let table = self.devices.read().unwrap_or_else(|e| e.into_inner());
        table.fds.get(&device_id).cloned()
    }

    /// Duplicate every registered host device descriptor with `F_DUPFD_CLOEXEC` for
    /// live Blue -> Green handover, sorted by `device_id`.
    #[cfg(target_os = "linux")]
    pub fn export_devices(&self) -> std::io::Result<Vec<(u32, std::os::fd::OwnedFd)>> {
        use std::os::fd::FromRawFd;

        let table = self.devices.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(table.fds.len());
        for (&id, fd) in &table.fds {
            let dup = crate::sys::fcntl_dupfd_cloexec(fd.as_raw_fd())
                .map_err(std::io::Error::from_raw_os_error)?;
            // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` returned a fresh owned file descriptor.
            out.push((id, unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) }));
        }
        out.sort_unstable_by_key(|(id, _)| *id);
        Ok(out)
    }

    /// Import a host character-device descriptor under an exact `device_id` during live handover.
    ///
    /// Anything that is not a character device is refused with
    /// [`std::io::ErrorKind::InvalidInput`] (matching [`Self::register_device`]).
    /// Also fails closed with [`std::io::ErrorKind::InvalidInput`] if `device_id == 0` or
    /// [`std::io::ErrorKind::AlreadyExists`] if `device_id` is already registered, and
    /// advances `last_id` so future [`Self::register_device`] calls never collide.
    #[cfg(target_os = "linux")]
    pub fn import_device(&self, device_id: u32, fd: std::os::fd::OwnedFd) -> std::io::Result<()> {
        use std::os::unix::fs::FileTypeExt;

        let file = std::fs::File::from(fd);
        if !file.metadata()?.file_type().is_char_device() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        self.insert_device_exact(device_id, file.into())
    }

    /// [`Self::import_device`] without the character-device check, for a
    /// stand-in device (a `memfd`) in this crate's tests and benchmarks.
    #[doc(hidden)]
    #[cfg(all(target_os = "linux", feature = "test-device"))]
    pub fn import_device_for_test(
        &self,
        device_id: u32,
        fd: std::os::fd::OwnedFd,
    ) -> std::io::Result<()> {
        self.insert_device_exact(device_id, fd)
    }

    #[cfg(target_os = "linux")]
    fn insert_device_exact(&self, device_id: u32, fd: std::os::fd::OwnedFd) -> std::io::Result<()> {
        if device_id == 0 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut table = self.devices.write().unwrap_or_else(|e| e.into_inner());
        if table.fds.contains_key(&device_id) {
            return Err(std::io::ErrorKind::AlreadyExists.into());
        }
        table.fds.insert(device_id, Arc::new(OwnedFd::from(fd)));
        if device_id > table.last_id {
            table.last_id = device_id;
        }
        Ok(())
    }

    /// Return the number of currently registered backings.
    pub fn len(&self) -> usize {
        self.entries.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Return `true` if no backings are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Clear the low `page_count` bits of `bitmap_out` without disturbing any
/// higher bits in a partially-used trailing word.
pub(crate) fn clear_bitmap_range(bitmap_out: &mut [u64], page_count: usize) {
    let full_words = page_count / 64;
    let rem_bits = page_count % 64;
    for word in &mut bitmap_out[..full_words] {
        *word = 0;
    }
    if rem_bits != 0 {
        let mask = (1u64 << rem_bits) - 1;
        bitmap_out[full_words] &= !mask;
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "mod_test.rs"]
mod tests;
