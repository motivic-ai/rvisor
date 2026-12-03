#![forbid(unsafe_code)]

//! Comprehensive unit and integration tests for Package C10 (`rvisor-infra-ami`).

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, AmiManifest, AmiManifestError, BinaryVersion,
    BinaryVersionParseError, BootStage, BootStageBudget, BootTrace, CloudProvider,
    HelloVerifyError, HostHardwareFacts, MachineCatalogEntry, MachineProfile, MachineQuery,
    MachineRegistry, NumaGeometry, RegistryError, VerifyTolerances, VersionRolloutWindow,
    VersionSkewError, cpu_caps, resolve_cpu_class,
};

fn sample_facts_for(registry: &MachineRegistry, machine_type: &str) -> HostHardwareFacts {
    let entry = registry.get(machine_type).expect("machine type in builtin");
    HostHardwareFacts {
        machine_type: entry.profile.machine_type.clone(),
        arch: entry.profile.arch.clone(),
        observed_vcpus: entry.profile.vcpus(),
        observed_ram_mib: entry.profile.ram_mib,
        observed_disk_mib: entry.profile.disk_mib,
        observed_cpu_caps_mask: entry.cpu_caps_mask,
        observed_numa_nodes: entry.profile.numa_nodes,
        observed_gpu_kind: entry.profile.gpu_kind.clone(),
        observed_gpu_count: entry.profile.gpu_count,
        binary_version: BinaryVersion(12),
    }
}

fn sample_manifest(registry: &MachineRegistry) -> AmiManifest {
    AmiManifest {
        ami_id: "ami-0123456789abcdef0".to_owned(),
        region: "us-west".to_owned(),
        arch: ARCH_X86_64.to_owned(),
        kernel_version: "6.12.18-rvisor".to_owned(),
        worker_version: BinaryVersion(12),
        warden_version: BinaryVersion(12),
        rootfs_sha256: [0xAB; 32],
        kernel_cmdline: vec![
            "console=ttyS0".to_owned(),
            "quiet".to_owned(),
            "init=/sbin/rvisor-init".to_owned(),
        ],
        sysctl_profile: vec![
            ("net.core.somaxconn".to_owned(), "65535".to_owned()),
            ("vm.max_map_count".to_owned(), "1048576".to_owned()),
        ],
        registry_digest: registry.registry_digest(),
        host_features: Default::default(),
    }
}

// ---------------------------------------------------------------------------
// 1. BinaryVersion & VersionRolloutWindow
// ---------------------------------------------------------------------------

#[test]
fn binary_version_parse_and_display() {
    assert_eq!(BinaryVersion(1).to_string(), "v1");
    assert_eq!(BinaryVersion(42).to_string(), "v42");

    assert_eq!("v1".parse::<BinaryVersion>(), Ok(BinaryVersion(1)));
    assert_eq!("v42".parse::<BinaryVersion>(), Ok(BinaryVersion(42)));
    assert_eq!(
        BinaryVersion::parse_tag("v18446744073709551615"),
        Ok(BinaryVersion(u64::MAX))
    );

    assert_eq!(
        BinaryVersion::parse_tag("v0"),
        Err(BinaryVersionParseError::ZeroVersion)
    );
    assert_eq!(
        BinaryVersion::parse_tag("v01"),
        Err(BinaryVersionParseError::LeadingZero)
    );
    assert_eq!(
        BinaryVersion::parse_tag("v"),
        Err(BinaryVersionParseError::EmptyNumber)
    );
    assert_eq!(
        BinaryVersion::parse_tag("42"),
        Err(BinaryVersionParseError::MissingPrefix)
    );
    assert_eq!(
        BinaryVersion::parse_tag("V42"),
        Err(BinaryVersionParseError::MissingPrefix)
    );
    assert_eq!(
        BinaryVersion::parse_tag(""),
        Err(BinaryVersionParseError::MissingPrefix)
    );
    assert_eq!(
        BinaryVersion::parse_tag("v-1"),
        Err(BinaryVersionParseError::InvalidDigits)
    );
    assert_eq!(
        BinaryVersion::parse_tag("v1 "),
        Err(BinaryVersionParseError::InvalidDigits)
    );
    assert_eq!(
        BinaryVersion::parse_tag("v18446744073709551616"),
        Err(BinaryVersionParseError::Overflow)
    );

    assert_eq!(BinaryVersion::new(0), None);
    assert_eq!(BinaryVersion::new(1), Some(BinaryVersion(1)));
    assert_eq!(BinaryVersion(1).previous(), None);
    assert_eq!(BinaryVersion(2).previous(), Some(BinaryVersion(1)));
    assert_eq!(BinaryVersion(1).next(), Some(BinaryVersion(2)));
    assert_eq!(BinaryVersion(u64::MAX).next(), None);
}

#[test]
fn rollout_window_n_minus_one_and_skew() {
    assert_eq!(
        VersionRolloutWindow::n_minus_one(BinaryVersion(0)),
        Err(VersionSkewError::InvalidVersion(BinaryVersion(0)))
    );

    let w1 = VersionRolloutWindow::n_minus_one(BinaryVersion(1)).unwrap();
    assert_eq!(w1.min_supported(), BinaryVersion(1));
    assert_eq!(w1.current(), BinaryVersion(1));
    assert!(w1.is_supported(BinaryVersion(1)));
    assert!(!w1.is_supported(BinaryVersion(0)));
    assert!(!w1.is_supported(BinaryVersion(2)));

    let w10 = VersionRolloutWindow::n_minus_one(BinaryVersion(10)).unwrap();
    assert_eq!(w10.min_supported(), BinaryVersion(9));
    assert_eq!(w10.current(), BinaryVersion(10));
    assert!(w10.check(BinaryVersion(9)).is_ok());
    assert!(w10.check(BinaryVersion(10)).is_ok());
    assert!(matches!(
        w10.check(BinaryVersion(8)),
        Err(VersionSkewError::TooOld {
            observed: BinaryVersion(8),
            min_supported: BinaryVersion(9),
            current: BinaryVersion(10),
        })
    ));
    assert!(matches!(
        w10.check(BinaryVersion(11)),
        Err(VersionSkewError::TooNew {
            observed: BinaryVersion(11),
            min_supported: BinaryVersion(9),
            current: BinaryVersion(10),
        })
    ));

    assert!(matches!(
        VersionRolloutWindow::new(BinaryVersion(5), BinaryVersion(4)),
        Err(VersionSkewError::InvalidWindow { .. })
    ));

    assert!(VersionRolloutWindow::is_skew_compatible(
        BinaryVersion(5),
        BinaryVersion(5)
    ));
    assert!(VersionRolloutWindow::is_skew_compatible(
        BinaryVersion(5),
        BinaryVersion(4)
    ));
    assert!(VersionRolloutWindow::is_skew_compatible(
        BinaryVersion(4),
        BinaryVersion(5)
    ));
    assert!(!VersionRolloutWindow::is_skew_compatible(
        BinaryVersion(5),
        BinaryVersion(3)
    ));
    assert!(!VersionRolloutWindow::is_skew_compatible(
        BinaryVersion(0),
        BinaryVersion(1)
    ));
}

// ---------------------------------------------------------------------------
// 2. Frozen MachineRegistry integrity, digest determinism & queries
// ---------------------------------------------------------------------------

#[test]
fn builtin_catalog_contains_expected_profiles_and_is_deterministic() {
    let reg_a = MachineRegistry::builtin();
    let reg_b = MachineRegistry::builtin();

    assert_eq!(reg_a.registry_digest(), reg_b.registry_digest());
    assert_ne!(reg_a.registry_digest(), [0u8; 32]);

    for required in [
        "c7g.8xlarge",
        "c8g.16xlarge",
        "c7i.8xlarge",
        "m7a.8xlarge",
        "m8a.16xlarge",
        "g6e.12xlarge",
        "p5.48xlarge",
        "c4a-standard-32",
        "c4-standard-32",
        "bm-zen5-32c",
        "bm-graviton4-32c",
    ] {
        assert!(
            reg_a.get(required).is_some(),
            "builtin catalog missing '{required}'"
        );
    }

    // Reversed insertion order must yield the exact same SHA-256 digest.
    let mut reversed: Vec<MachineCatalogEntry> = reg_a.entries().cloned().collect();
    reversed.reverse();
    let reg_rev = MachineRegistry::new(reversed).unwrap();
    assert_eq!(reg_a.registry_digest(), reg_rev.registry_digest());

    // Mutating a single field must change the digest.
    let mut mutated: Vec<MachineCatalogEntry> = reg_a.entries().cloned().collect();
    mutated[0].profile.ram_mib += 1;
    let reg_mut = MachineRegistry::new(mutated).unwrap();
    assert_ne!(reg_a.registry_digest(), reg_mut.registry_digest());
}

#[test]
fn registry_validation_rejects_bad_entries() {
    let base = MachineRegistry::builtin()
        .get("c7g.8xlarge")
        .unwrap()
        .clone();

    // Duplicate machine_type
    assert!(matches!(
        MachineRegistry::new(vec![base.clone(), base.clone()]),
        Err(RegistryError::DuplicateMachineType(mt)) if mt == "c7g.8xlarge"
    ));

    // Unsupported arch
    let mut bad_arch = base.clone();
    bad_arch.profile.arch = "riscv64".to_owned();
    assert!(matches!(
        MachineRegistry::new(vec![bad_arch]),
        Err(RegistryError::InvalidEntry { .. })
    ));

    // Inconsistent GPU metadata
    let mut bad_gpu = base.clone();
    bad_gpu.profile.gpu_count = 2;
    bad_gpu.profile.gpu_kind = None;
    assert!(matches!(
        MachineRegistry::new(vec![bad_gpu]),
        Err(RegistryError::InvalidEntry { .. })
    ));

    // Inconsistent NUMA metadata
    let mut bad_numa = base;
    bad_numa.numa_topology.nodes = 4;
    assert!(matches!(
        MachineRegistry::new(vec![bad_numa]),
        Err(RegistryError::InvalidEntry { .. })
    ));
}

#[test]
fn cpu_class_alias_resolution_and_queries() {
    let zen5 = resolve_cpu_class("zen5").expect("zen5 alias");
    assert_eq!(zen5.class_name, "zen5");
    assert_eq!(zen5.arch.as_deref(), Some(ARCH_X86_64));
    assert!((zen5.min_cpu_perf_score - 1.5).abs() < f32::EPSILON);
    assert_eq!(zen5.required_cpu_caps_mask, cpu_caps::X86_AVX512_AI);

    // Case-insensitive resolution
    assert_eq!(resolve_cpu_class("  ZEN5 "), Some(zen5));
    assert!(resolve_cpu_class("graviton4").is_some());
    assert!(resolve_cpu_class("baseline").is_some());
    assert!(resolve_cpu_class("nonexistent-cpu").is_none());

    let reg = MachineRegistry::builtin();

    // Query by cpu_class = "zen5"
    let zen5_machines: Vec<&str> = reg
        .query(&MachineQuery::new().with_cpu_class("zen5"))
        .into_iter()
        .map(MachineCatalogEntry::machine_type)
        .collect();
    assert_eq!(zen5_machines, vec!["bm-zen5-32c", "m8a.16xlarge"]);

    // Conflicting arch + cpu_class yields empty
    assert!(
        reg.query(
            &MachineQuery::new()
                .with_arch(ARCH_AARCH64)
                .with_cpu_class("zen5")
        )
        .is_empty()
    );

    // Query by GPU kind and count
    let h100s: Vec<&str> = reg
        .query(&MachineQuery::new().with_gpu("nvidia-h100", 8))
        .into_iter()
        .map(MachineCatalogEntry::machine_type)
        .collect();
    assert_eq!(h100s, vec!["p5.48xlarge"]);

    // Query by sensitive + bare-metal
    let sensitive_bm: Vec<&str> = reg
        .query(
            &MachineQuery::new()
                .with_provider(CloudProvider::BareMetal)
                .with_sensitive(true),
        )
        .into_iter()
        .map(MachineCatalogEntry::machine_type)
        .collect();
    assert_eq!(sensitive_bm, vec!["bm-graviton4-32c", "bm-zen5-32c"]);

    // Query by AMX capability mask
    let amx_nodes: Vec<&str> = reg
        .query(&MachineQuery::new().with_cpu_caps(cpu_caps::X86_AMX_TILE))
        .into_iter()
        .map(MachineCatalogEntry::machine_type)
        .collect();
    assert_eq!(amx_nodes, vec!["c4-standard-32", "c7i.8xlarge"]);

    // Custom cpu_class resolution on a custom registry
    let mut custom_entry = reg.get("c7g.8xlarge").unwrap().clone();
    custom_entry.profile.machine_type = "custom-arm-1".to_owned();
    custom_entry.cpu_class = "neoverse-v3-custom".to_owned();
    let custom_reg = MachineRegistry::new(vec![custom_entry]).unwrap();
    let resolved = custom_reg
        .resolve_cpu_class("NEOVERSE-V3-CUSTOM")
        .expect("custom cpu_class resolved");
    assert_eq!(resolved.arch.as_deref(), Some(ARCH_AARCH64));
    assert_eq!(
        resolved.required_cpu_caps_mask,
        cpu_caps::ARM64_GRAVITON3_SET
    );
}

// ---------------------------------------------------------------------------
// 3. Fast Worker Hello Verification (every accept & reject branch)
// ---------------------------------------------------------------------------

#[test]
fn verify_hello_facts_accepts_valid_hosts_and_tolerances() {
    let reg = MachineRegistry::builtin();
    let window = VersionRolloutWindow::n_minus_one(BinaryVersion(12)).unwrap();
    let tolerances = VerifyTolerances::default().with_allowed_versions(window);

    // Exact match on GPU + sensitive host (p5.48xlarge) with N-1 worker binary
    let mut p5 = sample_facts_for(&reg, "p5.48xlarge");
    p5.binary_version = BinaryVersion(11);
    // Simulate 3% kernel RAM reservation and extra CPU feature bits
    p5.observed_ram_mib = (p5.observed_ram_mib * 97) / 100;
    p5.observed_cpu_caps_mask |= cpu_caps::X86_AVX512F;
    let verified = reg.verify_hello_facts(&p5, &tolerances).unwrap();
    assert_eq!(verified.entry.machine_type(), "p5.48xlarge");
    assert_eq!(verified.binary_version, BinaryVersion(11));
    assert_eq!(verified.registry_digest, reg.registry_digest());

    // Non-sensitive host with different (but non-zero) NUMA node count is accepted when not strict
    let mut c7g = sample_facts_for(&reg, "c7g.8xlarge");
    c7g.observed_numa_nodes = 2;
    assert!(reg.verify_hello_facts(&c7g, &tolerances).is_ok());
}

#[test]
fn verify_hello_facts_rejects_every_error_variant() {
    let reg = MachineRegistry::builtin();
    let window = VersionRolloutWindow::n_minus_one(BinaryVersion(12)).unwrap();
    let tolerances = VerifyTolerances::default().with_allowed_versions(window);

    // 1. UnknownMachineType
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.machine_type = "z99.metal".to_owned();
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::UnknownMachineType { machine_type }) if machine_type == "z99.metal"
    ));

    // 2. ArchMismatch
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.arch = ARCH_X86_64.to_owned();
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::ArchMismatch { expected, observed })
            if expected == ARCH_AARCH64 && observed == ARCH_X86_64
    ));

    // 3. CpuCountMismatch
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.observed_vcpus = 16;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::CpuCountMismatch {
            expected_vcpus: 32,
            observed_vcpus: 16
        })
    ));

    // 4. RamOutOfBounds (too low and too high)
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.observed_ram_mib = 50_000; // < 90% of 65536
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::RamOutOfBounds { .. })
    ));
    facts.observed_ram_mib = 70_000; // > 102% of 65536
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::RamOutOfBounds { .. })
    ));

    // 5. DiskOutOfBounds (too low and too high)
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.observed_disk_mib = 100_000;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::DiskOutOfBounds { .. })
    ));
    facts.observed_disk_mib = 300_000;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::DiskOutOfBounds { .. })
    ));

    // 6. MissingCpuCaps
    let mut facts = sample_facts_for(&reg, "m8a.16xlarge");
    facts.observed_cpu_caps_mask &= !cpu_caps::X86_AVX512_BF16;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::MissingCpuCaps { missing_mask, .. })
            if missing_mask == cpu_caps::X86_AVX512_BF16
    ));

    // 7. NumaMismatch (strict on sensitive_pool_eligible)
    let mut facts = sample_facts_for(&reg, "bm-zen5-32c");
    facts.observed_numa_nodes = 1;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::NumaMismatch {
            expected_nodes: 2,
            observed_nodes: 1,
            strict: true
        })
    ));
    // Also reject 0 NUMA nodes on non-sensitive hosts
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.observed_numa_nodes = 0;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::NumaMismatch { strict: false, .. })
    ));
    // And reject mismatch on non-sensitive host when strict_numa_for_all = true
    facts.observed_numa_nodes = 2;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances.with_strict_numa(true)),
        Err(HelloVerifyError::NumaMismatch { strict: true, .. })
    ));

    // 8. GpuMismatch (wrong count & wrong kind)
    let mut facts = sample_facts_for(&reg, "g6e.12xlarge");
    facts.observed_gpu_count = 3;
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::GpuMismatch {
            expected_count: 4,
            observed_count: 3,
            ..
        })
    ));
    facts.observed_gpu_count = 4;
    facts.observed_gpu_kind = Some("nvidia-a10g".to_owned());
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::GpuMismatch { .. })
    ));

    // 9. UnsupportedBinaryVersion (v0, too old, too new)
    let mut facts = sample_facts_for(&reg, "c7g.8xlarge");
    facts.binary_version = BinaryVersion(0);
    assert!(matches!(
        reg.verify_hello_facts(&facts, &VerifyTolerances::default()),
        Err(HelloVerifyError::UnsupportedBinaryVersion {
            observed: BinaryVersion(0),
            ..
        })
    ));
    facts.binary_version = BinaryVersion(10);
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::UnsupportedBinaryVersion {
            observed: BinaryVersion(10),
            min_supported: Some(BinaryVersion(11)),
            max_supported: Some(BinaryVersion(12)),
        })
    ));
    facts.binary_version = BinaryVersion(13);
    assert!(matches!(
        reg.verify_hello_facts(&facts, &tolerances),
        Err(HelloVerifyError::UnsupportedBinaryVersion {
            observed: BinaryVersion(13),
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// 4. AmiManifest digest & validation
// ---------------------------------------------------------------------------

#[test]
fn ami_manifest_digest_and_validation() {
    let reg = MachineRegistry::builtin();
    let manifest = sample_manifest(&reg);

    assert!(manifest.validate().is_ok());
    assert!(manifest.validate_against_registry(&reg).is_ok());

    // Sysctl reordering must produce the exact same manifest digest.
    let mut reordered = manifest.clone();
    reordered.sysctl_profile.reverse();
    assert_eq!(manifest.manifest_digest(), reordered.manifest_digest());

    // Kernel cmdline reordering must change the digest.
    let mut reordered_cmd = manifest.clone();
    reordered_cmd.kernel_cmdline.reverse();
    assert_ne!(manifest.manifest_digest(), reordered_cmd.manifest_digest());

    // N/N-1 worker/warden skew is accepted; skew > 1 is rejected.
    let mut skew_ok = manifest.clone();
    skew_ok.warden_version = BinaryVersion(11);
    assert!(skew_ok.validate().is_ok());

    let mut skew_bad = manifest.clone();
    skew_bad.warden_version = BinaryVersion(10);
    assert!(matches!(
        skew_bad.validate(),
        Err(AmiManifestError::WorkerWardenSkew { .. })
    ));

    // Zero digest rejected
    let mut zero_rootfs = manifest.clone();
    zero_rootfs.rootfs_sha256 = [0u8; 32];
    assert_eq!(
        zero_rootfs.validate(),
        Err(AmiManifestError::ZeroDigest("rootfs_sha256"))
    );

    // Duplicate sysctl key rejected
    let mut dup_sysctl = manifest.clone();
    dup_sysctl
        .sysctl_profile
        .push(("net.core.somaxconn".to_owned(), "4096".to_owned()));
    assert!(matches!(
        dup_sysctl.validate(),
        Err(AmiManifestError::DuplicateSysctlKey(k)) if k == "net.core.somaxconn"
    ));

    // Registry digest mismatch rejected
    let mut stale = manifest;
    stale.registry_digest = [0xFF; 32];
    assert!(matches!(
        stale.validate_against_registry(&reg),
        Err(AmiManifestError::RegistryDigestMismatch { .. })
    ));
}

// ---------------------------------------------------------------------------
// 5. BootTrace & BootStageBudget hillclimbing telemetry
// ---------------------------------------------------------------------------

#[test]
fn boot_trace_budget_and_percentile_summaries() {
    let budget = BootStageBudget::default();

    let fast = BootTrace {
        instance_launch_ms: 4_200,
        kernel_boot_ms: 850,
        init_to_worker_ms: 180,
        svid_attest_ms: 95,
        hello_join_ms: 45,
        first_job_ready_ms: 130,
    };
    assert_eq!(fast.total_ms(), 5_500);
    assert!(fast.check_budget(&budget).is_ok());

    let slow = BootTrace {
        instance_launch_ms: 8_500,
        kernel_boot_ms: 1_600,
        init_to_worker_ms: 200,
        svid_attest_ms: 100,
        hello_join_ms: 50,
        first_job_ready_ms: 150,
    };
    let violations = slow.check_budget(&budget).unwrap_err();
    let stages: Vec<BootStage> = violations.iter().map(|v| v.stage).collect();
    assert_eq!(
        stages,
        vec![
            BootStage::InstanceLaunch,
            BootStage::KernelBoot,
            BootStage::Total
        ]
    );

    assert!(BootTrace::summarize(&[]).is_none());

    // 20 ordered samples: 1..=20 scaled per stage so p50 is sample #10 and p95 is sample #19.
    let samples: Vec<BootTrace> = (1..=20)
        .map(|i| BootTrace {
            instance_launch_ms: i * 300,
            kernel_boot_ms: i * 60,
            init_to_worker_ms: i * 20,
            svid_attest_ms: i * 10,
            hello_join_ms: i * 5,
            first_job_ready_ms: i * 15,
        })
        .collect();

    let summary = BootTrace::summarize(&samples).unwrap();
    assert_eq!(summary.sample_count, 20);
    assert_eq!(summary.instance_launch.p50_ms, 3_000);
    assert_eq!(summary.instance_launch.p95_ms, 5_700);
    assert_eq!(summary.instance_launch.max_ms, 6_000);
    assert_eq!(summary.total.p50_ms, 10 * 410);
    assert_eq!(summary.total.p95_ms, 19 * 410);
    assert_eq!(summary.total.max_ms, 20 * 410);
    assert!(summary.check_p95_budget(&budget).is_ok());

    // Tightening the budget fails p95 check cleanly.
    let tight = BootStageBudget {
        max_total_ms: 5_000,
        ..budget
    };
    let p95_violations = summary.check_p95_budget(&tight).unwrap_err();
    assert_eq!(p95_violations.len(), 1);
    assert_eq!(p95_violations[0].stage, BootStage::Total);
    assert_eq!(p95_violations[0].observed_ms, 19 * 410);
}

#[test]
fn machine_profile_existing_fields_preserved() {
    let profile = MachineProfile {
        machine_type: "c7g.8xlarge".to_owned(),
        arch: ARCH_AARCH64.to_owned(),
        cpu_millis: 32_000,
        ram_mib: 65_536,
        disk_mib: 204_800,
        cpu_perf_score: 1.0,
        numa_nodes: 1,
        gpu_kind: None,
        gpu_count: 0,
    };
    assert_eq!(profile.vcpus(), 32);

    let topo = NumaGeometry {
        nodes: 2,
        cores_per_node: 32,
        ram_mib_per_node: 131_072,
        chiplets_per_node: 4,
    };
    assert_eq!(topo.total_chiplets(), 8);

    assert_eq!("aws".parse::<CloudProvider>(), Ok(CloudProvider::Aws));
    assert_eq!("GCP".parse::<CloudProvider>(), Ok(CloudProvider::Gcp));
    assert_eq!(
        "bare-metal".parse::<CloudProvider>(),
        Ok(CloudProvider::BareMetal)
    );
    assert!(matches!(
        "azure".parse::<CloudProvider>(),
        Err(RegistryError::InvalidProvider(_))
    ));
}
