//! `NV_ESC_RM_ALLOC_MEMORY` of `NV01_MEMORY_SYSTEM_OS_DESCRIPTOR`.
//!
//! The driver pins the pages of a virtual range of the process issuing the ioctl, which
//! is the broker. As gVisor mirrors the application's pages into the sentry and passes
//! the mirror's address (`frontend.go` `rmAllocOSDescriptor`, `pinOSDescriptor`,
//! `mirrorAppRange`), the broker maps the region extent backing the guest range and the
//! driver gets that address; the guest's never reaches it. The mapping lives as long as
//! the object: `RM_FREE` of it or of an ancestor, or close of the issuing descriptor,
//! unmaps it. A range backed by more than one extent run is refused.

use core::mem::offset_of;

use rvisor_kernel_core::Prot;

use crate::abi::constants as c;
use crate::abi::structs::{NvIoctlNvos02ParametersWithFd, Nvos02Parameters};
use crate::object_tree::{CascadeFreeReport, RmObjectKind};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, GuestMemory, PassthroughFd, StagedIoctl, TransientMapId,
};
use crate::pinned::{PINNED_PAGE_SIZE, PinId};

use super::NvidiaProxy;
use super::staged::{Result, abi_err, invalid};

const PARAMS: usize = offset_of!(NvIoctlNvos02ParametersWithFd, params);
const STATUS: usize = PARAMS + offset_of!(Nvos02Parameters, status);
const P_MEMORY: usize = PARAMS + offset_of!(Nvos02Parameters, p_memory);
const FD: usize = offset_of!(NvIoctlNvos02ParametersWithFd, fd);

/// The broker mapping behind one OS-descriptor object.
#[derive(Copy, Clone, Debug)]
pub(super) struct OsDescPin {
    mapping: TransientMapId,
    owner: BrokerFdId,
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
        let extent = mem.backing(start, len, !read_only)?;
        if extent.len != len {
            return Err(invalid(format!(
                "OS descriptor: backing of {len} B at 0x{start:x} is {} B",
                extent.len
            )));
        }
        let prot = if read_only {
            Prot::READ
        } else {
            Prot::READ.union(Prot::WRITE)
        };
        let mirror = self.passthrough.map_transient_guarded(extent, prot)?;
        let mapping = mirror.mapping();

        primary[P_MEMORY..P_MEMORY + 8].copy_from_slice(&mapping.broker_va.to_le_bytes());
        // The class does not use `fd`; no guest number reaches the driver.
        primary[FD..FD + 4].copy_from_slice(&(-1i32).to_le_bytes());
        let mut staged = StagedIoctl {
            primary,
            nested: None,
            fd_patch: None,
        };
        let ret = self.passthrough.dispatch_staged(fd, request, &mut staged)?;
        if ret < 0 {
            return Ok(ret);
        }
        let out = &mut staged.primary;
        if u32::from_le_bytes(out[STATUS..STATUS + 4].try_into().unwrap()) == 0 {
            let pin = PinId(
                self.next_pin
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            );
            let kind = RmObjectKind::HostPinnedMemory { pin_id: pin };
            self.track_object(q.h_root.0, q.h_object_parent.0, q.h_object_new.0, kind)?;
            let key = (q.h_root.0, q.h_object_new.0);
            let pins = &mut self.os_desc_pins.lock().unwrap_or_else(|e| e.into_inner());
            pins.insert(
                key,
                OsDescPin {
                    mapping: mapping.id,
                    owner: fd.broker_fd,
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

    /// Unmaps the broker mappings of the OS-descriptor objects a free took.
    pub(super) fn release_os_descriptors(&self, report: &CascadeFreeReport) {
        let mut pins = self.os_desc_pins.lock().unwrap_or_else(|e| e.into_inner());
        for (client, object) in &report.freed_objects {
            if let Some(pin) = pins.remove(&(client.0, object.0)) {
                let _ = self.passthrough.broker().unmap_transient(pin.mapping);
            }
        }
    }

    /// Unmaps the broker mappings of the OS-descriptor objects allocated through `owner`,
    /// which the driver released when the descriptor closed.
    pub(super) fn release_os_descriptors_of(&self, owner: BrokerFdId) {
        let mut pins = self.os_desc_pins.lock().unwrap_or_else(|e| e.into_inner());
        pins.retain(|_, pin| {
            let keep = pin.owner != owner;
            if !keep {
                let _ = self.passthrough.broker().unmap_transient(pin.mapping);
            }
            keep
        });
    }

    /// Broker mappings that OS-descriptor objects hold.
    pub fn os_descriptor_mappings(&self) -> usize {
        self.os_desc_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}
