use super::*;
use crate::{Kvm, MachineArch};

#[test]
fn select_save_msrs_excludes_stripped_feature_msrs() {
    let listed = [
        0x0000_0010,
        0x0000_00e1, // IA32_UMWAIT_CONTROL (stripped)
        0x0000_0122, // IA32_TSX_CTRL (stripped)
        0x0000_0140,
        0x0000_01c4, // IA32_XFD (stripped)
        0x0000_01c5, // IA32_XFD_ERR (stripped)
        0x4b56_4d02, // MSR_KVM_ASYNC_PF_EN (stripped)
        0x4b56_4d05, // MSR_KVM_POLL_CONTROL (stripped)
        0x4b56_4d06, // MSR_KVM_ASYNC_PF_INT (stripped)
    ];
    let selected = select_save_msrs(&listed);
    assert_eq!(selected[..2], [0x0000_0010, 0x0000_0140]);
    assert_eq!(selected[2..], *ALWAYS_SAVED_MSRS);
}

#[test]
fn encode_and_decode_config_round_trip_with_cpu_tags() {
    for tag in [
        None,
        Some(CpuGenTag::IntelIceLake),
        Some(CpuGenTag::IntelSapphireRapids),
        Some(CpuGenTag::AmdZen4),
        Some(CpuGenTag::AmdZen5),
    ] {
        let vm_cfg = X86_64VmConfig { cpu_tag: tag };
        let vcpus = vec![X86_64VcpuConfig; 2];
        let mut buf = Vec::new();
        encode_config(&vm_cfg, &vcpus, &mut buf);
        assert_eq!(buf.len(), 13);
        assert_eq!(decode_config(&buf), Ok((vm_cfg, vcpus)));
    }
    let mut bad_tag = Vec::new();
    encode_config(
        &X86_64VmConfig::default(),
        &[X86_64VcpuConfig],
        &mut bad_tag,
    );
    bad_tag[12] = 99;
    assert_eq!(decode_config(&bad_tag), Err(PlatformError::InvalidArgument));
}

#[test]
fn machine_view_is_the_same_for_any_number_of_vcpus() {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping machine view test: /dev/kvm unavailable");
            return;
        }
        Err(e) => panic!("open KVM: {e}"),
    };
    let one = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).unwrap();
    let three = X86_64::build(
        &kvm,
        &X86_64VmConfig::default(),
        &[X86_64VcpuConfig, X86_64VcpuConfig, X86_64VcpuConfig],
    )
    .unwrap();
    assert!(!X86_64::machine_view(&one).is_empty());
    assert_eq!(X86_64::machine_view(&one), X86_64::machine_view(&three));
}

#[test]
fn decoder_refuses_unreadable_tsc_frequencies() {
    let config = (X86_64VmConfig::default(), vec![X86_64VcpuConfig]);
    let mut bytes = STATE_MAGIC.to_vec();
    let mut cfg = Vec::new();
    encode_config(&config.0, &config.1, &mut cfg);
    push_section(&mut bytes, &cfg).unwrap();
    push_uapi_section(&mut bytes, &KvmClockData::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmPitState2::default()).unwrap();
    for chip_id in IRQCHIP_IDS {
        push_uapi_section(
            &mut bytes,
            &KvmIrqchip {
                chip_id,
                ..Default::default()
            },
        )
        .unwrap();
    }
    push_uapi_section(&mut bytes, &KvmMpState::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmRegs::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmSregs::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmXcrs::default()).unwrap();
    push_section(&mut bytes, &[0; KVM_XSAVE_MAX_SIZE]).unwrap();
    push_uapi_section(&mut bytes, &KvmLapicState::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmVcpuEvents::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmDebugregs::default()).unwrap();
    push_section(&mut bytes, &0u32.to_le_bytes()).unwrap();
    push_section(&mut bytes, &1u32.to_le_bytes()).unwrap();

    let end = bytes.len();
    for (rate, expected) in [
        (1, Ok(1)),
        (0, Err(PlatformError::InvalidArgument)),
        (i32::MAX as u32, Ok(i32::MAX as u32)),
        (i32::MAX as u32 + 1, Err(PlatformError::InvalidArgument)),
    ] {
        bytes[end - 4..].copy_from_slice(&rate.to_le_bytes());
        assert_eq!(
            decode_state(&bytes, &config, KVM_XSAVE_MAX_SIZE, &[]).map(|s| s.tsc_khz),
            expected
        );
    }
}

fn kvm_with_tsc_control() -> Option<Kvm> {
    const KVM_CAP_TSC_CONTROL: c_long = 60;
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping TSC scaling test: /dev/kvm unavailable");
            return None;
        }
        Err(e) => panic!("open KVM: {e}"),
    };
    if kvm.check_extension(KVM_CAP_TSC_CONTROL) <= 0 {
        eprintln!("skipping TSC scaling test: KVM_CAP_TSC_CONTROL unavailable");
        return None;
    }
    Some(kvm)
}

#[test]
fn refused_tsc_frequency_reports_the_host_frequency() {
    let Some(kvm) = kvm_with_tsc_control() else {
        return;
    };
    let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).unwrap();
    let vcpu = machine.vcpus[0].lock().unwrap();
    let fd = vcpu.as_raw_fd();
    let host = tsc_khz(fd).unwrap();
    assert_eq!(
        set_tsc_khz(fd, u32::MAX),
        Err(MachineRestoreError::Mismatch(
            MachineMismatch::TscFrequency {
                saved: u32::MAX,
                host: Ok(host)
            }
        ))
    );
}

#[test]
fn restore_scales_every_vcpu_to_the_saved_frequency() {
    let Some(kvm) = kvm_with_tsc_control() else {
        return;
    };
    let build = || {
        X86_64::build(
            &kvm,
            &X86_64VmConfig::default(),
            &[X86_64VcpuConfig, X86_64VcpuConfig],
        )
        .unwrap()
    };
    let src = build();
    let scaled = tsc_khz(src.vcpus[0].lock().unwrap().as_raw_fd()).unwrap() / 2;
    for vcpu in &src.vcpus {
        kvm_ioctl(
            vcpu.lock().unwrap().as_raw_fd(),
            KVM_SET_TSC_KHZ,
            scaled.into(),
        )
        .unwrap();
    }
    let mut state = Vec::new();
    save(&src, &mut state).unwrap();
    let dest = build();
    X86_64::prepare_restore(&dest, X86_64::machine_view(&src), &state).unwrap();
    X86_64::restore_state(&dest, &state).unwrap();
    let mut restored = Vec::new();
    save(&dest, &mut restored).unwrap();
    let tsc_values = |bytes: &[u8]| {
        decode_state(
            bytes,
            &src.config,
            src.irqchip.xsave_size,
            &src.irqchip.save_msrs,
        )
        .unwrap()
        .vcpus
        .into_iter()
        .map(|v| v.msrs.into_iter().find(|&(idx, _)| idx == 0x10).unwrap().1)
        .collect::<Vec<_>>()
    };
    for (i, (before, after)) in tsc_values(&state)
        .into_iter()
        .zip(tsc_values(&restored))
        .enumerate()
    {
        let delta = before.abs_diff(after);
        assert!(
            delta < 5_000 * u64::from(scaled),
            "vCPU {i}: TSC moved by {delta} ticks at {scaled} kHz"
        );
    }
    for vcpu in &dest.vcpus {
        assert_eq!(tsc_khz(vcpu.lock().unwrap().as_raw_fd()).unwrap(), scaled);
    }
}

#[test]
fn mce_control_msrs_are_selected_when_kvm_lists_them() {
    const MCG_STATUS: u32 = 0x0000_017a;
    const MCG_CTL: u32 = 0x0000_017b;
    let listed = [0x10, 0x176, MCG_STATUS, MCG_CTL, 0x1a0];
    let selected = select_save_msrs(&listed);
    assert_eq!(selected[..5], listed);
    assert_eq!(selected[5..], *ALWAYS_SAVED_MSRS);

    let without_mce = select_save_msrs(&[0x10, 0x176, 0x1a0]);
    assert!(!without_mce.contains(&MCG_STATUS));
    assert!(!without_mce.contains(&MCG_CTL));
}

#[test]
fn restore_preserves_listed_mce_control_msrs() {
    const MCG_STATUS: u32 = 0x0000_017a;
    const MCG_CTL: u32 = 0x0000_017b;
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping MCE MSR test: /dev/kvm unavailable");
            return;
        }
        Err(e) => panic!("open KVM: {e}"),
    };
    let src = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).unwrap();
    if !src.irqchip.save_msrs.contains(&MCG_STATUS) {
        eprintln!("skipping MCE MSR test: KVM does not list IA32_MCG_STATUS");
        return;
    }
    assert!(
        src.irqchip.save_msrs.contains(&MCG_CTL),
        "KVM listed IA32_MCG_STATUS without IA32_MCG_CTL"
    );

    let read_msr = |fd: RawFd, index: u32| -> u64 {
        let mut one = [1u64, u64::from(index), 0];
        let count = kvm_ioctl(fd, KVM_GET_MSRS, one.as_mut_ptr() as c_long).unwrap();
        assert_eq!(count, 1);
        one[2]
    };
    let write_msr = |fd: RawFd, index: u32, val: u64| {
        let one = [1u64, u64::from(index), val];
        let count = kvm_ioctl(fd, KVM_SET_MSRS, one.as_ptr() as c_long).unwrap();
        assert_eq!(count, 1);
    };

    // Write a non-zero IA32_MCG_STATUS (RIPV | MCIP = 0x5) on src, save, and restore to dest.
    let expected_status = 0x5u64;
    let expected_ctl = {
        let vcpu = src.vcpus[0].lock().unwrap();
        write_msr(vcpu.as_raw_fd(), MCG_STATUS, expected_status);
        assert_eq!(read_msr(vcpu.as_raw_fd(), MCG_STATUS), expected_status);
        read_msr(vcpu.as_raw_fd(), MCG_CTL)
    };

    let mut state = Vec::new();
    save(&src, &mut state).unwrap();

    let dest = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).unwrap();
    X86_64::prepare_restore(&dest, X86_64::machine_view(&src), &state).unwrap();
    X86_64::restore_state(&dest, &state).unwrap();

    let dest_vcpu = dest.vcpus[0].lock().unwrap();
    assert_eq!(read_msr(dest_vcpu.as_raw_fd(), MCG_STATUS), expected_status);
    assert_eq!(read_msr(dest_vcpu.as_raw_fd(), MCG_CTL), expected_ctl);
}

fn build_synthetic_state(
    vcpu_count: usize,
    sregs: &KvmSregs,
    msrs: &[(u32, u64)],
    xsave_size: usize,
    tsc_khz_val: u32,
) -> Vec<u8> {
    let config = (
        X86_64VmConfig::default(),
        vec![X86_64VcpuConfig; vcpu_count],
    );
    let mut bytes = STATE_MAGIC.to_vec();
    let mut cfg = Vec::new();
    encode_config(&config.0, &config.1, &mut cfg);
    push_section(&mut bytes, &cfg).unwrap();
    push_uapi_section(&mut bytes, &KvmClockData::default()).unwrap();
    push_uapi_section(&mut bytes, &KvmPitState2::default()).unwrap();
    for chip_id in IRQCHIP_IDS {
        push_uapi_section(
            &mut bytes,
            &KvmIrqchip {
                chip_id,
                ..Default::default()
            },
        )
        .unwrap();
    }
    for _ in 0..vcpu_count {
        push_uapi_section(&mut bytes, &KvmMpState::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmRegs::default()).unwrap();
        push_uapi_section(&mut bytes, sregs).unwrap();
        push_uapi_section(&mut bytes, &KvmXcrs::default()).unwrap();
        push_section(&mut bytes, &vec![0u8; xsave_size]).unwrap();
        push_uapi_section(&mut bytes, &KvmLapicState::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmVcpuEvents::default()).unwrap();
        push_uapi_section(&mut bytes, &KvmDebugregs::default()).unwrap();
        let mut msr_sec = Vec::new();
        msr_sec.extend_from_slice(&(msrs.len() as u32).to_le_bytes());
        for &(idx, val) in msrs {
            msr_sec.extend_from_slice(&idx.to_le_bytes());
            msr_sec.extend_from_slice(&val.to_le_bytes());
        }
        push_section(&mut bytes, &msr_sec).unwrap();
    }
    push_section(&mut bytes, &tsc_khz_val.to_le_bytes()).unwrap();
    bytes
}

#[test]
fn decode_state_rejects_malformed_blobs() {
    let config = (X86_64VmConfig::default(), vec![X86_64VcpuConfig]);
    let expected_msrs = [WALL_CLOCK_NEW, SYSTEM_TIME_NEW];
    let valid = build_synthetic_state(
        1,
        &KvmSregs::default(),
        &[(WALL_CLOCK_NEW, 0), (SYSTEM_TIME_NEW, 0)],
        KVM_XSAVE_MAX_SIZE,
        2_000_000,
    );
    assert!(decode_state(&valid, &config, KVM_XSAVE_MAX_SIZE, &expected_msrs).is_ok());

    // Bad magic.
    let mut bad_magic = valid.clone();
    bad_magic[0] ^= 0xff;
    assert_eq!(
        decode_state(&bad_magic, &config, KVM_XSAVE_MAX_SIZE, &expected_msrs).err(),
        Some(PlatformError::InvalidArgument)
    );

    // Config mismatch (blob has 2 vCPUs, caller expects 1).
    let two_vcpu = build_synthetic_state(
        2,
        &KvmSregs::default(),
        &[(WALL_CLOCK_NEW, 0), (SYSTEM_TIME_NEW, 0)],
        KVM_XSAVE_MAX_SIZE,
        2_000_000,
    );
    assert_eq!(
        decode_state(&two_vcpu, &config, KVM_XSAVE_MAX_SIZE, &expected_msrs).err(),
        Some(PlatformError::InvalidArgument)
    );

    // Wrong XSAVE size.
    assert_eq!(
        decode_state(&valid, &config, KVM_XSAVE_MAX_SIZE + 64, &expected_msrs).err(),
        Some(PlatformError::InvalidArgument)
    );

    // Wrong MSR count.
    assert_eq!(
        decode_state(&valid, &config, KVM_XSAVE_MAX_SIZE, &[WALL_CLOCK_NEW]).err(),
        Some(PlatformError::InvalidArgument)
    );

    // Wrong MSR index ordering.
    assert_eq!(
        decode_state(
            &valid,
            &config,
            KVM_XSAVE_MAX_SIZE,
            &[SYSTEM_TIME_NEW, WALL_CLOCK_NEW],
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );

    // Trailing bytes.
    let mut with_trailing = valid.clone();
    with_trailing.push(0);
    assert_eq!(
        decode_state(&with_trailing, &config, KVM_XSAVE_MAX_SIZE, &expected_msrs).err(),
        Some(PlatformError::InvalidArgument)
    );

    // Truncated blob.
    assert_eq!(
        decode_state(
            &valid[..valid.len() - 1],
            &config,
            KVM_XSAVE_MAX_SIZE,
            &expected_msrs,
        )
        .err(),
        Some(PlatformError::InvalidArgument)
    );
}

#[test]
fn restore_guest_ranges_reports_pae_and_pvclock_pages() {
    use super::super::machine::{CR0_PG, CR4_PAE, EFER_LMA};

    let config = (X86_64VmConfig::default(), vec![X86_64VcpuConfig]);
    let msr_list = [WALL_CLOCK_NEW, SYSTEM_TIME_NEW];
    let view = super::super::machine_view::encode(&mut [], &msr_list, KVM_XSAVE_MAX_SIZE as u32);

    // Legacy PAE paging + enabled wall clock + in-page system time.
    let pae_sregs = KvmSregs {
        cr0: CR0_PG,
        cr4: CR4_PAE,
        efer: 0,
        cr3: 0x2000 | 0x1f,
        ..KvmSregs::default()
    };
    let state = build_synthetic_state(
        1,
        &pae_sregs,
        &[(WALL_CLOCK_NEW, 0x3000), (SYSTEM_TIME_NEW, 0x4000 | 1)],
        KVM_XSAVE_MAX_SIZE,
        2_000_000,
    );
    assert_eq!(
        X86_64::restore_guest_ranges(&config, &view, &state),
        Ok(vec![(0x2000, 32), (0x3000, 12), (0x4000, 32)])
    );

    // Long mode (EFER.LMA set), wall clock zero, system time straddling page boundary -> empty.
    let lm_sregs = KvmSregs {
        cr0: CR0_PG,
        cr4: CR4_PAE,
        efer: EFER_LMA,
        cr3: 0x2000,
        ..KvmSregs::default()
    };
    let state_empty = build_synthetic_state(
        1,
        &lm_sregs,
        &[(WALL_CLOCK_NEW, 0), (SYSTEM_TIME_NEW, 0x4ff0 | 1)],
        KVM_XSAVE_MAX_SIZE,
        2_000_000,
    );
    assert_eq!(
        X86_64::restore_guest_ranges(&config, &view, &state_empty),
        Ok(Vec::new())
    );
}

#[test]
fn x86_64_in_place_rollback_resets_executed_vcpu_and_rejects_tampered_view() {
    use std::sync::Arc;

    use super::super::super::guest_ram::GuestRam;
    use super::super::super::machine::{MachineRestoreError, VcpuFd, VmExit};
    use super::super::machine::X86_64BootState;

    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping x86_64 in-place rollback test: /dev/kvm unavailable");
            return;
        }
        Err(e) => panic!("open KVM: {e}"),
    };

    let m = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig]).unwrap();
    let ram = Arc::new(GuestRam::reserve(64 * 1024).unwrap());
    m.vm.set_ram(0, 0, &ram, false).unwrap();

    // Real-mode snippet at 0x1000:
    //   mov al, 0x41; out 0xe9, al
    //   mov al, 0x42; out 0xe9, al
    //   mov al, 0x43; out 0xe9, al
    let code: [u8; 12] = [
        0xb0, 0x41, 0xe6, 0xe9, 0xb0, 0x42, 0xe6, 0xe9, 0xb0, 0x43, 0xe6, 0xe9,
    ];
    ram.write(0x1000, &code).unwrap();

    X86_64::set_boot_state(
        &m,
        &X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: None,
        },
    )
    .unwrap();

    // Step 1: execute first `out 0xe9, 0x41`.
    let exit1 = m.vcpus[0].run().unwrap();
    assert!(matches!(
        exit1,
        VmExit::Pio {
            port: 0xe9,
            write: true,
            data: [0x41, ..],
            ..
        }
    ));
    assert!(m.vcpus.iter().any(VcpuFd::has_run));
    assert_eq!(m.vcpus[0].settle().unwrap(), None);

    // Save snapshot right after the first PIO (RIP now points to `mov al, 0x42`).
    let mut saved = Vec::new();
    X86_64::save(&m, &mut saved).unwrap();
    let view = X86_64::machine_view(&m).to_vec();

    // Fresh-only `prepare_restore` MUST refuse an already-run vCPU, whereas `prepare_rollback` accepts it.
    assert!(X86_64::prepare_restore(&m, &view, &saved).is_err());

    // Tampered machine view MUST be rejected by `prepare_rollback`.
    let mut bad_view = view.clone();
    bad_view[0] ^= 0xff;
    assert!(matches!(
        X86_64::prepare_rollback(&m, &bad_view, &saved),
        Err(MachineRestoreError::Platform(_)) | Err(MachineRestoreError::Mismatch(_))
    ));

    // Step 2: advance past second `out 0xe9, 0x42` into `hlt`.
    let exit2 = m.vcpus[0].run().unwrap();
    assert!(matches!(
        exit2,
        VmExit::Pio {
            port: 0xe9,
            write: true,
            data: [0x42, ..],
            ..
        }
    ));
    let exit3 = m.vcpus[0].run().unwrap();
    assert!(matches!(
        exit3,
        VmExit::Pio {
            port: 0xe9,
            write: true,
            data: [0x43, ..],
            ..
        }
    ));
    assert_eq!(m.vcpus[0].settle().unwrap(), None);

    // Step 3: roll the SAME executed vCPU back in place to the saved checkpoint!
    X86_64::prepare_rollback(&m, &view, &saved).expect("prepare_rollback");
    X86_64::restore_state_in_place(&m, &saved).expect("restore_state_in_place");

    // Next `run()` MUST replay `out 0xe9, 0x42` (NOT continue past `0x43`!).
    let replay = m.vcpus[0].run().unwrap();
    assert!(matches!(
        replay,
        VmExit::Pio {
            port: 0xe9,
            write: true,
            data: [0x42, ..],
            ..
        }
    ));
}
