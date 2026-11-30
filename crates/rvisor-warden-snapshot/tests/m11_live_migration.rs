#![forbid(unsafe_code)]

//! M11 Live-Migration Kernel Prep (L1 + L3) integration, wire codec,
//! chained-move residue tracker, pre-copy controller, and crash-injection tests.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobId, BlobTag, HashAlgorithm};
use rvisor_kernel_arch::{arm64, x86_64};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, host, init_host};
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_warden_snapshot::{
    DirtySource, GuestCpuFeatures, GuestPageRange, InMemoryMigrationTransport,
    MIGRATION_MANIFEST_MAGIC, MIGRATION_MANIFEST_VERSION, MIGRATION_WIRE_MAGIC,
    MIGRATION_WIRE_VERSION, MigrationCrashInjector, MigrationCrashPoint, MigrationError,
    MigrationFenceAuthority, MigrationLeaseFence, MigrationMessage, MigrationPhase,
    MigrationTransport, PeerRangeDescriptor, PeerRangePusher, PeerResidueTracker, PreCopyPolicy,
    PreCopySession, PreCopyStopReason, ReleasedPeer, SnapshotError, SourceMigrationCallbacks,
    SourceMigrationDriver, TargetMigrationCallbacks, TargetMigrationDriver,
    TransientMigrationManifest, canonicalize_guest_ranges,
};

// ===========================================================================
// Minimal Monotonic Test Host (Rule H1)
// ===========================================================================

struct MigrationTestHost {
    epoch: Instant,
    clock_offset_ns: AtomicU64,
}

impl MigrationTestHost {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            clock_offset_ns: AtomicU64::new(0),
        }
    }

    fn advance_ns(&self, delta_ns: u64) {
        self.clock_offset_ns.fetch_add(delta_ns, Ordering::SeqCst);
    }
}

impl Host for MigrationTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, _region: RegionId) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        out: &mut [u64],
    ) -> Result<usize, HostError> {
        out.fill(0);
        Ok(0)
    }

    fn monotonic_nanos(&self) -> u64 {
        let elapsed = u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX);
        elapsed.saturating_add(self.clock_offset_ns.load(Ordering::SeqCst))
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn write_console(&self, _buf: &[u8]) {}
}

static TEST_HOST: OnceLock<&'static MigrationTestHost> = OnceLock::new();

fn ensure_test_host() -> &'static MigrationTestHost {
    TEST_HOST.get_or_init(|| {
        let h: &'static MigrationTestHost = Box::leak(Box::new(MigrationTestHost::new()));
        let _ = init_host(h);
        h
    })
}

fn sample_job_id(seq: u64) -> JobId {
    JobId::new(3, seq)
}

fn sample_blob_id(seed: u8) -> BlobId {
    BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest: [seed; 32],
    }
}

fn sample_peer_range(
    space_id: u64,
    guest_start: u64,
    len_bytes: u64,
    source_worker_id: u64,
    origin_move_id: u64,
    epoch: u64,
) -> PeerRangeDescriptor {
    PeerRangeDescriptor {
        space_id,
        guest_start,
        len_bytes,
        source_worker_id,
        move_token: [source_worker_id as u8; 32],
        placement_epoch: PlacementEpoch(epoch),
        source_generation: epoch * 10,
        origin_move_id,
    }
}

fn sample_x86_cpu(leaf1_ecx: u32, clflush_size: u8) -> GuestCpuFeatures {
    GuestCpuFeatures::X86_64(x86_64::CpuFeatures {
        vendor_id: *b"GenuineIntel",
        leaf1_ecx,
        leaf1_edx: 0x078b_fbff,
        leaf7_ebx: 0x0000_0020,
        leaf7_ecx: 0,
        leaf7_edx: 0,
        leaf7_1_eax: 0,
        ext_leaf1_ecx: 0,
        ext_leaf1_edx: 0,
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size,
        _pad: 0,
        xcr0: 0x7,
        reserved: [0, 0],
    })
}

fn sample_arm64_cpu(hwcap: u64) -> GuestCpuFeatures {
    GuestCpuFeatures::Arm64(arm64::CpuFeatures {
        hwcap,
        hwcap2: 0,
        id_aa64isar0: 0,
        id_aa64isar1: 0,
        id_aa64pfr0: 0,
        id_aa64pfr1: 0,
        id_aa64mmfr0: 0,
        id_aa64mmfr1: 0,
        dczid_el0: 0x4,
        ctr_el0: 0x8444_8004,
    })
}

// ===========================================================================
// 1. Wire Codec Round-Trip & Corrupt Payload Rejection Tests
// ===========================================================================

#[test]
fn transient_manifest_codec_round_trip_and_multi_space() {
    let manifest = TransientMigrationManifest {
        job_id: sample_job_id(42),
        move_id: 9001,
        placement_epoch: PlacementEpoch(7),
        base_manifest_id: Some(sample_blob_id(0xAB)),
        peer_ranges: vec![
            sample_peer_range(1, 0x1000, 0x4000, 100, 9001, 7),
            sample_peer_range(1, 0x8000, 0x2000, 200, 8000, 6),
            // Same guest address in a different space_id is valid!
            sample_peer_range(2, 0x1000, 0x4000, 100, 9001, 7),
        ],
        pinned_ranges: vec![
            GuestPageRange::new(1, 0x20000, 0x2000).unwrap(),
            GuestPageRange::new(2, 0x20000, 0x1000).unwrap(),
        ],
    };

    let bytes = manifest.encode().expect("encode valid manifest");
    assert_eq!(&bytes[0..4], &MIGRATION_MANIFEST_MAGIC);
    assert_eq!(
        u16::from_le_bytes([bytes[4], bytes[5]]),
        MIGRATION_MANIFEST_VERSION
    );

    let decoded = TransientMigrationManifest::decode(&bytes).expect("decode valid manifest");
    assert_eq!(decoded, manifest);
    assert_eq!(decoded.total_peer_bytes().unwrap(), 0xA000);

    // Also verify None base_manifest_id and empty ranges round-trip cleanly.
    let minimal = TransientMigrationManifest {
        job_id: sample_job_id(43),
        move_id: 9002,
        placement_epoch: PlacementEpoch(2),
        base_manifest_id: None,
        peer_ranges: Vec::new(),
        pinned_ranges: Vec::new(),
    };
    let min_bytes = minimal.encode().unwrap();
    assert_eq!(
        TransientMigrationManifest::decode(&min_bytes).unwrap(),
        minimal
    );
}

#[test]
fn transient_manifest_rejects_corrupt_unaligned_overlapping_and_overflowing() {
    let valid = TransientMigrationManifest {
        job_id: sample_job_id(77),
        move_id: 11,
        placement_epoch: PlacementEpoch(3),
        base_manifest_id: Some(sample_blob_id(0x55)),
        peer_ranges: vec![sample_peer_range(1, 0x1000, 0x2000, 5, 11, 3)],
        pinned_ranges: vec![GuestPageRange::new(1, 0x10000, 0x1000).unwrap()],
    };
    let encoded = valid.encode().unwrap();

    // Bad magic.
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        TransientMigrationManifest::decode(&bad_magic),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Unsupported version.
    let mut bad_ver = encoded.clone();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        TransientMigrationManifest::decode(&bad_ver),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Truncated at every single byte offset (zero panics!).
    for cut in 0..encoded.len() {
        assert!(
            matches!(
                TransientMigrationManifest::decode(&encoded[..cut]),
                Err(SnapshotError::InvalidManifest(_))
            ),
            "expected truncation error at len {cut}"
        );
    }

    // Trailing bytes.
    let mut trailing = encoded.clone();
    trailing.push(0xFF);
    assert!(matches!(
        TransientMigrationManifest::decode(&trailing),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Invalid has_base_manifest flag (byte offset 4+2+10+8+8 = 32).
    let mut bad_flag = encoded.clone();
    bad_flag[32] = 2;
    assert!(matches!(
        TransientMigrationManifest::decode(&bad_flag),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Unaligned guest_start.
    let unaligned_start = TransientMigrationManifest {
        peer_ranges: vec![sample_peer_range(1, 0x1001, 0x1000, 5, 11, 3)],
        ..valid.clone()
    };
    assert!(matches!(
        unaligned_start.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Unaligned len_bytes.
    let unaligned_len = TransientMigrationManifest {
        peer_ranges: vec![sample_peer_range(1, 0x1000, 0x1234, 5, 11, 3)],
        ..valid.clone()
    };
    assert!(matches!(
        unaligned_len.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Zero len_bytes.
    let zero_len = TransientMigrationManifest {
        peer_ranges: vec![sample_peer_range(1, 0x1000, 0, 5, 11, 3)],
        ..valid.clone()
    };
    assert!(matches!(
        zero_len.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Address overflow (guest_start + len_bytes overflows u64).
    let overflow = TransientMigrationManifest {
        peer_ranges: vec![sample_peer_range(1, u64::MAX - 0xFFF, 0x2000, 5, 11, 3)],
        ..valid.clone()
    };
    assert!(matches!(
        overflow.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Overlapping peer ranges in same space_id.
    let overlapping = TransientMigrationManifest {
        peer_ranges: vec![
            sample_peer_range(1, 0x1000, 0x3000, 5, 11, 3),
            sample_peer_range(1, 0x3000, 0x2000, 6, 12, 3),
        ],
        ..valid.clone()
    };
    assert!(matches!(
        overlapping.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Overlapping pinned ranges in same space_id.
    let overlapping_pinned = TransientMigrationManifest {
        pinned_ranges: vec![
            GuestPageRange::new(1, 0x5000, 0x2000).unwrap(),
            GuestPageRange::new(1, 0x6000, 0x2000).unwrap(),
        ],
        ..valid.clone()
    };
    assert!(matches!(
        overlapping_pinned.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));

    // Zero move_id.
    let zero_move = TransientMigrationManifest {
        move_id: 0,
        ..valid
    };
    assert!(matches!(
        zero_move.encode(),
        Err(SnapshotError::InvalidManifest(_))
    ));
}

#[test]
fn migration_wire_messages_round_trip_and_reject_corrupt_frames() {
    let manifest = TransientMigrationManifest {
        job_id: sample_job_id(99),
        move_id: 500,
        placement_epoch: PlacementEpoch(4),
        base_manifest_id: None,
        peer_ranges: vec![sample_peer_range(1, 0x4000, 0x4000, 10, 500, 4)],
        pinned_ranges: vec![],
    };
    let fence = MigrationLeaseFence::new(LeaseTerm(3), LeaderTerm(2), u64::MAX);
    let msgs = vec![
        MigrationMessage::PrepareIntent {
            move_id: 500,
            job_id: sample_job_id(99),
            from_epoch: PlacementEpoch(3),
            to_epoch: PlacementEpoch(4),
            cpu_fingerprint: sample_x86_cpu(0x1, 64),
        },
        MigrationMessage::PrepareAck {
            move_id: 500,
            to_epoch: PlacementEpoch(4),
        },
        MigrationMessage::FreezeAndManifest {
            transient_manifest: manifest,
            lease_fence: fence,
        },
        MigrationMessage::TargetReady {
            move_id: 500,
            to_epoch: PlacementEpoch(4),
        },
        MigrationMessage::Commit {
            move_id: 500,
            to_epoch: PlacementEpoch(4),
            lease_fence: fence,
        },
        MigrationMessage::CommitReceived {
            move_id: 500,
            to_epoch: PlacementEpoch(4),
        },
        MigrationMessage::CommitAck {
            move_id: 500,
            to_epoch: PlacementEpoch(4),
        },
        MigrationMessage::Abort {
            move_id: 500,
            reason: "pre-commit abort".into(),
        },
    ];

    for msg in msgs {
        let bytes = msg.encode().expect("encode migration message");
        assert_eq!(&bytes[0..4], &MIGRATION_WIRE_MAGIC);
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            MIGRATION_WIRE_VERSION
        );
        let decoded = MigrationMessage::decode(&bytes).expect("decode migration message");
        assert_eq!(decoded, msg);

        // Truncated by 1 byte must fail cleanly.
        assert!(MigrationMessage::decode(&bytes[..bytes.len() - 1]).is_err());
        // Trailing byte must fail cleanly.
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(MigrationMessage::decode(&extra).is_err());
    }
}

// ===========================================================================
// 2. PeerResidueTracker & ResiduePullGuard Tests (Splitting, Coalescing, Chained A->B->C)
// ===========================================================================

#[test]
fn residue_tracker_exact_splitting_coalescing_and_peer_release() {
    let tracker = PeerResidueTracker::new();

    // Register two adjacent ranges from the same peer (should coalesce into [0x1000, 0x5000))
    // plus one adjacent range from a different peer ([0x5000, 0x7000), must NOT coalesce).
    let r1 = sample_peer_range(1, 0x1000, 0x2000, 10, 100, 2);
    let r2 = sample_peer_range(1, 0x3000, 0x2000, 10, 100, 2);
    let r3 = sample_peer_range(1, 0x5000, 0x2000, 20, 200, 3);
    tracker.register_ranges(&[r1, r2, r3]).unwrap();

    assert_eq!(tracker.pending_residue_bytes(), 0x6000);
    assert_eq!(tracker.pending_peer_count(), 2);
    assert!(!tracker.can_start_voluntary_op());

    let pending = tracker.pending_ranges();
    assert_eq!(
        pending.len(),
        2,
        "same-origin adjacent ranges must coalesce"
    );
    assert_eq!(pending[0].guest_start, 0x1000);
    assert_eq!(pending[0].len_bytes, 0x4000);
    assert_eq!(pending[0].source_worker_id, 10);
    assert_eq!(pending[1].guest_start, 0x5000);
    assert_eq!(pending[1].len_bytes, 0x2000);
    assert_eq!(pending[1].source_worker_id, 20);

    // Pull middle page [0x2000, 0x3000) -> splits peer 10 into [0x1000, 0x2000) and [0x3000, 0x5000).
    let released = tracker.mark_pulled(1, 0x2000, 0x1000).unwrap();
    assert!(released.is_empty());
    assert_eq!(tracker.pending_residue_bytes(), 0x5000);
    let after_split = tracker.pending_ranges();
    assert_eq!(after_split.len(), 3);
    assert_eq!(
        (after_split[0].guest_start, after_split[0].len_bytes),
        (0x1000, 0x1000)
    );
    assert_eq!(
        (after_split[1].guest_start, after_split[1].len_bytes),
        (0x3000, 0x2000)
    );
    assert_eq!(
        (after_split[2].guest_start, after_split[2].len_bytes),
        (0x5000, 0x2000)
    );

    // Spanning pull [0x3000, 0x6000) covers peer 10's right half + peer 20's first page.
    let released = tracker.mark_pulled(1, 0x3000, 0x3000).unwrap();
    assert!(
        released.is_empty(),
        "peer 10 still has [0x1000, 0x2000) and peer 20 has [0x6000, 0x7000)"
    );
    assert_eq!(tracker.pending_residue_bytes(), 0x2000);

    // Pull peer 10's last remaining page via ResiduePullGuard:
    // First test dropping a guard without complete() -> residue unchanged!
    {
        let _aborted_guard = tracker.begin_pull(1, 0x1000, 0x1000).unwrap();
        assert_eq!(tracker.active_pull_guards(), 1);
    }
    assert_eq!(tracker.active_pull_guards(), 0);
    assert_eq!(tracker.pending_residue_bytes(), 0x2000);

    // Now complete the guard -> releases peer 10!
    let guard = tracker.begin_pull(1, 0x1000, 0x1000).unwrap();
    assert_eq!(tracker.active_pull_guards(), 1);
    let released = guard.complete().unwrap();
    assert_eq!(tracker.active_pull_guards(), 0);
    assert_eq!(
        released,
        vec![ReleasedPeer {
            move_id: 100,
            source_worker_id: 10
        }]
    );
    assert_eq!(tracker.pending_peer_count(), 1);
    assert!(!tracker.can_start_voluntary_op());

    // Pull peer 20's final page -> releases peer 20 and unblocks voluntary ops!
    let released = tracker.mark_pulled(1, 0x6000, 0x1000).unwrap();
    assert_eq!(
        released,
        vec![ReleasedPeer {
            move_id: 200,
            source_worker_id: 20
        }]
    );
    assert_eq!(tracker.pending_residue_bytes(), 0);
    assert_eq!(tracker.pending_peer_count(), 0);
    assert!(tracker.can_start_voluntary_op());
}

#[test]
fn residue_tracker_chained_evacuation_a_to_b_to_c_preserves_origins() {
    // Move 1 (A -> B): Worker A (id=1) exports [0x10000, 0x18000) under move_id=101, epoch=2.
    let worker_a_id = 1;
    let worker_b_id = 2;
    let move_ab = 101;
    let move_bc = 202;

    let tracker_b = PeerResidueTracker::new();
    let desc_a = PeerRangeDescriptor {
        space_id: 1,
        guest_start: 0x10000,
        len_bytes: 0x8000,
        source_worker_id: worker_a_id,
        move_token: [0xAA; 32],
        placement_epoch: PlacementEpoch(2),
        source_generation: 7,
        origin_move_id: move_ab,
    };
    tracker_b.register_ranges(&[desc_a]).unwrap();

    // B pulls [0x12000, 0x14000) and locally dirties [0x12000, 0x14000) plus [0x20000, 0x22000).
    let rel = tracker_b.mark_pulled(1, 0x12000, 0x2000).unwrap();
    assert!(rel.is_empty());
    assert!(!tracker_b.can_start_voluntary_op());

    // B receives an involuntary evacuation notice and moves to C while still holding A's residue!
    let local_dirty_b = vec![
        GuestPageRange::new(1, 0x12000, 0x2000).unwrap(),
        GuestPageRange::new(1, 0x20000, 0x2000).unwrap(),
    ];
    let chained_ranges = tracker_b
        .export_chained_residue(
            &local_dirty_b,
            worker_b_id,
            move_bc,
            [0xBB; 32],
            PlacementEpoch(3),
            9,
        )
        .unwrap();

    // Build and wire-round-trip the chained manifest B -> C.
    let chained_manifest = TransientMigrationManifest {
        job_id: sample_job_id(505),
        move_id: move_bc,
        placement_epoch: PlacementEpoch(3),
        base_manifest_id: Some(sample_blob_id(0x11)),
        peer_ranges: chained_ranges,
        pinned_ranges: vec![],
    };
    let wire = chained_manifest.encode().unwrap();
    let decoded_on_c = TransientMigrationManifest::decode(&wire).unwrap();

    let tracker_c = PeerResidueTracker::new();
    tracker_c.register_manifest(&decoded_on_c).unwrap();
    assert_eq!(tracker_c.pending_peer_count(), 2);
    assert_eq!(tracker_c.pending_residue_bytes(), 0xA000);

    // Verify exact origin preservation on C:
    // [0x10000, 0x12000) -> A (move_ab, token 0xAA, epoch 2, gen 7)
    // [0x12000, 0x14000) -> B (move_bc, token 0xBB, epoch 3, gen 9)
    // [0x14000, 0x18000) -> A (move_ab, token 0xAA, epoch 2, gen 7)
    // [0x20000, 0x22000) -> B (move_bc, token 0xBB, epoch 3, gen 9)
    let on_c = tracker_c.pending_ranges();
    assert_eq!(on_c.len(), 4);
    assert_eq!(on_c[0].source_worker_id, worker_a_id);
    assert_eq!(on_c[0].move_token, [0xAA; 32]);
    assert_eq!(on_c[0].origin_move_id, move_ab);
    assert_eq!(on_c[1].source_worker_id, worker_b_id);
    assert_eq!(on_c[1].move_token, [0xBB; 32]);
    assert_eq!(on_c[1].origin_move_id, move_bc);
    assert_eq!(on_c[2].source_worker_id, worker_a_id);
    assert_eq!(on_c[2].origin_move_id, move_ab);
    assert_eq!(on_c[3].source_worker_id, worker_b_id);
    assert_eq!(on_c[3].origin_move_id, move_bc);

    // Pull all of A's ranges on C -> releases A immediately while B stays held!
    assert!(
        tracker_c
            .mark_pulled(1, 0x10000, 0x2000)
            .unwrap()
            .is_empty()
    );
    let rel_a = tracker_c.mark_pulled(1, 0x14000, 0x4000).unwrap();
    assert_eq!(
        rel_a,
        vec![ReleasedPeer {
            move_id: move_ab,
            source_worker_id: worker_a_id
        }]
    );
    assert_eq!(tracker_c.pending_peer_count(), 1);

    // Pull B's ranges -> releases B and drains C!
    assert!(
        tracker_c
            .mark_pulled(1, 0x12000, 0x2000)
            .unwrap()
            .is_empty()
    );
    let rel_b = tracker_c.mark_pulled(1, 0x20000, 0x2000).unwrap();
    assert_eq!(
        rel_b,
        vec![ReleasedPeer {
            move_id: move_bc,
            source_worker_id: worker_b_id
        }]
    );
    assert!(tracker_c.can_start_voluntary_op());
}

#[test]
fn residue_tracker_voluntary_op_blocks_and_wakes_immediately_on_drain() {
    let _host = ensure_test_host();
    let tracker = PeerResidueTracker::new();
    tracker
        .register_ranges(&[sample_peer_range(1, 0x1000, 0x2000, 7, 77, 1)])
        .unwrap();

    // Waiting with a short timeout while residue remains must return false.
    assert!(!tracker.can_start_voluntary_op());
    assert!(!tracker.wait_until_drained(Duration::from_millis(20)));

    // Spawn a thread that drains the remaining residue after 25 ms; waiter must wake promptly.
    let drainer = tracker.clone();
    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(25));
        let rel = drainer.mark_pulled(1, 0x1000, 0x2000).unwrap();
        assert_eq!(rel.len(), 1);
    });

    let start = Instant::now();
    assert!(tracker.wait_until_drained(Duration::from_secs(2)));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "wait_until_drained should wake immediately upon Condvar notify"
    );
    assert!(tracker.can_start_voluntary_op());
    handle.join().unwrap();
}

// ===========================================================================
// 3. L3 Pre-Copy Background Pass Controller Tests
// ===========================================================================

struct ScriptedDirtySource {
    rounds: Vec<Vec<GuestPageRange>>,
    cursor: usize,
    pinned: Vec<GuestPageRange>,
}

impl DirtySource for ScriptedDirtySource {
    fn take_dirty_ranges(&mut self) -> Result<Vec<GuestPageRange>, SnapshotError> {
        if self.cursor < self.rounds.len() {
            let out = self.rounds[self.cursor].clone();
            self.cursor += 1;
            Ok(out)
        } else {
            Ok(Vec::new())
        }
    }

    fn pinned_ranges(&self) -> Vec<GuestPageRange> {
        self.pinned.clone()
    }
}

struct RecordingPusher {
    pushed: Vec<GuestPageRange>,
    advance_clock_per_push_ns: u64,
}

impl PeerRangePusher for RecordingPusher {
    fn push_range(&mut self, range: GuestPageRange) -> Result<u64, SnapshotError> {
        self.pushed.push(range);
        if self.advance_clock_per_push_ns > 0 {
            ensure_test_host().advance_ns(self.advance_clock_per_push_ns);
        }
        Ok(range.len_bytes)
    }
}

#[test]
fn precopy_converging_workload_stops_early_and_finalize_includes_pinned_ranges() {
    let _host = ensure_test_host();

    let mut dirty = ScriptedDirtySource {
        rounds: vec![
            // Round 1: 64 KiB dirty
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
            // Round 2: 24 KiB dirty (> 15% reduction from 64 KiB)
            vec![GuestPageRange::new(1, 0x10000, 0x6000).unwrap()],
            // Round 3: 8 KiB dirty (<= 8 KiB stop_threshold_bytes -> Converged!)
            vec![GuestPageRange::new(1, 0x10000, 0x2000).unwrap()],
            // Post-STW final take_dirty_ranges() returns EMPTY!
            vec![],
        ],
        cursor: 0,
        pinned: vec![
            // Driver/GPU-pinned ranges (unsorted + adjacent to test canonicalization).
            GuestPageRange::new(1, 0x81000, 0x2000).unwrap(),
            GuestPageRange::new(1, 0x80000, 0x1000).unwrap(),
            GuestPageRange::new(2, 0x40000, 0x4000).unwrap(),
        ],
    };
    let mut pusher = RecordingPusher {
        pushed: Vec::new(),
        advance_clock_per_push_ns: 0,
    };

    let policy = PreCopyPolicy {
        max_rounds: 8,
        stop_threshold_bytes: 0x2000,
        max_total_bytes: 0,
        min_progress_ratio: 0.15,
        max_consecutive_stalls: 2,
        deadline_ns: None,
        freeze_reserve_ns: 0,
    };
    let mut session = PreCopySession::new(policy);
    let stats = session.run_passes(&mut dirty, &mut pusher).unwrap();

    assert_eq!(stats.stop_reason, PreCopyStopReason::Converged);
    assert_eq!(stats.rounds_completed, 3);
    assert_eq!(stats.dirty_bytes_per_round, vec![0x10000, 0x6000, 0x2000]);
    assert_eq!(stats.total_bytes_pushed, 0x18000);

    // At freeze, even though take_dirty_ranges() returns empty, finalize_residue MUST
    // include all driver/GPU-pinned ranges in canonical sorted non-overlapping order!
    let (residue, pinned) = session
        .finalize_residue(&mut dirty, 42, 700, [0x77; 32], PlacementEpoch(5), 1)
        .unwrap();

    assert_eq!(pinned.len(), 2);
    assert_eq!(pinned[0], GuestPageRange::new(1, 0x80000, 0x3000).unwrap());
    assert_eq!(pinned[1], GuestPageRange::new(2, 0x40000, 0x4000).unwrap());
    assert_eq!(residue.len(), 2);
    assert_eq!(residue[0].guest_range(), pinned[0]);
    assert_eq!(residue[1].guest_range(), pinned[1]);
    assert_eq!(residue[0].source_worker_id, 42);
    assert_eq!(residue[0].origin_move_id, 700);
}

#[test]
fn precopy_write_heavy_workload_stops_on_stall_and_max_rounds() {
    let _host = ensure_test_host();

    // Write-heavy workload that stays at 64 KiB every round -> hits Stalled!
    let mut dirty = ScriptedDirtySource {
        rounds: vec![
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
        ],
        cursor: 0,
        pinned: vec![],
    };
    let mut pusher = RecordingPusher {
        pushed: Vec::new(),
        advance_clock_per_push_ns: 0,
    };
    let policy = PreCopyPolicy {
        max_rounds: 10,
        stop_threshold_bytes: 0x1000,
        max_total_bytes: 0,
        min_progress_ratio: 0.20,
        max_consecutive_stalls: 1,
        deadline_ns: None,
        freeze_reserve_ns: 0,
    };
    let mut session = PreCopySession::new(policy);
    let stats = session.run_passes(&mut dirty, &mut pusher).unwrap();
    assert_eq!(stats.stop_reason, PreCopyStopReason::Stalled);
    assert_eq!(stats.rounds_completed, 2);

    // Disable stall detection (min_progress_ratio = 0.0) -> hits MaxRoundsReached.
    let mut dirty2 = ScriptedDirtySource {
        rounds: vec![
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
            vec![GuestPageRange::new(1, 0x10000, 0x10000).unwrap()],
        ],
        cursor: 0,
        pinned: vec![],
    };
    let mut pusher2 = RecordingPusher {
        pushed: Vec::new(),
        advance_clock_per_push_ns: 0,
    };
    let policy2 = PreCopyPolicy {
        max_rounds: 2,
        stop_threshold_bytes: 0x1000,
        max_total_bytes: 0,
        min_progress_ratio: 0.0,
        max_consecutive_stalls: 1,
        deadline_ns: None,
        freeze_reserve_ns: 0,
    };
    let mut session2 = PreCopySession::new(policy2);
    let stats2 = session2.run_passes(&mut dirty2, &mut pusher2).unwrap();
    assert_eq!(stats2.stop_reason, PreCopyStopReason::MaxRoundsReached);
    assert_eq!(stats2.rounds_completed, 2);
}

#[test]
fn precopy_evacuation_deadline_cutoff_via_host_monotonic_clock() {
    let _host = ensure_test_host();
    let now = host().monotonic_nanos();
    let deadline = now.saturating_add(50_000_000); // +50 ms
    let freeze_reserve = 10_000_000; // 10 ms reserve => 40 ms budget

    let mut dirty = ScriptedDirtySource {
        rounds: vec![
            vec![
                GuestPageRange::new(1, 0x10000, 0x4000).unwrap(),
                GuestPageRange::new(1, 0x20000, 0x4000).unwrap(),
                GuestPageRange::new(1, 0x30000, 0x4000).unwrap(),
                GuestPageRange::new(1, 0x40000, 0x4000).unwrap(),
            ],
            vec![GuestPageRange::new(1, 0x50000, 0x4000).unwrap()],
        ],
        cursor: 0,
        pinned: vec![],
    };
    // Each push advances the host monotonic clock by 25 ms -> after 2 pushes (50 ms),
    // deadline_ns - freeze_reserve_ns is exceeded and pre-copy stops cleanly!
    let mut pusher = RecordingPusher {
        pushed: Vec::new(),
        advance_clock_per_push_ns: 25_000_000,
    };

    let policy = PreCopyPolicy::evacuation(deadline, freeze_reserve);
    let mut session = PreCopySession::new(policy);
    let stats = session.run_passes(&mut dirty, &mut pusher).unwrap();

    assert_eq!(stats.stop_reason, PreCopyStopReason::DeadlineApproaching);
    assert_eq!(stats.rounds_completed, 1);
    assert!(
        pusher.pushed.len() <= 2,
        "must stop mid-round once evacuation deadline approaches (pushed {})",
        pusher.pushed.len()
    );
}

#[test]
fn canonicalize_guest_ranges_merges_overlapping_and_adjacent() {
    let merged = canonicalize_guest_ranges([
        GuestPageRange::new(1, 0x5000, 0x2000).unwrap(),
        GuestPageRange::new(1, 0x1000, 0x2000).unwrap(),
        GuestPageRange::new(1, 0x2000, 0x3000).unwrap(), // overlaps [0x1000,0x3000) & touches 0x5000
        GuestPageRange::new(2, 0x1000, 0x1000).unwrap(),
    ])
    .unwrap();

    assert_eq!(
        merged,
        vec![
            GuestPageRange::new(1, 0x1000, 0x6000).unwrap(),
            GuestPageRange::new(2, 0x1000, 0x1000).unwrap(),
        ]
    );
}

// ===========================================================================
// 4. L1 Live-Migration Handover State Machine & Crash-Injection Matrix
// ===========================================================================

struct TestSourceCallbacks {
    manifest: TransientMigrationManifest,
    thaw_count: Arc<AtomicUsize>,
    exit_count: Arc<AtomicUsize>,
}

impl SourceMigrationCallbacks for TestSourceCallbacks {
    fn freeze_and_build_manifest(&mut self) -> Result<TransientMigrationManifest, MigrationError> {
        Ok(self.manifest.clone())
    }

    fn thaw_on_abort(&mut self) {
        self.thaw_count.fetch_add(1, Ordering::SeqCst);
    }

    fn exit_without_thaw(&mut self) {
        self.exit_count.fetch_add(1, Ordering::SeqCst);
    }
}

struct TestTargetCallbacks {
    staged: Arc<AtomicBool>,
    resumed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    observed_residue_bytes: Arc<AtomicU64>,
}

impl TargetMigrationCallbacks for TestTargetCallbacks {
    fn stage_manifest(
        &mut self,
        _manifest: &TransientMigrationManifest,
    ) -> Result<(), MigrationError> {
        self.staged.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn resume_guest(
        &mut self,
        _manifest: &TransientMigrationManifest,
        residue_tracker: &PeerResidueTracker,
    ) -> Result<(), MigrationError> {
        self.observed_residue_bytes
            .store(residue_tracker.pending_residue_bytes(), Ordering::SeqCst);
        self.resumed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn abort_staged(&mut self) {
        self.aborted.store(true, Ordering::SeqCst);
    }
}

fn run_l1_pair(
    source_driver: SourceMigrationDriver,
    target_driver: TargetMigrationDriver,
    manifest: TransientMigrationManifest,
    fence: MigrationFenceAuthority,
    injector: MigrationCrashInjector,
) -> (
    rvisor_warden_snapshot::SourceMigrationOutcome,
    rvisor_warden_snapshot::TargetMigrationOutcome,
    usize,
    usize,
    u64,
) {
    let (mut src_tx, mut tgt_tx) = InMemoryMigrationTransport::pair();
    let src_fence = fence.clone();
    let tgt_fence = fence;
    let src_inj = injector.clone();
    let tgt_inj = injector;

    let thaw_count = Arc::new(AtomicUsize::new(0));
    let exit_count = Arc::new(AtomicUsize::new(0));
    let mut src_cb = TestSourceCallbacks {
        manifest,
        thaw_count: Arc::clone(&thaw_count),
        exit_count: Arc::clone(&exit_count),
    };

    let staged = Arc::new(AtomicBool::new(false));
    let resumed = Arc::new(AtomicBool::new(false));
    let aborted = Arc::new(AtomicBool::new(false));
    let observed_residue = Arc::new(AtomicU64::new(0));
    let mut tgt_cb = TestTargetCallbacks {
        staged,
        resumed,
        aborted,
        observed_residue_bytes: Arc::clone(&observed_residue),
    };

    let tgt_handle =
        thread::spawn(move || target_driver.run(&mut tgt_tx, &tgt_fence, &tgt_inj, &mut tgt_cb));
    let src_out = source_driver.run(&mut src_tx, &src_fence, &src_inj, &mut src_cb);
    let tgt_out = tgt_handle.join().expect("target thread must not panic");

    (
        src_out,
        tgt_out,
        thaw_count.load(Ordering::SeqCst),
        exit_count.load(Ordering::SeqCst),
        observed_residue.load(Ordering::SeqCst),
    )
}

#[test]
fn l1_happy_path_commits_advances_epoch_and_hands_off_residue() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(1001);
    let move_id = 55;
    let from_epoch = PlacementEpoch(4);
    let to_epoch = PlacementEpoch(5);

    let manifest = TransientMigrationManifest {
        job_id,
        move_id,
        placement_epoch: to_epoch,
        base_manifest_id: Some(sample_blob_id(0x33)),
        peer_ranges: vec![
            sample_peer_range(1, 0x10000, 0x4000, 7, move_id, 5),
            sample_peer_range(1, 0x20000, 0x2000, 7, move_id, 5),
        ],
        pinned_ranges: vec![GuestPageRange::new(1, 0x20000, 0x2000).unwrap()],
    };
    let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(3), LeaseTerm(9), u64::MAX);

    let (src, tgt, thaws, exits, observed_residue) = run_l1_pair(
        SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu),
        TargetMigrationDriver::new(cpu),
        manifest,
        fence.clone(),
        MigrationCrashInjector::none(),
    );

    assert!(
        src.error.is_none(),
        "unexpected source error: {:?}",
        src.error
    );
    assert!(
        tgt.error.is_none(),
        "unexpected target error: {:?}",
        tgt.error
    );
    assert_eq!(src.final_phase, MigrationPhase::SourceExited);
    assert_eq!(tgt.final_phase, MigrationPhase::Committed);
    assert!(!src.guest_owned_by_source);
    assert!(tgt.guest_owned_by_target);
    assert!(src.commit_confirmed);
    assert!(src.ack_received);
    assert!(tgt.resumed);
    assert!(tgt.ack_sent);
    assert_eq!(thaws, 0);
    assert_eq!(exits, 1);
    assert_eq!(fence.min_placement_epoch(), to_epoch);
    assert_eq!(observed_residue, 0x6000);
    assert_eq!(tgt.residue_tracker.pending_residue_bytes(), 0x6000);
    assert!(!tgt.residue_tracker.can_start_voluntary_op());
}

#[test]
fn l1_refuses_cpu_mismatch_stale_epoch_and_non_monotonic_epoch() {
    let _host = ensure_test_host();
    let job_id = sample_job_id(2002);

    // 1. CPU fingerprint mismatch (source has extra leaf1_ecx bit target lacks).
    let src_cpu = sample_x86_cpu(0x0000_0003, 64);
    let tgt_cpu = sample_x86_cpu(0x0000_0001, 64);
    let manifest = TransientMigrationManifest {
        job_id,
        move_id: 61,
        placement_epoch: PlacementEpoch(2),
        base_manifest_id: None,
        peer_ranges: vec![],
        pinned_ranges: vec![],
    };
    let fence =
        MigrationFenceAuthority::new(PlacementEpoch(1), LeaderTerm(1), LeaseTerm(1), u64::MAX);
    let (src, tgt, thaws, _, _) = run_l1_pair(
        SourceMigrationDriver::new(61, job_id, PlacementEpoch(1), PlacementEpoch(2), src_cpu),
        TargetMigrationDriver::new(tgt_cpu),
        manifest.clone(),
        fence,
        MigrationCrashInjector::none(),
    );
    assert!(src.guest_owned_by_source);
    assert!(!tgt.guest_owned_by_target);
    assert_eq!(thaws, 0, "refused before freeze so no thaw needed");
    assert!(matches!(
        tgt.error,
        Some(MigrationError::IncompatibleCpu(_))
    ));

    // 2. Cross-architecture refusal (arm64 -> x86_64).
    let fence_arch =
        MigrationFenceAuthority::new(PlacementEpoch(1), LeaderTerm(1), LeaseTerm(1), u64::MAX);
    let (src, tgt, _, _, _) = run_l1_pair(
        SourceMigrationDriver::new(
            62,
            job_id,
            PlacementEpoch(1),
            PlacementEpoch(2),
            sample_arm64_cpu(0x1),
        ),
        TargetMigrationDriver::new(tgt_cpu),
        TransientMigrationManifest {
            move_id: 62,
            ..manifest.clone()
        },
        fence_arch,
        MigrationCrashInjector::none(),
    );
    assert!(src.guest_owned_by_source);
    assert!(!tgt.guest_owned_by_target);
    assert!(matches!(
        tgt.error,
        Some(MigrationError::IncompatibleCpu(_))
    ));

    // 3. Non-monotonic epoch (from=1, to=3 != from+1) refused fail-closed.
    let fence_mono =
        MigrationFenceAuthority::new(PlacementEpoch(1), LeaderTerm(1), LeaseTerm(1), u64::MAX);
    let (src, tgt, _, _, _) = run_l1_pair(
        SourceMigrationDriver::new(63, job_id, PlacementEpoch(1), PlacementEpoch(3), tgt_cpu),
        TargetMigrationDriver::new(tgt_cpu),
        TransientMigrationManifest {
            move_id: 63,
            placement_epoch: PlacementEpoch(3),
            ..manifest.clone()
        },
        fence_mono,
        MigrationCrashInjector::none(),
    );
    assert!(src.guest_owned_by_source);
    assert!(!tgt.guest_owned_by_target);
    assert!(matches!(
        src.error,
        Some(MigrationError::InvalidEpochTransition { .. })
    ));

    // 4. Stale placement epoch (from=2 < min_epoch=5) refused fail-closed.
    let fence_stale =
        MigrationFenceAuthority::new(PlacementEpoch(5), LeaderTerm(1), LeaseTerm(1), u64::MAX);
    let (src, tgt, _, _, _) = run_l1_pair(
        SourceMigrationDriver::new(64, job_id, PlacementEpoch(2), PlacementEpoch(3), tgt_cpu),
        TargetMigrationDriver::new(tgt_cpu),
        TransientMigrationManifest {
            move_id: 64,
            placement_epoch: PlacementEpoch(3),
            ..manifest
        },
        fence_stale,
        MigrationCrashInjector::none(),
    );
    assert!(src.guest_owned_by_source);
    assert!(!tgt.guest_owned_by_target);
    assert!(matches!(
        src.error,
        Some(MigrationError::StalePlacementEpoch { .. })
    ));
}

#[test]
fn l1_exhaustive_crash_injection_matrix_proves_zero_split_brain_and_zero_orphan() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(3003);

    for (idx, point) in MigrationCrashPoint::ALL.into_iter().enumerate() {
        let move_id = 1000 + idx as u64;
        let from_epoch = PlacementEpoch(10);
        let to_epoch = PlacementEpoch(11);
        let manifest = TransientMigrationManifest {
            job_id,
            move_id,
            placement_epoch: to_epoch,
            base_manifest_id: None,
            peer_ranges: vec![sample_peer_range(1, 0x1000, 0x2000, 9, move_id, 11)],
            pinned_ranges: vec![],
        };
        let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(4), LeaseTerm(8), u64::MAX);
        let injector = MigrationCrashInjector::at(point);

        let (src, tgt, thaws, exits, _) = run_l1_pair(
            SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu),
            TargetMigrationDriver::new(cpu),
            manifest,
            fence,
            injector.clone(),
        );

        assert!(
            injector.triggered().contains(&point),
            "crash point {point:?} must have fired"
        );

        // INVARIANT 1: ZERO SPLIT-BRAIN across ALL 9 crash points!
        assert!(
            !(src.guest_owned_by_source && tgt.guest_owned_by_target),
            "SPLIT-BRAIN at {point:?}!"
        );

        if point.is_post_commit() {
            // Post-commit: Target MUST own the running sandbox; Source MUST NEVER thaw.
            assert!(!src.guest_owned_by_source, "{point:?}: source must not own");
            assert!(tgt.guest_owned_by_target, "{point:?}: target must own");
            assert!(src.commit_confirmed, "{point:?}: commit must be confirmed");
            assert_eq!(thaws, 0, "{point:?}: source must NEVER thaw post-commit");
            assert_eq!(exits, 1, "{point:?}: source must exit without thaw");
            assert_eq!(
                tgt.residue_tracker.pending_residue_bytes(),
                0x2000,
                "{point:?}: target must hold residue post-commit"
            );
        } else if point.is_fence_failure() {
            // Fence failure (expired lease / leader change mid-move):
            // Neither side commits; Target NEVER resumes; Source is cleanly fenced.
            assert!(src.fenced, "{point:?}: source must be fenced");
            assert!(
                !src.guest_owned_by_source,
                "{point:?}: fenced source must not own"
            );
            assert!(!tgt.guest_owned_by_target, "{point:?}: target must not own");
            assert!(!src.commit_confirmed, "{point:?}: must not commit");
            assert_eq!(thaws, 0, "{point:?}: fenced source must not thaw");
            assert_eq!(exits, 1, "{point:?}: fenced source must exit");
            assert_eq!(tgt.residue_tracker.pending_residue_bytes(), 0);
        } else {
            // Pre-commit crash/abort: ZERO ORPHAN — Source owns sandbox, Target never resumes!
            assert!(
                src.guest_owned_by_source,
                "{point:?}: source must retain ownership"
            );
            assert!(!tgt.guest_owned_by_target, "{point:?}: target must not own");
            assert!(!src.commit_confirmed, "{point:?}: must not confirm commit");
            assert_eq!(tgt.residue_tracker.pending_residue_bytes(), 0);
        }
    }
}

#[test]
fn l1_stress_commit_boundary_races_64_iterations_each() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(4004);

    for point in [
        MigrationCrashPoint::TargetAfterReadyBeforeCommit,
        MigrationCrashPoint::TargetAfterCommitBeforeAck,
    ] {
        for iter in 0..64u64 {
            let move_id = 5000 + iter;
            let from_epoch = PlacementEpoch(20);
            let to_epoch = PlacementEpoch(21);
            let manifest = TransientMigrationManifest {
                job_id,
                move_id,
                placement_epoch: to_epoch,
                base_manifest_id: None,
                peer_ranges: vec![sample_peer_range(1, 0x4000, 0x1000, 3, move_id, 21)],
                pinned_ranges: vec![],
            };
            let fence =
                MigrationFenceAuthority::new(from_epoch, LeaderTerm(2), LeaseTerm(5), u64::MAX);
            let (src, tgt, thaws, _, _) = run_l1_pair(
                SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu),
                TargetMigrationDriver::new(cpu),
                manifest,
                fence,
                MigrationCrashInjector::at(point),
            );

            // Exactly ONE owner in every single iteration (zero split-brain, zero orphan)!
            assert_ne!(
                src.guest_owned_by_source, tgt.guest_owned_by_target,
                "iter {iter} at {point:?}: expected exactly one owner (src={}, tgt={})",
                src.guest_owned_by_source, tgt.guest_owned_by_target
            );
            if point == MigrationCrashPoint::TargetAfterReadyBeforeCommit {
                assert!(src.guest_owned_by_source);
                assert_eq!(thaws, 1);
            } else {
                assert!(tgt.guest_owned_by_target);
                assert_eq!(thaws, 0);
            }
        }
    }
}

// ===========================================================================
// 5. Independent-Review Regression Tests (Fencing, CommitAck, Residue, Concurrency)
// ===========================================================================

#[test]
fn l1_source_abort_frozen_fences_instead_of_thawing_when_lease_or_leader_invalidated() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(5001);
    let from_epoch = PlacementEpoch(30);
    let to_epoch = PlacementEpoch(31);

    // Case A: Lease expires while Source is frozen waiting for `TargetReady`,
    // and Target replies `Abort` (e.g. due to expired lease).
    {
        let move_id = 6001;
        let manifest = TransientMigrationManifest {
            job_id,
            move_id,
            placement_epoch: to_epoch,
            base_manifest_id: None,
            peer_ranges: vec![sample_peer_range(1, 0x1000, 0x2000, 1, move_id, 31)],
            pinned_ranges: vec![],
        };
        let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(5), LeaseTerm(2), u64::MAX);
        let (mut src_tx, mut tgt_tx) = InMemoryMigrationTransport::pair();
        let peer_fence = fence.clone();

        let peer = thread::spawn(move || {
            let _ = tgt_tx.recv_message().expect("PrepareIntent");
            tgt_tx
                .send_message(&MigrationMessage::PrepareAck { move_id, to_epoch })
                .expect("PrepareAck");
            let _ = tgt_tx.recv_message().expect("FreezeAndManifest");
            // Expire lease while Source is frozen waiting for TargetReady!
            peer_fence.expire_lease();
            tgt_tx
                .send_message(&MigrationMessage::Abort {
                    move_id,
                    reason: "lease expired".into(),
                })
                .expect("Abort");
        });

        let thaw_count = Arc::new(AtomicUsize::new(0));
        let exit_count = Arc::new(AtomicUsize::new(0));
        let mut src_cb = TestSourceCallbacks {
            manifest,
            thaw_count: Arc::clone(&thaw_count),
            exit_count: Arc::clone(&exit_count),
        };
        let driver = SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu);
        let outcome = driver.run(
            &mut src_tx,
            &fence,
            &MigrationCrashInjector::none(),
            &mut src_cb,
        );
        peer.join().expect("peer thread must not panic");

        assert_eq!(outcome.final_phase, MigrationPhase::Fenced);
        assert!(!outcome.guest_owned_by_source);
        assert!(!outcome.rolled_back);
        assert!(outcome.fenced);
        assert!(outcome.exited_without_thaw);
        assert!(matches!(outcome.error, Some(MigrationError::LeaseExpired)));
        assert_eq!(
            thaw_count.load(Ordering::SeqCst),
            0,
            "fenced source MUST NEVER thaw"
        );
        assert_eq!(exit_count.load(Ordering::SeqCst), 1);
    }

    // Case B: Leader term changes while Source is frozen waiting for `CommitReceived`,
    // and Target aborts (or disconnects) on `Commit`.
    {
        let move_id = 6002;
        let manifest = TransientMigrationManifest {
            job_id,
            move_id,
            placement_epoch: to_epoch,
            base_manifest_id: None,
            peer_ranges: vec![sample_peer_range(1, 0x1000, 0x2000, 1, move_id, 31)],
            pinned_ranges: vec![],
        };
        let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(5), LeaseTerm(2), u64::MAX);
        let (mut src_tx, mut tgt_tx) = InMemoryMigrationTransport::pair();
        let peer_fence = fence.clone();

        let peer = thread::spawn(move || {
            let _ = tgt_tx.recv_message().expect("PrepareIntent");
            tgt_tx
                .send_message(&MigrationMessage::PrepareAck { move_id, to_epoch })
                .expect("PrepareAck");
            let _ = tgt_tx.recv_message().expect("FreezeAndManifest");
            tgt_tx
                .send_message(&MigrationMessage::TargetReady { move_id, to_epoch })
                .expect("TargetReady");
            let _ = tgt_tx.recv_message().expect("Commit");
            // Leader term advances while Source is waiting for CommitReceived!
            let _ = peer_fence.advance_leader_term();
            tgt_tx
                .send_message(&MigrationMessage::Abort {
                    move_id,
                    reason: "leader changed".into(),
                })
                .expect("Abort");
        });

        let thaw_count = Arc::new(AtomicUsize::new(0));
        let exit_count = Arc::new(AtomicUsize::new(0));
        let mut src_cb = TestSourceCallbacks {
            manifest,
            thaw_count: Arc::clone(&thaw_count),
            exit_count: Arc::clone(&exit_count),
        };
        let driver = SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu);
        let outcome = driver.run(
            &mut src_tx,
            &fence,
            &MigrationCrashInjector::none(),
            &mut src_cb,
        );
        peer.join().expect("peer thread must not panic");

        assert_eq!(outcome.final_phase, MigrationPhase::Fenced);
        assert!(!outcome.guest_owned_by_source);
        assert!(!outcome.rolled_back);
        assert!(outcome.fenced);
        assert!(outcome.exited_without_thaw);
        assert!(matches!(
            outcome.error,
            Some(MigrationError::LeaderChanged {
                expected: LeaderTerm(6),
                actual: LeaderTerm(5),
            })
        ));
        assert_eq!(
            thaw_count.load(Ordering::SeqCst),
            0,
            "fenced source MUST NEVER thaw"
        );
        assert_eq!(exit_count.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn l1_commit_ack_wrong_epoch_reports_stale_placement_epoch() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(5002);
    let move_id = 6003;
    let from_epoch = PlacementEpoch(40);
    let to_epoch = PlacementEpoch(41);
    let wrong_epoch = PlacementEpoch(99);

    let manifest = TransientMigrationManifest {
        job_id,
        move_id,
        placement_epoch: to_epoch,
        base_manifest_id: None,
        peer_ranges: vec![],
        pinned_ranges: vec![],
    };
    let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(1), LeaseTerm(1), u64::MAX);
    let (mut src_tx, mut tgt_tx) = InMemoryMigrationTransport::pair();

    let peer = thread::spawn(move || {
        let _ = tgt_tx.recv_message().expect("PrepareIntent");
        tgt_tx
            .send_message(&MigrationMessage::PrepareAck { move_id, to_epoch })
            .expect("PrepareAck");
        let _ = tgt_tx.recv_message().expect("FreezeAndManifest");
        tgt_tx
            .send_message(&MigrationMessage::TargetReady { move_id, to_epoch })
            .expect("TargetReady");
        let _ = tgt_tx.recv_message().expect("Commit");
        tgt_tx
            .send_message(&MigrationMessage::CommitReceived { move_id, to_epoch })
            .expect("CommitReceived");
        // Matching move_id, wrong to_epoch!
        tgt_tx
            .send_message(&MigrationMessage::CommitAck {
                move_id,
                to_epoch: wrong_epoch,
            })
            .expect("CommitAck");
    });

    let thaw_count = Arc::new(AtomicUsize::new(0));
    let exit_count = Arc::new(AtomicUsize::new(0));
    let mut src_cb = TestSourceCallbacks {
        manifest,
        thaw_count: Arc::clone(&thaw_count),
        exit_count: Arc::clone(&exit_count),
    };
    let driver = SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu);
    let outcome = driver.run(
        &mut src_tx,
        &fence,
        &MigrationCrashInjector::none(),
        &mut src_cb,
    );
    peer.join().expect("peer thread must not panic");

    assert_eq!(outcome.final_phase, MigrationPhase::SourceExited);
    assert!(outcome.commit_confirmed);
    assert!(!outcome.ack_received);
    assert!(outcome.exited_without_thaw);
    assert_eq!(thaw_count.load(Ordering::SeqCst), 0);
    assert_eq!(exit_count.load(Ordering::SeqCst), 1);
    assert!(matches!(
        outcome.error,
        Some(MigrationError::StalePlacementEpoch {
            expected_min,
            actual,
        }) if expected_min == to_epoch && actual == wrong_epoch
    ));
}

struct FailCommitReceivedSendTransport {
    inner: InMemoryMigrationTransport,
}

impl MigrationTransport for FailCommitReceivedSendTransport {
    fn send_frame(&mut self, payload: &[u8]) -> Result<(), MigrationError> {
        self.inner.send_frame(payload)
    }

    fn recv_frame(&mut self) -> Result<Vec<u8>, MigrationError> {
        self.inner.recv_frame()
    }

    fn send_message(&mut self, msg: &MigrationMessage) -> Result<(), MigrationError> {
        if matches!(msg, MigrationMessage::CommitReceived { .. }) {
            return Err(MigrationError::Transport(
                "injected CommitReceived send failure".into(),
            ));
        }
        self.inner.send_message(msg)
    }

    fn recv_message(&mut self) -> Result<MigrationMessage, MigrationError> {
        self.inner.recv_message()
    }

    fn close(&mut self) {
        self.inner.close();
    }
}

#[test]
fn l1_target_abort_on_commit_received_send_failure_returns_empty_residue_tracker() {
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(5003);
    let move_id = 6004;
    let from_epoch = PlacementEpoch(50);
    let to_epoch = PlacementEpoch(51);

    let manifest = TransientMigrationManifest {
        job_id,
        move_id,
        placement_epoch: to_epoch,
        base_manifest_id: None,
        peer_ranges: vec![
            sample_peer_range(1, 0x10000, 0x4000, 7, move_id, 51),
            sample_peer_range(1, 0x20000, 0x2000, 7, move_id, 51),
        ],
        pinned_ranges: vec![],
    };
    let fence = MigrationFenceAuthority::new(from_epoch, LeaderTerm(2), LeaseTerm(3), u64::MAX);
    let (mut src_tx, raw_tgt_tx) = InMemoryMigrationTransport::pair();
    let mut tgt_tx = FailCommitReceivedSendTransport { inner: raw_tgt_tx };

    let tgt_fence = fence.clone();
    let tgt_handle = thread::spawn(move || {
        let mut tgt_cb = TestTargetCallbacks {
            staged: Arc::new(AtomicBool::new(false)),
            resumed: Arc::new(AtomicBool::new(false)),
            aborted: Arc::new(AtomicBool::new(false)),
            observed_residue_bytes: Arc::new(AtomicU64::new(0)),
        };
        let target_driver = TargetMigrationDriver::new(cpu);
        target_driver.run(
            &mut tgt_tx,
            &tgt_fence,
            &MigrationCrashInjector::none(),
            &mut tgt_cb,
        )
    });

    let thaw_count = Arc::new(AtomicUsize::new(0));
    let exit_count = Arc::new(AtomicUsize::new(0));
    let mut src_cb = TestSourceCallbacks {
        manifest: manifest.clone(),
        thaw_count: Arc::clone(&thaw_count),
        exit_count: Arc::clone(&exit_count),
    };
    let src_driver = SourceMigrationDriver::new(move_id, job_id, from_epoch, to_epoch, cpu);
    let src_out = src_driver.run(
        &mut src_tx,
        &fence,
        &MigrationCrashInjector::none(),
        &mut src_cb,
    );
    let tgt_out = tgt_handle.join().expect("target thread must not panic");

    // Target failed sending CommitReceived -> aborted cleanly with empty residue_tracker
    // AND rolled back the in-flight commit epoch guard so min_placement_epoch stays at from_epoch!
    assert_eq!(tgt_out.final_phase, MigrationPhase::Aborted);
    assert!(tgt_out.aborted);
    assert!(!tgt_out.guest_owned_by_target);
    assert!(!tgt_out.resumed);
    assert!(matches!(tgt_out.error, Some(MigrationError::Transport(_))));
    assert_eq!(
        tgt_out.residue_tracker.pending_residue_bytes(),
        0,
        "aborted target outcome must return an empty PeerResidueTracker"
    );
    assert_eq!(
        fence.min_placement_epoch(),
        from_epoch,
        "failed CommitReceived send must NOT advance min_placement_epoch"
    );

    // Source never observed CommitReceived and fence is still valid -> rolled back and thawed.
    assert_eq!(src_out.final_phase, MigrationPhase::Aborted);
    assert!(src_out.guest_owned_by_source);
    assert!(src_out.rolled_back);
    assert_eq!(thaw_count.load(Ordering::SeqCst), 1);
    assert_eq!(exit_count.load(Ordering::SeqCst), 0);

    // Subsequent retry of the exact same `from_epoch -> to_epoch` transition MUST succeed cleanly!
    let retry_move_id = move_id + 1;
    let retry_manifest = TransientMigrationManifest {
        move_id: retry_move_id,
        peer_ranges: vec![
            sample_peer_range(1, 0x10000, 0x4000, 7, retry_move_id, 51),
            sample_peer_range(1, 0x20000, 0x2000, 7, retry_move_id, 51),
        ],
        ..manifest
    };
    let (retry_src, retry_tgt, retry_thaws, retry_exits, _) = run_l1_pair(
        SourceMigrationDriver::new(retry_move_id, job_id, from_epoch, to_epoch, cpu),
        TargetMigrationDriver::new(cpu),
        retry_manifest,
        fence.clone(),
        MigrationCrashInjector::none(),
    );
    assert_eq!(retry_src.final_phase, MigrationPhase::SourceExited);
    assert!(retry_src.commit_confirmed);
    assert!(retry_src.ack_received);
    assert!(!retry_src.guest_owned_by_source);
    assert_eq!(retry_thaws, 0);
    assert_eq!(retry_exits, 1);

    assert_eq!(retry_tgt.final_phase, MigrationPhase::Committed);
    assert!(retry_tgt.guest_owned_by_target);
    assert!(retry_tgt.resumed);
    assert!(retry_tgt.ack_sent);
    assert_eq!(retry_tgt.residue_tracker.pending_residue_bytes(), 0x6000);
    assert_eq!(fence.min_placement_epoch(), to_epoch);
}

#[test]
fn l1_commit_epoch_guard_fences_concurrent_commit_and_rolls_back_on_drop() {
    let _host = ensure_test_host();
    let from_epoch = PlacementEpoch(70);
    let to_epoch = PlacementEpoch(71);
    let authority = MigrationFenceAuthority::new(from_epoch, LeaderTerm(3), LeaseTerm(2), u64::MAX);
    let lease_fence = authority.current_fence();

    // Phase 1: acquire CommitEpochGuard; epoch floor must NOT advance yet.
    let guard = authority
        .try_begin_commit_epoch(from_epoch, to_epoch, &lease_fence)
        .expect("initial try_begin_commit_epoch must succeed");
    assert_eq!(authority.min_placement_epoch(), from_epoch);

    // While the guard is held (before commit()), any concurrent attempt for the same
    // transition must fail closed with StalePlacementEpoch.
    let concurrent = authority.try_begin_commit_epoch(from_epoch, to_epoch, &lease_fence);
    assert!(matches!(
        concurrent,
        Err(MigrationError::StalePlacementEpoch {
            expected_min,
            actual,
        }) if expected_min == to_epoch && actual == from_epoch
    ));

    // Dropping the uncommitted guard rolls back commit_in_progress without advancing epoch.
    drop(guard);
    assert_eq!(authority.min_placement_epoch(), from_epoch);

    // Retry succeeds cleanly and commit() advances min_placement_epoch to to_epoch.
    let retry_guard = authority
        .try_begin_commit_epoch(from_epoch, to_epoch, &lease_fence)
        .expect("retry after uncommitted drop must succeed");
    assert_eq!(authority.min_placement_epoch(), from_epoch);
    retry_guard.commit();
    assert_eq!(authority.min_placement_epoch(), to_epoch);

    // After commit(), repeating from_epoch -> to_epoch is permanently fenced.
    let post_commit = authority.try_begin_commit_epoch(from_epoch, to_epoch, &lease_fence);
    assert!(matches!(
        post_commit,
        Err(MigrationError::StalePlacementEpoch {
            expected_min,
            actual,
        }) if expected_min == to_epoch && actual == from_epoch
    ));
}

#[test]
fn l1_concurrent_duplicate_move_against_already_advanced_epoch_fails_closed_before_commit_received()
{
    let _host = ensure_test_host();
    let cpu = sample_x86_cpu(0x1, 64);
    let job_id = sample_job_id(5004);
    let from_epoch = PlacementEpoch(60);
    let to_epoch = PlacementEpoch(61);
    let move_a = 6010;
    let move_b = 6011;

    let shared_fence =
        MigrationFenceAuthority::new(from_epoch, LeaderTerm(7), LeaseTerm(4), u64::MAX);
    let lease_fence = shared_fence.current_fence();

    let manifest_a = TransientMigrationManifest {
        job_id,
        move_id: move_a,
        placement_epoch: to_epoch,
        base_manifest_id: None,
        peer_ranges: vec![sample_peer_range(1, 0x10000, 0x2000, 1, move_a, 61)],
        pinned_ranges: vec![],
    };
    let manifest_b = TransientMigrationManifest {
        job_id,
        move_id: move_b,
        placement_epoch: to_epoch,
        base_manifest_id: None,
        peer_ranges: vec![sample_peer_range(1, 0x10000, 0x2000, 1, move_b, 61)],
        pinned_ranges: vec![],
    };

    let (mut src_a, mut tgt_a) = InMemoryMigrationTransport::pair();
    let (mut src_b, mut tgt_b) = InMemoryMigrationTransport::pair();

    let fence_a = shared_fence.clone();
    let handle_a = thread::spawn(move || {
        let mut cb = TestTargetCallbacks {
            staged: Arc::new(AtomicBool::new(false)),
            resumed: Arc::new(AtomicBool::new(false)),
            aborted: Arc::new(AtomicBool::new(false)),
            observed_residue_bytes: Arc::new(AtomicU64::new(0)),
        };
        TargetMigrationDriver::new(cpu).run(
            &mut tgt_a,
            &fence_a,
            &MigrationCrashInjector::none(),
            &mut cb,
        )
    });

    let fence_b = shared_fence.clone();
    let handle_b = thread::spawn(move || {
        let mut cb = TestTargetCallbacks {
            staged: Arc::new(AtomicBool::new(false)),
            resumed: Arc::new(AtomicBool::new(false)),
            aborted: Arc::new(AtomicBool::new(false)),
            observed_residue_bytes: Arc::new(AtomicU64::new(0)),
        };
        TargetMigrationDriver::new(cpu).run(
            &mut tgt_b,
            &fence_b,
            &MigrationCrashInjector::none(),
            &mut cb,
        )
    });

    // Both moves pass PrepareIntent + FreezeAndManifest + TargetReady concurrently
    // before either commits (both are staged at from_epoch=60 -> to_epoch=61).
    for (src, move_id, manifest) in [
        (&mut src_a, move_a, manifest_a),
        (&mut src_b, move_b, manifest_b),
    ] {
        src.send_message(&MigrationMessage::PrepareIntent {
            move_id,
            job_id,
            from_epoch,
            to_epoch,
            cpu_fingerprint: cpu,
        })
        .expect("PrepareIntent");
        assert!(matches!(
            src.recv_message().expect("PrepareAck"),
            MigrationMessage::PrepareAck { .. }
        ));
        src.send_message(&MigrationMessage::FreezeAndManifest {
            transient_manifest: manifest,
            lease_fence,
        })
        .expect("FreezeAndManifest");
        assert!(matches!(
            src.recv_message().expect("TargetReady"),
            MigrationMessage::TargetReady { .. }
        ));
    }

    // Move A commits first and advances min_placement_epoch to 61.
    src_a
        .send_message(&MigrationMessage::Commit {
            move_id: move_a,
            to_epoch,
            lease_fence,
        })
        .expect("Commit A");
    assert!(matches!(
        src_a.recv_message().expect("CommitReceived A"),
        MigrationMessage::CommitReceived {
            move_id: id,
            to_epoch: ep
        } if id == move_a && ep == to_epoch
    ));
    assert!(matches!(
        src_a.recv_message().expect("CommitAck A"),
        MigrationMessage::CommitAck {
            move_id: id,
            to_epoch: ep
        } if id == move_a && ep == to_epoch
    ));

    // Move B now attempts to commit the already-advanced 60 -> 61 transition:
    // MUST fail closed BEFORE sending CommitReceived!
    src_b
        .send_message(&MigrationMessage::Commit {
            move_id: move_b,
            to_epoch,
            lease_fence,
        })
        .expect("Commit B");
    let reply_b = src_b.recv_message().expect("Abort B");
    assert!(
        matches!(reply_b, MigrationMessage::Abort { move_id: id, .. } if id == move_b),
        "duplicate move must receive Abort, not CommitReceived: got {reply_b:?}"
    );

    let out_a = handle_a.join().expect("target A must not panic");
    let out_b = handle_b.join().expect("target B must not panic");

    assert_eq!(out_a.final_phase, MigrationPhase::Committed);
    assert!(out_a.guest_owned_by_target);
    assert!(out_a.resumed);
    assert_eq!(out_a.residue_tracker.pending_residue_bytes(), 0x2000);

    assert_eq!(out_b.final_phase, MigrationPhase::Aborted);
    assert!(out_b.aborted);
    assert!(!out_b.guest_owned_by_target);
    assert!(!out_b.resumed);
    assert_eq!(out_b.residue_tracker.pending_residue_bytes(), 0);
    assert!(matches!(
        out_b.error,
        Some(MigrationError::StalePlacementEpoch {
            expected_min,
            actual,
        }) if expected_min == to_epoch && actual == from_epoch
    ));
}
