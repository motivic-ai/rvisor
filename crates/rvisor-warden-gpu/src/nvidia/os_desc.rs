//! `NV_ESC_RM_ALLOC_MEMORY` of `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`.
//!
//! The driver pins the pages of a virtual range of the process issuing the ioctl, which
//! is the broker, and keeps them for the object's life (`RmCreateOsDescriptor` ->
//! `os_lock_user_pages`). As gVisor pins the application's pages (`mm.Pin`) and passes a
//! mirror of them (`frontend.go` `rmAllocOSDescriptor`, `pinOSDescriptor`,
//! `mirrorAppRange`), the guest memory pins the one or more extent runs backing the
//! range ([`GuestMemory::pin_backing_runs`]), the broker maps them contiguously into a
//! single virtual address range (`MapTransient` for one run, `MapTransientScatter` for
//! multiple runs), and the driver gets that address; the guest's never reaches it. Every
//! pinned extent run is registered with the proxy's [`PinnedExtentTracker`], so the fork,
//! pause and close rules apply to all of them. They live as long as the driver's memory:
//! until the last of the object and its duplicates is freed, directly, with an ancestor,
//! or when the descriptor owning its client closes (gVisor `osDescMem.Release`).

use core::mem::offset_of;
use std::collections::{BTreeMap, BTreeSet};

use rvisor_kernel_core::{ExtentRun, GuestRange, Prot};

use crate::abi::constants as c;
use crate::abi::structs::{NvIoctlNvos02ParametersWithFd, Nvos02Parameters};
use crate::object_tree::{CascadeFreeReport, RmObjectKind};
use crate::passthrough::{
    BrokerTransport, GuestMemory, GuestPin, PassthroughFd, StagedIoctl, TransientMapId,
};
use crate::pinned::{
    AddressSpaceId, ExtentMemoryOps, PINNED_PAGE_SIZE, PinId, PinnedError, PinnedExtentTracker,
};

use super::NvidiaProxy;
use super::staged::{Result, abi_err, invalid};

const PARAMS: usize = offset_of!(NvIoctlNvos02ParametersWithFd, params);
const STATUS: usize = PARAMS + offset_of!(Nvos02Parameters, status);
const P_MEMORY: usize = PARAMS + offset_of!(Nvos02Parameters, p_memory);
const FD: usize = offset_of!(NvIoctlNvos02ParametersWithFd, fd);

/// Maximum number of disjoint backing extent runs accepted for a single
/// OS-descriptor allocation (matches `rvisor-warden-gpuio`'s
/// `MAX_TRANSIENT_SCATTER_RUNS`).
const MAX_OS_DESC_RUNS: usize = 256;

/// The OS-descriptor memory the proxy holds for the driver.
#[derive(Default)]
pub(super) struct OsDescriptors {
    pub(super) pins: BTreeMap<PinId, OsDescPin>,
    /// `(client, object)` of every handle naming a pin: the object and its duplicates.
    pub(super) owners: BTreeMap<(u32, u32), PinId>,
}

pub(super) struct OsDescPin {
    pub(super) mapping: TransientMapId,
    pub(super) extra_pin_ids: Vec<PinId>,
    pub(super) pins: Vec<GuestPin>,
    pub(super) owners: BTreeSet<(u32, u32)>,
}

/// A released pin: what is left to undo outside the lock.
struct Released {
    pin_ids: Vec<PinId>,
    mapping: TransientMapId,
    _pins: Vec<GuestPin>,
}

/// [`GuestMemory::pin_backing`] already returned an extent shared with nothing.
struct Exclusive;

impl ExtentMemoryOps for Exclusive {
    fn is_extent_shared(&self, _: ExtentRun) -> bool {
        false
    }
    fn break_sharing(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        _: ExtentRun,
    ) -> core::result::Result<ExtentRun, PinnedError> {
        Err(PinnedError::BackingError(
            "pinned extent is not shared".into(),
        ))
    }
    fn read_extent(&self, _: ExtentRun, _: &mut [u8]) -> core::result::Result<(), PinnedError> {
        Err(PinnedError::BackingError("not the guest memory".into()))
    }
    fn alloc_private_extent_copy(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        _: &[u8],
    ) -> core::result::Result<ExtentRun, PinnedError> {
        Err(PinnedError::BackingError("not the guest memory".into()))
    }
}

impl<B: BrokerTransport> NvidiaProxy<B> {
    pub(super) fn rm_alloc_os_descriptor<M: GuestMemory>(
        &self,
        fd: &PassthroughFd,
        request: u64,
        addr: u64,
        mem: &M,
        mut primary: Vec<u8>,
    ) -> Result<i32> {
        let p = NvIoctlNvos02ParametersWithFd::from_bytes(&primary).map_err(abi_err)?;
        let q = p.params;
        // The driver would pick a handle it does not return, so the pin could not be tracked.
        if q.h_object_new.0 == 0 {
            return self.alloc_memory_status(addr, mem, primary, c::NV_ERR_INVALID_OBJECT_HANDLE);
        }
        if self.require_client(q.h_root.0).is_err() {
            return self.alloc_memory_status(addr, mem, primary, c::NV_ERR_INVALID_CLIENT);
        }
        self.precheck_new_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0)?;
        // The statuses `RmCreateOsDescriptor` gives for these, as gVisor `pinOSDescriptor`.
        let start = q.p_memory.0;
        let pages = q
            .limit
            .checked_add(1)
            .map(|n| n.checked_next_multiple_of(PINNED_PAGE_SIZE));
        let len = match pages {
            _ if !start.is_multiple_of(PINNED_PAGE_SIZE) => Err(c::NV_ERR_NOT_SUPPORTED),
            None => Err(c::NV_ERR_INVALID_LIMIT),
            Some(Some(n)) if start.checked_add(n).is_some() => Ok(n),
            Some(_) => Err(c::NV_ERR_INVALID_ADDRESS),
        };
        let len = match len {
            Ok(n) => n,
            Err(status) => return self.alloc_memory_status(addr, mem, primary, status),
        };
        let read_only = (q.flags >> c::NVOS02_FLAGS_ALLOC_USER_READ_ONLY_SHIFT)
            & c::NVOS02_FLAGS_ALLOC_USER_READ_ONLY_MASK
            == c::NVOS02_FLAGS_ALLOC_USER_READ_ONLY_YES;
        let pins = mem.pin_backing_runs(start, len, !read_only)?;
        if pins.is_empty() || pins.len() > MAX_OS_DESC_RUNS {
            return Err(invalid(format!(
                "OS descriptor: backing run count {} must be in 1..={MAX_OS_DESC_RUNS}",
                pins.len()
            )));
        }
        let space = pins[0].space;
        let mut total_extent_len = 0u64;
        let mut extents = Vec::with_capacity(pins.len());
        for pin in &pins {
            if pin.space != space {
                return Err(invalid(
                    "OS descriptor: backing runs span multiple address spaces".into(),
                ));
            }
            if pin.extent.len == 0
                || !pin.extent.len.is_multiple_of(PINNED_PAGE_SIZE)
                || !pin.extent.offset.is_multiple_of(PINNED_PAGE_SIZE)
            {
                return Err(invalid(format!(
                    "OS descriptor: backing run offset {:#x} len {} is not non-zero and page-aligned",
                    pin.extent.offset, pin.extent.len
                )));
            }
            total_extent_len = total_extent_len
                .checked_add(pin.extent.len)
                .ok_or_else(|| {
                    invalid("OS descriptor: backing extent total length overflow".into())
                })?;
            extents.push(pin.extent);
        }
        if total_extent_len != len {
            return Err(invalid(format!(
                "OS descriptor: backing of {len} B at 0x{start:x} is {total_extent_len} B"
            )));
        }
        // The driver frees the object when the descriptor owning the client closes
        // (`rmclientValidate` lets other descriptors of the process use it). A duplicate
        // under another descriptor's client can outlive that, so release follows the
        // handles, never the tracker's `owner_fd`.
        let owner = self.client_fd(q.h_root.0).unwrap_or(fd.broker_fd);
        let key = (q.h_root.0, q.h_object_new.0);
        let pin_ids = self
            .with_pinned_extents_mut(|t| {
                let mut ids = Vec::with_capacity(pins.len());
                let mut cur_addr = start;
                for pin in &pins {
                    match t.pin_range(
                        owner,
                        pin.space,
                        GuestRange::new(cur_addr, pin.extent.len),
                        pin.extent,
                        Some(key),
                        &mut Exclusive,
                    ) {
                        Ok(rec) => {
                            ids.push(rec.id);
                            cur_addr += pin.extent.len;
                        }
                        Err(e) => {
                            for id in ids {
                                let _ = t.unpin(id);
                            }
                            return Err(e);
                        }
                    }
                }
                Ok(ids)
            })
            .map_err(|e| invalid(format!("OS descriptor: {e}")))?;
        let primary_id = pin_ids[0];
        let prot = if read_only {
            Prot::READ
        } else {
            Prot::READ.union(Prot::WRITE)
        };
        let mirror = match self.passthrough.map_transient_runs_guarded(&extents, prot) {
            Ok(m) => m,
            Err(e) => {
                self.unpin_extents(&pin_ids);
                return Err(e);
            }
        };
        let mapping = mirror.mapping();

        primary[P_MEMORY..P_MEMORY + 8].copy_from_slice(&mapping.broker_va.to_le_bytes());
        // The class does not use `fd`; no guest number reaches the driver.
        primary[FD..FD + 4].copy_from_slice(&(-1i32).to_le_bytes());
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: None,
        };
        let ok = self
            .passthrough
            .dispatch_staged(fd, request, &mut staged)
            .map(|ret| {
                let status = &staged.primary[STATUS..STATUS + 4];
                (
                    ret,
                    ret >= 0 && u32::from_le_bytes(status.try_into().unwrap()) == 0,
                )
            });
        let ret = match ok {
            Ok((ret, true)) => ret,
            Ok((ret, false)) => {
                self.unpin_extents(&pin_ids);
                if ret < 0 {
                    return Ok(ret);
                }
                ret
            }
            Err(e) => {
                self.unpin_extents(&pin_ids);
                return Err(e);
            }
        };
        let out = &mut staged.primary;
        if u32::from_le_bytes(out[STATUS..STATUS + 4].try_into().unwrap()) == 0 {
            let kind = RmObjectKind::HostPinnedMemory { pin_id: primary_id };
            if let Err(e) =
                self.track_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, kind)
            {
                self.free_untracked(fd, q.h_root.0, q.h_object_new.0);
                self.unpin_extents(&pin_ids);
                return Err(e);
            }
            let extra_pin_ids = pin_ids[1..].to_vec();
            let mut d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            d.owners.insert(key, primary_id);
            d.pins.insert(
                primary_id,
                OsDescPin {
                    mapping: mapping.id,
                    extra_pin_ids,
                    pins,
                    owners: BTreeSet::from([key]),
                },
            );
            // The object owns the mapping now.
            core::mem::forget(mirror);
        }
        out[P_MEMORY..P_MEMORY + 8].copy_from_slice(&start.to_le_bytes());
        out[FD..FD + 4].copy_from_slice(&p.fd.to_le_bytes());
        mem.write_bytes(addr, out)?;
        Ok(ret)
    }

    /// Answers `NV_ESC_RM_ALLOC_MEMORY` with `status` and return 0, without the driver.
    fn alloc_memory_status<M: GuestMemory>(
        &self,
        addr: u64,
        mem: &M,
        mut primary: Vec<u8>,
        status: u32,
    ) -> Result<i32> {
        primary[STATUS..STATUS + 4].copy_from_slice(&status.to_le_bytes());
        mem.write_bytes(addr, &primary)?;
        Ok(0)
    }

    /// A duplicate of an OS-descriptor object keeps the driver's memory, and the pin,
    /// until it is freed too.
    pub(super) fn add_os_descriptor_owner(&self, pin: PinId, client: u32, object: u32) {
        let mut d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = d.pins.get_mut(&pin) {
            p.owners.insert((client, object));
            d.owners.insert((client, object), pin);
        }
    }

    /// Releases the pins whose last handle a free took: unpin, unmap, release the guest
    /// memory, after the driver has freed them.
    pub(super) fn release_os_descriptors(&self, report: &CascadeFreeReport) {
        let released: Vec<Released> = {
            let mut d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for (client, object) in &report.freed_objects {
                let key = (client.0, object.0);
                let Some(id) = d.owners.remove(&key) else {
                    continue;
                };
                let last = d.pins.get_mut(&id).is_some_and(|p| {
                    p.owners.remove(&key);
                    p.owners.is_empty()
                });
                if let Some(mut p) = last.then(|| d.pins.remove(&id)).flatten() {
                    let mut pin_ids = Vec::with_capacity(1 + p.extra_pin_ids.len());
                    pin_ids.push(id);
                    pin_ids.append(&mut p.extra_pin_ids);
                    out.push(Released {
                        pin_ids,
                        mapping: p.mapping,
                        _pins: p.pins,
                    });
                }
            }
            out
        };
        for r in released {
            self.unpin_extents(&r.pin_ids);
            let _ = self.passthrough.broker().unmap_transient(r.mapping);
        }
    }

    fn unpin_extents(&self, ids: &[PinId]) {
        self.with_pinned_extents_mut(|t| {
            for &id in ids {
                let _ = t.unpin(id);
            }
        });
    }

    /// Broker mappings that OS-descriptor objects hold.
    pub fn os_descriptor_mappings(&self) -> usize {
        self.os_desc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pins
            .len()
    }

    /// The guest extents drivers hold pinned, for fork and snapshot.
    pub fn with_pinned_extents<R>(&self, f: impl FnOnce(&PinnedExtentTracker) -> R) -> R {
        f(&self.pinned.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn with_pinned_extents_mut<R>(&self, f: impl FnOnce(&mut PinnedExtentTracker) -> R) -> R {
        f(&mut self.pinned.lock().unwrap_or_else(|e| e.into_inner()))
    }
}
