#![forbid(unsafe_code)]

//! M8 Live Warden Blue-Green Handover (U1–U4) protocol, crash-injection,
//! and multi-version schema-upgrade corpus tests.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use rvisor_blob::BlobId;
use rvisor_kernel_core::kind::{AddressSpace, FileDescription, Inode, Task, ThreadGroup};
use rvisor_kernel_core::{Host, HostError, HostRegion, LockLevel, RegionId, init_host};
use rvisor_kernel_table::{
    ColumnDescriptor, ColumnSpec, ColumnUpgradePlan, Handle, PersistError, QuiescenceDomain,
    TableConfig, TableSchemaDescriptor, TableSet, define_plain,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_warden_snapshot::{
    BlueHandoverCallbacks, CrashInjector, CrashPoint, ExtentPayloadDescriptor,
    ExternalFdDescriptor, ExternalFdKind, GreenHandoverCallbacks, HANDOVER_MAGIC,
    HANDOVER_PROTOCOL_VERSION, HandoverEnvelope, HandoverError, HandoverMessage, HandoverMetadata,
    HandoverPhase, HandoverStateMachine, HandoverTransport, InMemoryFd, InMemoryHandoverTransport,
    MAX_HANDOVER_ENVELOPE_BYTES, MigrationRowView, MultiHopSchemaStep, PlacementEpochFence,
    SchemaRegistry, SnapshotTableTarget, TableImageDescriptor, TableTarget, load_handover_tables,
    run_blue_handover, run_green_handover, table_schema_digest,
};

#[repr(C, align(4096))]
struct AlignedPage([u8; 4096]);

struct HandoverTestHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl HandoverTestHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
        }
    }
}

impl Host for HandoverTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages = len.max(4096).div_ceil(4096);
        let mut buf: Box<[AlignedPage]> = (0..pages)
            .map(|_| AlignedPage([0u8; 4096]))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let base = buf.as_mut_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, buf);
        Ok(HostRegion {
            id,
            base,
            len: pages * 4096,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        bitmap_out.fill(0);
        Ok(0)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(31).wrapping_add(7);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        1_000_000
    }

    fn boottime_nanos(&self) -> u64 {
        1_000_000
    }

    fn realtime_nanos(&self) -> u64 {
        1_700_000_000_000_000_000
    }

    fn write_console(&self, _: &[u8]) {}
}

fn ensure_test_host() {
    static HOST: OnceLock<HandoverTestHost> = OnceLock::new();
    let host = HOST.get_or_init(HandoverTestHost::new);
    let _ = init_host(host);
}

fn sample_metadata(handover_id: u64, epoch: u64) -> HandoverMetadata {
    HandoverMetadata {
        build_id: 10,
        min_compatible_build: 10,
        schema_epoch: 1,
        job_id: JobId::new(1, 42),
        placement_epoch: PlacementEpoch(epoch),
        handover_id,
    }
}

fn sample_envelope(handover_id: u64, epoch: u64) -> (HandoverEnvelope, Vec<InMemoryFd>) {
    let table_bytes = b"dummy-table-image".to_vec();
    let extent_bytes = vec![0xABu8; 4096];
    let console_bytes = b"console-pipe-fd".to_vec();

    let env = HandoverEnvelope {
        metadata: sample_metadata(handover_id, epoch),
        tables: vec![TableImageDescriptor {
            table_name: "Task".into(),
            schema_epoch: 1,
            schema_digest: 0x1234_5678_9ABC_DEF0,
            byte_len: table_bytes.len() as u64,
            fd_index: 0,
        }],
        extents: vec![ExtentPayloadDescriptor {
            object_id: 1,
            label: "extent_slab_0".into(),
            byte_len: extent_bytes.len() as u64,
            fd_index: 1,
            sha256: Some([0x5Au8; 32]),
        }],
        external_fds: vec![ExternalFdDescriptor {
            kind: ExternalFdKind::ConsoleStdout,
            logical_id: 1,
            label: "stdout".into(),
            fd_index: 2,
        }],
        manifest_id: Some(BlobId::from_bytes([0x11u8; BlobId::WIRE_LEN])),
        inline_payload: b"inline-meta".to_vec(),
        expected_fd_count: 3,
    };
    let fds = vec![
        InMemoryFd::new(table_bytes),
        InMemoryFd::new(extent_bytes),
        InMemoryFd::new(console_bytes),
    ];
    (env, fds)
}

// ===========================================================================
// U1: Envelope Codec, Framing, and Strict Validation Bounds
// ===========================================================================

#[test]
fn u1_envelope_roundtrip_and_strict_bounds_validation() {
    let (env, fds) = sample_envelope(777, 5);
    env.validate(fds.len()).expect("valid envelope");

    // Roundtrip every message variant.
    let messages = [
        HandoverMessage::Prepare {
            envelope: env.clone(),
        },
        HandoverMessage::Ready {
            handover_id: 777,
            placement_epoch: PlacementEpoch(5),
            green_build_id: 11,
        },
        HandoverMessage::Reject {
            handover_id: 777,
            reason: "schema mismatch".into(),
        },
        HandoverMessage::Commit {
            handover_id: 777,
            placement_epoch: PlacementEpoch(5),
        },
        HandoverMessage::CommitReceived { handover_id: 777 },
        HandoverMessage::CommitAck { handover_id: 777 },
        HandoverMessage::Abort {
            handover_id: 777,
            reason: "pre-commit abort".into(),
        },
    ];
    for msg in &messages {
        let encoded = msg.encode().expect("encode");
        assert_eq!(&encoded[0..4], &HANDOVER_MAGIC);
        assert_eq!(
            u16::from_le_bytes([encoded[4], encoded[5]]),
            HANDOVER_PROTOCOL_VERSION
        );
        let decoded = HandoverMessage::decode(&encoded).expect("decode");
        assert_eq!(&decoded, msg);
    }

    // Invalid magic.
    let mut bad_magic = messages[1].encode().unwrap();
    bad_magic[0] = b'X';
    assert!(matches!(
        HandoverMessage::decode(&bad_magic),
        Err(HandoverError::Protocol(_))
    ));

    // Unsupported version.
    let mut bad_ver = messages[1].encode().unwrap();
    bad_ver[4..6].copy_from_slice(&99u16.to_le_bytes());
    assert!(matches!(
        HandoverMessage::decode(&bad_ver),
        Err(HandoverError::Protocol(_))
    ));

    // Truncated payload.
    let encoded_prep = messages[0].encode().unwrap();
    assert!(matches!(
        HandoverMessage::decode(&encoded_prep[..encoded_prep.len() - 3]),
        Err(HandoverError::Protocol(_))
    ));

    // Trailing garbage.
    let mut trailing = encoded_prep.clone();
    trailing.push(0xFF);
    assert!(matches!(
        HandoverMessage::decode(&trailing),
        Err(HandoverError::Protocol(_))
    ));

    // Oversized frame rejected.
    let oversized = vec![0u8; MAX_HANDOVER_ENVELOPE_BYTES + 1];
    assert!(matches!(
        HandoverMessage::decode(&oversized),
        Err(HandoverError::Protocol(_))
    ));

    // Mismatched FD count rejected.
    assert!(matches!(
        env.validate(2),
        Err(HandoverError::InvalidEnvelope(_))
    ));
    assert!(matches!(
        env.validate(4),
        Err(HandoverError::InvalidEnvelope(_))
    ));

    // Duplicate FD index rejected.
    let mut dup_fd = env.clone();
    dup_fd.extents[0].fd_index = 0; // collides with table[0]
    assert!(matches!(
        dup_fd.validate(3),
        Err(HandoverError::InvalidEnvelope(_))
    ));

    // Out-of-bounds FD index rejected.
    let mut oob_fd = env.clone();
    oob_fd.external_fds[0].fd_index = 9;
    assert!(matches!(
        oob_fd.validate(3),
        Err(HandoverError::InvalidEnvelope(_))
    ));

    // Unreferenced orphan FD rejected.
    let mut orphan = env.clone();
    orphan.expected_fd_count = 4;
    assert!(matches!(
        orphan.validate(4),
        Err(HandoverError::InvalidEnvelope(_))
    ));

    // Duplicate table name rejected.
    let mut dup_table = env.clone();
    dup_table.tables.push(TableImageDescriptor {
        table_name: "Task".into(),
        schema_epoch: 1,
        schema_digest: 1,
        byte_len: 10,
        fd_index: 3,
    });
    dup_table.expected_fd_count = 4;
    assert!(matches!(
        dup_table.validate(4),
        Err(HandoverError::InvalidEnvelope(_))
    ));

    // Zero handover_id rejected.
    let mut zero_id = env.clone();
    zero_id.metadata.handover_id = 0;
    assert!(matches!(
        zero_id.validate(3),
        Err(HandoverError::InvalidEnvelope(_))
    ));
}

// ===========================================================================
// U2: Strict Single-Commit State Machine & Monotonic PlacementEpochFence
// ===========================================================================

#[test]
fn u2_state_machine_transitions_and_lease_fence() {
    let mut sm = HandoverStateMachine::new();
    assert_eq!(sm.phase(), HandoverPhase::Idle);
    assert!(sm.can_blue_thaw());
    assert!(!sm.can_green_resume());

    // Illegal jump straight to Committed.
    assert!(matches!(
        sm.transition(HandoverPhase::Committed),
        Err(HandoverError::InvalidTransition {
            from: HandoverPhase::Idle,
            to: HandoverPhase::Committed
        })
    ));

    // Legal full path.
    for next in [
        HandoverPhase::Preparing,
        HandoverPhase::Prepared,
        HandoverPhase::Transferring,
        HandoverPhase::AwaitingReady,
        HandoverPhase::Ready,
    ] {
        sm.transition(next).unwrap();
        assert!(sm.can_blue_thaw());
        assert!(!sm.can_green_resume());
    }

    // Once CommitSent is entered, Blue MUST NEVER thaw or roll back!
    sm.transition(HandoverPhase::CommitSent).unwrap();
    assert!(!sm.can_blue_thaw());
    assert!(!sm.can_green_resume());
    assert!(matches!(
        sm.transition(HandoverPhase::RolledBack),
        Err(HandoverError::InvalidTransition {
            from: HandoverPhase::CommitSent,
            to: HandoverPhase::RolledBack
        })
    ));

    sm.transition(HandoverPhase::Committed).unwrap();
    assert!(!sm.can_blue_thaw());
    assert!(sm.can_green_resume());

    sm.transition(HandoverPhase::BlueExited).unwrap();
    assert!(!sm.can_blue_thaw());
    assert!(!sm.can_green_resume());

    // PlacementEpochFence monotonic placement_epoch check.
    let mut fence = PlacementEpochFence::new(PlacementEpoch(5));
    assert!(matches!(
        fence.verify(PlacementEpoch(4)),
        Err(HandoverError::StalePlacementEpoch {
            expected_min: PlacementEpoch(5),
            actual: PlacementEpoch(4),
        })
    ));
    fence.verify(PlacementEpoch(5)).unwrap();
    fence.advance(PlacementEpoch(5)).unwrap();
    assert_eq!(fence.min_placement_epoch(), PlacementEpoch(6));
    assert!(matches!(
        fence.verify(PlacementEpoch(5)),
        Err(HandoverError::StalePlacementEpoch { .. })
    ));

    fence.revoke();
    assert!(matches!(
        fence.verify(PlacementEpoch(100)),
        Err(HandoverError::PlacementEpochFenceRevoked)
    ));
}

// ===========================================================================
// U3: Exhaustive Crash Injection at Every Single Phase Boundary (All 11)
// ===========================================================================

struct SimpleBlue {
    handover_id: u64,
    epoch: u64,
    thaw_calls: Arc<AtomicUsize>,
    exit_calls: Arc<AtomicUsize>,
}

impl BlueHandoverCallbacks<InMemoryFd> for SimpleBlue {
    fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<InMemoryFd>), HandoverError> {
        Ok(sample_envelope(self.handover_id, self.epoch))
    }

    fn thaw_on_rollback(&mut self) {
        self.thaw_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn exit_after_commit(&mut self) {
        self.exit_calls.fetch_add(1, Ordering::SeqCst);
    }
}

struct SimpleGreen {
    staged: Arc<AtomicBool>,
    resumed: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
}

impl GreenHandoverCallbacks<InMemoryFd> for SimpleGreen {
    fn load_and_upgrade(
        &mut self,
        _envelope: &HandoverEnvelope,
        _fds: Vec<InMemoryFd>,
    ) -> Result<(), HandoverError> {
        self.staged.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn resume_guest(&mut self) -> Result<(), HandoverError> {
        self.resumed.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn abort_staged(&mut self) {
        self.aborted.store(true, Ordering::SeqCst);
    }
}

#[test]
fn u3_happy_path_and_all_11_crash_points_zero_split_brain() {
    // 1. Happy path (no crash injected).
    {
        let (mut blue_tx, mut green_tx) = InMemoryHandoverTransport::pair();
        let thaw_calls = Arc::new(AtomicUsize::new(0));
        let exit_calls = Arc::new(AtomicUsize::new(0));
        let staged = Arc::new(AtomicBool::new(false));
        let resumed = Arc::new(AtomicBool::new(false));
        let aborted = Arc::new(AtomicBool::new(false));

        let g_staged = Arc::clone(&staged);
        let g_resumed = Arc::clone(&resumed);
        let g_aborted = Arc::clone(&aborted);
        let green_handle = thread::spawn(move || {
            let mut fence = PlacementEpochFence::new(PlacementEpoch(10));
            let inj = CrashInjector::none();
            let mut cb = SimpleGreen {
                staged: g_staged,
                resumed: g_resumed,
                aborted: g_aborted,
            };
            run_green_handover(&mut green_tx, 11, &mut fence, &inj, &mut cb)
        });

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(10));
        let blue_inj = CrashInjector::none();
        let mut blue_cb = SimpleBlue {
            handover_id: 1000,
            epoch: 10,
            thaw_calls: Arc::clone(&thaw_calls),
            exit_calls: Arc::clone(&exit_calls),
        };
        let blue_out = run_blue_handover(&mut blue_tx, &mut blue_fence, &blue_inj, &mut blue_cb);
        let green_out = green_handle.join().expect("green thread");

        assert!(blue_out.error.is_none());
        assert!(green_out.error.is_none());
        assert_eq!(blue_out.final_phase, HandoverPhase::BlueExited);
        assert_eq!(green_out.final_phase, HandoverPhase::Committed);
        assert!(!blue_out.guest_owned_by_blue);
        assert!(green_out.guest_owned_by_green);
        assert!(blue_out.commit_sent && blue_out.ack_received);
        assert!(green_out.resumed && green_out.ack_sent);
        assert_eq!(thaw_calls.load(Ordering::SeqCst), 0);
        assert_eq!(exit_calls.load(Ordering::SeqCst), 1);
        assert!(staged.load(Ordering::SeqCst) && resumed.load(Ordering::SeqCst));
        assert!(!aborted.load(Ordering::SeqCst));
        // Both fences advanced past epoch 10.
        assert_eq!(blue_fence.min_placement_epoch(), PlacementEpoch(11));
    }

    // 2. Exhaustive crash injection across all 11 CrashPoints.
    for (idx, &point) in CrashPoint::ALL.iter().enumerate() {
        let (mut blue_tx, mut green_tx) = InMemoryHandoverTransport::pair();
        let thaw_calls = Arc::new(AtomicUsize::new(0));
        let exit_calls = Arc::new(AtomicUsize::new(0));
        let staged = Arc::new(AtomicBool::new(false));
        let resumed = Arc::new(AtomicBool::new(false));
        let aborted = Arc::new(AtomicBool::new(false));

        let shared_injector = CrashInjector::at(point);
        let green_inj = shared_injector.clone();
        let g_staged = Arc::clone(&staged);
        let g_resumed = Arc::clone(&resumed);
        let g_aborted = Arc::clone(&aborted);

        let green_handle = thread::spawn(move || {
            let mut fence = PlacementEpochFence::new(PlacementEpoch(20));
            let mut cb = SimpleGreen {
                staged: g_staged,
                resumed: g_resumed,
                aborted: g_aborted,
            };
            let out = run_green_handover(&mut green_tx, 11, &mut fence, &green_inj, &mut cb);
            drop(green_tx);
            out
        });

        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(20));
        let mut blue_cb = SimpleBlue {
            handover_id: 2000 + idx as u64,
            epoch: 20,
            thaw_calls: Arc::clone(&thaw_calls),
            exit_calls: Arc::clone(&exit_calls),
        };
        let blue_out = run_blue_handover(
            &mut blue_tx,
            &mut blue_fence,
            &shared_injector,
            &mut blue_cb,
        );
        drop(blue_tx);
        let green_out = green_handle.join().expect("green thread");

        // Crash point MUST have fired!
        assert_eq!(
            shared_injector.triggered(),
            vec![point],
            "expected crash point {point:?} to fire"
        );

        // ZERO SPLIT-BRAIN INVARIANT: strictly one side owns the guest!
        assert!(
            blue_out.guest_owned_by_blue ^ green_out.guest_owned_by_green,
            "SPLIT-BRAIN OR ORPHAN at {point:?}: blue_owns={}, green_owns={}",
            blue_out.guest_owned_by_blue,
            green_out.guest_owned_by_green
        );

        if point.is_post_commit() {
            // Post-commit crash: Green MUST own and resume; Blue MUST NOT thaw!
            assert!(
                !blue_out.guest_owned_by_blue,
                "{point:?}: Blue must not own guest after Commit"
            );
            assert!(blue_out.commit_sent, "{point:?}: Commit must be sent");
            assert!(
                blue_out.exited_without_thaw,
                "{point:?}: Blue must exit without thaw"
            );
            assert!(!blue_out.rolled_back, "{point:?}: Blue must NOT roll back");
            assert_eq!(
                thaw_calls.load(Ordering::SeqCst),
                0,
                "{point:?}: Blue thaw_on_rollback must NOT be called"
            );
            assert_eq!(exit_calls.load(Ordering::SeqCst), 1);

            assert!(
                green_out.guest_owned_by_green && green_out.resumed,
                "{point:?}: Green must own and resume guest after Commit"
            );
            assert!(resumed.load(Ordering::SeqCst));
        } else {
            // Pre-commit crash: Blue MUST own guest (and thaw if already stopped); Green MUST NOT resume!
            assert!(
                blue_out.guest_owned_by_blue,
                "{point:?}: Blue must retain ownership before Commit"
            );
            assert!(!blue_out.commit_sent, "{point:?}: Commit must NOT be sent");
            assert_eq!(exit_calls.load(Ordering::SeqCst), 0);
            if point == CrashPoint::BlueBeforePrepare {
                assert_eq!(thaw_calls.load(Ordering::SeqCst), 0);
            } else {
                assert!(blue_out.rolled_back, "{point:?}: Blue must roll back");
                assert_eq!(thaw_calls.load(Ordering::SeqCst), 1);
            }

            assert!(
                !green_out.guest_owned_by_green && !green_out.resumed,
                "{point:?}: Green must NOT resume before Commit"
            );
            assert!(!resumed.load(Ordering::SeqCst));
        }
    }
}

#[test]
fn u3_green_after_ready_before_commit_stress_zero_orphan_zero_split_brain() {
    // Regression stress test for #780: repeatedly hammer the commit-boundary crash
    // points across varied scheduling interleavings so Blue's `send(Commit)` races
    // both before and after Green's crash/close at `GreenAfterReadyBeforeCommit`.
    for iter in 0..64u64 {
        for &point in &[
            CrashPoint::GreenAfterReadyBeforeCommit,
            CrashPoint::GreenAfterCommitBeforeAck,
            CrashPoint::BlueAfterCommitBeforeExit,
        ] {
            let (mut blue_tx, mut green_tx) = InMemoryHandoverTransport::pair();
            let thaw_calls = Arc::new(AtomicUsize::new(0));
            let exit_calls = Arc::new(AtomicUsize::new(0));
            let staged = Arc::new(AtomicBool::new(false));
            let resumed = Arc::new(AtomicBool::new(false));
            let aborted = Arc::new(AtomicBool::new(false));

            let shared_injector = CrashInjector::at(point);
            let green_inj = shared_injector.clone();
            let g_staged = Arc::clone(&staged);
            let g_resumed = Arc::clone(&resumed);
            let g_aborted = Arc::clone(&aborted);
            let hold_green_tx_after_return = iter % 2 == 1;

            let green_handle = thread::spawn(move || {
                if iter % 3 == 0 {
                    thread::yield_now();
                }
                let mut fence = PlacementEpochFence::new(PlacementEpoch(30));
                let mut cb = SimpleGreen {
                    staged: g_staged,
                    resumed: g_resumed,
                    aborted: g_aborted,
                };
                let out = run_green_handover(&mut green_tx, 11, &mut fence, &green_inj, &mut cb);
                if hold_green_tx_after_return {
                    // Deliberately delay dropping `green_tx` so Blue must observe EOF via
                    // `transport.close()` / `CommitReceived` rather than relying on drop timing.
                    thread::yield_now();
                }
                drop(green_tx);
                out
            });

            if iter % 3 == 1 {
                thread::yield_now();
            }
            let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(30));
            let mut blue_cb = SimpleBlue {
                handover_id: 30_000 + iter * 4 + point as u64,
                epoch: 30,
                thaw_calls: Arc::clone(&thaw_calls),
                exit_calls: Arc::clone(&exit_calls),
            };
            let blue_out = run_blue_handover(
                &mut blue_tx,
                &mut blue_fence,
                &shared_injector,
                &mut blue_cb,
            );
            drop(blue_tx);
            let green_out = green_handle.join().expect("green thread");

            assert_eq!(shared_injector.triggered(), vec![point]);
            assert!(
                blue_out.guest_owned_by_blue ^ green_out.guest_owned_by_green,
                "iter={iter} SPLIT-BRAIN OR ORPHAN at {point:?}: blue_owns={}, green_owns={}",
                blue_out.guest_owned_by_blue,
                green_out.guest_owned_by_green
            );
            if point.is_post_commit() {
                assert!(!blue_out.guest_owned_by_blue && blue_out.commit_sent);
                assert_eq!(thaw_calls.load(Ordering::SeqCst), 0);
                assert_eq!(exit_calls.load(Ordering::SeqCst), 1);
                assert!(green_out.guest_owned_by_green && green_out.resumed);
                assert!(resumed.load(Ordering::SeqCst));
            } else {
                assert!(blue_out.guest_owned_by_blue && !blue_out.commit_sent);
                assert!(blue_out.rolled_back);
                assert_eq!(thaw_calls.load(Ordering::SeqCst), 1);
                assert_eq!(exit_calls.load(Ordering::SeqCst), 0);
                assert!(!green_out.guest_owned_by_green && !green_out.resumed);
                assert!(!resumed.load(Ordering::SeqCst));
            }
        }
    }
}

#[test]
fn u3_green_commit_received_send_failure_aborts_green_and_rolls_back_blue() {
    struct FailOnCommitReceived {
        inner: InMemoryHandoverTransport,
    }

    impl HandoverTransport for FailOnCommitReceived {
        type Fd = InMemoryFd;

        fn send_frame(&mut self, payload: &[u8], fds: &[Self::Fd]) -> Result<(), HandoverError> {
            if matches!(
                HandoverMessage::decode(payload),
                Ok(HandoverMessage::CommitReceived { .. })
            ) {
                return Err(HandoverError::Transport(
                    "injected CommitReceived send failure".into(),
                ));
            }
            self.inner.send_frame(payload, fds)
        }

        fn recv_frame(&mut self) -> Result<(Vec<u8>, Vec<Self::Fd>), HandoverError> {
            self.inner.recv_frame()
        }

        fn close(&mut self) {
            self.inner.close();
        }
    }

    let (mut blue_tx, green_inner) = InMemoryHandoverTransport::pair();
    let mut green_tx = FailOnCommitReceived { inner: green_inner };

    let thaw_calls = Arc::new(AtomicUsize::new(0));
    let exit_calls = Arc::new(AtomicUsize::new(0));
    let staged = Arc::new(AtomicBool::new(false));
    let resumed = Arc::new(AtomicBool::new(false));
    let aborted = Arc::new(AtomicBool::new(false));

    let g_staged = Arc::clone(&staged);
    let g_resumed = Arc::clone(&resumed);
    let g_aborted = Arc::clone(&aborted);
    let green_handle = thread::spawn(move || {
        let mut fence = PlacementEpochFence::new(PlacementEpoch(40));
        let inj = CrashInjector::none();
        let mut cb = SimpleGreen {
            staged: g_staged,
            resumed: g_resumed,
            aborted: g_aborted,
        };
        let out = run_green_handover(&mut green_tx, 11, &mut fence, &inj, &mut cb);
        (out, fence.min_placement_epoch())
    });

    let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(40));
    let mut blue_cb = SimpleBlue {
        handover_id: 40_001,
        epoch: 40,
        thaw_calls: Arc::clone(&thaw_calls),
        exit_calls: Arc::clone(&exit_calls),
    };
    let blue_out = run_blue_handover(
        &mut blue_tx,
        &mut blue_fence,
        &CrashInjector::none(),
        &mut blue_cb,
    );
    let (green_out, green_min_epoch) = green_handle.join().expect("green thread");

    assert!(blue_out.guest_owned_by_blue ^ green_out.guest_owned_by_green);
    assert!(blue_out.guest_owned_by_blue && blue_out.rolled_back && !blue_out.commit_sent);
    assert_eq!(thaw_calls.load(Ordering::SeqCst), 1);
    assert_eq!(exit_calls.load(Ordering::SeqCst), 0);
    assert_eq!(blue_fence.min_placement_epoch(), PlacementEpoch(40));

    assert!(!green_out.guest_owned_by_green && !green_out.resumed);
    assert_eq!(green_out.final_phase, HandoverPhase::RolledBack);
    assert!(staged.load(Ordering::SeqCst));
    assert!(!resumed.load(Ordering::SeqCst));
    assert!(aborted.load(Ordering::SeqCst));
    assert_eq!(green_min_epoch, PlacementEpoch(40));
}

// ===========================================================================
// U4: Multi-Version Schema-Upgrade Corpus (v1 -> v2 -> v3 across 5 tables)
//     + Incompatibility Rejections Triggering Clean Blue Rollback
// ===========================================================================

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct BaseRowV1 {
        pub id: u64,
        pub metric: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct DerivedV2 {
        pub scaled: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct DerivedV3 {
        pub checksum: u64,
    }
}

define_plain! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct AdditiveZeroV3 {
        pub flags: u64,
        pub reserved: u64,
    }
}

struct CorpusV1ToV2;

impl MultiHopSchemaStep for CorpusV1ToV2 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            if let Some(src_idx) = source.column_index_by_name(&col.name) {
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else if col.name == "derived_v2" {
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name == "derived_v2" {
            let base = source_row
                .column_bytes_by_name("base")
                .ok_or(PersistError::CorruptImage("missing base column"))?;
            let metric = u64::from_le_bytes(base[8..16].try_into().expect("8 bytes"));
            let scaled = metric * 5 + 11;
            dst[0..8].copy_from_slice(&scaled.to_le_bytes());
        }
        Ok(())
    }
}

struct CorpusV2ToV3;

impl MultiHopSchemaStep for CorpusV2ToV3 {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        let mut plans = Vec::with_capacity(target.columns.len());
        for col in &target.columns {
            if let Some(src_idx) = source.column_index_by_name(&col.name) {
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else if col.name == "derived_v3" {
                plans.push(ColumnUpgradePlan::TransformRow);
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }

    fn transform_row(
        &self,
        _target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &MigrationRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        if target_col.name == "derived_v3" {
            let base = source_row
                .column_bytes_by_name("base")
                .ok_or(PersistError::CorruptImage("missing base column"))?;
            let id = u64::from_le_bytes(base[0..8].try_into().expect("8 bytes"));
            let v2 = source_row
                .column_bytes_by_name("derived_v2")
                .ok_or(PersistError::CorruptImage("missing derived_v2 column"))?;
            let scaled = u64::from_le_bytes(v2[0..8].try_into().expect("8 bytes"));
            let checksum = scaled.wrapping_add(id * 1000);
            dst[0..8].copy_from_slice(&checksum.to_le_bytes());
        }
        Ok(())
    }
}

struct CorpusDump {
    descriptors: Vec<TableImageDescriptor>,
    fds: Vec<InMemoryFd>,
    task_handles: (Handle<Task>, Handle<Task>, Handle<Task>),
    tg_handles: (Handle<ThreadGroup>, Handle<ThreadGroup>),
    as_handle: Handle<AddressSpace>,
    inode_handle: Handle<Inode>,
    open_file_handle: Handle<FileDescription>,
}

fn build_v1_corpus_dump() -> CorpusDump {
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(Arc::clone(&q));
    let thread = q.register();
    let cfg = TableConfig {
        chunk_shift: 4,
        ..TableConfig::small()
    };

    // 1. Task table (v1): 3 allocated, middle one freed to verify generation & free-slot preservation.
    let t_task = ts.create_table_with_schema_version::<Task>(cfg, 1);
    let l_task = t_task
        .add_padded_lock_column(LockLevel::ProcessTree)
        .unwrap();
    let c_task = t_task
        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), l_task.domain())
        .unwrap();
    let h_t1 = {
        let mut d = t_task.alloc_draft(&thread).unwrap();
        c_task.init(&mut d, BaseRowV1 { id: 1, metric: 10 });
        d.publish()
    };
    let h_t2_freed = {
        let mut d = t_task.alloc_draft(&thread).unwrap();
        c_task.init(&mut d, BaseRowV1 { id: 2, metric: 20 });
        d.publish()
    };
    let h_t3 = {
        let mut d = t_task.alloc_draft(&thread).unwrap();
        c_task.init(&mut d, BaseRowV1 { id: 3, metric: 30 });
        d.publish()
    };
    assert!(t_task.free(&thread, h_t2_freed));
    let img_task = t_task.dump_full().unwrap();

    // 2. ThreadGroup table (v1).
    let t_tg = ts.create_table_with_schema_version::<ThreadGroup>(cfg, 1);
    let l_tg = t_tg.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
    let c_tg = t_tg
        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), l_tg.domain())
        .unwrap();
    let h_tg1 = {
        let mut d = t_tg.alloc_draft(&thread).unwrap();
        c_tg.init(
            &mut d,
            BaseRowV1 {
                id: 10,
                metric: 100,
            },
        );
        d.publish()
    };
    let h_tg2 = {
        let mut d = t_tg.alloc_draft(&thread).unwrap();
        c_tg.init(
            &mut d,
            BaseRowV1 {
                id: 11,
                metric: 110,
            },
        );
        d.publish()
    };
    let img_tg = t_tg.dump_full().unwrap();

    // 3. AddressSpace table (v1).
    let t_as = ts.create_table_with_schema_version::<AddressSpace>(cfg, 1);
    let l_as = t_as
        .add_padded_lock_column(LockLevel::AddressSpaceMapping)
        .unwrap();
    let c_as = t_as
        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), l_as.domain())
        .unwrap();
    let h_as = {
        let mut d = t_as.alloc_draft(&thread).unwrap();
        c_as.init(
            &mut d,
            BaseRowV1 {
                id: 20,
                metric: 200,
            },
        );
        d.publish()
    };
    let img_as = t_as.dump_full().unwrap();

    // 4. Inode table (v1).
    let t_ino = ts.create_table_with_schema_version::<Inode>(cfg, 1);
    let l_ino = t_ino
        .add_padded_lock_column(LockLevel::FileContent)
        .unwrap();
    let c_ino = t_ino
        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), l_ino.domain())
        .unwrap();
    let h_ino = {
        let mut d = t_ino.alloc_draft(&thread).unwrap();
        c_ino.init(
            &mut d,
            BaseRowV1 {
                id: 30,
                metric: 300,
            },
        );
        d.publish()
    };
    let img_ino = t_ino.dump_full().unwrap();

    // 5. OpenFile (FileDescription) table (v1).
    let t_of = ts.create_table_with_schema_version::<FileDescription>(cfg, 1);
    let l_of = t_of.add_padded_lock_column(LockLevel::FdTable).unwrap();
    let c_of = t_of
        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), l_of.domain())
        .unwrap();
    let h_of = {
        let mut d = t_of.alloc_draft(&thread).unwrap();
        c_of.init(
            &mut d,
            BaseRowV1 {
                id: 40,
                metric: 400,
            },
        );
        d.publish()
    };
    let img_of = t_of.dump_full().unwrap();

    let entries = [
        ("Task", t_task.schema_descriptor(), img_task),
        ("ThreadGroup", t_tg.schema_descriptor(), img_tg),
        ("AddressSpace", t_as.schema_descriptor(), img_as),
        ("Inode", t_ino.schema_descriptor(), img_ino),
        ("OpenFile", t_of.schema_descriptor(), img_of),
    ];

    let mut descriptors = Vec::with_capacity(entries.len());
    let mut fds = Vec::with_capacity(entries.len());
    for (idx, (name, schema, bytes)) in entries.into_iter().enumerate() {
        descriptors.push(TableImageDescriptor {
            table_name: name.into(),
            schema_epoch: schema.schema_version,
            schema_digest: table_schema_digest(&schema),
            byte_len: bytes.len() as u64,
            fd_index: idx as u32,
        });
        fds.push(InMemoryFd::new(bytes));
    }

    CorpusDump {
        descriptors,
        fds,
        task_handles: (h_t1, h_t2_freed, h_t3),
        tg_handles: (h_tg1, h_tg2),
        as_handle: h_as,
        inode_handle: h_ino,
        open_file_handle: h_of,
    }
}

fn register_v1_v2_v3_corpus(reg: &mut SchemaRegistry, q: &Arc<QuiescenceDomain>) {
    let ts = TableSet::new(Arc::clone(q));
    let cfg = TableConfig {
        chunk_shift: 4,
        ..TableConfig::small()
    };

    macro_rules! reg_kind {
        ($kind:ty, $name:expr, $lock:expr) => {{
            let v2 = ts.create_table_with_schema_version::<$kind>(cfg, 2);
            let lk = v2.add_padded_lock_column($lock).unwrap();
            let _ = v2
                .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), lk.domain())
                .unwrap();
            let _ = v2
                .add_named_guarded_column::<DerivedV2>(ColumnSpec::new("derived_v2"), lk.domain())
                .unwrap();
            let v2_schema = v2.schema_descriptor();
            reg.register_multi_hop_step($name, 1, 2, Some(v2_schema), Box::new(CorpusV1ToV2));
            reg.register_multi_hop_step($name, 2, 3, None, Box::new(CorpusV2ToV3));
        }};
    }

    reg_kind!(Task, "Task", LockLevel::ProcessTree);
    reg_kind!(ThreadGroup, "ThreadGroup", LockLevel::ProcessTree);
    reg_kind!(AddressSpace, "AddressSpace", LockLevel::AddressSpaceMapping);
    reg_kind!(Inode, "Inode", LockLevel::FileContent);
    reg_kind!(FileDescription, "OpenFile", LockLevel::FdTable);
}

#[test]
fn u4_multi_version_v1_to_v2_to_v3_handover_corpus_and_rejections() {
    ensure_test_host();
    let dump = build_v1_corpus_dump();

    // 1. Full end-to-end handover upgrading all 5 tables from v1 -> v2 -> v3!
    {
        let (mut blue_tx, mut green_tx) = InMemoryHandoverTransport::pair();
        let blue_descs = dump.descriptors.clone();
        let blue_fds = dump.fds.clone();

        struct CorpusBlue {
            descs: Vec<TableImageDescriptor>,
            fds: Vec<InMemoryFd>,
            thawed: bool,
            exited: bool,
        }
        impl BlueHandoverCallbacks<InMemoryFd> for CorpusBlue {
            fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<InMemoryFd>), HandoverError> {
                let env = HandoverEnvelope {
                    metadata: HandoverMetadata {
                        build_id: 1,
                        min_compatible_build: 1,
                        schema_epoch: 1,
                        job_id: JobId::new(1, 99),
                        placement_epoch: PlacementEpoch(50),
                        handover_id: 9001,
                    },
                    expected_fd_count: self.fds.len() as u32,
                    tables: self.descs.clone(),
                    extents: Vec::new(),
                    external_fds: Vec::new(),
                    manifest_id: None,
                    inline_payload: Vec::new(),
                };
                Ok((env, self.fds.clone()))
            }
            fn thaw_on_rollback(&mut self) {
                self.thawed = true;
            }
            fn exit_after_commit(&mut self) {
                self.exited = true;
            }
        }

        let task_handles = dump.task_handles;
        let tg_handles = dump.tg_handles;
        let as_handle = dump.as_handle;
        let inode_handle = dump.inode_handle;
        let open_file_handle = dump.open_file_handle;

        let green_thread = thread::spawn(move || {
            ensure_test_host();
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let cfg = TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            };

            let mut reg = SchemaRegistry::new();
            register_v1_v2_v3_corpus(&mut reg, &q);

            macro_rules! make_v3 {
                ($kind:ty, $lock:expr) => {{
                    let t = ts.create_table_with_schema_version::<$kind>(cfg, 3);
                    let lk = t.add_padded_lock_column($lock).unwrap();
                    let c_base = t
                        .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), lk.domain())
                        .unwrap();
                    let c_v2 = t
                        .add_named_guarded_column::<DerivedV2>(
                            ColumnSpec::new("derived_v2"),
                            lk.domain(),
                        )
                        .unwrap();
                    let c_v3 = t
                        .add_named_guarded_column::<DerivedV3>(
                            ColumnSpec::new("derived_v3"),
                            lk.domain(),
                        )
                        .unwrap();
                    let c_zero = t
                        .add_named_guarded_column::<AdditiveZeroV3>(
                            ColumnSpec::new("additive_zero"),
                            lk.domain(),
                        )
                        .unwrap();
                    (t, lk, c_base, c_v2, c_v3, c_zero)
                }};
            }

            let (mut t_task, l_task, cb_task, c2_task, c3_task, cz_task) =
                make_v3!(Task, LockLevel::ProcessTree);
            let (mut t_tg, l_tg, cb_tg, c2_tg, c3_tg, cz_tg) =
                make_v3!(ThreadGroup, LockLevel::ProcessTree);
            let (mut t_as, l_as, cb_as, c2_as, c3_as, cz_as) =
                make_v3!(AddressSpace, LockLevel::AddressSpaceMapping);
            let (mut t_ino, l_ino, cb_ino, c2_ino, c3_ino, cz_ino) =
                make_v3!(Inode, LockLevel::FileContent);
            let (mut t_of, l_of, cb_of, c2_of, c3_of, cz_of) =
                make_v3!(FileDescription, LockLevel::FdTable);

            struct CorpusGreen<'a> {
                reg: &'a SchemaRegistry,
                targets: Vec<&'a mut dyn SnapshotTableTarget>,
                loaded_count: usize,
                resumed: bool,
            }
            impl GreenHandoverCallbacks<InMemoryFd> for CorpusGreen<'_> {
                fn load_and_upgrade(
                    &mut self,
                    envelope: &HandoverEnvelope,
                    fds: Vec<InMemoryFd>,
                ) -> Result<(), HandoverError> {
                    let loaded =
                        load_handover_tables(envelope, self.reg, &mut self.targets, |fd_idx| {
                            fds.get(fd_idx as usize)
                                .map(|f| f.bytes.clone())
                                .ok_or_else(|| {
                                    HandoverError::InvalidEnvelope("missing fd index".into())
                                })
                        })?;
                    assert_eq!(loaded.len(), 5);
                    for entry in &loaded {
                        assert_eq!(entry.from_epoch, 1);
                        assert_eq!(entry.to_epoch, 3);
                        assert!(entry.upgraded);
                    }
                    self.loaded_count = loaded.len();
                    Ok(())
                }
                fn resume_guest(&mut self) -> Result<(), HandoverError> {
                    self.resumed = true;
                    Ok(())
                }
                fn abort_staged(&mut self) {}
            }

            let out = {
                let mut tgt_task = TableTarget::new("Task", &mut t_task);
                let mut tgt_tg = TableTarget::new("ThreadGroup", &mut t_tg);
                let mut tgt_as = TableTarget::new("AddressSpace", &mut t_as);
                let mut tgt_ino = TableTarget::new("Inode", &mut t_ino);
                let mut tgt_of = TableTarget::new("OpenFile", &mut t_of);

                let mut cb = CorpusGreen {
                    reg: &reg,
                    targets: vec![
                        &mut tgt_task,
                        &mut tgt_tg,
                        &mut tgt_as,
                        &mut tgt_ino,
                        &mut tgt_of,
                    ],
                    loaded_count: 0,
                    resumed: false,
                };
                let mut fence = PlacementEpochFence::new(PlacementEpoch(50));
                let inj = CrashInjector::none();
                let out = run_green_handover(&mut green_tx, 3, &mut fence, &inj, &mut cb);
                assert_eq!(cb.loaded_count, 5);
                assert!(cb.resumed);
                out
            };

            // Verify every single upgraded row, generation, free slot, and additive-zero column!
            let mut task_live = 0usize;
            t_task.for_each_live(|_| task_live += 1);
            assert_eq!(task_live, 2);
            assert!(l_task.read(&t_task, task_handles.1).is_none());
            for (h, id, metric) in [(task_handles.0, 1u64, 10u64), (task_handles.2, 3, 30)] {
                let g = l_task.read(&t_task, h).expect("live task handle");
                assert_eq!(*g.read(&cb_task), BaseRowV1 { id, metric });
                assert_eq!(
                    *g.read(&c2_task),
                    DerivedV2 {
                        scaled: metric * 5 + 11
                    }
                );
                assert_eq!(
                    *g.read(&c3_task),
                    DerivedV3 {
                        checksum: (metric * 5 + 11) + id * 1000
                    }
                );
                assert_eq!(*g.read(&cz_task), AdditiveZeroV3::default());
            }

            // ThreadGroup
            let mut tg_live = 0usize;
            t_tg.for_each_live(|_| tg_live += 1);
            assert_eq!(tg_live, 2);
            for (h, id, metric) in [(tg_handles.0, 10u64, 100u64), (tg_handles.1, 11, 110)] {
                let g = l_tg.read(&t_tg, h).expect("live tg handle");
                assert_eq!(*g.read(&cb_tg), BaseRowV1 { id, metric });
                assert_eq!(g.read(&c2_tg).scaled, metric * 5 + 11);
                assert_eq!(g.read(&c3_tg).checksum, (metric * 5 + 11) + id * 1000);
                assert_eq!(*g.read(&cz_tg), AdditiveZeroV3::default());
            }

            // AddressSpace, Inode, OpenFile
            {
                let g = l_as.read(&t_as, as_handle).expect("live as handle");
                assert_eq!(
                    *g.read(&cb_as),
                    BaseRowV1 {
                        id: 20,
                        metric: 200
                    }
                );
                assert_eq!(g.read(&c2_as).scaled, 200 * 5 + 11);
                assert_eq!(g.read(&c3_as).checksum, (200 * 5 + 11) + 20 * 1000);
                assert_eq!(*g.read(&cz_as), AdditiveZeroV3::default());
            }
            {
                let g = l_ino.read(&t_ino, inode_handle).expect("live inode handle");
                assert_eq!(
                    *g.read(&cb_ino),
                    BaseRowV1 {
                        id: 30,
                        metric: 300
                    }
                );
                assert_eq!(g.read(&c2_ino).scaled, 300 * 5 + 11);
                assert_eq!(g.read(&c3_ino).checksum, (300 * 5 + 11) + 30 * 1000);
                assert_eq!(*g.read(&cz_ino), AdditiveZeroV3::default());
            }
            {
                let g = l_of
                    .read(&t_of, open_file_handle)
                    .expect("live open_file handle");
                assert_eq!(
                    *g.read(&cb_of),
                    BaseRowV1 {
                        id: 40,
                        metric: 400
                    }
                );
                assert_eq!(g.read(&c2_of).scaled, 400 * 5 + 11);
                assert_eq!(g.read(&c3_of).checksum, (400 * 5 + 11) + 40 * 1000);
                assert_eq!(*g.read(&cz_of), AdditiveZeroV3::default());
            }

            out
        });

        let mut blue_cb = CorpusBlue {
            descs: blue_descs,
            fds: blue_fds,
            thawed: false,
            exited: false,
        };
        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(50));
        let blue_out = run_blue_handover(
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            &mut blue_cb,
        );
        let green_out = green_thread.join().expect("green thread");

        assert!(blue_out.error.is_none());
        assert!(green_out.error.is_none());
        assert!(!blue_cb.thawed && blue_cb.exited);
        assert!(green_out.guest_owned_by_green && !blue_out.guest_owned_by_blue);
    }

    // 2. Incompatibility rejections MUST cause Green to send `Reject` BEFORE `Ready`
    //    and trigger clean Blue rollback!
    enum RejectCase {
        TamperedDigest,
        MissingMigrationHop,
        DowngradeV3ToV1,
        IncompatibleBuild,
    }

    for case in [
        RejectCase::TamperedDigest,
        RejectCase::MissingMigrationHop,
        RejectCase::DowngradeV3ToV1,
        RejectCase::IncompatibleBuild,
    ] {
        let (mut blue_tx, mut green_tx) = InMemoryHandoverTransport::pair();
        let mut descs = vec![dump.descriptors[0].clone()];
        let mut fds = vec![dump.fds[0].clone()];
        let mut min_compat = 1u32;
        let green_build = 3u32;
        let target_version = match case {
            RejectCase::TamperedDigest => {
                descs[0].schema_digest ^= 0xDEAD_BEEF;
                3u32
            }
            RejectCase::MissingMigrationHop => 3u32,
            RejectCase::DowngradeV3ToV1 => {
                // Build a v3 image on Blue and send it to a v1 Green!
                let q = QuiescenceDomain::new();
                let ts = TableSet::new(Arc::clone(&q));
                let cfg = TableConfig {
                    chunk_shift: 4,
                    ..TableConfig::small()
                };
                let t3 = ts.create_table_with_schema_version::<Task>(cfg, 3);
                let lk = t3.add_padded_lock_column(LockLevel::ProcessTree).unwrap();
                let _ = t3
                    .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), lk.domain())
                    .unwrap();
                let bytes = t3.dump_full().unwrap();
                descs[0] = TableImageDescriptor {
                    table_name: "Task".into(),
                    schema_epoch: 3,
                    schema_digest: table_schema_digest(&t3.schema_descriptor()),
                    byte_len: bytes.len() as u64,
                    fd_index: 0,
                };
                fds[0] = InMemoryFd::new(bytes);
                1u32
            }
            RejectCase::IncompatibleBuild => {
                min_compat = 99;
                3u32
            }
        };

        let green_thread = thread::spawn(move || {
            ensure_test_host();
            let q = QuiescenceDomain::new();
            let ts = TableSet::new(Arc::clone(&q));
            let cfg = TableConfig {
                chunk_shift: 4,
                ..TableConfig::small()
            };
            let mut t_task = ts.create_table_with_schema_version::<Task>(cfg, target_version);
            let lk = t_task
                .add_padded_lock_column(LockLevel::ProcessTree)
                .unwrap();
            let _ = t_task
                .add_named_guarded_column::<BaseRowV1>(ColumnSpec::new("base"), lk.domain())
                .unwrap();
            let empty_reg = SchemaRegistry::new(); // intentionally empty for MissingMigrationHop

            struct RejectGreen<'a> {
                reg: &'a SchemaRegistry,
                target: TableTarget<'a, Task>,
            }
            impl GreenHandoverCallbacks<InMemoryFd> for RejectGreen<'_> {
                fn load_and_upgrade(
                    &mut self,
                    envelope: &HandoverEnvelope,
                    fds: Vec<InMemoryFd>,
                ) -> Result<(), HandoverError> {
                    let mut targets: [&mut dyn SnapshotTableTarget; 1] = [&mut self.target];
                    let _ = load_handover_tables(envelope, self.reg, &mut targets, |idx| {
                        fds.get(idx as usize)
                            .map(|f| f.bytes.clone())
                            .ok_or_else(|| HandoverError::InvalidEnvelope("missing fd".into()))
                    })?;
                    Ok(())
                }
                fn resume_guest(&mut self) -> Result<(), HandoverError> {
                    panic!("Green must NEVER resume on rejected handover");
                }
                fn abort_staged(&mut self) {}
            }

            let mut cb = RejectGreen {
                reg: &empty_reg,
                target: TableTarget::new("Task", &mut t_task),
            };
            let mut fence = PlacementEpochFence::new(PlacementEpoch(60));
            run_green_handover(
                &mut green_tx,
                green_build,
                &mut fence,
                &CrashInjector::none(),
                &mut cb,
            )
        });

        struct RejectBlue {
            descs: Vec<TableImageDescriptor>,
            fds: Vec<InMemoryFd>,
            min_compat: u32,
            thawed: bool,
        }
        impl BlueHandoverCallbacks<InMemoryFd> for RejectBlue {
            fn prepare(&mut self) -> Result<(HandoverEnvelope, Vec<InMemoryFd>), HandoverError> {
                Ok((
                    HandoverEnvelope {
                        metadata: HandoverMetadata {
                            build_id: 1,
                            min_compatible_build: self.min_compat,
                            schema_epoch: 1,
                            job_id: JobId::new(1, 100),
                            placement_epoch: PlacementEpoch(60),
                            handover_id: 9002,
                        },
                        tables: self.descs.clone(),
                        extents: Vec::new(),
                        external_fds: Vec::new(),
                        manifest_id: None,
                        inline_payload: Vec::new(),
                        expected_fd_count: self.fds.len() as u32,
                    },
                    self.fds.clone(),
                ))
            }
            fn thaw_on_rollback(&mut self) {
                self.thawed = true;
            }
            fn exit_after_commit(&mut self) {
                panic!("Blue must NOT commit on rejected handover");
            }
        }

        let mut blue_cb = RejectBlue {
            descs,
            fds,
            min_compat,
            thawed: false,
        };
        let mut blue_fence = PlacementEpochFence::new(PlacementEpoch(60));
        let blue_out = run_blue_handover(
            &mut blue_tx,
            &mut blue_fence,
            &CrashInjector::none(),
            &mut blue_cb,
        );
        let green_out = green_thread.join().expect("green thread");

        assert!(green_out.rejected, "Green must send Reject");
        assert!(!green_out.resumed && !green_out.guest_owned_by_green);
        assert!(blue_out.guest_owned_by_blue && blue_out.rolled_back && blue_cb.thawed);
        assert!(matches!(
            blue_out.error,
            Some(HandoverError::RejectedByPeer(_))
        ));
    }
}
