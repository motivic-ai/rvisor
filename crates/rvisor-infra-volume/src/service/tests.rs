use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rvisor_blob::MemoryStore;
use rvisor_protocol::{JobId, LeaderTerm, PlacementEpoch, WireError};

use super::apply::apply_volume_mutation;
use super::apply_ops::{apply_import, validate_import};
use super::command::{LOG_CMD_VERSION, LogCommand, ResolvedImportFile};
use super::snapshot::{decode_service_snapshot, encode_service_snapshot};
use super::state::{MIN_RECALL_HEAP_COMPACT_THRESHOLD, VolumeState};
use super::*;
use crate::clock::ManualClock;
use crate::error::VolumeError;
use crate::log::{LocalWalVolumeLog, LogEntry, VolumeLog};
use crate::proto::{
    DirBatchOp, ImportedBucketObject, LeaseMode, ROOT_INODE, VolumeConfig, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
};
use crate::tree::CowVolumeTree;

#[test]
fn import_preflight_matches_ordered_application() {
    let mut vol = VolumeState::new(VolumeConfig::default(), 1, CowVolumeTree::default());
    vol.create_directory_or_symlink(ROOT_INODE, "link", 0o777, 0, 0, 1, None, Some(b"x"))
        .unwrap();
    let file = |path: &str, size| ResolvedImportFile {
        rel_path: path.split('/').map(str::to_owned).collect(),
        size,
        mtime_unix_ms: 1,
        extents: vec![],
    };
    apply_import(&mut vol, ROOT_INODE, 1, &[file("d/file", 3)]).unwrap();
    let compare = |vol: &VolumeState, keys: &[(&str, u64)]| {
        let files: Vec<_> = keys.iter().map(|&(key, size)| file(key, size)).collect();
        let expected = apply_import(&mut vol.clone(), ROOT_INODE, 1, &files)
            .map(|_| ())
            .map_err(|e| e.to_string());
        let actual = validate_import(
            vol,
            ROOT_INODE,
            files.iter().map(|f| (f.rel_path.as_slice(), f.size)),
        )
        .map_err(|e| e.to_string());
        assert_eq!(actual, expected, "{keys:?}");
        actual
    };
    for (keys, max_inodes, max_bytes) in [
        (vec![("a", 0), ("a/b", 0)], 0, 0),
        (vec![("a/b", 0), ("a", 0)], 0, 0),
        (vec![("a/b", 0), ("a/c", 1)], 7, 5),
        (vec![("link", 2)], 0, 0),
        (vec![("link/child", 0)], 0, 0),
        (vec![("a/b", 0)], 5, 0),
        (vec![("d/file", 4)], 0, 4),
        (vec![("d/file", 0), ("d/file", 3)], 4, 4),
        (vec![("d/file", 0), ("new", 3)], 5, 4),
        (vec![("a", u64::MAX - 4), ("a", 5)], 0, 0),
        (vec![("a", u64::MAX)], 0, 0),
    ] {
        vol.config.max_inodes = max_inodes;
        vol.config.max_bytes = max_bytes;
        let _ = compare(&vol, &keys);
    }
    let mut empty = VolumeState::new(
        VolumeConfig {
            max_inodes: 4,
            ..Default::default()
        },
        1,
        CowVolumeTree::default(),
    );
    let keys = [("a/x", 0), ("a/y", 0), ("a/y", 0), ("a/y", 0)];
    for (next_inode, succeeds) in [(u64::MAX - 3, true), (u64::MAX, false)] {
        empty.next_inode = next_inode;
        assert_eq!(compare(&empty, &keys).is_ok(), succeeds);
    }

    let mut aliased = VolumeState::new(
        VolumeConfig {
            max_bytes: 1,
            ..Default::default()
        },
        1,
        CowVolumeTree::default(),
    );
    apply_import(&mut aliased, ROOT_INODE, 1, &[file("a", 1), file("c", 0)]).unwrap();
    let root = aliased.inodes.get_mut(&ROOT_INODE).unwrap();
    root.entries.insert("b".into(), root.entries["a"]);
    assert!(compare(&aliased, &[("a", 0), ("c", 1), ("b", 1)]).is_err());
    apply_import(&mut aliased, ROOT_INODE, 1, &[file("a", 0)]).unwrap();
    assert!(compare(&aliased, &[("a", 1), ("b", 1)]).is_ok());

    let mut dangling = VolumeState::new(VolumeConfig::default(), 1, CowVolumeTree::default());
    let root = dangling.inodes.get_mut(&ROOT_INODE).unwrap();
    root.entries.insert("b".into(), u64::MAX);
    let missing = VolumeError::NotFound(format!("inode {}", u64::MAX)).to_string();
    for key in ["b", "b/child"] {
        assert_eq!(compare(&dangling, &[(key, 0)]), Err(missing.clone()));
    }
}

struct ToggleLeaderLog {
    snapshot: std::sync::OnceLock<(u64, Vec<u8>)>,
    is_leader: AtomicBool,
    inner: LocalWalVolumeLog,
}

impl ToggleLeaderLog {
    fn new() -> Self {
        Self {
            snapshot: Default::default(),
            is_leader: AtomicBool::new(true),
            inner: LocalWalVolumeLog::in_memory(),
        }
    }
}

impl VolumeLog for ToggleLeaderLog {
    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, VolumeError> {
        Ok(self.snapshot.get().cloned())
    }

    fn append(&self, payload: &[u8]) -> Result<u64, VolumeError> {
        if !self.is_leader.load(Ordering::SeqCst) {
            return Err(VolumeError::NotLeader {
                leader_hint: None,
                term: self.inner.leader_term(),
            });
        }
        self.inner.append(payload)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<LogEntry>, VolumeError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), VolumeError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }
}

#[test]
fn exhausted_import_preserves_wal_for_reopen() {
    let log = Arc::new(ToggleLeaderLog::new());
    let store = Arc::new(MemoryStore::new());
    let open = || {
        VolumeService::open(
            store.clone(),
            log.clone(),
            Arc::new(ManualClock::new(1)),
            None,
            Default::default(),
        )
        .unwrap()
    };
    let svc = open();
    svc.create_volume(
        1,
        VolumeConfig {
            max_inodes: 4,
            ..Default::default()
        },
    )
    .unwrap();
    {
        let mut state = svc.state.lock().unwrap();
        state.volumes.get_mut(&1).unwrap().next_inode = u64::MAX - 1;
        let index = state.last_applied_index;
        log.snapshot
            .set((
                index,
                encode_service_snapshot(&state, index, log.leader_term()).unwrap(),
            ))
            .unwrap();
    }
    drop(svc);
    let svc = open();
    let (session_id, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let call = |seq, request| {
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq,
            request,
        })
    };
    let VolumeResponse::DirLeaseGranted {
        epoch, ino_start, ..
    } = call(
        1,
        VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 1,
        },
    )
    .unwrap()
    else {
        panic!("expected reservation")
    };
    assert_eq!(ino_start, u64::MAX - 1);
    call(
        2,
        VolumeRequest::ReleaseDirLease {
            dir_inode: ROOT_INODE,
            epoch,
        },
    )
    .unwrap();
    let before = log.last_index();
    let result = svc.execute(VolumeRequestEnvelope {
        session_id: 0,
        seq: 0,
        request: VolumeRequest::ImportBucketPrefix {
            volume_id: 1,
            grant_id: 1,
            bucket: "b".into(),
            prefix: String::new(),
            target_dir: ROOT_INODE,
            eager: false,
            objects: ["a/x", "a/y", "a/y", "a/y"]
                .into_iter()
                .map(|key| ImportedBucketObject {
                    key: key.into(),
                    size: 0,
                    pin: crate::proto::ExternalPin::ETag("empty".into()),
                    mtime_unix_ms: 1,
                })
                .collect(),
        },
    });
    assert_eq!(log.last_index(), before);
    assert!(
        matches!(result, Err(VolumeError::InvalidArgument(ref msg)) if msg == "inode space exhausted")
    );
    drop(svc);
    let reopened = open();
    assert_eq!(reopened.last_applied_index(), before);
    let state = reopened.state.lock().unwrap();
    assert_eq!(state.volumes[&1].next_inode, u64::MAX);
    assert!(state.volumes[&1].inodes[&ROOT_INODE].entries.is_empty());
}

#[test]
fn creates_at_the_end_of_the_inode_space_are_refused_before_appending() {
    let log = Arc::new(ToggleLeaderLog::new());
    let svc = VolumeService::open(
        Arc::new(MemoryStore::new()),
        log.clone(),
        Arc::new(ManualClock::new(1)),
        None,
        Default::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (session_id, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let seq = std::cell::Cell::new(0);
    let call = |request| {
        seq.set(seq.get() + 1);
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq: seq.get(),
            request,
        })
    };
    let create = |name: &str| VolumeRequest::Create {
        parent: ROOT_INODE,
        name: name.into(),
        mode: 0o644,
        uid: 0,
        gid: 0,
        exclusive: true,
    };
    svc.state
        .lock()
        .unwrap()
        .volumes
        .get_mut(&1)
        .unwrap()
        .next_inode = u64::MAX - 1;
    let VolumeResponse::Attr { attr } = call(create("last")).unwrap() else {
        panic!("expected attr")
    };
    assert_eq!(attr.inode, u64::MAX - 1);

    let before = log.last_index();
    let used = svc.state.lock().unwrap().volumes[&1].used_inodes;
    for request in [
        create("file"),
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
        VolumeRequest::Symlink {
            parent: ROOT_INODE,
            name: "link".into(),
            target: b"last".to_vec(),
            mode: 0o777,
            uid: 0,
            gid: 0,
        },
    ] {
        let result = call(request);
        assert!(
            matches!(result, Err(VolumeError::InvalidArgument(ref msg)) if msg == "inode space exhausted"),
            "{result:?}"
        );
    }
    assert_eq!(log.last_index(), before);
    let state = svc.state.lock().unwrap();
    let vol = &state.volumes[&1];
    assert_eq!(vol.next_inode, u64::MAX);
    assert_eq!(vol.used_inodes, used);
    let entries = &vol.inodes[&ROOT_INODE].entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries["last"], u64::MAX - 1);
}

#[test]
fn a_dir_lease_reserves_at_most_the_configured_inode_count() {
    let log = Arc::new(ToggleLeaderLog::new());
    let svc = VolumeService::open(
        Arc::new(MemoryStore::new()),
        log.clone(),
        Arc::new(ManualClock::new(1)),
        None,
        Default::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (session_id, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let cap = svc.config().max_dir_lease_inodes;
    let acquire = |seq, reserved_ino_count| {
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: ROOT_INODE,
                reserved_ino_count,
            },
        })
    };
    let before = log.last_index();
    let next = svc.state.lock().unwrap().volumes[&1].next_inode;

    let result = acquire(1, cap + 1);
    assert!(
        matches!(result, Err(VolumeError::InvalidArgument(_))),
        "{result:?}"
    );
    assert_eq!(log.last_index(), before);
    assert_eq!(svc.state.lock().unwrap().volumes[&1].next_inode, next);

    let VolumeResponse::DirLeaseGranted {
        ino_start,
        ino_count,
        ..
    } = acquire(2, cap).unwrap()
    else {
        panic!("expected reservation")
    };
    assert_eq!((ino_start, ino_count), (next, cap));
    assert_eq!(
        svc.state.lock().unwrap().volumes[&1].next_inode,
        next + u64::from(cap)
    );
}

#[test]
fn a_committed_grant_replays_the_same_under_a_smaller_cap() {
    let log = Arc::new(ToggleLeaderLog::new());
    let store = Arc::new(MemoryStore::new());
    let open = |max_dir_lease_inodes| {
        VolumeService::open(
            store.clone(),
            log.clone(),
            Arc::new(ManualClock::new(1)),
            None,
            VolumeServiceConfig {
                max_dir_lease_inodes,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let svc = open(70_000);
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (session_id, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let call = |seq, request| {
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq,
            request,
        })
        .unwrap()
    };
    call(
        1,
        VolumeRequest::AcquireDirLease {
            dir_inode: ROOT_INODE,
            reserved_ino_count: 70_000,
        },
    );
    let VolumeResponse::Attr { attr } = call(
        2,
        VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "file".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    ) else {
        panic!("expected attr")
    };
    assert_eq!(attr.inode, ROOT_INODE + 1 + 70_000);
    let next = svc.state.lock().unwrap().volumes[&1].next_inode;
    drop(svc);

    let reopened = open(1);
    let state = reopened.state.lock().unwrap();
    let vol = &state.volumes[&1];
    assert_eq!(vol.next_inode, next);
    assert_eq!(vol.inodes[&ROOT_INODE].entries["file"], attr.inode);
}

#[test]
fn import_through_an_entry_whose_inode_is_missing_is_refused_before_appending() {
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let svc = VolumeService::open(
        Arc::new(MemoryStore::new()),
        log.clone(),
        Arc::new(ManualClock::new(1)),
        None,
        Default::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    {
        let mut state = svc.state.lock().unwrap();
        let vol = state.volumes.get_mut(&1).unwrap();
        let root = vol.inodes.get_mut(&ROOT_INODE).unwrap();
        root.entries.insert("b".into(), u64::MAX);
    }
    let before = log.last_index();
    for key in ["b/child", "b"] {
        let result = svc.execute(VolumeRequestEnvelope {
            session_id: 0,
            seq: 0,
            request: VolumeRequest::ImportBucketPrefix {
                volume_id: 1,
                grant_id: 1,
                bucket: "b".into(),
                prefix: String::new(),
                target_dir: ROOT_INODE,
                eager: false,
                objects: vec![ImportedBucketObject {
                    key: key.into(),
                    size: 0,
                    pin: crate::proto::ExternalPin::ETag("empty".into()),
                    mtime_unix_ms: 1,
                }],
            },
        });
        assert!(
            matches!(result, Err(VolumeError::NotFound(ref msg)) if *msg == format!("inode {}", u64::MAX)),
            "{key}"
        );
        assert_eq!(log.last_index(), before);
    }
}

#[test]
fn recall_heap_recovers_pending_file_and_dir_recalls_across_wal_replay() {
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg = VolumeServiceConfig {
        recall_silence_ms: 5_000,
        leader_grace_ms: 10_000,
        ..VolumeServiceConfig::default()
    };

    let svc1 =
        VolumeService::open(store.clone(), log.clone(), clock.clone(), None, cfg.clone()).unwrap();
    svc1.create_volume(1, VolumeConfig::default()).unwrap();
    let (sa, _, _) = svc1
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sb, _, _) = svc1
        .open_session(1, 0, JobId::new(1, 2), PlacementEpoch(1), vec![])
        .unwrap();

    // Create file + directory, acquire leases under job 1.
    let VolumeResponse::Attr { attr: f_attr } = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::Attr { attr: d_attr } = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 2,
            request: VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "d".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::LeaseGranted { epoch: f_ep, .. } = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 3,
            request: VolumeRequest::AcquireLease {
                inode: f_attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::DirLeaseGranted { epoch: d_ep, .. } = svc1
        .execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 4,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: d_attr.inode,
                reserved_ino_count: 8,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };

    // Trigger both file recall and dir recall at T=1_000 (initial deadline 6_000).
    assert!(matches!(
        svc1.execute(VolumeRequestEnvelope {
            session_id: sb,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: f_attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    assert!(matches!(
        svc1.execute(VolumeRequestEnvelope {
            session_id: sb,
            seq: 2,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: d_attr.inode,
                reserved_ino_count: 4,
            },
        })
        .unwrap(),
        VolumeResponse::DirLeasePendingRecall { .. }
    ));

    // Extend dir recall via progress at T=4_000 -> deadline 9_000.
    clock.set_ms(4_000);
    svc1.execute(VolumeRequestEnvelope {
        session_id: sa,
        seq: 5,
        request: VolumeRequest::ReportRecallProgress {
            inode: d_attr.inode,
            epoch: d_ep,
            bytes_remaining: 512,
        },
    })
    .unwrap();
    let _ = f_ep;

    // Reopen service from WAL (simulating restart / failover replay).
    drop(svc1);
    let svc2 = VolumeService::open(store, log, clock.clone(), None, cfg).unwrap();

    clock.set_ms(5_999);
    assert_eq!(svc2.tick_timeouts().unwrap(), 0);
    // At T=6_000, file recall expires while progress-extended dir recall survives until 9_000.
    clock.set_ms(6_000);
    assert_eq!(svc2.tick_timeouts().unwrap(), 1);
    clock.set_ms(8_999);
    assert_eq!(svc2.tick_timeouts().unwrap(), 0);
    clock.set_ms(9_000);
    assert_eq!(svc2.tick_timeouts().unwrap(), 1);
}

#[test]
fn recall_heap_preserves_entries_on_not_leader_error_and_compacts_under_churn() {
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(ToggleLeaderLog::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let svc = VolumeService::open(
        store,
        log.clone(),
        clock.clone(),
        None,
        VolumeServiceConfig {
            recall_silence_ms: 5_000,
            ..VolumeServiceConfig::default()
        },
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (sa, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let (sb, _, _) = svc
        .open_session(1, 0, JobId::new(1, 2), PlacementEpoch(1), vec![])
        .unwrap();
    let VolumeResponse::Attr { attr } = svc
        .execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "hot".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };

    // Part 1: NotLeader during tick_timeouts() must NOT lose the expired recall entry.
    svc.execute(VolumeRequestEnvelope {
        session_id: sa,
        seq: 2,
        request: VolumeRequest::AcquireLease {
            inode: attr.inode,
            mode: LeaseMode::Exclusive,
        },
    })
    .unwrap();
    assert!(matches!(
        svc.execute(VolumeRequestEnvelope {
            session_id: sb,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    clock.set_ms(6_000);
    log.is_leader.store(false, Ordering::SeqCst);
    assert!(matches!(
        svc.tick_timeouts(),
        Err(VolumeError::NotLeader { .. })
    ));
    log.is_leader.store(true, Ordering::SeqCst);
    assert_eq!(svc.tick_timeouts().unwrap(), 1);

    // Part 2: Graceful release before deadline across > 4096 recalls compacts the heap cleanly.
    let mut seq_a = 10u64;
    for seq_b in (10u64..).take(MIN_RECALL_HEAP_COMPACT_THRESHOLD + 200) {
        let VolumeResponse::LeaseGranted { epoch, .. } = svc
            .execute(VolumeRequestEnvelope {
                session_id: sa,
                seq: seq_a,
                request: VolumeRequest::AcquireLease {
                    inode: attr.inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap()
        else {
            unreachable!();
        };
        seq_a += 1;
        let _ = svc
            .execute(VolumeRequestEnvelope {
                session_id: sb,
                seq: seq_b,
                request: VolumeRequest::AcquireLease {
                    inode: attr.inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap();
        svc.execute(VolumeRequestEnvelope {
            session_id: sa,
            seq: seq_a,
            request: VolumeRequest::ReleaseLease {
                inode: attr.inode,
                epoch,
            },
        })
        .unwrap();
        seq_a += 1;
    }
    let guard = svc.state.lock().unwrap();
    assert!(
        guard.recall_heap.len() < MIN_RECALL_HEAP_COMPACT_THRESHOLD,
        "expected recall_heap compaction to prune released entries, got {}",
        guard.recall_heap.len()
    );
}

#[test]
fn rename_noop_same_inode_destination_returns_attr() {
    let mut vol = VolumeState::new(VolumeConfig::default(), 1_000, CowVolumeTree::default());
    let job = JobId::new(1, 1);

    let created = match apply_volume_mutation(
        &mut vol,
        job,
        1_000,
        0,
        &VolumeRequest::Create {
            parent: ROOT_INODE,
            name: "orig".into(),
            mode: 0o644,
            uid: 0,
            gid: 0,
            exclusive: true,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr,
        other => panic!("expected Attr, got {other:?}"),
    };

    // Inject a second directory entry pointing to the same inode to exercise the
    // `dst_existing == Some(src_ino)` no-op path directly.
    vol.inodes
        .get_mut(&ROOT_INODE)
        .unwrap()
        .entries
        .insert("alias".into(), created.inode);

    let resp = apply_volume_mutation(
        &mut vol,
        job,
        2_000,
        0,
        &VolumeRequest::Rename {
            old_parent: ROOT_INODE,
            old_name: "orig".into(),
            new_parent: ROOT_INODE,
            new_name: "alias".into(),
        },
    )
    .unwrap();
    match resp {
        VolumeResponse::Renamed {
            attr,
            replaced_inode,
        } => {
            assert_eq!(attr, created);
            assert_eq!(replaced_inode, None);
        }
        other => panic!("expected Renamed on same-inode no-op rename, got {other:?}"),
    }
}

#[test]
fn rename_nested_dir_out_of_leased_root_detaches_from_old_lease() {
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(ToggleLeaderLog::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let svc = VolumeService::open(
        store,
        log.clone(),
        clock,
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    let (sa, _, _) = svc
        .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sb, _, _) = svc
        .open_session(1, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let exec = |session_id, seq, request| {
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq,
            request,
        })
    };

    let old_root = match exec(
        sa,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "old_root".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let outside = match exec(
        sa,
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "outside".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    let (old_ep, ino_start) = match exec(
        sa,
        3,
        VolumeRequest::AcquireDirLease {
            dir_inode: old_root,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } => (epoch, ino_start),
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    let nested = ino_start;
    let grandchild = ino_start + 1;
    exec(
        sa,
        4,
        VolumeRequest::PublishDirBatch {
            dir_inode: old_root,
            epoch: old_ep,
            ops: vec![
                DirBatchOp::Mkdir {
                    parent: old_root,
                    inode: nested,
                    name: "nested".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_001,
                },
                DirBatchOp::Mkdir {
                    parent: nested,
                    inode: grandchild,
                    name: "grandchild".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_002,
                },
            ],
        },
    )
    .unwrap();

    {
        let guard = svc.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        assert!(vol.dir_leases[&old_root].nested_dirs.contains(&nested));
        assert!(vol.dir_leases[&old_root].nested_dirs.contains(&grandchild));
        assert_eq!(vol.dir_lease_owner_by_inode.get(&nested), Some(&old_root));
        assert_eq!(
            vol.dir_lease_owner_by_inode.get(&grandchild),
            Some(&old_root)
        );
    }

    // Move `nested` (containing `grandchild`) out of `old_root` into `outside`.
    exec(
        sa,
        5,
        VolumeRequest::Rename {
            old_parent: old_root,
            old_name: "nested".into(),
            new_parent: outside,
            new_name: "moved".into(),
        },
    )
    .unwrap();

    {
        let guard = svc.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&nested));
        assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&grandchild));
        assert_eq!(vol.dir_lease_owner_by_inode.get(&nested), None);
        assert_eq!(vol.dir_lease_owner_by_inode.get(&grandchild), None);
    }

    // Operations by Job B on the moved subtree must NOT cause a spurious recall on `old_root`.
    assert!(exec(sb, 1, VolumeRequest::Readdir { dir: nested }).is_ok());
    assert!(exec(sb, 2, VolumeRequest::Readdir { dir: grandchild }).is_ok());
    assert!(svc.poll_recalls(1, job_a).is_empty());

    // Acquiring a fresh lease on `nested` and then releasing `old_root` preserves `nested`'s lease.
    exec(
        sa,
        6,
        VolumeRequest::AcquireDirLease {
            dir_inode: nested,
            reserved_ino_count: 4,
        },
    )
    .unwrap();
    exec(
        sa,
        7,
        VolumeRequest::ReleaseDirLease {
            dir_inode: old_root,
            epoch: old_ep,
        },
    )
    .unwrap();

    assert!(matches!(
        exec(sb, 3, VolumeRequest::Readdir { dir: nested }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == nested && holder_job_id == job_a
    ));

    // Snapshot encode/decode round-trip must succeed cleanly.
    let snap = {
        let guard = svc.state.lock().unwrap();
        encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
    };
    let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
    assert!(restored.volumes[&1].dir_leases.contains_key(&nested));
    assert!(!restored.volumes[&1].dir_leases.contains_key(&old_root));
}

#[test]
fn rename_replacing_empty_nested_dir_and_unlink_clean_dir_lease_bookkeeping() {
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(ToggleLeaderLog::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let svc = VolumeService::open(
        store,
        log.clone(),
        clock,
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let job_a = JobId::new(1, 1);
    let (sa, _, _) = svc
        .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();

    let exec = |seq, request| {
        svc.execute(VolumeRequestEnvelope {
            session_id: sa,
            seq,
            request,
        })
    };

    let root_a = match exec(
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "root_a".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let _src_dir = match exec(
        2,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "src_dir".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    let (ep, ino_start) = match exec(
        3,
        VolumeRequest::AcquireDirLease {
            dir_inode: root_a,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } => (epoch, ino_start),
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    let victim_rename = ino_start;
    let victim_unlink = ino_start + 1;
    exec(
        4,
        VolumeRequest::PublishDirBatch {
            dir_inode: root_a,
            epoch: ep,
            ops: vec![
                DirBatchOp::Mkdir {
                    parent: root_a,
                    inode: victim_rename,
                    name: "victim_rename".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_001,
                },
                DirBatchOp::Mkdir {
                    parent: root_a,
                    inode: victim_unlink,
                    name: "victim_unlink".into(),
                    mode: 0o755,
                    uid: 0,
                    gid: 0,
                    mtime_unix_ms: 1_002,
                },
            ],
        },
    )
    .unwrap();

    // Replace empty nested directory via Rename.
    exec(
        5,
        VolumeRequest::Rename {
            old_parent: ROOT_INODE,
            old_name: "src_dir".into(),
            new_parent: root_a,
            new_name: "victim_rename".into(),
        },
    )
    .unwrap();

    // Delete empty nested directory via Unlink.
    exec(
        6,
        VolumeRequest::Unlink {
            parent: root_a,
            name: "victim_unlink".into(),
            is_dir: true,
        },
    )
    .unwrap();

    {
        let guard = svc.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_rename));
        assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_unlink));
        assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_rename), None);
        assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_unlink), None);
    }

    let snap = {
        let guard = svc.state.lock().unwrap();
        encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
    };
    let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
    let vol = &restored.volumes[&1];
    assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_rename));
    assert!(!vol.dir_leases[&root_a].nested_dirs.contains(&victim_unlink));
    assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_rename), None);
    assert_eq!(vol.dir_lease_owner_by_inode.get(&victim_unlink), None);
}

#[test]
fn rename_dir_with_own_root_lease_out_of_leased_parent_preserves_own_lease() {
    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(ToggleLeaderLog::new());
    let clock = Arc::new(ManualClock::new(1_000));
    let svc = VolumeService::open(
        store,
        log.clone(),
        clock,
        None,
        VolumeServiceConfig::default(),
    )
    .unwrap();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let job_a = JobId::new(1, 1);
    let job_b = JobId::new(1, 2);
    let (sa, _, _) = svc
        .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();
    let (sb, _, _) = svc
        .open_session(1, 0, job_b, PlacementEpoch(1), vec![])
        .unwrap();

    let exec = |session_id, seq, request| {
        svc.execute(VolumeRequestEnvelope {
            session_id,
            seq,
            request,
        })
    };

    let old_root = match exec(
        sa,
        1,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "old_root".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let own_leased = match exec(
        sa,
        2,
        VolumeRequest::Mkdir {
            parent: old_root,
            name: "own_leased".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };
    let outside = match exec(
        sa,
        3,
        VolumeRequest::Mkdir {
            parent: ROOT_INODE,
            name: "outside".into(),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
    )
    .unwrap()
    {
        VolumeResponse::Attr { attr } => attr.inode,
        other => panic!("expected Attr, got {other:?}"),
    };

    let (old_ep, old_ino_start) = match exec(
        sa,
        4,
        VolumeRequest::AcquireDirLease {
            dir_inode: old_root,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } => (epoch, ino_start),
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };
    let (own_ep, own_ino_start) = match exec(
        sa,
        5,
        VolumeRequest::AcquireDirLease {
            dir_inode: own_leased,
            reserved_ino_count: 8,
        },
    )
    .unwrap()
    {
        VolumeResponse::DirLeaseGranted {
            epoch, ino_start, ..
        } => (epoch, ino_start),
        other => panic!("expected DirLeaseGranted, got {other:?}"),
    };

    let nested_sib = old_ino_start;
    exec(
        sa,
        6,
        VolumeRequest::PublishDirBatch {
            dir_inode: old_root,
            epoch: old_ep,
            ops: vec![DirBatchOp::Mkdir {
                parent: old_root,
                inode: nested_sib,
                name: "nested_sib".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_unix_ms: 1_001,
            }],
        },
    )
    .unwrap();
    let own_nested = own_ino_start;
    exec(
        sa,
        7,
        VolumeRequest::PublishDirBatch {
            dir_inode: own_leased,
            epoch: own_ep,
            ops: vec![DirBatchOp::Mkdir {
                parent: own_leased,
                inode: own_nested,
                name: "own_nested".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
                mtime_unix_ms: 1_002,
            }],
        },
    )
    .unwrap();

    // Move `own_leased` (which holds its own root lease) out of `old_root`.
    exec(
        sa,
        8,
        VolumeRequest::Rename {
            old_parent: old_root,
            old_name: "own_leased".into(),
            new_parent: outside,
            new_name: "own_leased_moved".into(),
        },
    )
    .unwrap();
    // Move `nested_sib` (which belongs to `old_root`) out of `old_root`.
    exec(
        sa,
        9,
        VolumeRequest::Rename {
            old_parent: old_root,
            old_name: "nested_sib".into(),
            new_parent: outside,
            new_name: "nested_sib_moved".into(),
        },
    )
    .unwrap();

    {
        let guard = svc.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        assert_eq!(
            vol.dir_lease_owner_by_inode.get(&own_leased),
            Some(&own_leased)
        );
        assert_eq!(
            vol.dir_lease_owner_by_inode.get(&own_nested),
            Some(&own_leased)
        );
        assert!(vol.dir_leases.contains_key(&own_leased));
        assert!(!vol.dir_leases[&old_root].nested_dirs.contains(&nested_sib));
        assert_eq!(vol.dir_lease_owner_by_inode.get(&nested_sib), None);
    }

    // Job B sees conflict on `own_leased` (preserved) and NO conflict on `nested_sib` (detached).
    assert!(matches!(
        exec(sb, 1, VolumeRequest::Readdir { dir: own_leased }),
        Err(VolumeError::DirLeasePendingRecall { dir_inode, holder_job_id })
            if dir_inode == own_leased && holder_job_id == job_a
    ));
    assert!(exec(sb, 2, VolumeRequest::Readdir { dir: nested_sib }).is_ok());

    let snap = {
        let guard = svc.state.lock().unwrap();
        encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
    };
    let (_idx, _term, restored) = decode_service_snapshot(&snap).unwrap();
    let vol = &restored.volumes[&1];
    assert!(vol.dir_leases.contains_key(&own_leased));
    assert_eq!(
        vol.dir_lease_owner_by_inode.get(&own_leased),
        Some(&own_leased)
    );
    assert_eq!(vol.dir_lease_owner_by_inode.get(&nested_sib), None);
}

#[test]
fn committed_publish_dir_batch_replays_under_smaller_max_dir_batch_ops() {
    use crate::raft_sm::VolumeRaftStateMachine;
    use rvisor_infra_log::raft::StateMachine;

    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg_proposer = VolumeServiceConfig {
        max_dir_batch_ops: 10,
        ..VolumeServiceConfig::default()
    };
    let cfg_replayer = VolumeServiceConfig {
        max_dir_batch_ops: 1,
        ..VolumeServiceConfig::default()
    };

    let svc_a = VolumeService::open(
        store.clone(),
        log.clone(),
        clock.clone(),
        None,
        cfg_proposer.clone(),
    )
    .unwrap();
    svc_a.create_volume(1, VolumeConfig::default()).unwrap();
    let job_a = JobId::new(1, 1);
    let (sess, _, _) = svc_a
        .open_session(1, 0, job_a, PlacementEpoch(1), vec![])
        .unwrap();

    let VolumeResponse::DirLeaseGranted {
        epoch, ino_start, ..
    } = svc_a
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq: 1,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: ROOT_INODE,
                reserved_ino_count: 16,
            },
        })
        .unwrap()
    else {
        panic!("expected DirLeaseGranted");
    };

    let make_batch = |start_idx: u64, prefix: &str| {
        (0..4u64)
            .map(|i| DirBatchOp::CreateFile {
                parent: ROOT_INODE,
                inode: ino_start + start_idx + i,
                name: format!("{prefix}{i}"),
                mode: 0o644,
                uid: 0,
                gid: 0,
                extents: vec![],
                size: 0,
                mtime_unix_ms: 10_000 + i,
            })
            .collect::<Vec<_>>()
    };

    let resp = svc_a
        .execute(VolumeRequestEnvelope {
            session_id: sess,
            seq: 2,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: ROOT_INODE,
                epoch,
                ops: make_batch(0, "file_"),
            },
        })
        .unwrap();
    assert!(matches!(
        resp,
        VolumeResponse::PublishDirBatch { applied: 4 }
    ));

    let snap_a = {
        let guard = svc_a.state.lock().unwrap();
        encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
    };
    drop(svc_a);

    // Reopen the same WAL on a node configured with `max_dir_batch_ops = 1`.
    let svc_b = VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
    let snap_b = {
        let guard = svc_b.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        for i in 0..4u64 {
            let name = format!("file_{i}");
            assert_eq!(
                vol.inodes[&ROOT_INODE].entries.get(&name),
                Some(&(ino_start + i))
            );
            assert_eq!(vol.inodes[&(ino_start + i)].attr.mtime_unix_ms, 10_000 + i);
        }
        encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap()
    };
    assert_eq!(snap_a, snap_b);

    // Also replay every WAL entry through two Raft state machines with differing configs.
    let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
    let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
    for entry in log.replay_from(1).unwrap() {
        assert!(
            sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
        assert!(
            sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
    }
    assert_eq!(
        sm_a.encode_to_bytes().unwrap(),
        sm_b.encode_to_bytes().unwrap()
    );

    // Fresh admission on Node B (`max_dir_batch_ops = 1`) must still reject a 4-op batch
    // without appending to the WAL.
    let last_idx_before = log.last_index();
    let rejected = svc_b.execute(VolumeRequestEnvelope {
        session_id: sess,
        seq: 3,
        request: VolumeRequest::PublishDirBatch {
            dir_inode: ROOT_INODE,
            epoch,
            ops: make_batch(4, "extra_"),
        },
    });
    assert!(
        matches!(rejected, Err(VolumeError::InvalidArgument(ref msg)) if msg.contains("dir batch has 4 ops, max is 1")),
        "expected InvalidArgument for 4-op batch under cap 1, got: {rejected:?}"
    );
    assert_eq!(log.last_index(), last_idx_before);
}

#[test]
fn committed_recall_deadlines_replay_identically_under_different_recall_silence_ms() {
    use crate::raft_sm::VolumeRaftStateMachine;
    use rvisor_infra_log::raft::StateMachine;

    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(10_000));
    let cfg_proposer = VolumeServiceConfig {
        recall_silence_ms: 9_000,
        ..VolumeServiceConfig::default()
    };
    let cfg_replayer = VolumeServiceConfig {
        recall_silence_ms: 1_000,
        ..VolumeServiceConfig::default()
    };

    let svc_a = VolumeService::open(
        store.clone(),
        log.clone(),
        clock.clone(),
        None,
        cfg_proposer.clone(),
    )
    .unwrap();
    svc_a.create_volume(1, VolumeConfig::default()).unwrap();
    let job_1 = JobId::new(1, 1);
    let job_2 = JobId::new(1, 2);
    let (s1, _, _) = svc_a
        .open_session(1, 0, job_1, PlacementEpoch(1), vec![])
        .unwrap();
    let (s2, _, _) = svc_a
        .open_session(1, 0, job_2, PlacementEpoch(1), vec![])
        .unwrap();

    let create_file = |sess, seq, name: &str| {
        let VolumeResponse::Attr { attr } = svc_a
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: name.into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .unwrap()
        else {
            panic!("expected Attr");
        };
        attr.inode
    };
    let f_resume = create_file(s1, 1, "f_resume");
    let f_progress = create_file(s1, 2, "f_progress");

    let acquire_excl = |sess, seq, inode| {
        let VolumeResponse::LeaseGranted { epoch, .. } = svc_a
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::AcquireLease {
                    inode,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap()
        else {
            panic!("expected LeaseGranted");
        };
        epoch
    };
    let _ep_resume = acquire_excl(s1, 3, f_resume);
    let ep_progress = acquire_excl(s1, 4, f_progress);

    // (a) Pause job 1, trigger recall on `f_resume`, then resume job 1 via OpenSession at
    // T=12_000 -> resumed recall deadline must be 12_000 + 9_000 = 21_000.
    svc_a
        .execute(VolumeRequestEnvelope {
            session_id: s1,
            seq: 0,
            request: VolumeRequest::AnnouncePause {
                job_id: job_1,
                until_unix_ms: 50_000,
            },
        })
        .unwrap();
    assert!(matches!(
        svc_a
            .execute(VolumeRequestEnvelope {
                session_id: s2,
                seq: 1,
                request: VolumeRequest::AcquireLease {
                    inode: f_resume,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    clock.set_ms(12_000);
    let (s1_resumed, _, _) = svc_a
        .open_session(1, 0, job_1, PlacementEpoch(2), vec![])
        .unwrap();

    // (b) Trigger recall on `f_progress` at T=12_000 (initial deadline 21_000), then renew
    // via ReportRecallProgress at T=15_000 -> renewed deadline must be 15_000 + 9_000 = 24_000.
    assert!(matches!(
        svc_a
            .execute(VolumeRequestEnvelope {
                session_id: s2,
                seq: 2,
                request: VolumeRequest::AcquireLease {
                    inode: f_progress,
                    mode: LeaseMode::Exclusive,
                },
            })
            .unwrap(),
        VolumeResponse::LeasePendingRecall { .. }
    ));
    clock.set_ms(15_000);
    svc_a
        .execute(VolumeRequestEnvelope {
            session_id: s1_resumed,
            seq: 1,
            request: VolumeRequest::ReportRecallProgress {
                inode: f_progress,
                epoch: ep_progress,
                bytes_remaining: 4096,
            },
        })
        .unwrap();

    let (resume_deadline_a, progress_deadline_a, snap_a) = {
        let guard = svc_a.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        let d_resume = vol.file_leases[&f_resume][&job_1]
            .recall
            .as_ref()
            .unwrap()
            .silence_deadline_ms;
        let d_progress = vol.file_leases[&f_progress][&job_1]
            .recall
            .as_ref()
            .unwrap()
            .silence_deadline_ms;
        let snap =
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap();
        (d_resume, d_progress, snap)
    };
    assert_eq!(resume_deadline_a, 21_000);
    assert_eq!(progress_deadline_a, 24_000);
    drop(svc_a);

    // Replay the exact same WAL on a node with `recall_silence_ms = 1_000`.
    let svc_b = VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
    let (resume_deadline_b, progress_deadline_b, snap_b) = {
        let guard = svc_b.state.lock().unwrap();
        let vol = &guard.volumes[&1];
        let d_resume = vol.file_leases[&f_resume][&job_1]
            .recall
            .as_ref()
            .unwrap()
            .silence_deadline_ms;
        let d_progress = vol.file_leases[&f_progress][&job_1]
            .recall
            .as_ref()
            .unwrap()
            .silence_deadline_ms;
        let snap =
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap();
        (d_resume, d_progress, snap)
    };
    assert_eq!(resume_deadline_b, 21_000);
    assert_eq!(progress_deadline_b, 24_000);
    assert_eq!(snap_a, snap_b);

    // Also replay through two Raft state machines with differing configs.
    let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
    let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
    for entry in log.replay_from(1).unwrap() {
        assert!(
            sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
        assert!(
            sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
    }
    assert_eq!(
        sm_a.file_recall_silence_deadline(1, f_resume, job_1),
        Some(21_000)
    );
    assert_eq!(
        sm_b.file_recall_silence_deadline(1, f_resume, job_1),
        Some(21_000)
    );
    assert_eq!(
        sm_a.file_recall_silence_deadline(1, f_progress, job_1),
        Some(24_000)
    );
    assert_eq!(
        sm_b.file_recall_silence_deadline(1, f_progress, job_1),
        Some(24_000)
    );
    assert_eq!(
        sm_a.encode_to_bytes().unwrap(),
        sm_b.encode_to_bytes().unwrap()
    );
}

#[test]
fn committed_session_dedup_entries_replay_identically_under_smaller_cap() {
    use crate::raft_sm::VolumeRaftStateMachine;
    use rvisor_infra_log::raft::StateMachine;

    let store = Arc::new(MemoryStore::new());
    let log = Arc::new(LocalWalVolumeLog::in_memory());
    let clock = Arc::new(ManualClock::new(1_000));
    let cfg_proposer = VolumeServiceConfig {
        max_session_dedup_entries: 6,
        ..VolumeServiceConfig::default()
    };
    let cfg_replayer = VolumeServiceConfig {
        max_session_dedup_entries: 2,
        ..VolumeServiceConfig::default()
    };

    let svc_a = VolumeService::open(
        store.clone(),
        log.clone(),
        clock.clone(),
        None,
        cfg_proposer.clone(),
    )
    .unwrap();
    svc_a.create_volume(1, VolumeConfig::default()).unwrap();
    let job_1 = JobId::new(1, 1);
    let (sess, _, _) = svc_a
        .open_session(1, 0, job_1, PlacementEpoch(1), vec![])
        .unwrap();

    for seq in 1..=6u64 {
        svc_a
            .execute(VolumeRequestEnvelope {
                session_id: sess,
                seq,
                request: VolumeRequest::Create {
                    parent: ROOT_INODE,
                    name: format!("f{seq}"),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    exclusive: true,
                },
            })
            .unwrap();
    }

    let (seqs_a, snap_a) = {
        let guard = svc_a.state.lock().unwrap();
        let seqs: Vec<u64> = guard.active_sessions[&(1, job_1)]
            .applied_seqs
            .keys()
            .copied()
            .collect();
        let snap =
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap();
        (seqs, snap)
    };
    assert_eq!(seqs_a, vec![1, 2, 3, 4, 5, 6]);
    drop(svc_a);

    // Replay the same WAL on a node configured with `max_session_dedup_entries = 2`.
    let svc_b = VolumeService::open(store, log.clone(), clock, None, cfg_replayer.clone()).unwrap();
    let (seqs_b, snap_b) = {
        let guard = svc_b.state.lock().unwrap();
        let seqs: Vec<u64> = guard.active_sessions[&(1, job_1)]
            .applied_seqs
            .keys()
            .copied()
            .collect();
        let snap =
            encode_service_snapshot(&guard, guard.last_applied_index, log.leader_term()).unwrap();
        (seqs, snap)
    };
    assert_eq!(seqs_b, vec![1, 2, 3, 4, 5, 6]);
    assert_eq!(snap_a, snap_b);

    // Also replay through two Raft state machines with differing configs.
    let mut sm_a = VolumeRaftStateMachine::with_config(cfg_proposer);
    let mut sm_b = VolumeRaftStateMachine::with_config(cfg_replayer);
    for entry in log.replay_from(1).unwrap() {
        assert!(
            sm_a.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
        assert!(
            sm_b.apply(entry.index, LeaderTerm(1), &entry.payload)
                .is_empty()
        );
    }
    assert_eq!(sm_a.session_applied_seq_count(1, job_1), Some(6));
    assert_eq!(sm_b.session_applied_seq_count(1, job_1), Some(6));
    assert_eq!(
        sm_a.encode_to_bytes().unwrap(),
        sm_b.encode_to_bytes().unwrap()
    );
}

#[test]
fn log_command_rejects_v5_and_roundtrips_v6_deterministic_fields() {
    let open_cmd = LogCommand::OpenSession {
        volume_id: 7,
        tenant_id: 3,
        job_id: JobId::new(1, 9),
        placement_epoch: PlacementEpoch(4),
        client_instance: 55,
        now_unix_ms: 10_000,
        resumed_recall_deadline_ms: 19_000,
        held_leases: vec![],
    };
    let open_bytes = open_cmd.encode().unwrap();
    assert_eq!(
        u16::from_le_bytes([open_bytes[0], open_bytes[1]]),
        LOG_CMD_VERSION
    );
    match LogCommand::decode(&open_bytes).unwrap() {
        LogCommand::OpenSession {
            volume_id,
            resumed_recall_deadline_ms,
            ..
        } => {
            assert_eq!(volume_id, 7);
            assert_eq!(resumed_recall_deadline_ms, 19_000);
        }
        other => panic!("expected OpenSession, got {other:?}"),
    }

    let op_cmd = LogCommand::SessionOp {
        session_id: 11,
        seq: 2,
        now_unix_ms: 15_000,
        recall_deadline_ms: 24_000,
        max_session_dedup_entries: 6,
        request: VolumeRequest::ReportRecallProgress {
            inode: 42,
            epoch: 3,
            bytes_remaining: 512,
        },
    };
    let op_bytes = op_cmd.encode().unwrap();
    match LogCommand::decode(&op_bytes).unwrap() {
        LogCommand::SessionOp {
            session_id,
            seq,
            now_unix_ms,
            recall_deadline_ms,
            max_session_dedup_entries,
            ..
        } => {
            assert_eq!(session_id, 11);
            assert_eq!(seq, 2);
            assert_eq!(now_unix_ms, 15_000);
            assert_eq!(recall_deadline_ms, 24_000);
            assert_eq!(max_session_dedup_entries, 6);
        }
        other => panic!("expected SessionOp, got {other:?}"),
    }

    let mut legacy_v5 = open_bytes;
    legacy_v5[..2].copy_from_slice(&5u16.to_le_bytes());
    assert!(matches!(
        LogCommand::decode(&legacy_v5),
        Err(VolumeError::Wire(WireError::UnsupportedVersion(5)))
    ));
}

#[test]
fn stale_file_and_dir_lease_epochs_rejected_across_raft_snapshot_restore() {
    let log = Arc::new(ToggleLeaderLog::new());
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(ManualClock::new(10_000));
    let open = || {
        VolumeService::open(
            store.clone(),
            log.clone(),
            clock.clone(),
            None,
            VolumeServiceConfig::default(),
        )
        .unwrap()
    };

    let svc = open();
    svc.create_volume(1, VolumeConfig::default()).unwrap();
    let (s1, _, _) = svc
        .open_session(1, 0, JobId::new(1, 1), PlacementEpoch(1), vec![])
        .unwrap();
    let (s2, _, _) = svc
        .open_session(1, 0, JobId::new(1, 2), PlacementEpoch(1), vec![])
        .unwrap();

    // Create a file and a directory, then acquire and release leases on s1 to establish epoch 1.
    let VolumeResponse::Attr { attr: f_attr } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s1,
            seq: 1,
            request: VolumeRequest::Create {
                parent: ROOT_INODE,
                name: "f".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                exclusive: true,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::Attr { attr: d_attr } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s1,
            seq: 2,
            request: VolumeRequest::Mkdir {
                parent: ROOT_INODE,
                name: "d".into(),
                mode: 0o755,
                uid: 0,
                gid: 0,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };

    let VolumeResponse::LeaseGranted { epoch: f_ep1, .. } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s1,
            seq: 3,
            request: VolumeRequest::AcquireLease {
                inode: f_attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::DirLeaseGranted { epoch: d_ep1, .. } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s1,
            seq: 4,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: d_attr.inode,
                reserved_ino_count: 4,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };

    // Release on s1 and re-acquire on s2 so epochs advance to f_ep2 > f_ep1 and d_ep2 > d_ep1.
    svc.execute(VolumeRequestEnvelope {
        session_id: s1,
        seq: 5,
        request: VolumeRequest::ReleaseLease {
            inode: f_attr.inode,
            epoch: f_ep1,
        },
    })
    .unwrap();
    svc.execute(VolumeRequestEnvelope {
        session_id: s1,
        seq: 6,
        request: VolumeRequest::ReleaseDirLease {
            dir_inode: d_attr.inode,
            epoch: d_ep1,
        },
    })
    .unwrap();

    let VolumeResponse::LeaseGranted { epoch: f_ep2, .. } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s2,
            seq: 1,
            request: VolumeRequest::AcquireLease {
                inode: f_attr.inode,
                mode: LeaseMode::Exclusive,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    let VolumeResponse::DirLeaseGranted {
        epoch: d_ep2,
        ino_start,
        ..
    } = svc
        .execute(VolumeRequestEnvelope {
            session_id: s2,
            seq: 2,
            request: VolumeRequest::AcquireDirLease {
                dir_inode: d_attr.inode,
                reserved_ino_count: 4,
            },
        })
        .unwrap()
    else {
        unreachable!();
    };
    assert!(f_ep2 > f_ep1);
    assert!(d_ep2 > d_ep1);

    // Snapshot and compact the log so reopen restores purely from the RVVR Raft snapshot.
    let snap_index = {
        let state = svc.state.lock().unwrap();
        let idx = state.last_applied_index;
        let bytes = encode_service_snapshot(&state, idx, log.leader_term()).unwrap();
        log.snapshot.set((idx, bytes)).unwrap();
        idx
    };
    log.compact_up_to(snap_index).unwrap();
    drop(svc);

    let restored = open();

    // Stale file lease epoch must be rejected after snapshot restore.
    let stale_file = restored.execute(VolumeRequestEnvelope {
        session_id: s2,
        seq: 3,
        request: VolumeRequest::Publish {
            inode: f_attr.inode,
            lease_epoch: f_ep1,
            deltas: vec![],
            mtime_unix_ms: 11_000,
            expected_base_versions: None,
        },
    });
    assert!(
        matches!(
            stale_file,
            Err(VolumeError::StaleLeaseEpoch {
                inode,
                expected: Some(exp),
                provided,
            }) if inode == f_attr.inode && exp == f_ep2 && provided == f_ep1
        ),
        "expected StaleLeaseEpoch for file after snapshot restore, got {stale_file:?}"
    );

    // Stale directory lease epoch must be rejected after snapshot restore.
    let stale_dir = restored.execute(VolumeRequestEnvelope {
        session_id: s2,
        seq: 4,
        request: VolumeRequest::PublishDirBatch {
            dir_inode: d_attr.inode,
            epoch: d_ep1,
            ops: vec![DirBatchOp::CreateFile {
                parent: d_attr.inode,
                inode: ino_start,
                name: "stale.txt".into(),
                mode: 0o644,
                uid: 0,
                gid: 0,
                size: 0,
                mtime_unix_ms: 11_000,
                extents: vec![],
            }],
        },
    });
    assert!(
        matches!(
            stale_dir,
            Err(VolumeError::StaleLeaseEpoch {
                inode,
                expected: Some(exp),
                provided,
            }) if inode == d_attr.inode && exp == d_ep2 && provided == d_ep1
        ),
        "expected StaleLeaseEpoch for dir after snapshot restore, got {stale_dir:?}"
    );

    // Current file and dir lease epochs must still succeed after snapshot restore.
    restored
        .execute(VolumeRequestEnvelope {
            session_id: s2,
            seq: 5,
            request: VolumeRequest::Publish {
                inode: f_attr.inode,
                lease_epoch: f_ep2,
                deltas: vec![],
                mtime_unix_ms: 12_000,
                expected_base_versions: None,
            },
        })
        .unwrap();
    restored
        .execute(VolumeRequestEnvelope {
            session_id: s2,
            seq: 6,
            request: VolumeRequest::PublishDirBatch {
                dir_inode: d_attr.inode,
                epoch: d_ep2,
                ops: vec![DirBatchOp::CreateFile {
                    parent: d_attr.inode,
                    inode: ino_start,
                    name: "fresh.txt".into(),
                    mode: 0o644,
                    uid: 0,
                    gid: 0,
                    size: 0,
                    mtime_unix_ms: 12_000,
                    extents: vec![],
                }],
            },
        })
        .unwrap();
}
