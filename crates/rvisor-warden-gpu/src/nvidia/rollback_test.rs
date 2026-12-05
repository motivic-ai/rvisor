use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{ExtentRun, GuestRange, Prot, RegionId};

use crate::nvidia::os_desc::OsDescPin;
use crate::nvidia::{GpuUuid, HostGpuConfig, NvidiaProxy};
use crate::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use crate::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityMask, GuestPin, PassthroughError, TransientMapId,
    TransientMapping,
};
use crate::pinned::{AddressSpaceId, ExtentMemoryOps, PinnedError};

#[derive(Default)]
struct MockBroker {
    next_fd: Mutex<u32>,
    open_fds: Mutex<Vec<BrokerFdId>>,
    closed_fds: Mutex<Vec<BrokerFdId>>,
    unmapped_transients: Mutex<Vec<TransientMapId>>,
    events: Arc<Mutex<Vec<String>>>,
    fail_close_fd: Mutex<Option<i32>>,
}

impl MockBroker {
    fn open_count(&self) -> usize {
        self.open_fds.lock().unwrap().len()
    }

    fn closed_count(&self) -> usize {
        self.closed_fds.lock().unwrap().len()
    }
}

impl BrokerTransport for MockBroker {
    fn arena_capacity(&self) -> usize {
        64 * 1024
    }

    fn open_device(&self, _host_path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let mut next = self.next_fd.lock().unwrap();
        *next += 1;
        let fd = BrokerFdId(*next);
        self.open_fds.lock().unwrap().push(fd);
        Ok(fd)
    }

    fn close_fd(&self, broker_fd: BrokerFdId) -> Result<(), PassthroughError> {
        if let Some(errno) = *self.fail_close_fd.lock().unwrap() {
            return Err(PassthroughError::BrokerErrno {
                op: "close_fd",
                errno,
            });
        }
        self.open_fds.lock().unwrap().retain(|&f| f != broker_fd);
        self.closed_fds.lock().unwrap().push(broker_fd);
        self.events
            .lock()
            .unwrap()
            .push(format!("close_fd:{}", broker_fd.0));
        Ok(())
    }

    fn ioctl(
        &self,
        _broker_fd: BrokerFdId,
        _request: u64,
        _arena_offset: u64,
        _param_buf: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        Ok(0)
    }

    fn import_fd(&self, external_fd: u32) -> Result<BrokerFdId, PassthroughError> {
        Ok(BrokerFdId(external_fd))
    }

    fn export_fd(&self, fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(fd.0)
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        _prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        Ok(TransientMapping {
            id: TransientMapId(1),
            broker_va: 0x7000_0000,
            len: extent.len,
        })
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.unmapped_transients.lock().unwrap().push(id);
        self.events
            .lock()
            .unwrap()
            .push(format!("unmap_transient:{}", id.0));
        Ok(())
    }

    fn arm_poll(&self, _broker_fd: BrokerFdId, _events: u32) -> Result<(), PassthroughError> {
        Ok(())
    }

    fn take_poll_latch(&self, _broker_fd: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }

    fn arena_base(&self) -> u64 {
        0x6000_0000
    }
}

struct ExclusiveOps;

impl ExtentMemoryOps for ExclusiveOps {
    fn is_extent_shared(&self, _: ExtentRun) -> bool {
        false
    }
    fn break_sharing(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        e: ExtentRun,
    ) -> Result<ExtentRun, PinnedError> {
        Ok(e)
    }
    fn read_extent(&self, _: ExtentRun, _: &mut [u8]) -> Result<(), PinnedError> {
        Ok(())
    }
    fn alloc_private_extent_copy(
        &mut self,
        _: AddressSpaceId,
        _: GuestRange,
        _: &[u8],
    ) -> Result<ExtentRun, PinnedError> {
        Err(PinnedError::BackingError("unused".into()))
    }
}

fn sample_gpu() -> HostGpuConfig {
    HostGpuConfig {
        host_minor: 0,
        host_gpu_id: 0x0000_1300,
        uuid: GpuUuid([0x11; 16]),
        guest_uuid: Some(GpuUuid([0xAA; 16])),
        pci_domain: 0,
        pci_bus: 0x13,
        pci_slot: 0,
        pci_function: 0,
        guest_pci: None,
        pci_vendor_id: 0x10de,
        pci_device_id: 0x2330,
        total_vram_bytes: 80 * 1024 * 1024 * 1024,
        model_name: "NVIDIA H100 80GB HBM3".into(),
        driver_version: "580.95.05".into(),
        mig_slice: None,
    }
}

#[test]
fn fresh_and_control_only_proxy_has_no_active_cuda_context() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );

    assert!(!proxy.has_active_cuda_context());
    assert!(!proxy.active_cuda_context_summary().has_active_context());

    // Opening /dev/nvidiactl without creating RM clients or UVM state is stateless.
    let ctl = proxy.open_ctl(0).unwrap();
    assert!(!proxy.has_active_cuda_context());
    proxy.close_fd(ctl.guest_fd).unwrap();
    assert!(!proxy.has_active_cuda_context());
}

#[test]
fn active_cuda_context_detects_rm_objects_uvm_fds_mappings_and_pins() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );

    // 1. Live RM client + compute context + VRAM.
    proxy.with_object_tree_mut(|t| {
        let c = RmClientHandle(0xC100);
        t.create_client(c).unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(c.0),
            RmObjectHandle(1),
            RmObjectKind::Device {
                virtual_gpu_index: 0,
            },
        )
        .unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(1),
            RmObjectHandle(2),
            RmObjectKind::ComputeContext,
        )
        .unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(1),
            RmObjectHandle(3),
            RmObjectKind::DeviceMemory { bytes: 4096 },
        )
        .unwrap();
    });
    assert!(proxy.has_active_cuda_context());
    let summary = proxy.active_cuda_context_summary();
    assert_eq!(summary.rm_clients, 1);
    assert_eq!(summary.rm_contexts, 1);
    assert_eq!(summary.rm_objects, 3);
    assert_eq!(summary.tracked_gpu_bytes, 4096);
    assert!(summary.to_string().contains("rm_contexts=1"));

    // Freeing the client returns to clean state.
    proxy.free_rm_client(RmClientHandle(0xC100)).unwrap();
    assert!(!proxy.has_active_cuda_context());

    // 2. Open /dev/nvidia-uvm FD alone indicates active CUDA/UVM state.
    let uvm = proxy.open_uvm(0).unwrap();
    assert!(proxy.has_active_cuda_context());
    assert_eq!(proxy.active_cuda_context_summary().open_uvm_fds, 1);

    // 3. Live UVM mapping persists even after closing the UVM FD (Linux mmap semantics).
    let mapping_id = proxy.record_uvm_mapping(uvm.guest_fd, 4096);
    proxy.close_fd(uvm.guest_fd).unwrap();
    assert!(proxy.has_active_cuda_context());
    assert_eq!(proxy.active_cuda_context_summary().open_uvm_fds, 0);
    assert_eq!(proxy.active_cuda_context_summary().uvm_mappings, 1);
    proxy.remove_uvm_mapping(mapping_id);
    assert!(!proxy.has_active_cuda_context());

    // 4. Live pinned extent indicates active DMA state.
    let pin = proxy.with_pinned_extents_mut_inner(|t| {
        t.pin_range(
            BrokerFdId(1),
            AddressSpaceId(1),
            GuestRange::new(0x10000, 4096),
            ExtentRun {
                region: RegionId(1),
                offset: 0,
                len: 4096,
            },
            None,
            &mut ExclusiveOps,
        )
        .unwrap()
    });
    assert!(proxy.has_active_cuda_context());
    assert_eq!(proxy.active_cuda_context_summary().pinned_extents, 1);
    proxy.with_pinned_extents_mut_inner(|t| t.unpin(pin.id).unwrap());
    assert!(!proxy.has_active_cuda_context());
}

#[test]
fn reset_for_in_place_rollback_tears_down_all_state_and_preserves_broker() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );

    let ctl = proxy.open_ctl(0).unwrap();
    let gpu = proxy.open_gpu(0, 0).unwrap();
    let uvm = proxy.open_uvm(0).unwrap();
    assert_eq!(proxy.passthrough().broker().open_count(), 3);

    proxy.with_object_tree_mut(|t| {
        let c = RmClientHandle(0xC200);
        t.create_client(c).unwrap();
        t.alloc_object(
            c,
            RmObjectHandle(c.0),
            RmObjectHandle(10),
            RmObjectKind::ComputeContext,
        )
        .unwrap();
    });
    let _mapping_id = proxy.record_uvm_mapping(uvm.guest_fd, 8192);
    proxy.with_pinned_extents_mut_inner(|t| {
        t.pin_range(
            ctl.broker_fd,
            AddressSpaceId(2),
            GuestRange::new(0x20000, 4096),
            ExtentRun {
                region: RegionId(1),
                offset: 0,
                len: 4096,
            },
            None,
            &mut ExclusiveOps,
        )
        .unwrap();
    });
    assert!(proxy.has_active_cuda_context());
    assert_eq!(proxy.passthrough().open_fds().len(), 3);

    // Arm gate (normal rollback state) and reset.
    proxy.arm_gate_after_locks(true).unwrap();
    let report = proxy.reset_for_in_place_rollback().unwrap();
    assert_eq!(report.closed_fds, 3);
    assert_eq!(report.cleared_rm_objects, 2);
    assert_eq!(report.released_pinned_extents, 1);
    assert_eq!(report.cleared_uvm_mappings, 1);

    // Proxy is completely clean, broker closed all 3 FDs, assigned GPUs intact.
    assert!(!proxy.has_active_cuda_context());
    assert!(proxy.passthrough().open_fds().is_empty());
    assert_eq!(proxy.passthrough().broker().open_count(), 0);
    assert_eq!(proxy.passthrough().broker().closed_count(), 3);
    assert_eq!(proxy.assigned_gpus().len(), 1);
    assert_ne!(ctl.guest_fd, gpu.guest_fd);

    // Reopen gate and prove broker still accepts brand-new CUDA opens cleanly.
    proxy.open_gate();
    let new_ctl = proxy.open_ctl(0).unwrap();
    assert_eq!(proxy.passthrough().broker().open_count(), 1);
    proxy.close_fd(new_ctl.guest_fd).unwrap();
}

#[test]
fn reset_for_in_place_rollback_refuses_when_fenced_or_close_fails() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let _ctl = proxy.open_ctl(0).unwrap();

    // Broker close error fails closed (returns Err, still clears proxy tracking).
    *proxy.passthrough().broker().fail_close_fd.lock().unwrap() = Some(5);
    let err = proxy.reset_for_in_place_rollback().unwrap_err();
    assert!(matches!(
        err,
        PassthroughError::BrokerErrno {
            op: "close_fd",
            errno: 5
        }
    ));
    *proxy.passthrough().broker().fail_close_fd.lock().unwrap() = None;

    // Lease fence rejects rollback reset.
    proxy.trigger_lease_fence();
    assert!(matches!(
        proxy.reset_for_in_place_rollback(),
        Err(PassthroughError::Fenced)
    ));
}

#[test]
fn reset_for_in_place_rollback_preserves_os_desc_pins_when_broker_close_fails() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = proxy.open_ctl(0).unwrap();
    let _gpu = proxy.open_gpu(0, 0).unwrap();
    let events = proxy.passthrough().broker().events.clone();

    let extent = ExtentRun {
        region: RegionId(7),
        offset: 0,
        len: 4096,
    };
    let pin = proxy.with_pinned_extents_mut_inner(|t| {
        t.pin_range(
            ctl.broker_fd,
            AddressSpaceId(1),
            GuestRange::new(0x40000, 4096),
            extent,
            Some((0xC100, 0x10)),
            &mut ExclusiveOps,
        )
        .unwrap()
    });
    let drop_events = events.clone();
    let guest_pin = GuestPin::new(extent, AddressSpaceId(1), move || {
        drop_events.lock().unwrap().push("drop_guest_pin".into());
    });
    {
        let mut d = proxy.os_desc.lock().unwrap();
        d.owners.insert((0xC100, 0x10), pin.id);
        d.pins.insert(
            pin.id,
            OsDescPin {
                mapping: TransientMapId(42),
                extra_pin_ids: Vec::new(),
                pins: vec![guest_pin],
                owners: BTreeSet::from([(0xC100, 0x10)]),
            },
        );
    }

    // If closing a broker FD fails, OS-descriptor mappings and GuestPins MUST NOT be dropped.
    *proxy.passthrough().broker().fail_close_fd.lock().unwrap() = Some(5);
    assert!(matches!(
        proxy.reset_for_in_place_rollback(),
        Err(PassthroughError::BrokerErrno {
            op: "close_fd",
            errno: 5
        })
    ));
    assert_eq!(proxy.os_descriptor_mappings(), 1);
    assert!(
        proxy
            .passthrough()
            .broker()
            .unmapped_transients
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn reset_for_in_place_rollback_closes_broker_fds_before_unmapping_os_desc_and_dropping_pins() {
    let proxy = NvidiaProxy::new(
        MockBroker::default(),
        vec![sample_gpu()],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let ctl = proxy.open_ctl(0).unwrap();
    let gpu = proxy.open_gpu(0, 0).unwrap();
    let events = proxy.passthrough().broker().events.clone();

    let extent = ExtentRun {
        region: RegionId(7),
        offset: 0,
        len: 4096,
    };
    let pin = proxy.with_pinned_extents_mut_inner(|t| {
        t.pin_range(
            ctl.broker_fd,
            AddressSpaceId(1),
            GuestRange::new(0x40000, 4096),
            extent,
            Some((0xC100, 0x10)),
            &mut ExclusiveOps,
        )
        .unwrap()
    });
    let drop_events = events.clone();
    let guest_pin = GuestPin::new(extent, AddressSpaceId(1), move || {
        drop_events.lock().unwrap().push("drop_guest_pin".into());
    });
    {
        let mut d = proxy.os_desc.lock().unwrap();
        d.owners.insert((0xC100, 0x10), pin.id);
        d.pins.insert(
            pin.id,
            OsDescPin {
                mapping: TransientMapId(42),
                extra_pin_ids: Vec::new(),
                pins: vec![guest_pin],
                owners: BTreeSet::from([(0xC100, 0x10)]),
            },
        );
    }

    // ALL broker FDs close strictly BEFORE unmap_transient & GuestPin drop.
    let report = proxy.reset_for_in_place_rollback().unwrap();
    assert_eq!(report.closed_fds, 2);
    assert_eq!(report.released_os_desc_mappings, 1);
    assert_eq!(report.released_pinned_extents, 1);
    assert!(!proxy.has_active_cuda_context());

    let log = events.lock().unwrap().clone();
    assert_eq!(log.len(), 4);
    assert!(log[0].starts_with("close_fd:"));
    assert!(log[1].starts_with("close_fd:"));
    assert_eq!(log[2], "unmap_transient:42");
    assert_eq!(log[3], "drop_guest_pin");
    assert_ne!(ctl.guest_fd, gpu.guest_fd);
}
