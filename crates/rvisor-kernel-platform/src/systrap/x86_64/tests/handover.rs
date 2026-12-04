//! Live stub handover wire format, ABI digest, and export limit unit tests
//! for Linux x86-64 `systrap`.

use rvisor_kernel_core::{Platform, PlatformError, Prot, RegionId};

use super::super::super::SeccompTrapConfig;
use super::super::super::common::{
    LIVE_STUB_ARCH_X86_64, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubSlotV1,
};
use super::super::abi::{STUB_BASE_STEP_SHIFT, STUB_RESERVED_START};
use super::super::handover::{
    LIVE_STUB_FD_COUNT, LiveStubExportV1, LiveStubUtMapV1, MAX_LIVE_STUB_UT_MAPS, prot_to_u8,
    stub_abi_digest,
};
use super::super::platform::SeccompTrapPlatform;
use super::super::usertrap::{MapEntry, lock_ut};

#[test]
fn live_stub_export_v1_roundtrip_and_digest_determinism() {
    let d1 = stub_abi_digest();
    let d2 = stub_abi_digest();
    assert_eq!(d1, d2);
    assert_ne!(d1, [0u8; 32]);

    let export = LiveStubExportV1 {
        version: LIVE_STUB_EXPORT_VERSION,
        arch: LIVE_STUB_ARCH_X86_64,
        stub_abi_digest: d1,
        old_space_id: 42,
        stub_pid: 12345,
        stub_base: STUB_RESERVED_START + (3u64 << STUB_BASE_STEP_SHIFT),
        mm_seq: 9,
        lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
        pidfd_idx: 0,
        parent_sock_idx: 1,
        mm_req_fd_idx: 2,
        rw_shm_fd_idx: 3,
        reply_fd_idx: 4,
        slots: vec![
            LiveStubSlotV1 {
                index: 0,
                tid: 12346,
            },
            LiveStubSlotV1 {
                index: 1,
                tid: 12347,
            },
        ],
        ut_maps: vec![LiveStubUtMapV1 {
            start: 0x0040_0000,
            end: 0x0040_1000,
            prot: prot_to_u8(Prot::READ.union(Prot::EXEC)),
            has_src: true,
            region_id: 7,
            offset: 0,
        }],
    };
    let bytes = export.to_bytes();
    let decoded = LiveStubExportV1::from_bytes(&bytes).expect("roundtrip decode");
    assert_eq!(decoded, export);

    // Corrupt magic and truncated payload must fail cleanly.
    let mut bad_magic = bytes.clone();
    bad_magic[0] ^= 0xFF;
    assert_eq!(
        LiveStubExportV1::from_bytes(&bad_magic),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        LiveStubExportV1::from_bytes(&bytes[..bytes.len() - 1]),
        Err(PlatformError::InvalidArgument)
    );

    let mut empty_slots = export;
    empty_slots.slots.clear();
    assert_eq!(
        LiveStubExportV1::from_bytes(&empty_slots.to_bytes()),
        Err(PlatformError::InvalidArgument)
    );
}

#[test]
fn live_stub_export_v1_rejects_bad_version_arch_and_excess_ut_maps() {
    let base = LiveStubExportV1 {
        version: LIVE_STUB_EXPORT_VERSION,
        arch: LIVE_STUB_ARCH_X86_64,
        stub_abi_digest: stub_abi_digest(),
        old_space_id: 7,
        stub_pid: 4321,
        stub_base: STUB_RESERVED_START + (2u64 << STUB_BASE_STEP_SHIFT),
        mm_seq: 3,
        lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
        pidfd_idx: 0,
        parent_sock_idx: 1,
        mm_req_fd_idx: 2,
        rw_shm_fd_idx: 3,
        reply_fd_idx: 4,
        slots: vec![LiveStubSlotV1 {
            index: 0,
            tid: 4322,
        }],
        ut_maps: Vec::new(),
    };
    let good = base.to_bytes();

    // Unsupported version must be rejected during deserialization.
    let mut bad_ver = good.clone();
    bad_ver[4..6].copy_from_slice(&(LIVE_STUB_EXPORT_VERSION + 1).to_le_bytes());
    assert_eq!(
        LiveStubExportV1::from_bytes(&bad_ver),
        Err(PlatformError::InvalidArgument)
    );

    // Wrong architecture tag must be rejected during deserialization.
    let mut bad_arch = good.clone();
    bad_arch[6] = 1; // arm64
    assert_eq!(
        LiveStubExportV1::from_bytes(&bad_arch),
        Err(PlatformError::InvalidArgument)
    );

    // Over-limit ut_map_count in wire header must be rejected.
    let mut bad_ut_count = good;
    bad_ut_count[88..92].copy_from_slice(&((MAX_LIVE_STUB_UT_MAPS as u32) + 1).to_le_bytes());
    assert_eq!(
        LiveStubExportV1::from_bytes(&bad_ut_count),
        Err(PlatformError::InvalidArgument)
    );

    // `to_bytes` must refuse (panic) instead of silently truncating over-limit `ut_maps`.
    let mut over_limit = base;
    over_limit.ut_maps = vec![
        LiveStubUtMapV1 {
            start: 0x0040_0000,
            end: 0x0040_1000,
            prot: prot_to_u8(Prot::READ),
            has_src: false,
            region_id: 0,
            offset: 0,
        };
        MAX_LIVE_STUB_UT_MAPS + 1
    ];
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = over_limit.to_bytes();
    }))
    .is_err();
    assert!(panicked, "to_bytes must guard MAX_LIVE_STUB_UT_MAPS");
}

#[test]
fn export_space_live_enforces_max_live_stub_ut_maps() {
    let plat = SeccompTrapPlatform::with_config(
        SeccompTrapConfig::pure_futex()
            .with_handover_lifeline_ns(100_000_000)
            .with_stub_pool_size(0),
    )
    .expect("create platform");
    let space = plat.new_address_space().expect("new_address_space");
    let stub = plat.get_space(space).expect("get_space");

    if let Some(ut) = &stub.ut {
        {
            let mut u = lock_ut(ut);
            for i in 0..=(MAX_LIVE_STUB_UT_MAPS as u64) {
                let start = 0x0040_0000 + i * 0x1000;
                u.maps.insert(
                    start,
                    MapEntry {
                        end: start + 0x1000,
                        src: Some((RegionId(1), i * 0x1000)),
                        prot: Prot::READ,
                    },
                );
            }
        }

        // Exporting with > MAX_LIVE_STUB_UT_MAPS must fail cleanly and leave the space unfenced.
        assert_eq!(
            plat.export_space_live(space).err(),
            Some(PlatformError::InvalidArgument)
        );
        assert!(!stub.is_fenced(), "failed export must clear handover fence");

        // Removing the single extra entry brings the map count within limit so export succeeds.
        {
            let mut u = lock_ut(ut);
            let last = 0x0040_0000 + (MAX_LIVE_STUB_UT_MAPS as u64) * 0x1000;
            u.maps.remove(&last);
            assert_eq!(u.maps.len(), MAX_LIVE_STUB_UT_MAPS);
        }
        let (export, fds) = plat
            .export_space_live(space)
            .expect("export at exact MAX_LIVE_STUB_UT_MAPS limit");
        assert_eq!(fds.len(), LIVE_STUB_FD_COUNT);
        assert_eq!(export.ut_maps.len(), MAX_LIVE_STUB_UT_MAPS);
        plat.abort_space_handoff(space)
            .expect("abort_space_handoff");
    }

    plat.destroy_address_space(space)
        .expect("destroy_address_space");
}
