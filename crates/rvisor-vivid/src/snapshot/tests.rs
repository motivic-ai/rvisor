use super::*;
use crate::block::VIRTIO_ID_BLOCK;
use crate::console::VIRTIO_ID_CONSOLE;
use crate::machine::VividArch;
use crate::mmio::{
    INTERRUPT_VRING, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    VIRTIO_F_VERSION_1,
};
use crate::pmem::PMEM_ALIGN;

#[cfg(target_arch = "x86_64")]
type HostArch = rvisor_kernel_platform::kvm::x86_64::X86_64;
#[cfg(target_arch = "x86_64")]
const OTHER_ARCH_MAGIC: &[u8; 8] = b"RVVMDA64";

#[cfg(target_arch = "aarch64")]
type HostArch = rvisor_kernel_platform::kvm::arm64::Arm64;
#[cfg(target_arch = "aarch64")]
const OTHER_ARCH_MAGIC: &[u8; 8] = b"RVVMDX64";

fn sample_with_disk() -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
    let cfg = MachineSnapshotConfig {
        ram_bytes: 64 * 1024 * 1024,
        vcpus: 2,
        console_output_capacity: 4096,
        console_input_capacity: 2048,
        console_input_queue_size: 16,
        root_disk: Some(DiskSnapshotConfig {
            sectors: 128,
            read_only: true,
            queue_size: 64,
        }),
        agent_channel: None,
        extra_disks: Vec::new(),
        mapped: Vec::new(),
        net: None,
    };
    let platform_cfg = b"RVXC0002\x02\x00\x00\x00\x00".to_vec();
    let isa = vec![0xaa, 0xbb, 0xcc, 0xdd];
    let devices = DeviceSnapshotState {
        serial: Serial8250State {
            dll: 0x01,
            dlm: 0x02,
            ier: 0x05,
            fifo_enabled: true,
            lcr: 0x83,
            mcr: 0x1b,
            scr: 0x5c,
        },
        transports: vec![
            MmioTransportState {
                device_type: VIRTIO_ID_CONSOLE,
                status: STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
                device_features_sel: 1,
                driver_features_sel: 1,
                driver_features: VIRTIO_F_VERSION_1,
                unsupported_driver_features: false,
                queue_sel: 1,
                interrupt_status: INTERRUPT_VRING,
                config_generation: 0,
                queues: vec![
                    QueueState {
                        configured_size: 16,
                        ready: true,
                        faulted: false,
                        desc_table: GuestAddress(0x10_0000),
                        avail_ring: GuestAddress(0x10_1000),
                        used_ring: GuestAddress(0x10_2000),
                        next_avail: 3,
                        next_used: 3,
                    },
                    QueueState {
                        configured_size: 32,
                        ready: true,
                        faulted: false,
                        desc_table: GuestAddress(0x10_4000),
                        avail_ring: GuestAddress(0x10_5000),
                        used_ring: GuestAddress(0x10_6000),
                        next_avail: 42,
                        next_used: 42,
                    },
                ],
            },
            MmioTransportState {
                device_type: VIRTIO_ID_BLOCK,
                status: STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
                device_features_sel: 0,
                driver_features_sel: 0,
                driver_features: VIRTIO_F_VERSION_1,
                unsupported_driver_features: false,
                queue_sel: 0,
                interrupt_status: 0,
                config_generation: 0,
                queues: vec![QueueState {
                    configured_size: 64,
                    ready: true,
                    faulted: false,
                    desc_table: GuestAddress(0x20_0000),
                    avail_ring: GuestAddress(0x20_1000),
                    used_ring: GuestAddress(0x20_2000),
                    next_avail: 7,
                    next_used: 7,
                }],
            },
        ],
    };
    (cfg, platform_cfg, isa, devices)
}

#[cfg(target_arch = "x86_64")]
#[test]
fn restore_touched_ranges_from_edited_state_without_kvm() {
    use crate::x86_64::{
        X86_64Machine,
        layout::{MMIO_WINDOW_END, MMIO_WINDOW_START, RAM_ALIGN},
    };
    use rvisor_kernel_core::PlatformError;

    let (mut cfg, platform, _, devices) = sample_with_disk();
    cfg.ram_bytes = MMIO_WINDOW_START + RAM_ALIGN;
    let view: Vec<u8> = [4096u32, 0, 0x4b56_4d00, 0x4b56_4d01]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let mut isa = b"RVVX0002".to_vec();
    push_section(&mut isa, &platform).unwrap();
    push_section(&mut isa, &[0; 48]).unwrap(); // clock
    push_section(&mut isa, &[0; 112]).unwrap(); // PIT
    for id in 0..3 {
        let mut chip = [0; 520];
        chip[0] = id;
        push_section(&mut isa, &chip).unwrap();
    }
    let mut clocks = Vec::new();
    let mut sregs = Vec::new();
    for _ in 0..2 {
        // mp_state, regs, sregs, xcrs, xsave, lapic, events, debugregs
        for len in [4, 144, 312, 392, 4096, 1024, 64, 128] {
            if len == 312 {
                sregs.push(isa.len() + 4);
            }
            push_section(&mut isa, &vec![0; len]).unwrap();
        }
        let mut msrs = 2u32.to_le_bytes().to_vec();
        for index in [0x4b56_4d00u32, 0x4b56_4d01] {
            msrs.extend(index.to_le_bytes());
            clocks.push(isa.len() + 4 + msrs.len());
            msrs.extend(0u64.to_le_bytes());
        }
        push_section(&mut isa, &msrs).unwrap();
    }
    push_section(&mut isa, &1u32.to_le_bytes()).unwrap();
    let encode =
        |isa: &[u8]| encode_snapshot(X86_64_MAGIC, &cfg, &platform, isa, &devices, &view).unwrap();
    let ranges = |isa: &[u8]| X86_64Machine::restore_touched_ranges(&encode(isa));
    let high = MMIO_WINDOW_END;
    let hole = MMIO_WINDOW_START;
    for (values, expected) in [
        ([0, 0, 0, 0], vec![]),
        ([hole, 0x2000, high + RAM_ALIGN, u64::MAX], vec![]),
        ([0, 1, 0, 0], vec![(0, 4096)]), // enabled system time at GPA zero
        ([0, 0x6ff1, 0, 0], vec![]),     // system time would straddle
        ([0, 0x6fe1, 0, 0], vec![(0x6000, 4096)]), // the last address at which it fits
        ([0, 0x6fe3, 0, 0], vec![]),
        ([high + 0x1ff8, 0, 0, 0], vec![(hole + 0x1000, 8192)]),
        (
            [high + RAM_ALIGN - 1, 0, 0, 0],
            vec![(hole + RAM_ALIGN - 4096, 4096)],
        ),
        (
            [high + 0x2010, 0x3001, 0x4014, high + 0x2081],
            vec![(0x3000, 8192), (hole + 0x2000, 4096)],
        ),
    ] {
        for (&pos, value) in clocks.iter().zip(values) {
            isa[pos..pos + 8].copy_from_slice(&value.to_le_bytes());
        }
        assert_eq!(ranges(&isa), Ok(expected), "saved MSRs {values:x?}");
    }

    for &pos in &clocks {
        isa[pos..pos + 8].fill(0);
    }
    // CR3 is a source only in legacy PAE paging. Exercise the second vCPU alone.
    let sr = sregs[1];
    isa[sr + 240..sr + 248].copy_from_slice(&(high + 0x2340).to_le_bytes());
    for (pg, pae, long, expected) in [
        (true, true, false, vec![(hole + 0x2000, 4096)]),
        (true, true, true, vec![]),
        (false, true, false, vec![]),
        (true, false, false, vec![]),
    ] {
        // CR0.PE stays set: KVM refuses paging without protection.
        isa[sr + 224..sr + 232].copy_from_slice(&(u64::from(pg) << 31 | 1).to_le_bytes());
        isa[sr + 248..sr + 256].copy_from_slice(&(u64::from(pae) << 5).to_le_bytes());
        isa[sr + 264..sr + 272].copy_from_slice(&(u64::from(long) << 10).to_le_bytes());
        assert_eq!(ranges(&isa), Ok(expected));
    }

    // The ISA section has a valid envelope but an invalid TSC frequency.
    let end = isa.len();
    isa[end - 4..].fill(0);
    assert_eq!(
        ranges(&isa),
        Err(Error::Platform(PlatformError::InvalidArgument))
    );
    let mut state = encode(&isa);
    state[12] ^= 1;
    assert_eq!(
        X86_64Machine::restore_touched_ranges(&state),
        Err(Error::SnapshotMalformed("machine view digest mismatch"))
    );
}

#[test]
fn snapshot_codec_round_trips_with_and_without_root_disk() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode with disk");
    let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
        .expect("decode with disk");
    assert_eq!(decoded.config, cfg);
    assert_eq!(decoded.platform_config, platform_cfg.as_slice());
    assert_eq!(decoded.isa_state, isa.as_slice());
    assert_eq!(decoded.machine_view, b"view");
    assert_eq!(decoded.devices, devices);

    let mut cfg_no_disk = cfg.clone();
    cfg_no_disk.root_disk = None;
    let mut dev_no_disk = devices;
    dev_no_disk.transports.truncate(1);
    let blob2 = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg_no_disk,
        &platform_cfg,
        &isa,
        &dev_no_disk,
        b"view",
    )
    .expect("encode without disk");
    let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
        .expect("decode without disk");
    assert_eq!(decoded2.config, cfg_no_disk);
    assert_eq!(decoded2.devices, dev_no_disk);
}

#[test]
fn snapshot_header_carries_sha256_of_magic_and_view() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    for (magic, view) in [(X86_64_MAGIC, b"view".as_slice()), (ARM64_MAGIC, &[][..])] {
        let blob = encode_snapshot(magic, &cfg, &platform_cfg, &isa, &devices, view).unwrap();
        let expected: [u8; 32] = Sha256::digest([magic.as_slice(), view].concat()).into();
        assert_eq!(&blob[12..44], expected);
        assert_eq!(snapshot_view_digest(&blob[..44]), Some(expected));
    }
}

#[test]
fn snapshot_decoder_rejects_changed_digest_or_view() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let magic = HostArch::SNAPSHOT_MAGIC;
    let blob = encode_snapshot(magic, &cfg, &platform_cfg, &isa, &devices, b"view").unwrap();
    for pos in (12..44).chain([blob.len() - 1]) {
        let mut changed = blob.clone();
        changed[pos] ^= 1;
        assert_eq!(
            decode_snapshot(magic, HostArch::MAX_VCPUS, &changed),
            Err(Error::SnapshotMalformed("machine view digest mismatch"))
        );
    }
}

#[test]
fn snapshot_decoder_rejects_other_architecture_magic() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let other_blob = encode_snapshot(
        OTHER_ARCH_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode other arch");
    assert_eq!(
        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &other_blob),
        Err(Error::SnapshotBadMagic)
    );
    let host_blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode host arch");
    assert_eq!(
        decode_snapshot(OTHER_ARCH_MAGIC, HostArch::MAX_VCPUS, &host_blob),
        Err(Error::SnapshotBadMagic)
    );
}

#[test]
fn snapshot_decoder_rejects_every_truncation_trailing_bytes_and_bad_header() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode");

    for cut in 0..44 {
        assert_eq!(snapshot_view_digest(&blob[..cut]), None, "cut={cut}");
    }
    for cut in 0..blob.len() {
        let err = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob[..cut])
            .expect_err("truncated must fail");
        assert_eq!(
            err,
            Error::SnapshotTruncated,
            "cut={cut} produced unexpected error {err:?}"
        );
    }

    let mut trailing = blob.clone();
    trailing.push(0);
    assert!(matches!(
        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &trailing),
        Err(Error::SnapshotMalformed(_))
    ));

    let mut bad_magic = blob.clone();
    bad_magic[0] ^= 0xff;
    assert_eq!(snapshot_view_digest(&bad_magic), None);
    assert_eq!(
        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_magic),
        Err(Error::SnapshotBadMagic)
    );

    for ver in [0u32, 1, 2, 3, 5, u32::MAX] {
        let mut bad_ver = blob.clone();
        bad_ver[8..12].copy_from_slice(&ver.to_le_bytes());
        assert_eq!(snapshot_view_digest(&bad_ver), None);
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_ver),
            Err(Error::SnapshotUnsupportedVersion(ver))
        );
    }
}

#[test]
fn snapshot_decoder_rejects_oversized_lengths_and_counts_without_allocating() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode");

    // Oversized top-level section length prefixes (all 5 sections).
    let mut pos = HEADER_LEN;
    for sec_idx in 0..5 {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().expect("u32")) as usize;
        for bad_len in [u32::MAX, u32::MAX - 1, (blob.len() as u32) + 1] {
            let mut tampered = blob.clone();
            tampered[pos..pos + 4].copy_from_slice(&bad_len.to_le_bytes());
            assert_eq!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                Err(Error::SnapshotTruncated),
                "section {sec_idx} bad_len={bad_len:#x}"
            );
        }
        pos += 4 + len;
    }
    assert_eq!(pos, blob.len());

    // Oversized transport_count inside device state section.
    let dev_len_pos = {
        let mut p = HEADER_LEN;
        for _ in 0..3 {
            let l = u32::from_le_bytes(blob[p..p + 4].try_into().expect("u32")) as usize;
            p += 4 + l;
        }
        p
    };
    let transport_count_pos = dev_len_pos + 4 + 7;
    for bad_count in [0u32, 1, 3, u32::MAX] {
        let mut tampered = blob.clone();
        tampered[transport_count_pos..transport_count_pos + 4]
            .copy_from_slice(&bad_count.to_le_bytes());
        assert!(
            matches!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                Err(Error::SnapshotMalformed(_))
            ),
            "transport_count={bad_count}"
        );
    }

    // Oversized transport record length prefix.
    let t0_len_pos = transport_count_pos + 4;
    let mut bad_tlen = blob.clone();
    bad_tlen[t0_len_pos..t0_len_pos + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_tlen),
        Err(Error::SnapshotTruncated)
    );

    // Oversized queue_count inside transport 0.
    let q_count_pos = t0_len_pos + 4 + 37;
    for bad_q in [3u32, 1024, u32::MAX] {
        let mut tampered = blob.clone();
        tampered[q_count_pos..q_count_pos + 4].copy_from_slice(&bad_q.to_le_bytes());
        assert!(
            matches!(
                decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &tampered),
                Err(Error::SnapshotMalformed(_))
            ),
            "queue_count={bad_q}"
        );
    }
}

#[test]
fn config_mismatch_reports_exact_field_name() {
    let (base, _, _, _) = sample_with_disk();
    assert_eq!(check_config_match(&base, &base), Ok(()));

    let mut c = base.clone();
    c.ram_bytes += 2 * 1024 * 1024;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch { field: "ram_bytes" })
    );

    let mut c = base.clone();
    c.vcpus = 1;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch { field: "vcpus" })
    );

    let mut c = base.clone();
    c.console_output_capacity += 1;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "console.output_capacity"
        })
    );

    let mut c = base.clone();
    c.console_input_capacity += 1;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "console.input_capacity"
        })
    );

    let mut c = base.clone();
    c.console_input_queue_size *= 2;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "console.input_queue_size"
        })
    );

    let mut c = base.clone();
    c.root_disk = None;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch { field: "root_disk" })
    );
    assert_eq!(
        check_config_match(&c, &base),
        Err(Error::SnapshotConfigMismatch { field: "root_disk" })
    );

    let mut c = base.clone();
    c.root_disk.as_mut().expect("disk").sectors += 1;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "root_disk.sectors"
        })
    );

    let mut c = base.clone();
    c.root_disk.as_mut().expect("disk").read_only = false;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "root_disk.read_only"
        })
    );

    let mut c = base.clone();
    c.root_disk.as_mut().expect("disk").queue_size = 32;
    assert_eq!(
        check_config_match(&base, &c),
        Err(Error::SnapshotConfigMismatch {
            field: "root_disk.queue_size"
        })
    );
}

#[test]
fn snapshot_decoder_rejects_invalid_console_input_queue_size() {
    let (base_cfg, platform_cfg, isa, devices) = sample_with_disk();
    for bad in [0u16, 1, 3, 512, 257, u16::MAX] {
        let mut cfg = base_cfg.clone();
        cfg.console_input_queue_size = bad;
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob),
            Err(Error::SnapshotMalformed("invalid console input queue size")),
            "invalid console_input_queue_size={bad} must be refused"
        );
    }
    for good in [2u16, 4, 16, 256] {
        let mut cfg = base_cfg.clone();
        cfg.console_input_queue_size = good;
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
            .expect("valid console_input_queue_size");
        assert_eq!(decoded.config.console_input_queue_size, good);
    }
}

#[test]
fn snapshot_codec_round_trips_with_agent_channel_and_checks_config() {
    let (mut cfg, platform_cfg, isa, mut devices) = sample_with_disk();
    let agent_transport = devices.transports[0].clone();
    cfg.agent_channel = Some(AgentChannelConfig {
        input_queue_size: 32,
    });
    devices.transports.push(agent_transport);

    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode with agent");
    let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
        .expect("decode with agent");
    assert_eq!(decoded.config, cfg);
    assert_eq!(decoded.devices, devices);

    let mut no_agent = cfg.clone();
    no_agent.agent_channel = None;
    assert_eq!(
        check_config_match(&cfg, &no_agent),
        Err(Error::SnapshotConfigMismatch {
            field: "agent_channel"
        })
    );
    assert_eq!(
        check_config_match(&no_agent, &cfg),
        Err(Error::SnapshotConfigMismatch {
            field: "agent_channel"
        })
    );

    let mut other_q = cfg.clone();
    other_q.agent_channel = Some(AgentChannelConfig {
        input_queue_size: 16,
    });
    assert_eq!(
        check_config_match(&cfg, &other_q),
        Err(Error::SnapshotConfigMismatch {
            field: "agent_channel.input_queue_size"
        })
    );

    // Without root disk, agent channel is the second transport.
    let mut no_disk_cfg = cfg.clone();
    no_disk_cfg.root_disk = None;
    let mut no_disk_devs = devices.clone();
    no_disk_devs.transports.remove(1);
    let blob2 = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &no_disk_cfg,
        &platform_cfg,
        &isa,
        &no_disk_devs,
        b"view",
    )
    .expect("encode no disk with agent");
    let decoded2 = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob2)
        .expect("decode no disk with agent");
    assert_eq!(decoded2.config, no_disk_cfg);
    assert_eq!(decoded2.devices, no_disk_devs);

    for bad in [0u16, 1, 3, 257, u16::MAX] {
        let mut bad_cfg = cfg.clone();
        bad_cfg.agent_channel = Some(AgentChannelConfig {
            input_queue_size: bad,
        });
        let bad_blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &bad_cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &bad_blob),
            Err(Error::SnapshotMalformed(
                "invalid agent channel input queue size"
            ))
        );
    }
}

fn sample_extra_disks(
    agent: bool,
) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
    let (mut cfg, platform_cfg, isa, mut devices) = sample_with_disk();
    let block = devices.transports[1].clone();
    if agent {
        cfg.agent_channel = Some(AgentChannelConfig {
            input_queue_size: 64,
        });
        devices.transports.push(devices.transports[0].clone());
    }
    cfg.extra_disks = vec![
        DiskSnapshotConfig {
            sectors: 2048,
            read_only: true,
            queue_size: 64,
        },
        DiskSnapshotConfig {
            sectors: 4096,
            read_only: false,
            queue_size: 128,
        },
    ];
    devices.transports.push(block.clone());
    devices.transports.push(block);
    (cfg, platform_cfg, isa, devices)
}

fn config_section(blob: &[u8]) -> &[u8] {
    let len = u32::from_le_bytes(blob[44..48].try_into().unwrap()) as usize;
    &blob[48..48 + len]
}

fn with_config_section(blob: &[u8], section: &[u8]) -> Vec<u8> {
    let old_len = config_section(blob).len();
    let mut out = blob[..HEADER_LEN].to_vec();
    out.extend_from_slice(&u32::try_from(section.len()).unwrap().to_le_bytes());
    out.extend_from_slice(section);
    out.extend_from_slice(&blob[48 + old_len..]);
    out
}

#[test]
fn snapshot_codec_round_trips_extra_disks_with_and_without_agent_channel() {
    for agent in [false, true] {
        let (cfg, platform_cfg, isa, devices) = sample_extra_disks(agent);
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let decoded =
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob).expect("decode");
        assert_eq!(decoded.config, cfg, "agent={agent}");
        assert_eq!(decoded.devices, devices, "agent={agent}");

        // One transport per configured device: a state with one fewer is refused.
        let mut short = devices.clone();
        short.transports.pop();
        let short_blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &short,
            b"view",
        )
        .expect("encode short");
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
            Err(Error::SnapshotMalformed("virtio transport count mismatch"))
        );
    }
}

#[test]
fn snapshot_config_section_has_fixed_canonical_layout() {
    let (cfg, platform_cfg, isa, devices) = sample_with_disk();
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode");
    let section = config_section(&blob);
    // ram(8), vcpus(1), two console capacities(16), console queue(2), root flag(1), root disk(11),
    // agent flag(1), extra disk count(1), mapped count(1), net flag(1).
    let expected_len = 8 + 1 + 8 + 8 + 2 + 1 + 11 + 1 + 1 + 1 + 1;
    assert_eq!(section.len(), expected_len);
    assert_eq!(&section[expected_len - 4..], &[0, 0, 0, 0]);

    // Omitting any of the trailing optional fields is truncated.
    for cut in expected_len - 4..expected_len {
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &section[..cut])
            ),
            Err(Error::SnapshotTruncated),
            "cut={cut}"
        );
    }

    // Any extra byte past the fixed layout is rejected as trailing garbage.
    let mut trailing = section.to_vec();
    trailing.push(0);
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &trailing)
        ),
        Err(Error::SnapshotMalformed(
            "trailing bytes in machine config section"
        ))
    );
}

#[test]
fn snapshot_decoder_rejects_bad_extra_disk_fields_and_truncated_lists() {
    let (cfg, platform_cfg, isa, devices) = sample_extra_disks(false);
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode");
    let section = config_section(&blob).to_vec();
    // Trailer: agent flag (0), count (2), two 11-byte disks, mapped count (0), net flag (0).
    let trailer = section.len() - (1 + 1 + 2 * 11 + 1 + 1);
    assert_eq!(section[trailer..trailer + 2], [0, 2]);
    assert_eq!(&section[section.len() - 2..], &[0, 0]);

    for cut in trailer + 2..section.len() {
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &section[..cut])
            ),
            Err(Error::SnapshotTruncated),
            "cut={cut}"
        );
    }

    let mut bad_flag = section.clone();
    bad_flag[trailer + 2 + 8] = 2;
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &bad_flag)
        ),
        Err(Error::SnapshotMalformed(
            "invalid extra disk read_only flag"
        ))
    );

    for bad in [0u16, 1, 3, u16::MAX] {
        let mut bad_queue = section.clone();
        bad_queue[trailer + 2 + 9..trailer + 2 + 11].copy_from_slice(&bad.to_le_bytes());
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad_queue)
            ),
            Err(Error::SnapshotMalformed("invalid extra disk queue_size")),
            "queue_size={bad}"
        );
    }

    // A count above what the transports carry is a mismatch, not an allocation.
    let mut many = section[..section.len() - 2].to_vec();
    many[trailer + 1] = 255;
    many.extend(std::iter::repeat_n(section[trailer + 2..trailer + 13].to_vec(), 253).flatten());
    many.extend_from_slice(&[0, 0]);
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &many)
        ),
        Err(Error::SnapshotMalformed("virtio transport count mismatch"))
    );
}

#[test]
fn config_match_names_the_extra_disk_field_that_differs() {
    let (cfg, ..) = sample_extra_disks(true);
    assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

    let mut fewer = cfg.clone();
    fewer.extra_disks.pop();
    for (stored, target) in [(&cfg, &fewer), (&fewer, &cfg)] {
        assert_eq!(
            check_config_match(stored, target),
            Err(Error::SnapshotConfigMismatch {
                field: "extra.disks"
            })
        );
    }

    let mut swapped = cfg.clone();
    swapped.extra_disks.swap(0, 1);
    assert_eq!(
        check_config_match(&cfg, &swapped),
        Err(Error::SnapshotConfigMismatch {
            field: "extra.disks.sectors"
        })
    );

    let mut writable = cfg.clone();
    writable.extra_disks[0].read_only = false;
    assert_eq!(
        check_config_match(&cfg, &writable),
        Err(Error::SnapshotConfigMismatch {
            field: "extra.disks.read_only"
        })
    );

    let mut other_queue = cfg.clone();
    other_queue.extra_disks[1].queue_size = 64;
    assert_eq!(
        check_config_match(&cfg, &other_queue),
        Err(Error::SnapshotConfigMismatch {
            field: "extra.disks.queue_size"
        })
    );
}

fn sample_mapped(
    agent: bool,
    disks: bool,
) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
    let (mut cfg, platform_cfg, isa, mut devices) = if disks {
        sample_extra_disks(agent)
    } else {
        let mut sample = sample_with_disk();
        if agent {
            sample.0.agent_channel = Some(AgentChannelConfig {
                input_queue_size: 64,
            });
            let console = sample.3.transports[0].clone();
            sample.3.transports.push(console);
        }
        sample
    };
    cfg.mapped = vec![PMEM_ALIGN, 3 * PMEM_ALIGN];
    let block = devices.transports[1].clone();
    devices.transports.push(block.clone());
    devices.transports.push(block);
    (cfg, platform_cfg, isa, devices)
}

#[test]
fn snapshot_codec_round_trips_mapped_devices_with_and_without_disks_and_agent_channel() {
    for (agent, disks) in [(false, false), (false, true), (true, false), (true, true)] {
        let (cfg, platform_cfg, isa, devices) = sample_mapped(agent, disks);
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let decoded =
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob).expect("decode");
        assert_eq!(decoded.config, cfg, "agent={agent} disks={disks}");
        assert_eq!(decoded.devices, devices, "agent={agent} disks={disks}");

        // The list is a count and one length each, after the disk list and before has_net(0).
        let section = config_section(&blob);
        let mut list = vec![2u8];
        list.extend_from_slice(&PMEM_ALIGN.to_le_bytes());
        list.extend_from_slice(&(3 * PMEM_ALIGN).to_le_bytes());
        let list_start = section.len() - list.len() - 1;
        assert_eq!(&section[list_start..section.len() - 1], list.as_slice());
        assert_eq!(section[section.len() - 1], 0);
        if !disks {
            assert_eq!(
                section[list_start - 1],
                0,
                "an empty disk list is spelled out"
            );
            if !agent {
                assert_eq!(section[list_start - 2], 0, "and so is no agent channel");
            }
        }

        // One transport per configured device: a state with one fewer is refused.
        let mut short = devices.clone();
        short.transports.pop();
        let short_blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &short,
            b"view",
        )
        .expect("encode short");
        assert_eq!(
            decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
            Err(Error::SnapshotMalformed("virtio transport count mismatch")),
            "agent={agent} disks={disks}"
        );
    }
}

#[test]
fn snapshot_decoder_rejects_bad_mapped_lengths_and_truncated_lists() {
    for disks in [false, true] {
        let (cfg, platform_cfg, isa, devices) = sample_mapped(false, disks);
        let blob = encode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            &cfg,
            &platform_cfg,
            &isa,
            &devices,
            b"view",
        )
        .expect("encode");
        let section = config_section(&blob).to_vec();
        // The mapped list: count (2), then two lengths, followed by has_net (0).
        let list = section.len() - (1 + 2 * 8 + 1);
        assert_eq!(section[list], 2);
        assert_eq!(section[section.len() - 1], 0);

        for cut in list..section.len() {
            assert_eq!(
                decode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    HostArch::MAX_VCPUS,
                    &with_config_section(&blob, &section[..cut])
                ),
                Err(Error::SnapshotTruncated),
                "disks={disks} cut={cut}"
            );
        }

        // Replacing the mapped list with an empty list leaves too many transports.
        let mut empty_list = section[..list].to_vec();
        empty_list.extend_from_slice(&[0, 0]);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &empty_list)
            ),
            Err(Error::SnapshotMalformed("virtio transport count mismatch")),
            "disks={disks}"
        );

        for bad in [0, 4096, PMEM_ALIGN - 1, PMEM_ALIGN + 4096, u64::MAX] {
            for which in 0..2 {
                let mut bad_len = section.clone();
                bad_len[list + 1 + which * 8..][..8].copy_from_slice(&bad.to_le_bytes());
                assert_eq!(
                    decode_snapshot(
                        HostArch::SNAPSHOT_MAGIC,
                        HostArch::MAX_VCPUS,
                        &with_config_section(&blob, &bad_len)
                    ),
                    Err(Error::SnapshotMalformed("invalid mapped device length")),
                    "disks={disks} length={bad} which={which}"
                );
            }
        }

        // A count above what the transports carry is a mismatch, not an allocation.
        let mut many = section[..section.len() - 1].to_vec();
        many[list] = 255;
        many.extend(std::iter::repeat_n(PMEM_ALIGN.to_le_bytes(), 253).flatten());
        many.push(0);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &many)
            ),
            Err(Error::SnapshotMalformed("virtio transport count mismatch")),
            "disks={disks}"
        );

        let mut trailing = section.clone();
        trailing.push(0);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &trailing)
            ),
            Err(Error::SnapshotMalformed(
                "trailing bytes in machine config section"
            )),
            "disks={disks}"
        );
    }
}

#[test]
fn config_match_names_the_mapped_field_that_differs() {
    let (cfg, ..) = sample_mapped(true, true);
    assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

    let mut fewer = cfg.clone();
    fewer.mapped.pop();
    let mut none = cfg.clone();
    none.mapped.clear();
    for other in [&fewer, &none] {
        for (stored, target) in [(&cfg, other), (other, &cfg)] {
            assert_eq!(
                check_config_match(stored, target),
                Err(Error::SnapshotConfigMismatch {
                    field: "extra.mapped"
                })
            );
        }
    }

    let mut swapped = cfg.clone();
    swapped.mapped.swap(0, 1);
    let mut longer = cfg.clone();
    longer.mapped[1] += PMEM_ALIGN;
    for other in [&swapped, &longer] {
        assert_eq!(
            check_config_match(&cfg, other),
            Err(Error::SnapshotConfigMismatch {
                field: "extra.mapped.len"
            })
        );
    }
}

fn sample_net(
    agent: bool,
    disks: bool,
    mapped: bool,
) -> (MachineSnapshotConfig, Vec<u8>, Vec<u8>, DeviceSnapshotState) {
    let (mut cfg, platform_cfg, isa, mut devices) = if mapped {
        sample_mapped(agent, disks)
    } else if disks {
        sample_extra_disks(agent)
    } else {
        let mut sample = sample_with_disk();
        if agent {
            sample.0.agent_channel = Some(AgentChannelConfig {
                input_queue_size: 64,
            });
            let console = sample.3.transports[0].clone();
            sample.3.transports.push(console);
        }
        sample
    };
    cfg.net = Some(NetSnapshotConfig {
        mac: [0x02, 0x72, 0x76, 0x00, 0x00, 0x42],
        mtu: 1420,
        queue_size: 128,
    });
    let mut net_transport = devices.transports[0].clone();
    net_transport.device_type = crate::net::VIRTIO_ID_NET;
    devices.transports.push(net_transport);
    (cfg, platform_cfg, isa, devices)
}

#[test]
fn snapshot_codec_round_trips_net_with_all_optional_combinations() {
    for agent in [false, true] {
        for disks in [false, true] {
            for mapped in [false, true] {
                let (cfg, platform_cfg, isa, devices) = sample_net(agent, disks, mapped);
                let blob = encode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    &cfg,
                    &platform_cfg,
                    &isa,
                    &devices,
                    b"view",
                )
                .expect("encode");
                let decoded = decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &blob)
                    .expect("decode");
                assert_eq!(
                    decoded.config, cfg,
                    "agent={agent} disks={disks} mapped={mapped}"
                );
                assert_eq!(
                    decoded.devices, devices,
                    "agent={agent} disks={disks} mapped={mapped}"
                );

                // One fewer transport is rejected.
                let mut short = devices.clone();
                short.transports.pop();
                let short_blob = encode_snapshot(
                    HostArch::SNAPSHOT_MAGIC,
                    &cfg,
                    &platform_cfg,
                    &isa,
                    &short,
                    b"view",
                )
                .expect("encode short");
                assert_eq!(
                    decode_snapshot(HostArch::SNAPSHOT_MAGIC, HostArch::MAX_VCPUS, &short_blob),
                    Err(Error::SnapshotMalformed("virtio transport count mismatch"))
                );
            }
        }
    }
}

#[test]
fn snapshot_decoder_rejects_malformed_net_fields_and_trailing_bytes() {
    let (cfg, platform_cfg, isa, devices) = sample_net(false, false, false);
    let blob = encode_snapshot(
        HostArch::SNAPSHOT_MAGIC,
        &cfg,
        &platform_cfg,
        &isa,
        &devices,
        b"view",
    )
    .expect("encode");
    let section = config_section(&blob).to_vec();
    // Net trailer is 11 bytes: flag(1) + mac(6) + mtu(2) + queue_size(2).
    let net_off = section.len() - 11;
    assert_eq!(section[net_off], 1);

    // Truncated net trailer.
    for cut in net_off..section.len() {
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &section[..cut])
            ),
            Err(Error::SnapshotTruncated),
            "cut={cut}"
        );
    }

    // Invalid has_net flag (2).
    let mut bad_flag = section.clone();
    bad_flag[net_off] = 2;
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &bad_flag)
        ),
        Err(Error::SnapshotMalformed("invalid has_net flag"))
    );

    // Disabled net flag (0) with net transport still present fails transport count check.
    let mut disabled = section[..net_off + 1].to_vec();
    disabled[net_off] = 0;
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &disabled)
        ),
        Err(Error::SnapshotMalformed("virtio transport count mismatch"))
    );

    // Zero MAC and multicast MAC.
    for bad_mac in [[0u8; 6], [0x01, 0x00, 0x00, 0x00, 0x00, 0x01]] {
        let mut bad = section.clone();
        bad[net_off + 1..net_off + 7].copy_from_slice(&bad_mac);
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad)
            ),
            Err(Error::SnapshotMalformed("invalid net MAC address"))
        );
    }

    // Invalid MTU (< 68).
    for bad_mtu in [0u16, 67] {
        let mut bad = section.clone();
        bad[net_off + 7..net_off + 9].copy_from_slice(&bad_mtu.to_le_bytes());
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad)
            ),
            Err(Error::SnapshotMalformed("invalid net MTU"))
        );
    }

    // Invalid queue_size.
    for bad_q in [0u16, 1, 3, 512] {
        let mut bad = section.clone();
        bad[net_off + 9..net_off + 11].copy_from_slice(&bad_q.to_le_bytes());
        assert_eq!(
            decode_snapshot(
                HostArch::SNAPSHOT_MAGIC,
                HostArch::MAX_VCPUS,
                &with_config_section(&blob, &bad)
            ),
            Err(Error::SnapshotMalformed("invalid net queue_size"))
        );
    }

    // Trailing bytes after net.
    let mut trailing = section.clone();
    trailing.push(0);
    assert_eq!(
        decode_snapshot(
            HostArch::SNAPSHOT_MAGIC,
            HostArch::MAX_VCPUS,
            &with_config_section(&blob, &trailing)
        ),
        Err(Error::SnapshotMalformed(
            "trailing bytes in machine config section"
        ))
    );
}

#[test]
fn config_match_names_the_net_field_that_differs() {
    let (cfg, ..) = sample_net(false, false, false);
    assert_eq!(check_config_match(&cfg, &cfg), Ok(()));

    let mut none = cfg.clone();
    none.net = None;
    for (stored, target) in [(&cfg, &none), (&none, &cfg)] {
        assert_eq!(
            check_config_match(stored, target),
            Err(Error::SnapshotConfigMismatch { field: "net" })
        );
    }

    let mut bad_mac = cfg.clone();
    bad_mac.net.as_mut().unwrap().mac[5] ^= 1;
    assert_eq!(
        check_config_match(&cfg, &bad_mac),
        Err(Error::SnapshotConfigMismatch { field: "net.mac" })
    );

    let mut bad_mtu = cfg.clone();
    bad_mtu.net.as_mut().unwrap().mtu = 1500;
    assert_eq!(
        check_config_match(&cfg, &bad_mtu),
        Err(Error::SnapshotConfigMismatch { field: "net.mtu" })
    );

    let mut bad_q = cfg.clone();
    bad_q.net.as_mut().unwrap().queue_size = 64;
    assert_eq!(
        check_config_match(&cfg, &bad_q),
        Err(Error::SnapshotConfigMismatch {
            field: "net.queue_size"
        })
    );
}
