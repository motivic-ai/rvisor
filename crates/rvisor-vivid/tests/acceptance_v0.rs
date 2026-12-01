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

/// A device raises its interrupt through `irqfd` and is notified through `ioeventfd`: a queue
/// notification is handled without the vCPU thread seeing an exit.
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

/// A guest power-off and a guest reset each end the machine loop with a distinct result. On x86-64,
/// where the first machine has no ACPI, power-off is the agent saying so and then resetting.
#[test]
#[ignore = "acceptance: V0 power-off and reset"]
fn guest_power_off_and_reset_are_reported_distinctly() {
    unimplemented!()
}

/// Pause returns once every vCPU has left the guest and every device thread is at a queue
/// boundary; resume continues the guest with nothing lost.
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
