use super::*;

#[test]
fn config_encode_decode_roundtrip_and_rejections() {
    let vm = Arm64VmConfig {
        ipa_bits: 40,
        gic_dist_addr: 0x0800_0000,
        gic_redist_addr: 0x080a_0000,
    };
    let vcpus = vec![Arm64VcpuConfig; 4];

    let mut buf = Vec::new();
    encode_config(&vm, &vcpus, &mut buf);
    assert_eq!(buf.len(), CONFIG_LEN);

    let (dec_vm, dec_vcpus) = decode_config(&buf).expect("roundtrip");
    assert_eq!(dec_vm.ipa_bits, vm.ipa_bits);
    assert_eq!(dec_vm.gic_dist_addr, vm.gic_dist_addr);
    assert_eq!(dec_vm.gic_redist_addr, vm.gic_redist_addr);
    assert_eq!(dec_vcpus.len(), 4);

    // Bad magic.
    let mut bad_magic = buf.clone();
    bad_magic[0] ^= 0xff;
    assert_eq!(
        decode_config(&bad_magic),
        Err(PlatformError::InvalidArgument)
    );

    // Truncated / trailing byte.
    assert_eq!(
        decode_config(&buf[..CONFIG_LEN - 1]),
        Err(PlatformError::InvalidArgument)
    );
    let mut extra = buf.clone();
    extra.push(0);
    assert_eq!(decode_config(&extra), Err(PlatformError::InvalidArgument));

    // ipa_bits < 32 rejected.
    let mut bad_ipa = buf.clone();
    bad_ipa[8] = 31;
    assert_eq!(decode_config(&bad_ipa), Err(PlatformError::InvalidArgument));

    // Zero and > MAX_VCPUS vCPU counts rejected.
    let mut zero_vcpus = buf.clone();
    zero_vcpus[25..29].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        decode_config(&zero_vcpus),
        Err(PlatformError::InvalidArgument)
    );

    let mut too_many = buf;
    too_many[25..29].copy_from_slice(&((MAX_VCPUS as u32) + 1).to_le_bytes());
    assert_eq!(
        decode_config(&too_many),
        Err(PlatformError::InvalidArgument)
    );
}

#[test]
fn reg_lists_match_is_order_insensitive_and_rejects_mismatches_or_duplicates() {
    let make_reg = |id: u64| SavedReg {
        id,
        value: vec![0u8; 8],
    };

    let saved = vec![make_reg(0x10), make_reg(0x30), make_reg(0x20)];
    // Same order.
    assert!(reg_lists_match(&saved, vec![0x10, 0x30, 0x20]));
    // Different kernel iteration order (must match machine_view::compare).
    assert!(reg_lists_match(&saved, vec![0x20, 0x10, 0x30]));
    // Missing or extra register.
    assert!(!reg_lists_match(&saved, vec![0x10, 0x20]));
    assert!(!reg_lists_match(&saved, vec![0x10, 0x20, 0x30, 0x40]));
    // Different element.
    assert!(!reg_lists_match(&saved, vec![0x10, 0x20, 0x99]));
    // Duplicate register ID in saved state rejected even if dest also has it.
    let dup = vec![make_reg(0x10), make_reg(0x10)];
    assert!(!reg_lists_match(&dup, vec![0x10, 0x10]));
}

#[test]
fn uapi_pod_roundtrip_and_length_validation() {
    let mp = KvmMpState { mp_state: 3 };
    let bytes = uapi_as_bytes(&mp);
    let roundtrip: KvmMpState = uapi_from_bytes(bytes).expect("mp_state roundtrip");
    assert_eq!(roundtrip.mp_state, 3);
    assert!(matches!(
        uapi_from_bytes::<KvmMpState>(&bytes[..bytes.len() - 1]),
        Err(PlatformError::InvalidArgument)
    ));

    let events = KvmVcpuEvents {
        ext_dabt_pending: 1,
        ..KvmVcpuEvents::default()
    };
    let ev_bytes = uapi_as_bytes(&events);
    let ev_rt: KvmVcpuEvents = uapi_from_bytes(ev_bytes).expect("events roundtrip");
    assert_eq!(ev_rt.ext_dabt_pending, 1);
    assert!(matches!(
        uapi_from_bytes::<KvmVcpuEvents>(&[]),
        Err(PlatformError::InvalidArgument)
    ));
}

#[test]
fn reg_id_size_and_coproc_allowlist() {
    // 64-bit sysreg (size shift 3 => 8 bytes).
    assert_eq!(reg_size_bytes(KVM_REG_ARM64_SYSREG_MPIDR_EL1), 8);
    assert!(is_allowed_reg_id(KVM_REG_ARM64_SYSREG_MPIDR_EL1));
    // Non-arm64 arch rejected.
    assert!(!is_allowed_reg_id(0));
    // Unknown coproc (0x1f) rejected.
    let unknown_coproc = KVM_REG_ARM64 | (0x1fu64 << KVM_REG_ARM_COPROC_SHIFT);
    assert!(!is_allowed_reg_id(unknown_coproc));
}

#[test]
fn icc_ap_reg_count_maps_pri_bits_and_rejects_invalid() {
    // pri_bits = ((icc_ctlr_el1 >> 8) & 0x7) + 1
    assert_eq!(icc_ap_reg_count(4 << 8), Ok(1)); // 5 priority bits
    assert_eq!(icc_ap_reg_count(5 << 8), Ok(2)); // 6 priority bits
    assert_eq!(icc_ap_reg_count(6 << 8), Ok(4)); // 7 priority bits
    assert_eq!(
        icc_ap_reg_count(3 << 8),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        icc_ap_reg_count(7 << 8),
        Err(PlatformError::InvalidArgument)
    );
}

#[test]
fn decode_state_rejects_bad_magic_and_truncated_blob() {
    let cfg = (
        Arm64VmConfig {
            ipa_bits: 40,
            gic_dist_addr: 0x0800_0000,
            gic_redist_addr: 0x080a_0000,
        },
        vec![Arm64VcpuConfig],
    );
    assert!(decode_state(&[], &cfg).is_err());
    assert!(decode_state(b"BADMAGIC", &cfg).is_err());
    assert!(decode_state(STATE_MAGIC, &cfg).is_err());
}
