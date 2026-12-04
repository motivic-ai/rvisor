use std::collections::{BTreeMap, BTreeSet};

use rvisor_kernel_abi::signal::{SIGKILL, SIGUSR1, SIGUSR2};
use rvisor_kernel_fs::OpenFlags;

use super::*;

fn sample_state() -> GuestFsSnapshotState {
    let mut acked = BTreeSet::new();
    acked.insert("maint-1".to_owned());

    let mut snap_opts = BTreeMap::new();
    snap_opts.insert("label".to_owned(), "ckpt-1".to_owned());

    let mut fork_opts = BTreeMap::new();
    fork_opts.insert("region".to_owned(), "us-east".to_owned());

    GuestFsSnapshotState {
        events: EventCounters {
            cloned: 2,
            resumed: 5,
            maintenance: 1,
            generation: 8,
        },
        lifetime: Lifetime::Seconds(3600),
        next_tx_gen: 42,
        signals: vec![
            SavedSignalRegistration {
                tgid: 1,
                event: EventKey::Resumed,
                signo: SIGUSR1,
            },
            SavedSignalRegistration {
                tgid: 1,
                event: EventKey::Cloned,
                signo: SIGUSR2,
            },
        ],
        holds: vec![SavedHold {
            open_id: 10,
            kind: MaintenanceKind::Pause,
            max_ms: 5000,
            acked_events: acked,
        }],
        open_fds: vec![
            GuestFsOpenFd {
                fd: 3,
                rel_path: "events".into(),
                open_flags: OpenFlags::RDONLY.bits(),
                cloexec: true,
                offset: 0,
                desc_id: 1,
                attr_open_id: Some(9),
            },
            GuestFsOpenFd {
                fd: 4,
                rel_path: "hold".into(),
                open_flags: OpenFlags::RDWR.bits(),
                cloexec: false,
                offset: 0,
                desc_id: 2,
                attr_open_id: Some(10),
            },
            GuestFsOpenFd {
                fd: 5,
                rel_path: "snapshot".into(),
                open_flags: OpenFlags::RDWR.bits(),
                cloexec: false,
                offset: 0,
                desc_id: 3,
                attr_open_id: Some(11),
            },
            GuestFsOpenFd {
                fd: 6,
                rel_path: "fork".into(),
                open_flags: OpenFlags::RDWR.bits(),
                cloexec: true,
                offset: 4,
                desc_id: 4,
                attr_open_id: Some(12),
            },
            GuestFsOpenFd {
                fd: 7,
                rel_path: "".into(),
                open_flags: OpenFlags::RDONLY.bits(),
                cloexec: false,
                offset: 0,
                desc_id: 5,
                attr_open_id: None,
            },
            GuestFsOpenFd {
                fd: 8,
                rel_path: "meta".into(),
                open_flags: (OpenFlags::RDONLY | OpenFlags::PATH).bits(),
                cloexec: true,
                offset: 0,
                desc_id: 6,
                attr_open_id: None,
            },
            // dup() of fd 4 (`hold`): same desc_id and OFD fields, different cloexec
            GuestFsOpenFd {
                fd: 9,
                rel_path: "hold".into(),
                open_flags: OpenFlags::RDWR.bits(),
                cloexec: true,
                offset: 0,
                desc_id: 2,
                attr_open_id: Some(10),
            },
        ],
        events_open_seen: vec![(9, 8)],
        transactions: vec![
            SavedTxEntry {
                open_id: 11,
                kind: TxKind::Snapshot,
                tx_gen: 40,
                submitted_epoch: 1,
                request: TxRequest::Snapshot(SnapshotTxRequest {
                    mode: Some("full".into()),
                    options: snap_opts,
                }),
                status: SavedTxStatus::Pending,
            },
            SavedTxEntry {
                open_id: 12,
                kind: TxKind::Fork,
                tx_gen: 41,
                submitted_epoch: 1,
                request: TxRequest::Fork(ForkTxRequest { options: fork_opts }),
                status: SavedTxStatus::Ready(b"role parent\n".to_vec()),
            },
        ],
        ready: true,
    }
}

#[test]
fn codec_round_trip_and_corrupt_rejection() {
    let state = sample_state();
    assert!(!state.is_empty());
    let encoded = state.encode_bytes();
    let decoded = GuestFsSnapshotState::decode_bytes(&encoded).expect("decode valid state");
    assert_eq!(decoded, state);

    // Deterministic encoding
    assert_eq!(decoded.encode_bytes(), encoded);

    // Empty default state round-trips and reports is_empty()
    let empty = GuestFsSnapshotState::default();
    assert!(empty.is_empty());
    assert_eq!(
        GuestFsSnapshotState::decode_bytes(&empty.encode_bytes()).unwrap(),
        empty
    );

    // Bad magic rejected
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(GuestFsSnapshotState::decode_bytes(&bad_magic).is_err());

    // Unsupported version rejected
    let mut bad_ver = encoded.clone();
    for version in [1u16, 99] {
        bad_ver[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(GuestFsSnapshotState::decode_bytes(&bad_ver).is_err());
    }

    let mut bad_ready = encoded.clone();
    *bad_ready.last_mut().unwrap() = 2;
    assert!(GuestFsSnapshotState::decode_bytes(&bad_ready).is_err());

    // Truncated payload rejected
    assert!(GuestFsSnapshotState::decode_bytes(&encoded[..encoded.len() - 1]).is_err());
    assert!(GuestFsSnapshotState::decode_bytes(&encoded[..3]).is_err());

    // Trailing bytes rejected
    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(GuestFsSnapshotState::decode_bytes(&trailing).is_err());

    // Uncatchable signal (SIGKILL) rejected
    let mut bad_sig = state.clone();
    bad_sig.signals[0].signo = SIGKILL;
    assert!(GuestFsSnapshotState::decode_bytes(&bad_sig.encode_bytes()).is_err());

    // Path traversal in rel_path rejected
    let mut bad_path = state.clone();
    bad_path.open_fds[0].rel_path = "../etc/passwd".into();
    assert!(GuestFsSnapshotState::decode_bytes(&bad_path.encode_bytes()).is_err());

    let mut abs_path = state.clone();
    abs_path.open_fds[0].rel_path = "/events".into();
    assert!(GuestFsSnapshotState::decode_bytes(&abs_path.encode_bytes()).is_err());
}

#[test]
fn decode_rejects_duplicates_disagreeing_dups_and_mismatched_open_id_bindings() {
    let base = sample_state();

    // 1. Duplicate fd number
    let mut dup_fd = base.clone();
    dup_fd.open_fds.push(GuestFsOpenFd {
        fd: 3,
        rel_path: "meta".into(),
        open_flags: OpenFlags::RDONLY.bits(),
        cloexec: false,
        offset: 0,
        desc_id: 99,
        attr_open_id: None,
    });
    assert!(GuestFsSnapshotState::decode_bytes(&dup_fd.encode_bytes()).is_err());

    // 2. Duplicate (tgid, event) in signals
    let mut dup_sig = base.clone();
    dup_sig.signals.push(SavedSignalRegistration {
        tgid: 1,
        event: EventKey::Resumed,
        signo: SIGUSR2,
    });
    assert!(GuestFsSnapshotState::decode_bytes(&dup_sig.encode_bytes()).is_err());

    // 3. Duplicate open_id in holds
    let mut dup_hold = base.clone();
    let hold0 = dup_hold.holds[0].clone();
    dup_hold.holds.push(hold0);
    assert!(GuestFsSnapshotState::decode_bytes(&dup_hold.encode_bytes()).is_err());

    // 4. Duplicate open_id in events_open_seen
    let mut dup_seen = base.clone();
    dup_seen.events_open_seen.push((9, 9));
    assert!(GuestFsSnapshotState::decode_bytes(&dup_seen.encode_bytes()).is_err());

    // 5. Duplicate open_id in transactions
    let mut dup_tx = base.clone();
    let tx0 = dup_tx.transactions[0].clone();
    dup_tx.transactions.push(tx0);
    assert!(GuestFsSnapshotState::decode_bytes(&dup_tx.encode_bytes()).is_err());

    // 6. dup()ed open_fds sharing desc_id disagreeing on rel_path / open_flags / offset / attr_open_id
    let mut bad_dup_path = base.clone();
    bad_dup_path.open_fds[6].rel_path = "events".into();
    assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_path.encode_bytes()).is_err());

    let mut bad_dup_flags = base.clone();
    bad_dup_flags.open_fds[6].open_flags = OpenFlags::RDONLY.bits();
    assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_flags.encode_bytes()).is_err());

    let mut bad_dup_offset = base.clone();
    bad_dup_offset.open_fds[6].offset = 123;
    assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_offset.encode_bytes()).is_err());

    let mut bad_dup_attr = base.clone();
    bad_dup_attr.open_fds[6].attr_open_id = Some(999);
    assert!(GuestFsSnapshotState::decode_bytes(&bad_dup_attr.encode_bytes()).is_err());

    // 7. Distinct desc_ids claiming the same attr_open_id
    let mut aliased_attr = base.clone();
    aliased_attr.open_fds.push(GuestFsOpenFd {
        fd: 10,
        rel_path: "hold".into(),
        open_flags: OpenFlags::RDWR.bits(),
        cloexec: false,
        offset: 0,
        desc_id: 77,
        attr_open_id: Some(10),
    });
    assert!(GuestFsSnapshotState::decode_bytes(&aliased_attr.encode_bytes()).is_err());

    // 8. O_PATH FD carrying attr_open_id
    let mut opath_attr = base.clone();
    opath_attr.open_fds.push(GuestFsOpenFd {
        fd: 10,
        rel_path: "hold".into(),
        open_flags: (OpenFlags::RDONLY | OpenFlags::PATH).bits(),
        cloexec: false,
        offset: 0,
        desc_id: 78,
        attr_open_id: Some(777),
    });
    assert!(GuestFsSnapshotState::decode_bytes(&opath_attr.encode_bytes()).is_err());

    // 9. Mismatched open_id bindings:
    //    - SavedHold pointing to "events" (open_id 9)
    let mut hold_on_events = base.clone();
    hold_on_events.holds[0].open_id = 9;
    assert!(GuestFsSnapshotState::decode_bytes(&hold_on_events.encode_bytes()).is_err());

    //    - SavedHold pointing to an O_PATH FD (no attr_open_id)
    let mut hold_on_opath = base.clone();
    hold_on_opath.open_fds[1].open_flags |= OpenFlags::PATH.bits();
    hold_on_opath.open_fds[1].attr_open_id = None;
    hold_on_opath.open_fds[6].open_flags |= OpenFlags::PATH.bits();
    hold_on_opath.open_fds[6].attr_open_id = None;
    assert!(GuestFsSnapshotState::decode_bytes(&hold_on_opath.encode_bytes()).is_err());

    //    - events_open_seen pointing to "hold" (open_id 10)
    let mut seen_on_hold = base.clone();
    seen_on_hold.events_open_seen[0].0 = 10;
    assert!(GuestFsSnapshotState::decode_bytes(&seen_on_hold.encode_bytes()).is_err());

    //    - Snapshot tx pointing to "fork" (open_id 12)
    let mut snap_on_fork = base.clone();
    snap_on_fork.transactions[0].open_id = 12;
    assert!(GuestFsSnapshotState::decode_bytes(&snap_on_fork.encode_bytes()).is_err());

    //    - Fork tx pointing to "snapshot" (open_id 11)
    let mut fork_on_snap = base.clone();
    fork_on_snap.transactions[1].open_id = 11;
    assert!(GuestFsSnapshotState::decode_bytes(&fork_on_snap.encode_bytes()).is_err());

    //    - Dangling open_id not present in open_fds
    let mut dangling_hold = base;
    dangling_hold.holds[0].open_id = 9999;
    assert!(GuestFsSnapshotState::decode_bytes(&dangling_hold.encode_bytes()).is_err());
}

#[test]
fn readiness_uses_one_wire_layout() {
    for ready in [false, true] {
        let state = GuestFsSnapshotState {
            ready,
            ..GuestFsSnapshotState::default()
        };
        let bytes = state.encode_bytes();
        assert_eq!(&bytes[4..6], &GUESTFS_SNAPSHOT_VERSION.to_le_bytes());
        assert_eq!(bytes.last(), Some(&u8::from(ready)));
        assert_eq!(state.is_empty(), !ready);
        assert_eq!(GuestFsSnapshotState::decode_bytes(&bytes).unwrap(), state);
    }
}
