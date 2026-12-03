#![forbid(unsafe_code)]

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, AmiGateError, AmiManifest, AmiRolloutDecision, AmiRolloutGate,
    AmiSignerKey, BinaryVersion, BootStageBudget, BootTrace, CATALOG_SCHEMA_VERSION, CatalogError,
    HillclimbError, HillclimbPolicy, HillclimbVerdict, MachineCatalogEntry, MachineCatalogSnapshot,
    MachineRegistry, SignedAmiBundle, VersionRolloutWindow, VersionSkewError, cpu_caps,
    validate_profile,
};

fn sample_entry_x86() -> MachineCatalogEntry {
    MachineRegistry::builtin()
        .get("m8a.16xlarge")
        .expect("builtin m8a.16xlarge")
        .clone()
}

fn sample_entry_arm64() -> MachineCatalogEntry {
    MachineRegistry::builtin()
        .get("c8g.16xlarge")
        .expect("builtin c8g.16xlarge")
        .clone()
}

fn sample_manifest(ami_id: &str, arch: &str, version: BinaryVersion) -> AmiManifest {
    AmiManifest {
        ami_id: ami_id.to_owned(),
        region: "us-west".to_owned(),
        arch: arch.to_owned(),
        kernel_version: "6.12.18-rvisor".to_owned(),
        worker_version: version,
        warden_version: version,
        rootfs_sha256: [0x11; 32],
        kernel_cmdline: vec![
            "console=ttyS0".to_owned(),
            "quiet".to_owned(),
            "mitigations=auto".to_owned(),
        ],
        sysctl_profile: vec![
            ("net.core.somaxconn".to_owned(), "4096".to_owned()),
            ("vm.max_map_count".to_owned(), "262144".to_owned()),
        ],
        registry_digest: MachineRegistry::builtin().registry_digest(),
        host_features: Default::default(),
    }
}

fn sample_trace(instance_launch_ms: u64, kernel_boot_ms: u64) -> BootTrace {
    BootTrace {
        instance_launch_ms,
        kernel_boot_ms,
        init_to_worker_ms: 120,
        svid_attest_ms: 80,
        hello_join_ms: 50,
        first_job_ready_ms: 100,
    }
}

fn valid_sha256_hex() -> String {
    "a1b2c3d4e5f60718293a4b5c6d7e8f90123456789abcdef0123456789abcdef0".to_owned()
}

#[test]
fn canonical_json_round_trip_preserves_builtin_registry() {
    let builtin = MachineRegistry::builtin();
    let snapshot = MachineCatalogSnapshot::from_registry(&builtin, 1_735_000_000);
    assert_eq!(snapshot.schema_version, CATALOG_SCHEMA_VERSION);
    assert_eq!(snapshot.profiles.len(), builtin.len());

    let json = snapshot.to_canonical_json();
    // Deterministic canonical output regardless of input profile order.
    let mut reversed = snapshot.clone();
    reversed.profiles.reverse();
    assert_eq!(reversed.to_canonical_json(), json);

    // Import -> validate -> into_registry preserves every field and exact digest.
    let parsed = MachineCatalogSnapshot::from_json(&json).expect("valid canonical JSON");
    assert_eq!(parsed.schema_version, CATALOG_SCHEMA_VERSION);
    assert_eq!(parsed.generated_at_unix_secs, 1_735_000_000);
    assert_eq!(parsed.profiles.len(), builtin.len());

    let rebuilt = parsed.into_registry().expect("into_registry");
    assert_eq!(rebuilt.registry_digest(), builtin.registry_digest());
    assert_eq!(rebuilt, builtin);
}

#[test]
fn catalog_rejects_duplicate_entries_and_bad_schema_version() {
    let entry = sample_entry_x86();
    let dup = MachineCatalogSnapshot {
        schema_version: CATALOG_SCHEMA_VERSION,
        generated_at_unix_secs: 1_735_000_000,
        profiles: vec![entry.clone(), entry.clone()],
    };
    assert!(matches!(
        dup.validate(),
        Err(CatalogError::DuplicateMachineType { ref machine_type, .. })
            if machine_type == "m8a.16xlarge"
    ));

    let bad_schema = MachineCatalogSnapshot {
        schema_version: 99,
        generated_at_unix_secs: 1_735_000_000,
        profiles: vec![entry],
    };
    assert!(matches!(
        bad_schema.validate(),
        Err(CatalogError::UnsupportedSchemaVersion {
            expected: 1,
            observed: 99
        })
    ));

    let empty = MachineCatalogSnapshot {
        schema_version: CATALOG_SCHEMA_VERSION,
        generated_at_unix_secs: 1_735_000_000,
        profiles: Vec::new(),
    };
    assert_eq!(empty.validate(), Err(CatalogError::EmptyCatalog));
}

#[test]
fn catalog_enforces_strict_cpu_caps_arch_hygiene() {
    // AVX2 on aarch64 -> CrossArchCpuCaps
    let mut arm_with_avx2 = sample_entry_arm64();
    arm_with_avx2.cpu_caps_mask |= cpu_caps::X86_AVX2;
    assert!(matches!(
        validate_profile(&arm_with_avx2),
        Err(CatalogError::CrossArchCpuCaps {
            ref arch,
            unexpected_bits,
            ..
        }) if arch == ARCH_AARCH64 && unexpected_bits == cpu_caps::X86_AVX2
    ));

    // NEON on x86_64 -> CrossArchCpuCaps
    let mut x86_with_neon = sample_entry_x86();
    x86_with_neon.cpu_caps_mask |= cpu_caps::ARM64_NEON;
    assert!(matches!(
        validate_profile(&x86_with_neon),
        Err(CatalogError::CrossArchCpuCaps {
            ref arch,
            unexpected_bits,
            ..
        }) if arch == ARCH_X86_64 && unexpected_bits == cpu_caps::ARM64_NEON
    ));

    // Undefined x86 bit (bit 15) -> UnknownCpuCapsBits
    let mut x86_unknown = sample_entry_x86();
    x86_unknown.cpu_caps_mask |= 1 << 15;
    assert!(matches!(
        validate_profile(&x86_unknown),
        Err(CatalogError::UnknownCpuCapsBits {
            ref arch,
            unknown_bits,
            ..
        }) if arch == ARCH_X86_64 && unknown_bits == (1 << 15)
    ));

    // Undefined arm64 bit (bit 40) -> UnknownCpuCapsBits
    let mut arm_unknown = sample_entry_arm64();
    arm_unknown.cpu_caps_mask |= 1 << 40;
    assert!(matches!(
        validate_profile(&arm_unknown),
        Err(CatalogError::UnknownCpuCapsBits {
            ref arch,
            unknown_bits,
            ..
        }) if arch == ARCH_AARCH64 && unknown_bits == (1 << 40)
    ));
}

#[test]
fn catalog_rejects_inconsistent_gpu_numa_and_capacity_fields() {
    // gpu_kind without gpu_count
    let mut bad_gpu_a = sample_entry_x86();
    bad_gpu_a.profile.gpu_kind = Some("nvidia-h100".to_owned());
    bad_gpu_a.profile.gpu_count = 0;
    assert!(matches!(
        validate_profile(&bad_gpu_a),
        Err(CatalogError::InvalidProfile { .. })
    ));

    // gpu_count without gpu_kind
    let mut bad_gpu_b = sample_entry_x86();
    bad_gpu_b.profile.gpu_kind = None;
    bad_gpu_b.profile.gpu_count = 4;
    assert!(matches!(
        validate_profile(&bad_gpu_b),
        Err(CatalogError::InvalidProfile { .. })
    ));

    // NUMA geometry mismatch: cores_per_node * nodes != vcpus
    let mut bad_numa_cores = sample_entry_x86();
    bad_numa_cores.numa_topology.cores_per_node = 16; // 2 * 16 != 64
    assert!(matches!(
        validate_profile(&bad_numa_cores),
        Err(CatalogError::InvalidProfile { .. })
    ));

    // NUMA geometry mismatch: nodes != profile.numa_nodes
    let mut bad_numa_nodes = sample_entry_x86();
    bad_numa_nodes.numa_topology.nodes = 1;
    assert!(matches!(
        validate_profile(&bad_numa_nodes),
        Err(CatalogError::InvalidProfile { .. })
    ));

    // RAM below 256 MiB
    let mut low_ram = sample_entry_arm64();
    low_ram.profile.ram_mib = 128;
    low_ram.numa_topology.ram_mib_per_node = 128;
    assert!(matches!(
        validate_profile(&low_ram),
        Err(CatalogError::InvalidProfile { .. })
    ));

    // Non-finite cpu_perf_score
    let mut nan_perf = sample_entry_x86();
    nan_perf.profile.cpu_perf_score = f32::NAN;
    assert!(matches!(
        validate_profile(&nan_perf),
        Err(CatalogError::InvalidProfile { .. })
    ));
}

#[test]
fn signed_ami_bundle_sign_verify_and_tamper_detection() {
    let signer = AmiSignerKey::generate_ephemeral("prod-ami-key-2026").expect("generate key");
    let other_signer = AmiSignerKey::generate_ephemeral("other-key").expect("generate other key");
    let trusted = vec![signer.trusted_key(), other_signer.trusted_key()];

    let v10 = BinaryVersion::new(10).unwrap();
    let manifest = sample_manifest("ami-0abc1234", ARCH_AARCH64, v10);
    let bundle = SignedAmiBundle::sign(
        manifest.clone(),
        v10,
        ARCH_AARCH64,
        valid_sha256_hex(),
        1_735_000_123,
        &signer,
    )
    .expect("sign bundle");

    assert_eq!(bundle.verify(&trusted), Ok(()));

    // Tampered artifact hash
    let mut tampered_hash = bundle.clone();
    tampered_hash.artifact_sha256_hex =
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_owned();
    assert_eq!(
        tampered_hash.verify(&trusted),
        Err(AmiGateError::InvalidSignature)
    );

    // Tampered binary version
    let mut tampered_ver = bundle.clone();
    tampered_ver.binary_version = BinaryVersion::new(11).unwrap();
    assert_eq!(
        tampered_ver.verify(&trusted),
        Err(AmiGateError::InvalidSignature)
    );

    // Tampered arch (fails arch/manifest consistency or signature)
    let mut tampered_arch = bundle.clone();
    tampered_arch.arch = ARCH_X86_64.to_owned();
    assert!(matches!(
        tampered_arch.verify(&trusted),
        Err(AmiGateError::InvalidArch { .. })
    ));

    // Tampered manifest field
    let mut tampered_manifest = bundle.clone();
    tampered_manifest
        .manifest
        .kernel_cmdline
        .push("init=/bin/sh".to_owned());
    assert_eq!(
        tampered_manifest.verify(&trusted),
        Err(AmiGateError::InvalidSignature)
    );

    // Tampered signature byte
    let mut tampered_sig = bundle.clone();
    tampered_sig.signature[0] ^= 0xFF;
    assert_eq!(
        tampered_sig.verify(&trusted),
        Err(AmiGateError::InvalidSignature)
    );

    // Unknown signer key ID
    assert_eq!(
        bundle.verify(&[other_signer.trusted_key()]),
        Err(AmiGateError::UntrustedSignerKey(
            "prod-ami-key-2026".to_owned()
        ))
    );

    // Invalid artifact digest rejected at sign time
    assert!(matches!(
        SignedAmiBundle::sign(
            manifest,
            v10,
            ARCH_AARCH64,
            "NOT-HEX-OR-SHORT",
            1_735_000_123,
            &signer,
        ),
        Err(AmiGateError::InvalidArtifactDigest(_))
    ));
}

#[test]
fn ami_rollout_gate_end_to_end_admits_and_rejects() {
    let signer = AmiSignerKey::generate_ephemeral("release-ed25519-1").expect("generate key");
    let v10 = BinaryVersion::new(10).unwrap();
    let v9 = BinaryVersion::new(9).unwrap();
    let v8 = BinaryVersion::new(8).unwrap();
    let v11 = BinaryVersion::new(11).unwrap();

    let window = VersionRolloutWindow::n_minus_one(v10).expect("window [v9, v10]");
    let gate = AmiRolloutGate::new(
        vec![signer.trusted_key()],
        window,
        BootStageBudget::default(),
        HillclimbPolicy::default(),
    );

    let baseline_manifest = sample_manifest("ami-base-v9", ARCH_X86_64, v9);
    let baseline_traces = vec![
        sample_trace(3_000, 900),
        sample_trace(3_100, 920),
        sample_trace(3_200, 950),
    ];

    // 1. Valid signed candidate within window + faster boot -> Admitted(Promote)
    let cand_manifest = sample_manifest("ami-cand-v10", ARCH_X86_64, v10);
    let valid_bundle = SignedAmiBundle::sign(
        cand_manifest.clone(),
        v10,
        ARCH_X86_64,
        valid_sha256_hex(),
        1_735_100_000,
        &signer,
    )
    .expect("sign valid candidate");
    let faster_traces = vec![
        sample_trace(2_600, 750),
        sample_trace(2_650, 780),
        sample_trace(2_700, 800),
    ];

    let decision = gate
        .admit_candidate(
            &valid_bundle,
            &baseline_manifest,
            &baseline_traces,
            &faster_traces,
        )
        .expect("gate evaluation");
    assert_eq!(
        decision,
        AmiRolloutDecision::Admitted {
            binary_version: v10,
            hillclimb_verdict: HillclimbVerdict::Promote,
        }
    );
    assert!(decision.is_admitted());

    // 2. Bad signature -> Rejected(InvalidSignature)
    let mut bad_sig_bundle = valid_bundle.clone();
    bad_sig_bundle.signature[31] ^= 0x01;
    let bad_sig_decision = gate
        .admit_candidate(
            &bad_sig_bundle,
            &baseline_manifest,
            &baseline_traces,
            &faster_traces,
        )
        .expect("gate evaluation");
    assert_eq!(
        bad_sig_decision,
        AmiRolloutDecision::Rejected(AmiGateError::InvalidSignature)
    );
    assert!(!bad_sig_decision.is_admitted());

    // 3. Out-of-window BinaryVersion (too old v8 and too new v11) -> Rejected(VersionSkew)
    let too_old_bundle = SignedAmiBundle::sign(
        sample_manifest("ami-old-v8", ARCH_X86_64, v8),
        v8,
        ARCH_X86_64,
        valid_sha256_hex(),
        1_735_100_001,
        &signer,
    )
    .expect("sign v8");
    let old_decision = gate
        .admit_candidate(
            &too_old_bundle,
            &baseline_manifest,
            &baseline_traces,
            &faster_traces,
        )
        .expect("gate evaluation");
    assert!(matches!(
        old_decision,
        AmiRolloutDecision::Rejected(AmiGateError::VersionSkew(VersionSkewError::TooOld {
            observed,
            ..
        })) if observed == v8
    ));

    let too_new_bundle = SignedAmiBundle::sign(
        sample_manifest("ami-new-v11", ARCH_X86_64, v11),
        v11,
        ARCH_X86_64,
        valid_sha256_hex(),
        1_735_100_002,
        &signer,
    )
    .expect("sign v11");
    let new_decision = gate
        .admit_candidate(
            &too_new_bundle,
            &baseline_manifest,
            &baseline_traces,
            &faster_traces,
        )
        .expect("gate evaluation");
    assert!(matches!(
        new_decision,
        AmiRolloutDecision::Rejected(AmiGateError::VersionSkew(VersionSkewError::TooNew {
            observed,
            ..
        })) if observed == v11
    ));

    // 4. Boot latency regression -> Rejected(BootRegression)
    let regressed_traces = vec![
        sample_trace(3_100, 1_400),
        sample_trace(3_200, 1_450),
        sample_trace(3_300, 1_480),
    ];
    let regressed_decision = gate
        .admit_candidate(
            &valid_bundle,
            &baseline_manifest,
            &baseline_traces,
            &regressed_traces,
        )
        .expect("gate evaluation");
    assert!(matches!(
        regressed_decision,
        AmiRolloutDecision::Rejected(AmiGateError::BootRegression { ref reasons })
            if !reasons.is_empty()
    ));

    // 5. Empty candidate traces -> Err(AmiGateError::Hillclimb(EmptyCandidateSummary))
    assert_eq!(
        gate.admit_candidate(&valid_bundle, &baseline_manifest, &baseline_traces, &[]),
        Err(AmiGateError::Hillclimb(
            HillclimbError::EmptyCandidateSummary
        ))
    );
}
