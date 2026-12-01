//! Acceptance tests for package V0: the first Vivid machine.
//!
//! Library acceptance tests: each name is a required behaviour, the body is yours to write against
//! the API you design. Tests that need `/dev/kvm` or the guest fixture skip with a printed reason
//! when it is absent. See `AGENTS.md` in this crate.

#![forbid(unsafe_code)]

/// A driver that follows the virtio-mmio register protocol reaches `DRIVER_OK` with the features
/// and queue addresses it negotiated, and a device reset returns every register to its initial value.
#[test]
#[ignore = "acceptance: V0 virtio-mmio transport"]
fn virtio_mmio_transport_negotiates_features_and_queues_and_resets() {
    unimplemented!()
}

/// Descriptor chains that loop, exceed the queue size, point outside guest RAM or overflow an
/// address are refused with an error. The monitor never panics and never touches memory outside
/// the guest's RAM, whatever the guest writes to a queue or a register.
#[test]
#[ignore = "acceptance: V0 virtqueue hostile guest"]
fn virtqueue_refuses_malformed_descriptor_chains_without_panicking() {
    unimplemented!()
}

/// A second thread rewrites descriptors, ring indices and request headers while a device processes
/// them. Each request is handled as one consistent copy taken once: the device never acts on a
/// length, address or type that it did not validate.
#[test]
#[ignore = "acceptance: V0 virtqueue double fetch"]
fn concurrent_guest_mutation_cannot_change_a_request_after_validation() {
    unimplemented!()
}

/// Register accesses of the wrong width or to unassigned offsets, a queue selected past the last,
/// a queue size that is zero, too large or not a power of two, ring addresses that are unaligned
/// or outside guest RAM, `DRIVER_OK` before `FEATURES_OK`, and writes after the device has failed
/// are each ignored or put the device in its failed state. None panics, and none enables a queue.
#[test]
#[ignore = "acceptance: V0 virtio-mmio hostile driver"]
fn out_of_order_and_malformed_transport_writes_fail_closed() {
    unimplemented!()
}

/// A guest that floods console output faster than the host reads it, or submits the largest
/// descriptor chains the queue allows, does not grow the monitor's memory past a bound fixed when
/// the device was configured.
#[test]
#[ignore = "acceptance: V0 bounded monitor memory"]
fn guest_cannot_grow_monitor_memory_without_bound() {
    unimplemented!()
}

/// Bytes the guest writes to the console reach the host side in order, and bytes the host writes
/// reach the guest, on each of two console devices independently.
#[test]
#[ignore = "acceptance: V0 virtio console"]
fn console_carries_bytes_both_ways_on_two_independent_devices() {
    unimplemented!()
}

/// Reads, writes and flushes against a backing file return the file's bytes and persist the
/// guest's, including a request that spans several descriptors.
#[test]
#[ignore = "acceptance: V0 virtio block"]
fn block_device_reads_writes_and_flushes_a_backing_file() {
    unimplemented!()
}

/// A request past the end of the disk, or a write to a read-only disk, completes with an error
/// status and changes nothing.
#[test]
#[ignore = "acceptance: V0 virtio block bounds"]
fn block_device_refuses_requests_outside_the_disk_or_against_read_only() {
    unimplemented!()
}

/// With a running vCPU (this one needs `/dev/kvm`): a guest write to a queue's notify register
/// is handled by the device and answered with an interrupt the guest observes, while the thread
/// that runs the vCPU sees no exit for either.
#[test]
#[ignore = "acceptance: V0 notification without exits"]
fn queue_notifications_and_interrupts_bypass_the_vcpu_thread() {
    unimplemented!()
}

/// The pinned guest kernel boots from an uncompressed image to user space on the virtio console,
/// with the root filesystem on the virtio block device.
#[test]
#[ignore = "acceptance: V0 Linux direct boot"]
fn linux_boots_to_user_space_with_its_root_on_virtio_block() {
    unimplemented!()
}

/// With more than one vCPU configured, the guest reports every processor online.
#[test]
#[ignore = "acceptance: V0 multiprocessor guest"]
fn every_configured_vcpu_comes_online_in_the_guest() {
    unimplemented!()
}

/// A command sent over the agent channel runs in the guest; its output and exit status come back.
#[test]
#[ignore = "acceptance: V0 guest exec"]
fn exec_through_the_agent_channel_returns_output_and_exit_status() {
    unimplemented!()
}

/// A guest reset ends the machine loop with a result that says so. So does a guest power-off, with a
/// different result, on a machine that has a way for the guest to ask for one.
#[test]
#[ignore = "acceptance: V0 power-off and reset"]
fn guest_reset_and_power_off_are_reported_distinctly() {
    unimplemented!()
}

/// A guest that faults beyond recovery (a triple fault on x86-64) ends the machine loop with an
/// error. So does a kernel image whose segments fall outside guest RAM, overlap each other or the
/// boot data, or overflow an address: it is refused before any vCPU runs. Neither panics or hangs.
#[test]
#[ignore = "acceptance: V0 fatal guest exit and malformed image"]
fn fatal_guest_exit_and_malformed_kernel_image_end_with_an_error() {
    unimplemented!()
}

/// After pause returns, the guest makes no progress and no device writes guest RAM: a counter the
/// guest increments and the contents of an in-flight request's buffers stay unchanged for as long
/// as the machine is paused, and the machine can be saved. Resume continues the guest with nothing
/// lost: every request that was in flight completes exactly once.
#[test]
#[ignore = "acceptance: V0 pause and resume"]
fn pause_stops_every_vcpu_and_device_and_resume_continues() {
    unimplemented!()
}

/// A process in the guest holding a value in memory and a file open at an offset continues after
/// the machine is saved, destroyed, rebuilt from the stored configuration and restored.
#[test]
#[ignore = "acceptance: V0 snapshot and restore"]
fn snapshot_and_restore_keep_guest_memory_and_an_open_file_offset() {
    unimplemented!()
}

/// Restoring saved state into a machine built from a different configuration is refused before
/// any guest state is set.
#[test]
#[ignore = "acceptance: V0 restore configuration check"]
fn restore_into_a_differently_configured_machine_is_refused() {
    unimplemented!()
}

/// Restore into a machine whose vCPUs have already run is refused. Saved state that is truncated
/// at any point, carries an unknown version, or has had any single byte of its device state changed
/// is either refused or restores a machine that still upholds every bound in this file; it never
/// panics.
#[test]
#[ignore = "acceptance: V0 restore refuses used machines and corrupt state"]
fn restore_refuses_a_machine_that_has_run_and_survives_corrupt_state() {
    unimplemented!()
}
