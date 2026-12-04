use super::*;

#[test]
fn parse_gpu_uuid_accepts_lowercase_and_uppercase() {
    let expected = GpuUuid([
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ]);
    assert_eq!(
        parse_gpu_uuid("GPU-01234567-89ab-cdef-fedc-ba9876543210"),
        Some(expected)
    );
    assert_eq!(
        parse_gpu_uuid("GPU-01234567-89AB-CDEF-FEDC-BA9876543210"),
        Some(expected)
    );
}

#[test]
fn parse_gpu_uuid_rejects_malformed_inputs() {
    // Missing prefix
    assert_eq!(parse_gpu_uuid("01234567-89ab-cdef-fedc-ba9876543210"), None);
    assert_eq!(
        parse_gpu_uuid("gpu-01234567-89ab-cdef-fedc-ba9876543210"),
        None
    );
    // Misplaced hyphens (still 32 hex chars, wrong 8-4-4-4-12 layout)
    assert_eq!(
        parse_gpu_uuid("GPU-0123456-789ab-cdef-fedc-ba9876543210"),
        None
    );
    assert_eq!(
        parse_gpu_uuid("GPU-0123456789ab-cdef-fedc-ba9876543210"),
        None
    );
    assert_eq!(parse_gpu_uuid("GPU-0123456789abcdeffedcba9876543210"), None);
    // Non-hex characters
    assert_eq!(
        parse_gpu_uuid("GPU-0123456g-89ab-cdef-fedc-ba9876543210"),
        None
    );
    assert_eq!(
        parse_gpu_uuid("GPU-01234567-89ab-cdef-fedc-ba987654321-"),
        None
    );
    // Wrong length (too short / too long)
    assert_eq!(
        parse_gpu_uuid("GPU-01234567-89ab-cdef-fedc-ba987654321"),
        None
    );
    assert_eq!(
        parse_gpu_uuid("GPU-01234567-89ab-cdef-fedc-ba98765432100"),
        None
    );
    assert_eq!(parse_gpu_uuid("GPU-"), None);
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    fn inventory() -> (NvidiaHost, QueriedNvidiaGpu) {
        let uuid = GpuUuid([7; 16]);
        let query = QueriedNvidiaGpu {
            minor_number: 3,
            gpu_id: 0x300,
            pci_domain: 0,
            pci_bus: 3,
            pci_slot: 0,
            pci_function: 0,
            vram_bytes: None,
            uuid_ascii: Some(uuid.to_string()),
            uuid_binary: Some(uuid.0),
            mig_mode: None,
            nvlink_active_links: 0,
            fabric_probe: None,
        };
        let device = DeviceNode {
            path: "dev/nvidia3".into(),
            major: NVIDIA_MAJOR,
            minor: 3,
            present: true,
        };
        let gpu = NvidiaGpu {
            bus_location: query.bus_location(),
            model: "test".into(),
            uuid: Some(uuid),
            pci_vendor_id: None,
            pci_device_id: None,
            pci_subsystem_vendor_id: None,
            pci_subsystem_device_id: None,
            vram_bytes: None,
            rm_gpu_id: None,
            numa_node: None,
            local_cpulist: None,
            pci_root_complex: None,
            pci_switch_path: Vec::new(),
            nvlink_active_links: 0,
            fabric_probe: None,
            excluded: false,
            device,
            caps: Vec::new(),
            mig_slots: Vec::new(),
        };
        let host = NvidiaHost {
            driver_details: BTreeMap::new(),
            driver_version: "615.71.09".into(),
            gpus: vec![gpu],
            gpu_errors: Vec::new(),
            control: DeviceNode {
                path: "dev/nvidiactl".into(),
                major: NVIDIA_MAJOR,
                minor: NVIDIA_CTL_MINOR,
                present: true,
            },
            uvm: None,
            uvm_tools: None,
            caps: Vec::new(),
            p2p_pairs: Vec::new(),
        };
        (host, query)
    }

    #[test]
    fn whole_card_slots_follow_driver_mig_mode() {
        let (mut host, mut query) = inventory();
        let whole = GpuSlotKey::whole_gpu(3, GpuUuid([7; 16]));
        assert_eq!(host.assignable_slots(), [whole]);
        for (mode, allowed) in [
            (Some(MigMode::Enabled), false),
            (Some(MigMode::EnablePending), false),
            (Some(MigMode::DisablePending), false),
            (Some(MigMode::Disabled), true),
            (Some(MigMode::Unsupported), true),
            (Some(MigMode::Unknown(99)), true),
            (None, true),
        ] {
            query.mig_mode = mode;
            assert_eq!(host.record_driver_details(vec![query.clone()]), 1);
            let expected = if allowed { vec![whole] } else { vec![] };
            assert_eq!(host.assignable_slots(), expected, "{mode:?}");
        }
    }

    #[test]
    fn driver_uuid_mismatch_skips_whole_card_and_slices() {
        let (mut host, mut query) = inventory();
        query.uuid_binary = Some([8; 16]);
        host.record_driver_details(vec![query.clone()]);
        assert!(host.assignable_slots().is_empty());

        let cap = host.gpus[0].device.clone();
        host.gpus[0].mig_slots.push(MigSlot {
            gi_id: 1,
            ci_id: 2,
            gi_cap: cap.clone(),
            ci_cap: cap,
        });
        query.uuid_binary = None;
        query.uuid_ascii = Some(GpuUuid([8; 16]).to_string());
        query.mig_mode = Some(MigMode::Enabled);
        host.record_driver_details(vec![query.clone()]);
        assert!(host.assignable_slots().is_empty());

        query.uuid_ascii = Some(GpuUuid([7; 16]).to_string());
        host.record_driver_details(vec![query]);
        assert_eq!(
            host.assignable_slots(),
            [GpuSlotKey::mig_slice(3, GpuUuid([7; 16]), 1, 2)]
        );
    }

    #[test]
    fn a_refresh_replaces_the_driver_table_and_a_pci_conflict_vetoes_the_minor() {
        let (mut host, mut query) = inventory();
        let whole = GpuSlotKey::whole_gpu(3, GpuUuid([7; 16]));
        query.mig_mode = Some(MigMode::Enabled);
        assert_eq!(host.record_driver_details(vec![query.clone()]), 1);
        assert!(host.assignable_slots().is_empty());
        assert_eq!(host.record_driver_details(Vec::new()), 0);
        assert_eq!(host.assignable_slots(), [whole]);

        query.mig_mode = Some(MigMode::Disabled);
        query.pci_bus = 4;
        assert_eq!(host.record_driver_details(vec![query]), 0);
        assert!(host.assignable_slots().is_empty());

        let dir = tempfile::tempdir().expect("tempdir");
        host.control.path = dir.path().join("nvidiactl");
        assert_eq!(host.populate_driver_details().unwrap(), 0);
        assert!(host.assignable_slots().is_empty());
    }
}
