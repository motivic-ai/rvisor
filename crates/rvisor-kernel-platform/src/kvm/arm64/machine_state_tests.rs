use super::super::vgic_state::{
    REDIST_PRIO_REGS, SPI_CFG_REGS, SPI_PRIO_REGS, SPI_ROUTER_REGS, SPI_WORDS, icc_ap_reg_count,
};
use super::*;

#[test]
fn config_encode_decode_roundtrip_and_rejections() {
    let vm = Arm64VmConfig {
        ipa_bits: 40,
        gic_dist_addr: 0x0800_0000,
        gic_redist_addr: 0x080a_0000,
        cpu_tag: Some(Arm64CpuTag::Arm64V82),
    };
    let vcpus = vec![Arm64VcpuConfig; 4];

    let mut buf = Vec::new();
    encode_config(&vm, &vcpus, &mut buf);
    assert_eq!(buf.len(), CONFIG_LEN);

    let (dec_vm, dec_vcpus) = decode_config(&buf).expect("roundtrip");
    assert_eq!(dec_vm.ipa_bits, vm.ipa_bits);
    assert_eq!(dec_vm.gic_dist_addr, vm.gic_dist_addr);
    assert_eq!(dec_vm.gic_redist_addr, vm.gic_redist_addr);
    assert_eq!(dec_vm.cpu_tag, vm.cpu_tag);
    assert_eq!(dec_vcpus.len(), 4);

    // Unknown cpu_tag byte rejected.
    let mut bad_tag = buf.clone();
    bad_tag[29] = 99;
    assert_eq!(decode_config(&bad_tag), Err(PlatformError::InvalidArgument));

    // None and Neoverse V2 cpu_tag roundtrip cleanly.
    for tag in [None, Some(Arm64CpuTag::Arm64NeoverseV2)] {
        let mut t_vm = vm.clone();
        t_vm.cpu_tag = tag;
        let mut t_buf = Vec::new();
        encode_config(&t_vm, &vcpus, &mut t_buf);
        let (rt, _) = decode_config(&t_buf).expect("tag roundtrip");
        assert_eq!(rt.cpu_tag, tag);
    }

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
            cpu_tag: None,
        },
        vec![Arm64VcpuConfig],
    );
    assert!(decode_state(&[], &cfg).is_err());
    assert!(decode_state(b"BADMAGIC", &cfg).is_err());
    assert!(decode_state(STATE_MAGIC, &cfg).is_err());
}

#[test]
fn vgic_attr_mpidr_packs_affinities_and_masks_reserved_bits() {
    assert_eq!(vgic_attr_mpidr(0), 0);
    // Aff0..2 (bits 0..23) -> bits 32..55; Aff3 (bits 32..39) -> bits 56..63.
    assert_eq!(
        vgic_attr_mpidr(0x0000_00ab_0012_3456),
        0xab12_3456_0000_0000
    );
    // Reserved, U (bit 30), RES1 (bit 31), MT (bit 24), and bits 40..63 are masked out.
    assert_eq!(
        vgic_attr_mpidr(0xffff_ffab_ff12_3456),
        0xab12_3456_0000_0000
    );
    assert_eq!(vgic_attr_mpidr(0xffff_ff00_ff00_0000), 0);
}

fn synthetic_gic_dist() -> GicDistState {
    GicDistState {
        iidr: 0x0400_043b,
        ctlr: 0x37,
        statusr: 0,
        igroupr: [0xffff_ffff; SPI_WORDS],
        isenabler: [0x0000_000f, 0x00f0_0000, 0x8000_0001],
        ispendr: [0x0000_0001, 0, 0],
        isactiver: [0, 0x0000_0002, 0],
        ipriorityr: [0xa0a0_a0a0; SPI_PRIO_REGS],
        icfgr: [0x5555_5555; SPI_CFG_REGS],
        irouter: [0x0000_0000_0000_0001; SPI_ROUTER_REGS],
    }
}

fn synthetic_gic_redist(seed: u32) -> GicRedistState {
    GicRedistState {
        ctlr: 1,
        statusr: 0,
        waker: 0,
        propbaser: 0x4000_0000 | u64::from(seed),
        pendbaser: 0x4001_0000 | u64::from(seed),
        igroupr0: 0xffff_ffff,
        isenabler0: 0x0000_ffff ^ seed,
        ispendr0: 0x0000_0001,
        isactiver0: 0,
        ipriorityr: [0xa0a0_a0a0; REDIST_PRIO_REGS],
        icfgr0: 0xaaaa_aaaa,
        icfgr1: 0x5555_5555,
    }
}

fn synthetic_gic_cpu_sysregs(pri_bits_field: u64) -> GicCpuSysregsState {
    let ctlr = pri_bits_field << 8;
    let ap_count = icc_ap_reg_count(ctlr).expect("valid pri_bits_field");
    GicCpuSysregsState {
        sre: 0x7,
        ctlr,
        igrpen0: 1,
        igrpen1: 1,
        pmr: 0xf0,
        bpr0: 2,
        bpr1: 3,
        ap0r: (0..ap_count).map(|i| 0x100 + i as u64).collect(),
        ap1r: (0..ap_count).map(|i| 0x200 + i as u64).collect(),
    }
}

fn encode_reg_section(regs: &[(u64, &[u8])]) -> Vec<u8> {
    let mut sec = Vec::new();
    sec.extend_from_slice(&(regs.len() as u32).to_le_bytes());
    for &(id, val) in regs {
        sec.extend_from_slice(&id.to_le_bytes());
        sec.extend_from_slice(&(val.len() as u32).to_le_bytes());
        sec.extend_from_slice(val);
    }
    sec
}

fn build_synthetic_blob(
    cfg: &(Arm64VmConfig, Vec<Arm64VcpuConfig>),
    vcpu_regs: &[Vec<(u64, Vec<u8>)>],
    dist: &GicDistState,
    redists: &[GicRedistState],
    cpus: &[GicCpuSysregsState],
    levels: &GicLineLevelsState,
) -> Vec<u8> {
    let mut blob = Vec::new();
    blob.extend_from_slice(STATE_MAGIC);

    let mut cfg_bytes = Vec::new();
    encode_config(&cfg.0, &cfg.1, &mut cfg_bytes);
    push_section(&mut blob, &cfg_bytes).unwrap();

    for (i, regs) in vcpu_regs.iter().enumerate() {
        let mp = KvmMpState { mp_state: i as u32 };
        let ev = KvmVcpuEvents {
            ext_dabt_pending: u8::from(i == 1),
            ..KvmVcpuEvents::default()
        };
        push_uapi_section(&mut blob, &mp).unwrap();
        push_uapi_section(&mut blob, &ev).unwrap();
        let pairs: Vec<(u64, &[u8])> = regs.iter().map(|(id, v)| (*id, v.as_slice())).collect();
        push_section(&mut blob, &encode_reg_section(&pairs)).unwrap();
    }

    encode_gic_dist(dist, &mut blob).unwrap();
    for (r, c) in redists.iter().zip(cpus) {
        encode_gic_redist(r, &mut blob).unwrap();
        encode_gic_cpu_sysregs(c, &mut blob).unwrap();
    }
    encode_gic_line_levels(levels, &mut blob).unwrap();
    blob
}

#[test]
fn decode_state_synthetic_full_blob_roundtrip_and_negative_matrix() {
    let cfg = (
        Arm64VmConfig {
            ipa_bits: 40,
            gic_dist_addr: 0x0800_0000,
            gic_redist_addr: 0x080a_0000,
            cpu_tag: None,
        },
        vec![Arm64VcpuConfig; 2],
    );
    let vcpu_regs = vec![
        vec![
            (
                KVM_REG_ARM64_SYSREG_MPIDR_EL1,
                0x8000_0000u64.to_le_bytes().to_vec(),
            ),
            (KVM_REG_ARM_TIMER_CTL, 0x0000_0001u64.to_le_bytes().to_vec()),
        ],
        vec![(
            KVM_REG_ARM64_SYSREG_MPIDR_EL1,
            0x8000_0001u64.to_le_bytes().to_vec(),
        )],
    ];
    let dist = synthetic_gic_dist();
    let redists = vec![synthetic_gic_redist(0), synthetic_gic_redist(1)];
    let cpus = vec![synthetic_gic_cpu_sysregs(4), synthetic_gic_cpu_sysregs(5)];
    let levels = GicLineLevelsState {
        ppi_levels: vec![0x0000_0010, 0x0000_0020],
        spi_levels: [0x1111_1111, 0x2222_2222, 0x3333_3333],
    };

    let blob = build_synthetic_blob(&cfg, &vcpu_regs, &dist, &redists, &cpus, &levels);
    let decoded = decode_state(&blob, &cfg).expect("synthetic blob roundtrip");
    assert_eq!(decoded.vcpus.len(), 2);
    assert_eq!(decoded.vcpus[0].mp_state.mp_state, 0);
    assert_eq!(decoded.vcpus[1].mp_state.mp_state, 1);
    assert_eq!(decoded.vcpus[0].events.ext_dabt_pending, 0);
    assert_eq!(decoded.vcpus[1].events.ext_dabt_pending, 1);
    assert_eq!(decoded.vcpus[0].regs.len(), 2);
    assert_eq!(decoded.vcpus[0].regs[0].id, KVM_REG_ARM64_SYSREG_MPIDR_EL1);
    assert_eq!(decoded.vcpus[0].regs[0].value, 0x8000_0000u64.to_le_bytes());
    assert_eq!(decoded.vcpus[1].regs.len(), 1);
    assert_eq!(decoded.gic_dist, dist);
    assert_eq!(decoded.gic_redists, redists);
    assert_eq!(decoded.gic_cpu_sysregs, cpus);
    assert_eq!(decoded.gic_line_levels, levels);

    // 1. Config mismatch rejected.
    let mut wrong_cfg = cfg.clone();
    wrong_cfg.0.ipa_bits = 44;
    assert_eq!(
        decode_state(&blob, &wrong_cfg).err(),
        Some(PlatformError::InvalidArgument)
    );

    // 2. Trailing byte in top-level blob rejected.
    let mut trailing_top = blob.clone();
    trailing_top.push(0);
    assert_eq!(
        decode_state(&trailing_top, &cfg).err(),
        Some(PlatformError::InvalidArgument)
    );

    // 3. Disallowed reg_id rejected.
    let bad_reg_id = KVM_REG_ARM64 | (0x1fu64 << KVM_REG_ARM_COPROC_SHIFT);
    let mut bad_id_regs = vcpu_regs.clone();
    bad_id_regs[0] = vec![(bad_reg_id, vec![0u8; 8])];
    let bad_id_blob = build_synthetic_blob(&cfg, &bad_id_regs, &dist, &redists, &cpus, &levels);
    assert_eq!(
        decode_state(&bad_id_blob, &cfg).err(),
        Some(PlatformError::InvalidArgument)
    );

    // 4. Mismatched val_len != reg_size_bytes(id) rejected.
    let mut bad_len_regs = vcpu_regs.clone();
    bad_len_regs[0] = vec![(KVM_REG_ARM64_SYSREG_MPIDR_EL1, vec![0u8; 4])];
    let bad_len_blob = build_synthetic_blob(&cfg, &bad_len_regs, &dist, &redists, &cpus, &levels);
    assert_eq!(
        decode_state(&bad_len_blob, &cfg).err(),
        Some(PlatformError::InvalidArgument)
    );

    // 5. Trailing byte inside vCPU reg section rejected.
    let mut trailing_reg_blob = Vec::new();
    trailing_reg_blob.extend_from_slice(STATE_MAGIC);
    let mut cfg_bytes = Vec::new();
    encode_config(&cfg.0, &cfg.1, &mut cfg_bytes);
    push_section(&mut trailing_reg_blob, &cfg_bytes).unwrap();
    for (i, regs) in vcpu_regs.iter().enumerate() {
        push_uapi_section(&mut trailing_reg_blob, &KvmMpState::default()).unwrap();
        push_uapi_section(&mut trailing_reg_blob, &KvmVcpuEvents::default()).unwrap();
        let pairs: Vec<(u64, &[u8])> = regs.iter().map(|(id, v)| (*id, v.as_slice())).collect();
        let mut reg_sec = encode_reg_section(&pairs);
        if i == 0 {
            reg_sec.push(0xaa);
        }
        push_section(&mut trailing_reg_blob, &reg_sec).unwrap();
    }
    encode_gic_dist(&dist, &mut trailing_reg_blob).unwrap();
    for (r, c) in redists.iter().zip(&cpus) {
        encode_gic_redist(r, &mut trailing_reg_blob).unwrap();
        encode_gic_cpu_sysregs(c, &mut trailing_reg_blob).unwrap();
    }
    encode_gic_line_levels(&levels, &mut trailing_reg_blob).unwrap();
    assert_eq!(
        decode_state(&trailing_reg_blob, &cfg).err(),
        Some(PlatformError::InvalidArgument)
    );

    // 6. Invalid ap_count in decode_gic_cpu_sysregs rejected.
    let mut bad_cpu = synthetic_gic_cpu_sysregs(4); // ctlr expects ap_count == 1
    bad_cpu.ap0r.push(0x999);
    bad_cpu.ap1r.push(0xaaa);
    let mut bad_cpu_sec = Vec::new();
    encode_gic_cpu_sysregs(&bad_cpu, &mut bad_cpu_sec).unwrap();
    assert_eq!(
        decode_gic_cpu_sysregs(&bad_cpu_sec[4..]),
        Err(PlatformError::InvalidArgument)
    );

    // 7. Truncated and trailing-byte GIC dist / redist / cpu_sysregs / line-levels sections rejected.
    let mut dist_sec = Vec::new();
    encode_gic_dist(&dist, &mut dist_sec).unwrap();
    let dist_body = &dist_sec[4..];
    assert_eq!(
        decode_gic_dist(&dist_body[..dist_body.len() - 1]),
        Err(PlatformError::InvalidArgument)
    );
    let mut dist_extra = dist_body.to_vec();
    dist_extra.push(0);
    assert_eq!(
        decode_gic_dist(&dist_extra),
        Err(PlatformError::InvalidArgument)
    );

    let mut redist_sec = Vec::new();
    encode_gic_redist(&redists[0], &mut redist_sec).unwrap();
    let redist_body = &redist_sec[4..];
    assert_eq!(
        decode_gic_redist(&redist_body[..redist_body.len() - 1]),
        Err(PlatformError::InvalidArgument)
    );
    let mut redist_extra = redist_body.to_vec();
    redist_extra.push(0);
    assert_eq!(
        decode_gic_redist(&redist_extra),
        Err(PlatformError::InvalidArgument)
    );

    let mut cpu_sec = Vec::new();
    encode_gic_cpu_sysregs(&cpus[0], &mut cpu_sec).unwrap();
    let cpu_body = &cpu_sec[4..];
    assert_eq!(
        decode_gic_cpu_sysregs(&cpu_body[..cpu_body.len() - 1]),
        Err(PlatformError::InvalidArgument)
    );
    let mut cpu_extra = cpu_body.to_vec();
    cpu_extra.push(0);
    assert_eq!(
        decode_gic_cpu_sysregs(&cpu_extra),
        Err(PlatformError::InvalidArgument)
    );

    let mut levels_sec = Vec::new();
    encode_gic_line_levels(&levels, &mut levels_sec).unwrap();
    let levels_body = &levels_sec[4..];
    assert_eq!(
        decode_gic_line_levels(&levels_body[..levels_body.len() - 1], 2),
        Err(PlatformError::InvalidArgument)
    );
    let mut levels_extra = levels_body.to_vec();
    levels_extra.push(0);
    assert_eq!(
        decode_gic_line_levels(&levels_extra, 2),
        Err(PlatformError::InvalidArgument)
    );
}
