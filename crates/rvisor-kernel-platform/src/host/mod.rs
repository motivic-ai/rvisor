//! Shared `Host` layer: [`BackingRegistry`], [`PortableHost`], and (on Linux) [`LinuxHost`].

#[cfg(target_os = "linux")]
pub mod linux;
pub mod portable;

#[cfg(target_os = "linux")]
pub use linux::{ExportedRegion, LinuxHost};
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
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};

    use rvisor_kernel_core::Host;

    const F_GETFD: usize = 1;
    const FD_CLOEXEC: usize = 1;

    static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let pid = std::process::id();
            let seq = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
            fs::create_dir_all(&path).expect("create unique temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn fcntl_getfd(fd: i32) -> usize {
        // SAFETY: `F_GETFD` takes no pointer argument and reads only descriptor flags.
        let ret =
            unsafe { crate::sys::syscall2(crate::sys::SYS_FCNTL, fd as isize as usize, F_GETFD) };
        assert!(ret >= 0, "fcntl(F_GETFD) failed with errno {}", -ret);
        ret as usize
    }

    #[test]
    fn dup_backing_fd_shared_memfd() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let ps = host.page_size();

        let region = host.alloc_backing(ps).expect("alloc_backing");
        let (dup_fd, offset) = registry
            .dup_backing_fd(region.id)
            .expect("dup_backing_fd for SharedMemfd");
        assert_eq!(offset, 0);
        assert_ne!(
            fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
            0,
            "duplicated backing fd must have FD_CLOEXEC set"
        );

        let payload = b"rvisor-dup-backing-fd-shared-memfd";
        // SAFETY: `region.base` points to `ps` writable bytes while `region` is live.
        unsafe {
            std::ptr::copy_nonoverlapping(payload.as_ptr(), region.base as *mut u8, payload.len());
        }

        let file = File::from(dup_fd);
        let mut buf = vec![0u8; payload.len()];
        file.read_exact_at(&mut buf, 0)
            .expect("read from dup_fd before release");
        assert_eq!(&buf, payload);

        // Releasing the region must close the host's copy, not our duplicated fd.
        host.release_region(region.id).expect("release_region");
        assert!(registry.dup_backing_fd(region.id).is_none());

        let mut after_release = vec![0u8; payload.len()];
        file.read_exact_at(&mut after_release, 0)
            .expect("dup_fd must remain valid after host.release_region");
        assert_eq!(&after_release, payload);
    }

    #[test]
    fn dup_backing_fd_private_file_nonzero_offset() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let ps = host.page_size();

        let tmp = TempDir::new("dup-backing-private-file");
        let path = tmp.path().join("backing.bin");
        let mut content = vec![0x11u8; ps * 2];
        let marker = b"rvisor-private-file-page1-payload";
        content[ps..ps + marker.len()].copy_from_slice(marker);
        fs::write(&path, &content).expect("write temp file");

        let src = host
            .register_readonly_path(&path)
            .expect("register_readonly_path");
        let file_offset = ps as u64;
        let region = host
            .map_readonly_private(src, file_offset, ps)
            .expect("map_readonly_private");

        let (dup_fd, returned_offset) = registry
            .dup_backing_fd(region.id)
            .expect("dup_backing_fd for PrivateFile");
        assert_eq!(returned_offset, file_offset);
        assert_ne!(
            fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
            0,
            "duplicated PrivateFile fd must have FD_CLOEXEC set"
        );

        let file = File::from(dup_fd);
        let mut buf = vec![0u8; marker.len()];
        file.read_exact_at(&mut buf, returned_offset)
            .expect("read PrivateFile dup_fd at returned offset");
        assert_eq!(&buf, marker);

        host.release_region(region.id).expect("release_region");
        host.unregister_source(src).expect("unregister_source");
    }

    #[test]
    fn dup_backing_fd_rejects_private_anon() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let ps = host.page_size();

        let region = host.alloc_region(ps).expect("alloc_region");
        assert!(registry.dup_backing_fd(region.id).is_none());
        host.release_region(region.id).expect("release_region");
    }

    #[test]
    fn dup_backing_fd_rejects_unknown_and_negative_fd() {
        let registry = BackingRegistry::new();
        assert!(registry.dup_backing_fd(RegionId(u64::MAX)).is_none());

        for (raw_id, kind, fd) in [
            (BackingRegistry::next_id(), RegionKind::SharedMemfd, -1),
            (BackingRegistry::next_id(), RegionKind::PrivateFile, -1),
            (BackingRegistry::next_id(), RegionKind::SharedMemfd, -42),
        ] {
            let id = RegionId(raw_id);
            registry.register(
                id,
                BackingEntry {
                    fd,
                    fd_offset: 0,
                    base: 0,
                    len: 4096,
                    kind,
                },
            );
            assert!(
                registry.dup_backing_fd(id).is_none(),
                "negative fd {fd} ({kind:?}) must be rejected"
            );
            registry.unregister(id);
        }
    }

    fn not_shareable<T>(dup: Result<T, PlatformError>) -> bool {
        matches!(dup, Err(PlatformError::InvalidArgument))
    }

    #[test]
    fn dup_shared_memfd_checks_kind_and_returns_len_and_offset() {
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let ps = host.page_size();

        let shared = host.alloc_backing(ps * 2).expect("alloc_backing");
        let (dup_fd, len, offset) = registry
            .dup_shared_memfd(shared.id)
            .expect("dup_shared_memfd for SharedMemfd");
        assert_eq!(len, ps * 2);
        assert_eq!(offset, 0);
        assert_ne!(
            fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
            0,
            "duplicated SharedMemfd fd must have FD_CLOEXEC set"
        );

        let custom_id = RegionId(BackingRegistry::next_id());
        let shared_entry = registry.get(shared.id).expect("shared entry");
        registry.register(
            custom_id,
            BackingEntry {
                fd: shared_entry.fd,
                fd_offset: ps as u64,
                base: 0,
                len: ps,
                kind: RegionKind::SharedMemfd,
            },
        );
        let (_custom_fd, custom_len, custom_off) = registry
            .dup_shared_memfd(custom_id)
            .expect("dup_shared_memfd with non-zero offset");
        assert_eq!(custom_len, ps);
        assert_eq!(custom_off, ps as u64);
        registry.unregister(custom_id);

        let payload = b"rvisor-dup-shared-memfd";
        // SAFETY: `shared.base` points to `ps * 2` writable bytes while `shared` is live.
        unsafe {
            std::ptr::copy_nonoverlapping(payload.as_ptr(), shared.base as *mut u8, payload.len());
        }
        host.release_region(shared.id).expect("release_region");
        assert!(not_shareable(registry.dup_shared_memfd(shared.id)));

        let file = File::from(dup_fd);
        let mut buf = vec![0u8; payload.len()];
        file.read_exact_at(&mut buf, 0)
            .expect("dup_fd must remain readable after release_region");
        assert_eq!(&buf, payload);

        let priv_anon = host.alloc_region(ps).expect("alloc_region");
        assert!(not_shareable(registry.dup_shared_memfd(priv_anon.id)));
        host.release_region(priv_anon.id).expect("release_region");

        let tmp = TempDir::new("dup-shared-memfd-private-file");
        let path = tmp.path().join("backing.bin");
        fs::write(&path, vec![0x22u8; ps]).expect("write temp file");
        let src = host
            .register_readonly_path(&path)
            .expect("register_readonly_path");
        let priv_file = host
            .map_readonly_private(src, 0, ps)
            .expect("map_readonly_private");
        assert!(not_shareable(registry.dup_shared_memfd(priv_file.id)));
        host.release_region(priv_file.id).expect("release_region");
        host.unregister_source(src).expect("unregister_source");

        assert!(not_shareable(registry.dup_shared_memfd(RegionId(u64::MAX))));
        let neg_id = RegionId(BackingRegistry::next_id());
        registry.register(
            neg_id,
            BackingEntry {
                fd: -1,
                fd_offset: 0,
                base: 0,
                len: ps,
                kind: RegionKind::SharedMemfd,
            },
        );
        assert!(not_shareable(registry.dup_shared_memfd(neg_id)));
        registry.unregister(neg_id);
    }
}
