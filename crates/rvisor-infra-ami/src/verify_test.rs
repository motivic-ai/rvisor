use super::*;
use rvisor_protocol::{GpuClass, GpuSlotClass, HostArch};

fn base_probe(gpu_count: u16, gpu_classes: Vec<GpuSlotClass>) -> HostProbe {
    HostProbe {
        arch: HostArch::X86_64,
        cpu_feature_fingerprint: [0u8; 32],
        total_memory_mib: 65_536,
        total_cpu_millis: 16_000,
        has_kvm: true,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count,
        kernel_major: 6,
        kernel_minor: 8,
        page_size_bytes: 4096,
        user_va_bits: 47,
        warden_build_digest: [0u8; 32],
        gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
        gpu_classes,
        vivid_machine_view_digest: [0; 32],
        vivid_cpu_tags: Vec::new(),
    }
}

fn h100_slot(count: u16, mig_profile: &str) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x2330,
            memory_mib: if mig_profile.is_empty() {
                81_920
            } else {
                10_240
            },
            driver_version: "580.105.08".into(),
            mig_profile: mig_profile.into(),
        },
        model: "NVIDIA H100 80GB HBM3".into(),
        count,
    }
}

fn l4_slot(count: u16) -> GpuSlotClass {
    GpuSlotClass {
        class: GpuClass {
            pci_vendor_id: 0x10de,
            pci_device_id: 0x27b8,
            memory_mib: 23_034,
            driver_version: "580.105.08".into(),
            mig_profile: String::new(),
        },
        model: "NVIDIA L4".into(),
        count,
    }
}

#[test]
fn host_probe_gpu_classes_verify_against_builtin_machine_registry() {
    let registry = MachineRegistry::builtin();

    // Find the builtin H100 (8x nvidia-h100) and CPU entries.
    let h100_entry = registry
        .entries()
        .find(|e| e.profile.gpu_kind.as_deref() == Some("nvidia-h100"))
        .expect("builtin H100 class");
    let cpu_entry = registry
        .entries()
        .find(|e| e.profile.gpu_count == 0)
        .expect("builtin CPU class");

    // 1. Whole-card H100 matches builtin H100 class.
    let h100_probe = base_probe(
        h100_entry.profile.gpu_count,
        vec![h100_slot(h100_entry.profile.gpu_count, "")],
    );
    registry
        .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &h100_probe)
        .expect("whole-card H100 should verify");

    // 2. H100 partitioned into whole-card + MIG slices still maps to nvidia-h100 with physical count.
    let mig_probe = base_probe(
        h100_entry.profile.gpu_count,
        vec![h100_slot(7, "1g.10gb"), h100_slot(7, "")],
    );
    registry
        .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &mig_probe)
        .expect("H100 with MIG slices should verify against H100 machine class");

    // 3. Apply probe GPU classes into HostHardwareFacts and run combined verify_hello_facts_with_probe.
    let mut facts = HostHardwareFacts {
        machine_type: h100_entry.profile.machine_type.clone(),
        arch: h100_entry.profile.arch.clone(),
        observed_vcpus: h100_entry.profile.cpu_millis / 1000,
        observed_ram_mib: h100_entry.profile.ram_mib,
        observed_disk_mib: h100_entry.profile.disk_mib,
        observed_cpu_caps_mask: h100_entry.cpu_caps_mask,
        observed_numa_nodes: h100_entry.profile.numa_nodes,
        observed_gpu_kind: None,
        observed_gpu_count: 0,
        binary_version: BinaryVersion::new(1).unwrap(),
    };
    facts.apply_host_probe_gpu_classes(&h100_probe).unwrap();
    assert_eq!(facts.observed_gpu_kind.as_deref(), Some("nvidia-h100"));
    assert_eq!(facts.observed_gpu_count, h100_entry.profile.gpu_count);
    registry
        .verify_hello_facts_with_probe(&facts, &h100_probe, &VerifyTolerances::default())
        .expect("combined hello + probe verification succeeds");

    // 4. Model mismatch (L4 probe claiming H100 machine class) is rejected.
    let l4_mismatch_probe = base_probe(
        h100_entry.profile.gpu_count,
        vec![l4_slot(h100_entry.profile.gpu_count)],
    );
    let err = registry
        .verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &l4_mismatch_probe)
        .unwrap_err();
    assert!(matches!(
        err,
        HelloVerifyError::GpuMismatch {
            expected_kind: Some(ref exp),
            observed_kind: Some(ref obs),
            ..
        } if exp == "nvidia-h100" && obs == "nvidia-l4"
    ));

    // 5. Heterogeneous GPUs on one host are rejected.
    let hetero_probe = base_probe(
        h100_entry.profile.gpu_count,
        vec![h100_slot(4, ""), l4_slot(4)],
    );
    assert!(matches!(
        registry.verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &hetero_probe),
        Err(HelloVerifyError::GpuMismatch { .. })
    ));

    // 6. Empty gpu_classes: matches CPU machine class (0 GPUs) and legacy count-only check,
    //    and rejects count mismatch.
    let cpu_probe = base_probe(0, Vec::new());
    registry
        .verify_host_probe_gpu_classes(&cpu_entry.profile.machine_type, &cpu_probe)
        .expect("CPU probe matches CPU machine class");
    assert!(matches!(
        registry.verify_host_probe_gpu_classes(&h100_entry.profile.machine_type, &cpu_probe),
        Err(HelloVerifyError::GpuMismatch {
            expected_count,
            observed_count: 0,
            ..
        }) if expected_count == h100_entry.profile.gpu_count
    ));
}
