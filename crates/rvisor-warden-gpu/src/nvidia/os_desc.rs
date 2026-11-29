//! `NV_ESC_RM_ALLOC_MEMORY` of `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`.
//!
//! The driver pins the pages of a virtual range of the process issuing the ioctl, which
//! is the broker, and keeps them for the object's life (`RmCreateOsDescriptor` ->
//! `os_lock_user_pages`). As gVisor pins the application's pages (`mm.Pin`) and passes a
//! mirror of them (`frontend.go` `rmAllocOSDescriptor`, `pinOSDescriptor`,
//! `mirrorAppRange`), the guest memory pins the one extent backing the range
//! ([`GuestMemory::pin_backing`]), the broker maps it, and the driver gets that address;
//! the guest's never reaches it. The pin is registered with the proxy's
//! [`PinnedExtentTracker`], so the fork, pause and close rules apply to it. It lives as
//! long as the driver's memory: until the last of the object and its duplicates is freed,
//! directly, with an ancestor, or when the descriptor owning its client closes (gVisor
//! `osDescMem.Release`). A range backed by more than one extent run is refused.

use core::mem::offset_of;
use std::collections::{BTreeMap, BTreeSet};

use rvisor_kernel_core::{ExtentRun, GuestRange, Prot};

use crate::abi::constants as c;
use crate::abi::structs::{NvIoctlNvos02ParametersWithFd, Nvos02Parameters};
use crate::object_tree::{CascadeFreeReport, RmObjectKind};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, GuestMemory, GuestPin, PassthroughFd, StagedIoctl, TransientMapId,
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

/// The OS-descriptor memory the proxy holds for the driver.
#[derive(Default)]
pub(super) struct OsDescriptors {
    pins: BTreeMap<PinId, OsDescPin>,
    /// `(client, object)` of every handle naming a pin: the object and its duplicates.
    owners: BTreeMap<(u32, u32), PinId>,
}

struct OsDescPin {
    mapping: TransientMapId,
    pin: GuestPin,
    owners: BTreeSet<(u32, u32)>,
}

/// A released pin: what is left to undo outside the lock.
struct Released {
    id: PinId,
    mapping: TransientMapId,
    _pin: GuestPin,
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
        let pin = mem.pin_backing(start, len, !read_only)?;
        let extent = pin.extent;
        if extent.len != len {
            return Err(invalid(format!(
                "OS descriptor: backing of {len} B at 0x{start:x} is {} B",
                extent.len
            )));
        }
        // The driver frees the object, and unpins, when the descriptor owning the client
        // closes (`rmclientValidate` lets other descriptors of the process use it).
        let owner = self.client_fd(q.h_root.0).unwrap_or(fd.broker_fd);
        let key = (q.h_root.0, q.h_object_new.0);
        let id = self
            .with_pinned_extents_mut(|t| {
                t.pin_range(
                    owner,
                    pin.space,
                    GuestRange::new(start, len),
                    extent,
                    Some(key),
                    &mut Exclusive,
                )
            })
            .map_err(|e| invalid(format!("OS descriptor: {e}")))?
            .id;
        let prot = if read_only {
            Prot::READ
        } else {
            Prot::READ.union(Prot::WRITE)
        };
        let mirror = match self.passthrough.map_transient_guarded(extent, prot) {
            Ok(m) => m,
            Err(e) => {
                self.unpin_extent(id);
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
                self.unpin_extent(id);
                if ret < 0 {
                    return Ok(ret);
                }
                ret
            }
            Err(e) => {
                self.unpin_extent(id);
                return Err(e);
            }
        };
        let out = &mut staged.primary;
        if u32::from_le_bytes(out[STATUS..STATUS + 4].try_into().unwrap()) == 0 {
            let kind = RmObjectKind::HostPinnedMemory { pin_id: id };
            self.track_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, kind)?;
            let mut d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            d.owners.insert(key, id);
            d.pins.insert(
                id,
                OsDescPin {
                    mapping: mapping.id,
                    pin,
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
                if let Some(p) = last.then(|| d.pins.remove(&id)).flatten() {
                    out.push(Released {
                        id,
                        mapping: p.mapping,
                        _pin: p.pin,
                    });
                }
            }
            out
        };
        for r in released {
            self.unpin_extent(r.id);
            let _ = self.passthrough.broker().unmap_transient(r.mapping);
        }
    }

    /// Pins left on `owner` once the clients it owned are freed.
    pub(super) fn release_pins_of(&self, owner: BrokerFdId) {
        let ids: Vec<PinId> = self
            .with_pinned_extents_mut(|t| t.unpin_all_for_fd(owner).iter().map(|p| p.id).collect());
        let released: Vec<OsDescPin> = {
            let mut d = self.os_desc.lock().unwrap_or_else(|e| e.into_inner());
            let gone: Vec<OsDescPin> = ids.iter().filter_map(|id| d.pins.remove(id)).collect();
            d.owners.retain(|_, id| !ids.contains(id));
            gone
        };
        for p in released {
            let _ = self.passthrough.broker().unmap_transient(p.mapping);
        }
    }

    fn unpin_extent(&self, id: PinId) {
        let _ = self.with_pinned_extents_mut(|t| t.unpin(id));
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
