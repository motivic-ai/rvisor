use super::*;

#[test]
fn snapshot_gate_refuses_arm_before_locks() {
    let gate = SnapshotGate::new();
    assert_eq!(
        gate.arm_after_locks(false),
        Err(NvidiaError::GateArmedBeforeLocks)
    );
    assert_eq!(gate.state(), GateState::Open);

    gate.arm_after_locks(true).unwrap();
    assert_eq!(gate.state(), GateState::Armed);
    // Checkpoint helper passes cleanly while armed.
    gate.check_or_wait(IoctlCaller::CheckpointHelper, true)
        .unwrap();
    gate.open();
    assert_eq!(gate.state(), GateState::Open);
}

#[test]
fn uvm_mmap_tracking_distinguishes_plain_from_managed() {
    let proxy = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![]),
        vec![],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let fd1 = GuestFd(105);
    let fd2 = GuestFd(106);

    let plain1 = proxy.record_uvm_mapping(fd1, 2 << 20);
    let plain2 = proxy.record_uvm_mapping(fd2, 2 << 20);
    assert!(proxy.check_checkpointable().is_ok());

    let managed = proxy.record_uvm_mapping(fd1, 64 << 20);
    let blockers = proxy.check_checkpointable().unwrap_err();
    assert_eq!(
        blockers,
        vec![NonCheckpointableReason::UvmMappings {
            guest_fd: fd1,
            count: 2,
            bytes: 66 << 20,
        }]
    );
    assert_eq!(
        blockers[0].to_string(),
        format!("UVM descriptor 105 has 2 mappings, {} bytes", 66u64 << 20)
    );

    proxy.remove_uvm_mapping(managed);
    assert!(proxy.check_checkpointable().is_ok());

    proxy.remove_uvm_mapping(plain1);
    proxy.remove_uvm_mapping(plain2);
    assert!(proxy.check_checkpointable().is_ok());

    let half1 = proxy.record_uvm_mapping(fd1, 1 << 20);
    let half2 = proxy.record_uvm_mapping(fd1, 1 << 20);
    assert_eq!(
        proxy.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappings {
            guest_fd: fd1,
            count: 2,
            bytes: 2 << 20,
        }]
    );
    proxy.remove_uvm_mapping(half1);
    assert_eq!(
        proxy.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappings {
            guest_fd: fd1,
            count: 1,
            bytes: 1 << 20,
        }]
    );
    assert_eq!(
        proxy.check_checkpointable().unwrap_err()[0].to_string(),
        format!("UVM descriptor 105 has 1 mapping, {} bytes", 1u64 << 20)
    );
    proxy.remove_uvm_mapping(half2);
    assert!(proxy.check_checkpointable().is_ok());
}

#[test]
fn upgrade_round_trip_preserves_uvm_mapping_checkpointability() {
    use crate::passthrough::BrokerRole;

    let round_trip = |proxy: &NvidiaProxy<MockNvidiaBroker>| {
        let state = proxy.export_upgrade_state().unwrap();
        let wire = state.encode().unwrap();
        let decoded = NvidiaUpgradeState::decode(&wire).unwrap();
        let next = NvidiaProxy::from_upgrade_state(
            MockNvidiaBroker::new(vec![]),
            decoded,
            BrokerRole::Active,
        )
        .unwrap();
        for fd in next.passthrough().open_fds() {
            next.passthrough()
                .broker()
                .open_fds
                .write()
                .unwrap()
                .insert(fd.broker_fd, "/dev/nvidia-uvm".into());
        }
        next
    };

    // 1. Open UVM descriptor with no mapping stays checkpointable across upgrade.
    let p_none = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![]),
        vec![],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let _uvm_none = p_none.open_uvm(0).unwrap();
    assert!(p_none.check_checkpointable().is_ok());
    let p_none_after = round_trip(&p_none);
    assert!(p_none_after.check_checkpointable().is_ok());

    // 2. One plain 2 MiB mapping exports cleanly, refuses on the new proxy until the
    //    UVM descriptor is closed, survives a second upgrade, and allows a fresh UVM fd.
    let p_plain = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![]),
        vec![],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let uvm_plain = p_plain.open_uvm(0).unwrap();
    p_plain.record_uvm_mapping(uvm_plain.guest_fd, 2 << 20);
    assert!(p_plain.check_checkpointable().is_ok());

    let p_plain_after = round_trip(&p_plain);
    assert_eq!(
        p_plain_after.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
            guest_fd: uvm_plain.guest_fd,
        }]
    );
    let p_plain_chained = round_trip(&p_plain_after);
    assert_eq!(
        p_plain_chained.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
            guest_fd: uvm_plain.guest_fd,
        }]
    );
    p_plain_chained.close_fd(uvm_plain.guest_fd).unwrap();
    assert!(p_plain_chained.check_checkpointable().is_ok());
    let fresh_uvm = p_plain_chained.open_uvm(0).unwrap();
    p_plain_chained.record_uvm_mapping(fresh_uvm.guest_fd, 2 << 20);
    assert!(p_plain_chained.check_checkpointable().is_ok());

    // 3. Plain + managed mapping refuses before upgrade and must still refuse after upgrade.
    let p_managed = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![]),
        vec![],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let uvm_managed = p_managed.open_uvm(0).unwrap();
    p_managed.record_uvm_mapping(uvm_managed.guest_fd, 2 << 20);
    p_managed.record_uvm_mapping(uvm_managed.guest_fd, 64 << 20);
    assert!(matches!(
        p_managed.check_checkpointable().unwrap_err().as_slice(),
        [NonCheckpointableReason::UvmMappings {
            count: 2,
            bytes,
            ..
        }] if *bytes == (66 << 20)
    ));

    let p_managed_after = round_trip(&p_managed);
    assert_eq!(
        p_managed_after.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
            guest_fd: uvm_managed.guest_fd,
        }]
    );
    p_managed_after.close_fd(uvm_managed.guest_fd).unwrap();
    assert!(p_managed_after.check_checkpointable().is_ok());

    // 4. Two open UVM descriptors, only one mapped: only the mapped one is marked;
    //    closing the other keeps refusing; closing the marked one clears refusal and
    //    leaves the other tracked exactly.
    let p_two = NvidiaProxy::new(
        MockNvidiaBroker::new(vec![]),
        vec![],
        CapabilityMask::DEFAULT_COMPUTE,
    );
    let uvm_mapped = p_two.open_uvm(0).unwrap();
    let uvm_unmapped = p_two.open_uvm(0).unwrap();
    p_two.record_uvm_mapping(uvm_mapped.guest_fd, 2 << 20);
    assert!(p_two.check_checkpointable().is_ok());

    let p_two_close_other = round_trip(&p_two);
    assert_eq!(
        p_two_close_other.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
            guest_fd: uvm_mapped.guest_fd,
        }]
    );
    p_two_close_other.close_fd(uvm_unmapped.guest_fd).unwrap();
    assert_eq!(
        p_two_close_other.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappingsUntrackedAfterUpgrade {
            guest_fd: uvm_mapped.guest_fd,
        }]
    );
    p_two_close_other.close_fd(uvm_mapped.guest_fd).unwrap();
    assert!(p_two_close_other.check_checkpointable().is_ok());

    let p_two_keep_other = round_trip(&p_two);
    p_two_keep_other.close_fd(uvm_mapped.guest_fd).unwrap();
    assert!(p_two_keep_other.check_checkpointable().is_ok());
    let plain = p_two_keep_other.record_uvm_mapping(uvm_unmapped.guest_fd, 2 << 20);
    assert!(p_two_keep_other.check_checkpointable().is_ok());
    let managed = p_two_keep_other.record_uvm_mapping(uvm_unmapped.guest_fd, 64 << 20);
    assert_eq!(
        p_two_keep_other.check_checkpointable().unwrap_err(),
        vec![NonCheckpointableReason::UvmMappings {
            guest_fd: uvm_unmapped.guest_fd,
            count: 2,
            bytes: 66 << 20,
        }]
    );
    p_two_keep_other.remove_uvm_mapping(managed);
    assert!(p_two_keep_other.check_checkpointable().is_ok());
    p_two_keep_other.remove_uvm_mapping(plain);
    assert!(p_two_keep_other.check_checkpointable().is_ok());
}
