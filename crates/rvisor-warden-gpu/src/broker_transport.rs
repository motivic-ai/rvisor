//! Safe `BrokerTransport` implementation backed by a live `rvisor-warden-gpuio`
//! device broker process (`GpuioBrokerTransport`).
//!
//! All raw OS syscalls (`memfd_create`, `MAP_FIXED_NOREPLACE`, `ioctl`,
//! `SCM_RIGHTS`, cross-process `futex`) remain encapsulated inside
//! `rvisor-warden-gpuio`. This module is strictly `#![forbid(unsafe_code)]`.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, Prot, RegionId};
use rvisor_warden_gpuio::{
    ARENA_SLOT_ALIGN, ArenaLease, BrokerClient, BrokerError, BrokerFd, BrokerStateSnapshot,
    IoctlPatch, MAX_IOCTL_PATCHES, TransientMappingId, WardenRole,
};

use crate::passthrough::{
    BrokerFdId, BrokerTransport, MAX_IOCTL_PARAM_BYTES, PassthroughError, PollNotifier,
    StagedBlock, StagedIoctl, TransientMapId, TransientMapping, staged_nested_offset,
};

/// Read end of the broker's `PollNotifier` pipe: a byte per latch, EOF when the connection ends.
struct PipeNotifier(File);

impl PollNotifier for PipeNotifier {
    fn wait(&mut self) -> bool {
        let mut buf = [0u8; 64];
        loop {
            match self.0.read(&mut buf) {
                Ok(n) => return n > 0,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(_) => return false,
            }
        }
    }
}

/// Linux `PROT_READ` bitmask value (architecture-independent POSIX/Linux ABI).
const LINUX_PROT_READ: u32 = 0x1;
/// Linux `PROT_WRITE` bitmask value (architecture-independent POSIX/Linux ABI).
const LINUX_PROT_WRITE: u32 = 0x2;
/// Linux `EPIPE` errno used when the broker connection closes unexpectedly.
const LINUX_EPIPE: i32 = 32;

/// Alignment (bytes) between the primary ioctl struct and a nested user-pointer
/// buffer inside a single contiguous [`ArenaLease`].
pub const NESTED_ARENA_ALIGN: usize = 64;

/// Callback resolving a kernel [`RegionId`] to its backing `(OwnedFd, base_offset)`
/// so [`GpuioBrokerTransport`] can import a kernel backing region into the broker on
/// first [`BrokerTransport::map_transient`].
pub type RegionFdResolver = Arc<dyn Fn(RegionId) -> Option<(OwnedFd, u64)> + Send + Sync>;

/// Production [`BrokerTransport`] backed by a real `rvisor-warden-gpuio` broker
/// via [`BrokerClient`].
///
/// Uses the broker's lock-free SHM futex ring and fixed-address `memfd` shared
/// parameter arena for zero-copy ioctl dispatch, and the multiplexed UDS
/// control channel for device opens/closes, `SCM_RIGHTS` FD transfers,
/// transient extent mirrors, edge-triggered poll latches, and two-phase
/// `AttachStandby` -> `CommitActive` -> `Detach` live warden upgrades.
pub struct GpuioBrokerTransport {
    client: BrokerClient,
    local_fds: Mutex<BTreeMap<u32, OwnedFd>>,
    next_local_fd_token: AtomicU32,
    region_fds: RwLock<BTreeMap<RegionId, (BrokerFdId, u64)>>,
    region_resolver: RwLock<Option<RegionFdResolver>>,
}

impl GpuioBrokerTransport {
    /// Connects to a running `rvisor-warden-gpuio` broker at `socket_path` and
    /// attaches as the `Active` warden.
    pub fn attach_active(socket_path: impl AsRef<Path>) -> Result<Self, PassthroughError> {
        let client = BrokerClient::connect(socket_path).map_err(map_attach_error)?;
        Ok(Self::from_client(client))
    }

    /// Connects to a running `rvisor-warden-gpuio` broker at `socket_path` and
    /// attaches as the `Standby` warden for a zero-downtime live upgrade.
    pub fn attach_standby(socket_path: impl AsRef<Path>) -> Result<Self, PassthroughError> {
        let client = BrokerClient::attach_standby(socket_path)
            .map_err(|e| map_broker_error("attach_standby", e, 0))?;
        Ok(Self::from_client(client))
    }

    /// Wraps an already-connected [`BrokerClient`].
    pub fn from_client(client: BrokerClient) -> Self {
        Self {
            client,
            local_fds: Mutex::new(BTreeMap::new()),
            next_local_fd_token: AtomicU32::new(1),
            region_fds: RwLock::new(BTreeMap::new()),
            region_resolver: RwLock::new(None),
        }
    }

    /// Returns a reference to the underlying [`BrokerClient`].
    pub const fn client(&self) -> &BrokerClient {
        &self.client
    }

    /// Demotes the previous active warden and waits for running ioctls with no active.
    /// On success the broker advances the epoch and grants this standby the new ring.
    /// A broker `CommitDrainTimeout` returns `ETIMEDOUT` and leaves the standby in place.
    pub fn commit_active(&self) -> Result<u64, PassthroughError> {
        self.client
            .commit_active()
            .map_err(|e| map_broker_error("commit_active", e, self.arena_capacity()))
    }

    /// Cleanly detaches this warden from the broker. If this is the last
    /// attached warden, the broker tears down all host descriptors and exits.
    pub fn detach(self) -> Result<(), PassthroughError> {
        let cap = self.arena_capacity();
        self.client
            .detach()
            .map_err(|e| map_broker_error("detach", e, cap))
    }

    /// Sends a `Ping` health/latency check and verifies the echoed nonce.
    pub fn ping(&self, nonce: u64) -> Result<u64, PassthroughError> {
        self.client
            .ping(nonce)
            .map_err(|e| map_broker_error("ping", e, self.arena_capacity()))
    }

    /// Queries the broker's current state snapshot (epoch, arena, open FDs).
    pub fn get_state(&self) -> Result<BrokerStateSnapshot, PassthroughError> {
        self.client
            .get_state()
            .map_err(|e| map_broker_error("get_state", e, self.arena_capacity()))
    }

    /// Returns the last observed active broker epoch.
    pub fn epoch(&self) -> u64 {
        self.client.epoch()
    }

    /// Returns the locally tracked [`WardenRole`] of this connection.
    pub fn role(&self) -> WardenRole {
        self.client.role()
    }

    /// Maximum ioctl parameter length permitted by the broker.
    pub fn max_ioctl_param_len(&self) -> usize {
        self.client.max_ioctl_param_len() as usize
    }

    /// Effective per-ioctl byte cap enforced across both the passthrough
    /// framework (`1 MiB`), the broker configuration, and the shared arena size.
    pub fn effective_ioctl_cap(&self) -> usize {
        MAX_IOCTL_PARAM_BYTES
            .min(self.max_ioctl_param_len())
            .min(self.arena_capacity())
    }

    /// Registers an [`OwnedFd`] in the transport's safe descriptor table,
    /// returning an opaque token suitable for [`BrokerTransport::import_fd`].
    pub fn register_local_fd(&self, fd: OwnedFd) -> u32 {
        let token = self.next_local_fd_token.fetch_add(1, Ordering::Relaxed);
        let mut table = self.local_fds.lock().unwrap_or_else(|e| e.into_inner());
        table.insert(token, fd);
        token
    }

    /// Takes ownership of a descriptor previously registered or exported via
    /// [`BrokerTransport::export_fd`].
    pub fn take_local_fd(&self, token: u32) -> Option<OwnedFd> {
        let mut table = self.local_fds.lock().unwrap_or_else(|e| e.into_inner());
        table.remove(&token)
    }

    /// Directly imports a borrowed host OS descriptor into the broker via
    /// `SCM_RIGHTS` without registering it in the token table.
    pub fn import_borrowed_fd(&self, fd: BorrowedFd<'_>) -> Result<BrokerFdId, PassthroughError> {
        let bfd = self
            .client
            .import_fd(fd)
            .map_err(|e| map_broker_error("import_fd", e, self.arena_capacity()))?;
        Ok(BrokerFdId(bfd.0))
    }

    /// Directly exports a broker-held descriptor into this process via
    /// `SCM_RIGHTS`, returning an [`OwnedFd`].
    pub fn export_owned_fd(&self, fd: BrokerFdId) -> Result<OwnedFd, PassthroughError> {
        self.client
            .export_fd(BrokerFd(fd.0))
            .map_err(|e| map_broker_error("export_fd", e, self.arena_capacity()))
    }

    /// Associates a kernel [`RegionId`] with a broker-imported descriptor for
    /// [`BrokerTransport::map_transient`].
    pub fn register_region_fd(&self, region: RegionId, fd: BrokerFdId) {
        self.region_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(region, (fd, 0));
    }

    /// Removes a [`RegionId`] mapping registered with [`Self::register_region_fd`].
    pub fn unregister_region_fd(&self, region: RegionId) -> Option<BrokerFdId> {
        self.region_fds
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&region)
            .map(|(fd, _)| fd)
    }

    /// Installs a lazy [`RegionFdResolver`] used by [`BrokerTransport::map_transient`] to
    /// import a kernel [`RegionId`]'s backing memfd into the broker on first use, caching
    /// `(BrokerFdId, base_offset)` for subsequent transient mappings of that region.
    pub fn set_region_resolver(&self, f: RegionFdResolver) {
        *self
            .region_resolver
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Allocates an exclusive, cache-line-aligned [`ArenaLease`] from the
    /// broker's fixed-address shared parameter arena.
    pub fn alloc_arena_lease(&self, len: usize) -> Result<ArenaLease<'_>, PassthroughError> {
        self.client
            .arena()
            .alloc(len)
            .map_err(|e| map_alloc_error("arena_alloc", e, len, self.arena_capacity()))
    }

    /// Allocates an exclusive [`ArenaLease`] with explicit power-of-two `align`.
    pub fn alloc_arena_lease_aligned(
        &self,
        len: usize,
        align: usize,
    ) -> Result<ArenaLease<'_>, PassthroughError> {
        self.client
            .arena()
            .alloc_aligned(len, align)
            .map_err(|e| map_alloc_error("arena_alloc_aligned", e, len, self.arena_capacity()))
    }

    /// Executes an ioctl directly against an already-populated [`ArenaLease`].
    pub fn ioctl_with_lease(
        &self,
        fd: BrokerFdId,
        request: u64,
        lease: &ArenaLease<'_>,
    ) -> Result<i32, PassthroughError> {
        let res = self
            .client
            .ioctl_with_lease(BrokerFd(fd.0), request, lease)
            .map_err(|e| map_broker_error("ioctl", e, self.arena_capacity()))?;
        Ok(res.ret)
    }

    /// Executes a flat ioctl explicitly over the broker's UDS control channel
    /// (bypassing the SHM futex ring). Primarily useful for diagnostics and
    /// transport comparisons.
    pub fn ioctl_via_uds(
        &self,
        fd: BrokerFdId,
        request: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        if param_buf.is_empty() {
            let res = self
                .client
                .ioctl_via_uds(BrokerFd(fd.0), request, 0, 0)
                .map_err(|e| map_broker_error("ioctl_via_uds", e, self.arena_capacity()))?;
            return Ok(res.ret);
        }
        let cap = self.effective_ioctl_cap();
        if param_buf.len() > cap {
            return Err(PassthroughError::ParamTooLarge {
                len: param_buf.len(),
                max: cap,
            });
        }
        let mut lease = self.alloc_arena_lease(param_buf.len())?;
        lease
            .write(0, param_buf)
            .map_err(|e| map_broker_error("ioctl_via_uds_write", e, self.arena_capacity()))?;
        let res = self
            .client
            .ioctl_via_uds(
                BrokerFd(fd.0),
                request,
                lease.offset() as u64,
                param_buf.len() as u32,
            )
            .map_err(|e| map_broker_error("ioctl_via_uds", e, self.arena_capacity()))?;
        if res.ret >= 0 {
            lease
                .read(0, param_buf)
                .map_err(|e| map_broker_error("ioctl_via_uds_read", e, self.arena_capacity()))?;
        }
        Ok(res.ret)
    }

    /// Stages `[primary | aligned_nested]` inside a single contiguous
    /// [`ArenaLease`] in the broker's fixed-address shared arena, patches the
    /// `__u64` pointer field at `ptr_field_offset` with the exact broker-space
    /// VA (`arena_base + lease.offset() + nested_rel_offset`, or `0` when
    /// `nested` is empty), executes the broker ioctl, reads back both `primary`
    /// and `nested` only when `ret >= 0`, and restores `primary`'s original
    /// pointer bytes so broker VAs never escape back into guest memory.
    pub fn ioctl_with_nested_arena(
        &self,
        fd: BrokerFdId,
        request: u64,
        primary: &mut [u8],
        ptr_field_offset: usize,
        nested: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        let ptr_end = ptr_field_offset.checked_add(8).ok_or_else(|| {
            PassthroughError::InvalidArgument("nested pointer field offset overflow".into())
        })?;
        if ptr_end > primary.len() {
            return Err(PassthroughError::InvalidArgument(format!(
                "nested pointer field [{ptr_field_offset}..{ptr_end}) out of bounds for primary len {}",
                primary.len()
            )));
        }
        if primary.is_empty() {
            return Err(PassthroughError::InvalidArgument(
                "nested ioctl requires non-empty primary parameter struct".into(),
            ));
        }

        let effective_cap = self.effective_ioctl_cap();
        let (nested_rel_offset, total_len) = if nested.is_empty() {
            (0usize, primary.len())
        } else {
            let rel = primary
                .len()
                .checked_next_multiple_of(NESTED_ARENA_ALIGN)
                .ok_or(PassthroughError::ParamTooLarge {
                    len: primary.len(),
                    max: effective_cap,
                })?;
            let total = rel
                .checked_add(nested.len())
                .ok_or(PassthroughError::ParamTooLarge {
                    len: usize::MAX,
                    max: effective_cap,
                })?;
            (rel, total)
        };
        if total_len > effective_cap {
            return Err(PassthroughError::ParamTooLarge {
                len: total_len,
                max: effective_cap,
            });
        }

        let mut orig_ptr = [0u8; 8];
        orig_ptr.copy_from_slice(&primary[ptr_field_offset..ptr_end]);

        let mut lease = self.alloc_arena_lease(total_len)?;
        lease.write(0, primary).map_err(|e| {
            map_broker_error("ioctl_nested_write_primary", e, self.arena_capacity())
        })?;

        let nested_broker_va = if nested.is_empty() {
            0u64
        } else {
            lease.write(nested_rel_offset, nested).map_err(|e| {
                map_broker_error("ioctl_nested_write_nested", e, self.arena_capacity())
            })?;
            lease
                .broker_va_at(nested_rel_offset)
                .map_err(|e| map_broker_error("ioctl_nested_va", e, self.arena_capacity()))?
        };
        lease
            .write_u64(ptr_field_offset, nested_broker_va)
            .map_err(|e| map_broker_error("ioctl_nested_patch_ptr", e, self.arena_capacity()))?;

        let total_len_u32 =
            u32::try_from(total_len).map_err(|_| PassthroughError::ParamTooLarge {
                len: total_len,
                max: effective_cap,
            })?;
        let res = self
            .client
            .ioctl(
                BrokerFd(fd.0),
                request,
                lease.offset() as u64,
                total_len_u32,
            )
            .map_err(|e| map_broker_error("ioctl", e, self.arena_capacity()))?;

        if res.ret >= 0 {
            lease.read(0, primary).map_err(|e| {
                map_broker_error("ioctl_nested_read_primary", e, self.arena_capacity())
            })?;
            // Always restore the caller's original pointer bytes so broker arena
            // VAs never escape out of the transport boundary.
            primary[ptr_field_offset..ptr_end].copy_from_slice(&orig_ptr);
            if !nested.is_empty() {
                lease.read(nested_rel_offset, nested).map_err(|e| {
                    map_broker_error("ioctl_nested_read_nested", e, self.arena_capacity())
                })?;
            }
        }
        Ok(res.ret)
    }

    /// Attempts to reserve an [`ArenaLease`] at `preferred_offset` when it is
    /// aligned to [`ARENA_SLOT_ALIGN`] and fits within the broker arena.
    ///
    /// **Fallback semantics:** If `preferred_offset` is misaligned, out of
    /// bounds, or already occupied (`BrokerError::Busy`), this transparently
    /// falls back to allocating any free slot via [`Self::alloc_arena_lease`].
    /// That fallback is safe for flat [`BrokerTransport::ioctl`] payloads
    /// containing no embedded broker-arena pointers; callers whose parameter
    /// structs embed broker-space VAs (e.g., nested user-pointer ioctls) MUST
    /// use [`Self::ioctl_with_nested_arena`] or explicit
    /// [`Self::alloc_arena_lease`] + [`Self::ioctl_with_lease`] so every
    /// embedded VA is computed from the actual granted lease offset.
    fn alloc_lease_preferring_offset(
        &self,
        preferred_offset: u64,
        len: usize,
    ) -> Result<ArenaLease<'_>, PassthroughError> {
        let arena = self.client.arena();
        if let Ok(off) = usize::try_from(preferred_offset)
            && off.is_multiple_of(ARENA_SLOT_ALIGN)
            && off.checked_add(len).is_some_and(|end| end <= arena.size())
        {
            match arena.alloc_at(off, len) {
                Ok(lease) => return Ok(lease),
                Err(BrokerError::Busy) => {}
                Err(other) => {
                    return Err(map_alloc_error("arena_alloc_at", other, len, arena.size()));
                }
            }
        }
        self.alloc_arena_lease(len)
    }

    fn resolve_region_fd(&self, region: RegionId) -> Result<(BrokerFdId, u64), PassthroughError> {
        if let Some(&entry) = self
            .region_fds
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&region)
        {
            return Ok(entry);
        }
        let resolver = self
            .region_resolver
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(resolver) = resolver
            && let Some((owned_fd, base_offset)) = resolver(region)
        {
            let bfd = self.import_borrowed_fd(owned_fd.as_fd())?;
            let mut cache = self.region_fds.write().unwrap_or_else(|e| e.into_inner());
            if let Some(&existing) = cache.get(&region) {
                drop(cache);
                let _ = self.close_fd(bfd);
                return Ok(existing);
            }
            cache.insert(region, (bfd, base_offset));
            return Ok((bfd, base_offset));
        }
        let raw = u32::try_from(region.0).map_err(|_| {
            PassthroughError::InvalidArgument(format!(
                "unregistered region id {} exceeds BrokerFd u32 range",
                region.0
            ))
        })?;
        Ok((BrokerFdId(raw), 0))
    }
}

impl BrokerTransport for GpuioBrokerTransport {
    fn abandon_broker(&self) {
        self.client.abandon();
    }

    fn open_device(&self, path: &str, flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let bfd = self
            .client
            .open_device(path, flags as i32)
            .map_err(|e| map_broker_error("open_device", e, self.arena_capacity()))?;
        Ok(BrokerFdId(bfd.0))
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        self.client
            .close_fd(BrokerFd(fd.0))
            .map_err(|e| map_broker_error("close_fd", e, self.arena_capacity()))
    }

    fn ioctl(
        &self,
        fd: BrokerFdId,
        request: u64,
        arena_offset: u64,
        param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        if param_buf.is_empty() {
            let res = self
                .client
                .ioctl(BrokerFd(fd.0), request, arena_offset, 0)
                .map_err(|e| map_broker_error("ioctl", e, self.arena_capacity()))?;
            return Ok(res.ret);
        }

        let cap = self.effective_ioctl_cap();
        if param_buf.len() > cap {
            return Err(PassthroughError::ParamTooLarge {
                len: param_buf.len(),
                max: cap,
            });
        }

        let mut lease = self.alloc_lease_preferring_offset(arena_offset, param_buf.len())?;
        lease
            .write(0, param_buf)
            .map_err(|e| map_broker_error("ioctl_write", e, self.arena_capacity()))?;
        let res = self
            .client
            .ioctl_with_lease(BrokerFd(fd.0), request, &lease)
            .map_err(|e| map_broker_error("ioctl", e, self.arena_capacity()))?;
        if res.ret >= 0 {
            lease
                .read(0, param_buf)
                .map_err(|e| map_broker_error("ioctl_read", e, self.arena_capacity()))?;
        }
        Ok(res.ret)
    }

    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        let table = self.local_fds.lock().unwrap_or_else(|e| e.into_inner());
        let owned = table.get(&external_fd).ok_or_else(|| {
            PassthroughError::InvalidArgument(format!(
                "external fd token {external_fd} is not registered in GpuioBrokerTransport"
            ))
        })?;
        let bfd = self
            .client
            .import_fd(owned.as_fd())
            .map_err(|e| map_broker_error("import_fd", e, self.arena_capacity()))?;
        Ok(BrokerFdId(bfd.0))
    }

    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        let owned = self.export_owned_fd(fd)?;
        Ok(self.register_local_fd(owned))
    }

    fn export_device_fd(&self, fd: BrokerFdId) -> Result<OwnedFd, PassthroughError> {
        self.export_owned_fd(fd)
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        let linux_prot = validate_transient_prot(prot)?;
        let (bfd, base_offset) = self.resolve_region_fd(extent.region)?;
        let map_offset = base_offset.checked_add(extent.offset).ok_or_else(|| {
            PassthroughError::InvalidArgument("map_transient offset overflow".into())
        })?;
        let info = self
            .client
            .map_transient(BrokerFd(bfd.0), map_offset, extent.len, linux_prot)
            .map_err(|e| map_broker_error("map_transient", e, self.arena_capacity()))?;
        Ok(TransientMapping {
            id: TransientMapId(info.mapping_id.0),
            broker_va: info.broker_va,
            len: info.len,
        })
    }

    fn map_transient_runs(
        &self,
        extents: &[ExtentRun],
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        match extents {
            [] => Err(PassthroughError::InvalidArgument(
                "map_transient_runs requires at least one extent".into(),
            )),
            [single] => self.map_transient(*single, prot),
            runs => {
                let linux_prot = validate_transient_prot(prot)?;
                let mut scatter = Vec::with_capacity(runs.len());
                for run in runs {
                    let (bfd, base_offset) = self.resolve_region_fd(run.region)?;
                    let map_offset = base_offset.checked_add(run.offset).ok_or_else(|| {
                        PassthroughError::InvalidArgument(
                            "map_transient_runs offset overflow".into(),
                        )
                    })?;
                    scatter.push(rvisor_warden_gpuio::TransientScatterRun {
                        fd: BrokerFd(bfd.0),
                        offset: map_offset,
                        len: run.len,
                    });
                }
                let info = self
                    .client
                    .map_transient_scatter(&scatter, linux_prot)
                    .map_err(|e| {
                        map_broker_error("map_transient_scatter", e, self.arena_capacity())
                    })?;
                Ok(TransientMapping {
                    id: TransientMapId(info.mapping_id.0),
                    broker_va: info.broker_va,
                    len: info.len,
                })
            }
        }
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.client
            .unmap_transient(TransientMappingId(id.0))
            .map_err(|e| map_broker_error("unmap_transient", e, self.arena_capacity()))
    }

    fn arm_poll(&self, fd: BrokerFdId, events: u32) -> Result<(), PassthroughError> {
        self.client
            .arm_poll(BrokerFd(fd.0), events)
            .map_err(|e| map_broker_error("arm_poll", e, self.arena_capacity()))
    }

    fn take_poll_latch(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        let latch = self
            .client
            .take_poll_latch(BrokerFd(fd.0))
            .map_err(|e| map_broker_error("take_poll_latch", e, self.arena_capacity()))?;
        Ok(latch.events)
    }

    fn poll_notifier(&self) -> Result<Option<Box<dyn PollNotifier>>, PassthroughError> {
        let pipe = self
            .client
            .poll_notifier()
            .map_err(|e| map_broker_error("poll_notifier", e, self.arena_capacity()))?;
        Ok(Some(Box::new(PipeNotifier(File::from(pipe)))))
    }

    fn arena_base(&self) -> u64 {
        self.client.arena().base()
    }

    fn arena_capacity(&self) -> usize {
        self.client.arena().size()
    }

    fn ioctl_with_nested_arena(
        &self,
        fd: BrokerFdId,
        request: u64,
        primary: &mut [u8],
        ptr_field_offset: usize,
        nested: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        Self::ioctl_with_nested_arena(self, fd, request, primary, ptr_field_offset, nested)
    }

    /// Stages the block in one lease with `-1` in the descriptor field; the broker writes
    /// the real descriptor (and relocates the nested pointer) on its private copy only.
    fn ioctl_staged(
        &self,
        fd: BrokerFdId,
        request: u64,
        staged: &mut StagedIoctl,
    ) -> Result<i32, PassthroughError> {
        let ranges = staged.ranges()?;
        let len = staged.block_len();
        let cap = self.effective_ioctl_cap();
        let len_u32 = u32::try_from(len)
            .ok()
            .filter(|_| len <= cap)
            .ok_or(PassthroughError::ParamTooLarge { len, max: cap })?;
        let err = |op, e| map_broker_error(op, e, self.arena_capacity());
        let orig = staged.to_block();
        let mut block = orig.clone();
        let mut lease = self.alloc_arena_lease(len)?;
        if let Some(r) = &ranges.ptr {
            let va = lease
                .broker_va_at(staged_nested_offset(staged.primary.len()))
                .map_err(|e| err("ioctl_staged_va", e))?;
            block[r.clone()].copy_from_slice(&va.to_le_bytes());
        }
        if let Some(r) = &ranges.fd {
            block[r.clone()].copy_from_slice(&(-1i32).to_le_bytes());
        }
        lease
            .write(0, &block)
            .map_err(|e| err("ioctl_staged_write", e))?;
        let (bfd, off) = (BrokerFd(fd.0), lease.offset() as u64);
        let res = match staged.fd_patch {
            None => self.client.ioctl(bfd, request, off, len_u32),
            Some(p) => {
                let mut patches = [IoctlPatch::NONE; MAX_IOCTL_PATCHES];
                patches[0] = IoctlPatch::fd(p.offset, BrokerFd(p.fd.0))
                    .map_err(|e| err("ioctl_patch", e))?;
                if let Some(r) = &ranges.ptr {
                    patches[1] = IoctlPatch::ptr(r.start).map_err(|e| err("ioctl_patch", e))?;
                }
                self.client
                    .ioctl_patched(bfd, request, off, len_u32, patches)
            }
        }
        .map_err(|e| err("ioctl", e))?;
        if res.ret >= 0 {
            lease
                .read(0, &mut block)
                .map_err(|e| err("ioctl_staged_read", e))?;
            for r in [ranges.ptr, ranges.fd].into_iter().flatten() {
                block[r.clone()].copy_from_slice(&orig[r]);
            }
            staged.read_back(&block);
        }
        Ok(res.ret)
    }

    /// Stages the block in one lease with each pointer field holding the broker address
    /// of its target inside that lease.
    fn ioctl_block(
        &self,
        fd: BrokerFdId,
        request: u64,
        block: &mut StagedBlock,
    ) -> Result<i32, PassthroughError> {
        block.check()?;
        let len = block.bytes.len();
        let cap = self.effective_ioctl_cap();
        let len_u32 = u32::try_from(len)
            .ok()
            .filter(|_| len <= cap)
            .ok_or(PassthroughError::ParamTooLarge { len, max: cap })?;
        let err = |op, e| map_broker_error(op, e, self.arena_capacity());
        let mut staged = block.bytes.clone();
        let mut lease = self.alloc_arena_lease(len)?;
        for &(field, target) in &block.ptrs {
            let va = lease
                .broker_va_at(target)
                .map_err(|e| err("ioctl_block_va", e))?;
            staged[field..field + 8].copy_from_slice(&va.to_le_bytes());
        }
        lease
            .write(0, &staged)
            .map_err(|e| err("ioctl_block_write", e))?;
        let res = self
            .client
            .ioctl(BrokerFd(fd.0), request, lease.offset() as u64, len_u32)
            .map_err(|e| err("ioctl", e))?;
        if res.ret >= 0 {
            lease
                .read(0, &mut staged)
                .map_err(|e| err("ioctl_block_read", e))?;
            for &(field, _) in &block.ptrs {
                staged[field..field + 8].copy_from_slice(&block.bytes[field..field + 8]);
            }
            block.bytes = staged;
        }
        Ok(res.ret)
    }
}

fn validate_transient_prot(prot: Prot) -> Result<u32, PassthroughError> {
    if prot.exec() {
        return Err(PassthroughError::InvalidArgument(
            "map_transient forbids PROT_EXEC".into(),
        ));
    }
    let mut linux_prot = 0u32;
    if prot.read() {
        linux_prot |= LINUX_PROT_READ;
    }
    if prot.write() {
        linux_prot |= LINUX_PROT_WRITE;
    }
    if linux_prot == 0 {
        return Err(PassthroughError::InvalidArgument(
            "map_transient requires PROT_READ and/or PROT_WRITE".into(),
        ));
    }
    Ok(linux_prot)
}

fn map_alloc_error(
    op: &'static str,
    err: BrokerError,
    requested: usize,
    arena_capacity: usize,
) -> PassthroughError {
    match err {
        BrokerError::Busy => PassthroughError::ArenaExhausted {
            requested,
            capacity: arena_capacity,
        },
        other => map_broker_error(op, other, arena_capacity),
    }
}

/// An attach refused with `Busy` waits on a pending commit or on fenced ioctls, not on the arena.
fn map_attach_error(err: BrokerError) -> PassthroughError {
    match err {
        BrokerError::Busy => PassthroughError::BrokerErrno {
            op: "attach_active",
            errno: Errno::EBUSY.raw(),
        },
        other => map_broker_error("attach_active", other, 0),
    }
}

fn map_broker_error(op: &'static str, err: BrokerError, arena_capacity: usize) -> PassthroughError {
    match err {
        BrokerError::Os { errno, .. } => PassthroughError::BrokerErrno { op, errno },
        BrokerError::StandbyRestricted => PassthroughError::StandbyRoleViolation(op),
        BrokerError::NotActive => PassthroughError::BrokerNotActive(op),
        BrokerError::InvalidFd(raw) => PassthroughError::UnknownBrokerFd(BrokerFdId(raw)),
        BrokerError::ParamTooLarge { len, max } => PassthroughError::ParamTooLarge {
            len: len as usize,
            max: if max == 0 {
                MAX_IOCTL_PARAM_BYTES
            } else {
                max as usize
            },
        },
        BrokerError::ArenaOutOfBounds {
            len, arena_size, ..
        } => PassthroughError::ParamTooLarge {
            len: usize::try_from(len).unwrap_or(usize::MAX),
            max: usize::try_from(arena_size).unwrap_or(arena_capacity),
        },
        BrokerError::PathNotAllowed(path) => PassthroughError::DeviceNotAssigned(path),
        BrokerError::Busy => PassthroughError::ArenaExhausted {
            requested: 0,
            capacity: arena_capacity,
        },
        BrokerError::Closed => PassthroughError::BrokerErrno {
            op,
            errno: LINUX_EPIPE,
        },
        BrokerError::CommitDrainTimeout => PassthroughError::BrokerErrno {
            op,
            errno: Errno::ETIMEDOUT.raw(),
        },
        other => PassthroughError::InvalidArgument(format!("{op}: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_slot_and_a_drain_timeout_keep_their_reason() {
        assert_eq!(
            map_attach_error(BrokerError::Busy),
            PassthroughError::BrokerErrno {
                op: "attach_active",
                errno: 16,
            }
        );
        assert_eq!(
            map_broker_error("commit_active", BrokerError::CommitDrainTimeout, 0),
            PassthroughError::BrokerErrno {
                op: "commit_active",
                errno: 110,
            }
        );
        assert_eq!(
            map_broker_error("alloc", BrokerError::Busy, 64),
            PassthroughError::ArenaExhausted {
                requested: 0,
                capacity: 64,
            }
        );
    }
}
