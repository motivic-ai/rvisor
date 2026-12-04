use super::*;

fn tempdir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-raft-wal-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn make_entry(index: u64, term: u64, data: &[u8]) -> LogEntry {
    LogEntry {
        index,
        term: LeaderTerm(term),
        kind: EntryKind::Normal,
        payload: data.to_vec(),
    }
}

#[test]
fn wal_recovers_hard_state_entries_truncation_and_torn_tail() {
    let dir = tempdir("recover");
    {
        let (mut wal, rec) =
            RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        assert_eq!(rec.hard_state, HardState::default());
        assert!(rec.entries.is_empty());

        wal.apply_persist_group(&[
            PersistRequest {
                persist_id: 1,
                hard_state: Some(HardState {
                    term: LeaderTerm(2),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: vec![
                    make_entry(1, 1, b"a"),
                    make_entry(2, 1, b"b"),
                    make_entry(3, 1, b"c"),
                ],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            },
            PersistRequest {
                persist_id: 2,
                hard_state: Some(HardState {
                    term: LeaderTerm(3),
                    voted_for: Some(2),
                }),
                truncate_after: Some(1),
                entries: vec![make_entry(2, 3, b"b2"), make_entry(3, 3, b"c2")],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            },
        ])
        .unwrap();
        assert_eq!(
            wal.sync_count(),
            1,
            "group commit must coalesce into 1 sync"
        );
    }

    // Append a torn partial record tail to simulate crash mid-write.
    let wal_path = dir.path().join(WAL_FILE_NAME);
    let valid_len = fs::metadata(&wal_path).unwrap().len();
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        f.write_all(&REC_MAGIC).unwrap();
        f.write_all(&100u32.to_le_bytes()).unwrap();
        f.write_all(&0xDEAD_BEEFu32.to_le_bytes()).unwrap();
        f.write_all(&[1, 2, 3, 4]).unwrap(); // short of 100 bytes
    }

    let (_, rec) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(
        rec.hard_state,
        HardState {
            term: LeaderTerm(3),
            voted_for: Some(2),
        }
    );
    assert_eq!(
        rec.entries,
        vec![
            make_entry(1, 1, b"a"),
            make_entry(2, 3, b"b2"),
            make_entry(3, 3, b"c2"),
        ]
    );
    assert_eq!(
        fs::metadata(&wal_path).unwrap().len(),
        valid_len,
        "torn tail must be truncated cleanly"
    );
}

#[test]
fn wal_rejects_corrupt_mid_log_frame() {
    let dir = tempdir("corrupt");
    {
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::WriteOnly).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: None,
            truncate_after: None,
            entries: vec![make_entry(1, 1, b"hello"), make_entry(2, 1, b"world")],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }
    let wal_path = dir.path().join(WAL_FILE_NAME);
    let mut bytes = fs::read(&wal_path).unwrap();
    // Flip a payload byte in the first record.
    let pos = WAL_HEADER_LEN + REC_PREFIX_LEN + 22;
    bytes[pos] ^= 0xFF;
    fs::write(&wal_path, &bytes).unwrap();

    let err = RaftWal::open_and_recover(dir.path(), WalDurability::WriteOnly)
        .err()
        .expect("must reject CRC corruption");
    assert!(matches!(err, RaftError::Corruption(_)));
}

#[test]
fn wal_snapshot_rotation_and_recovery_preserves_suffix() {
    let dir = tempdir("snap");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
    let snap = Snapshot {
        last_included_index: 2,
        last_included_term: LeaderTerm(4),
        config: cfg,
        data: b"snap-state-at-2".to_vec().into(),
    };
    {
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(4),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: Vec::new(),
            snapshot: Some(snap.clone()),
            snapshot_suffix: vec![make_entry(3, 4, b"after-snap")],
        }])
        .unwrap();
    }
    let (_, rec) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(rec.snapshot, Some(snap));
    assert_eq!(rec.hard_state.term, LeaderTerm(4));
    assert_eq!(rec.hard_state.voted_for, Some(1));
    assert_eq!(rec.entries, vec![make_entry(3, 4, b"after-snap")]);
}

#[test]
fn wal_crash_between_snap_rename_and_wal_rotate_discards_conflicting_suffix() {
    let dir = tempdir("crash-conflict");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);

    // 1. Write an old-term WAL with entries 1..=6 in term 1 and HardState (term=1, voted_for=1).
    {
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(1),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: (1..=6)
                .map(|i| make_entry(i, 1, format!("old-{i}").as_bytes()))
                .collect(),
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    // 2. Simulate crash right after renaming `raft.snap` (index=3, term=2, hs=(5, Some(2)))
    //    BEFORE `raft.wal` was rotated.
    let snap = Snapshot {
        last_included_index: 3,
        last_included_term: LeaderTerm(2),
        config: cfg,
        data: b"new-leader-snap".to_vec().into(),
    };
    let snap_hs = HardState {
        term: LeaderTerm(5),
        voted_for: Some(2),
    };
    let snap_bytes = encode_snapshot_file(&snap, snap_hs).unwrap();
    fs::write(dir.path().join(SNAP_FILE_NAME), &snap_bytes).unwrap();

    // 3. Recovery must discard stale conflicting entries 4..=6, preserve snap's HardState,
    //    and finish rotating `raft.wal` so a subsequent append at index 4 succeeds cleanly.
    {
        let (mut wal, rec) =
            RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        assert_eq!(rec.snapshot, Some(snap.clone()));
        assert_eq!(rec.hard_state, snap_hs);
        assert!(
            rec.entries.is_empty(),
            "stale conflicting WAL entries must be discarded, got {:?}",
            rec.entries
        );

        wal.apply_persist_group(&[PersistRequest {
            persist_id: 2,
            hard_state: None,
            truncate_after: None,
            entries: vec![make_entry(4, 5, b"new-entry-4")],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    // 4. Second restart verifies the rotated WAL + appended entry 4 recover cleanly.
    let (_, rec2) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(rec2.snapshot, Some(snap));
    assert_eq!(rec2.hard_state, snap_hs);
    assert_eq!(rec2.entries, vec![make_entry(4, 5, b"new-entry-4")]);
}

#[test]
fn wal_crash_between_snap_rename_and_wal_rotate_keeps_matching_suffix() {
    let dir = tempdir("crash-match");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);

    // 1. Write WAL with entries 1..=5 in term 2.
    {
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(HardState {
                term: LeaderTerm(2),
                voted_for: Some(1),
            }),
            truncate_after: None,
            entries: (1..=5)
                .map(|i| make_entry(i, 2, format!("ok-{i}").as_bytes()))
                .collect(),
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    // 2. Simulate crash after renaming `raft.snap` for local compaction at (3, term=2).
    let snap = Snapshot {
        last_included_index: 3,
        last_included_term: LeaderTerm(2),
        config: cfg,
        data: b"compact-at-3".to_vec().into(),
    };
    let snap_hs = HardState {
        term: LeaderTerm(2),
        voted_for: Some(1),
    };
    fs::write(
        dir.path().join(SNAP_FILE_NAME),
        encode_snapshot_file(&snap, snap_hs).unwrap(),
    )
    .unwrap();

    // 3. Recovery must keep matching suffix entries 4..=5 and allow appending entry 6.
    {
        let (mut wal, rec) =
            RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        assert_eq!(rec.snapshot, Some(snap.clone()));
        assert_eq!(rec.hard_state, snap_hs);
        assert_eq!(
            rec.entries,
            vec![make_entry(4, 2, b"ok-4"), make_entry(5, 2, b"ok-5")]
        );
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 2,
            hard_state: None,
            truncate_after: None,
            entries: vec![make_entry(6, 2, b"ok-6")],
            snapshot: None,
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    let (_, rec2) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(rec2.snapshot, Some(snap));
    assert_eq!(
        rec2.entries,
        vec![
            make_entry(4, 2, b"ok-4"),
            make_entry(5, 2, b"ok-5"),
            make_entry(6, 2, b"ok-6"),
        ]
    );
}

#[test]
fn wal_rejects_snapshot_without_hard_state_and_writer_poisons_on_error() {
    let dir = tempdir("writer-poison");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
    let (wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();

    let (ack_tx, ack_rx) = mpsc::channel::<Result<PersistAck, RaftError>>();
    let mut writer = WalWriter::spawn(wal, move |res| ack_tx.send(res).is_ok());

    // Batch 1: invalid snapshot request missing HardState -> MUST fail and poison writer.
    let bad_snap = Snapshot {
        last_included_index: 1,
        last_included_term: LeaderTerm(1),
        config: cfg,
        data: vec![1, 2, 3].into(),
    };
    writer
        .enqueue(PersistRequest {
            persist_id: 1,
            hard_state: None,
            truncate_after: None,
            entries: Vec::new(),
            snapshot: Some(bad_snap),
            snapshot_suffix: Vec::new(),
        })
        .unwrap();

    let first_ack = ack_rx
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("receive error ack");
    assert!(
        matches!(first_ack, Err(RaftError::Corruption(_))),
        "missing HardState on snapshot must error, got {first_ack:?}"
    );

    // Wait briefly for the writer thread to observe poisoning and exit, then verify
    // a subsequent valid batch is rejected and NEVER persisted.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut rejected = false;
    while std::time::Instant::now() < deadline {
        if writer
            .enqueue(PersistRequest {
                persist_id: 2,
                hard_state: Some(HardState {
                    term: LeaderTerm(2),
                    voted_for: Some(1),
                }),
                truncate_after: None,
                entries: vec![make_entry(1, 2, b"must-not-persist")],
                snapshot: None,
                snapshot_suffix: Vec::new(),
            })
            .is_err()
        {
            rejected = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(
        rejected,
        "poisoned WalWriter must reject subsequent enqueues"
    );
    writer.shutdown_graceful();

    // Disk state must NOT contain the entry from batch 2.
    let (_, rec) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert!(rec.entries.is_empty());
    assert_eq!(rec.hard_state, HardState::default());
}

#[test]
fn wal_streaming_snapshot_write_matches_v3_binary_format() {
    let dir = tempdir("stream-snap-v3");
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
    let payload: Vec<u8> = (0..262_144).map(|i| (i % 251) as u8).collect();
    let snap = Snapshot {
        last_included_index: 42,
        last_included_term: LeaderTerm(7),
        config: cfg,
        data: payload.into(),
    };
    let hs = HardState {
        term: LeaderTerm(7),
        voted_for: Some(1),
    };
    {
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 1,
            hard_state: Some(hs),
            truncate_after: None,
            entries: Vec::new(),
            snapshot: Some(snap.clone()),
            snapshot_suffix: Vec::new(),
        }])
        .unwrap();
    }

    let on_disk = fs::read(dir.path().join(SNAP_FILE_NAME)).unwrap();
    let expected = encode_snapshot_file(&snap, hs).unwrap();
    assert_eq!(
        on_disk, expected,
        "streaming write_snapshot_and_rotate must be byte-for-byte identical to RVLS v3 format"
    );

    let (_, rec) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(rec.snapshot, Some(snap));
    assert_eq!(rec.hard_state, hs);
}

#[test]
fn wal_open_cleans_up_leftover_async_snapshot_temp_files() {
    let dir = tempdir("async-snap-tmp-cleanup");
    let stale_tmp = async_snapshot_tmp_path(dir.path(), 17, LeaderTerm(3), 9);
    fs::write(&stale_tmp, b"partial-async-snapshot-bytes").unwrap();
    assert!(stale_tmp.exists());

    let _ = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert!(
        !stale_tmp.exists(),
        "open_and_recover must remove leftover raft.snap.<idx>.<term>.<seq>.tmp files"
    );
}
const SMALL_EXTENT: WalGrowth = WalGrowth::ZeroFill(4096);

fn group_of(first_index: u64, payload_lens: &[usize]) -> PersistRequest {
    PersistRequest {
        persist_id: first_index,
        hard_state: None,
        truncate_after: None,
        entries: payload_lens
            .iter()
            .enumerate()
            .map(|(i, &len)| make_entry(first_index + i as u64, 1, &vec![0xA5; len]))
            .collect(),
        snapshot: None,
        snapshot_suffix: Vec::new(),
    }
}

fn open_small(dir: &Path) -> Result<(RaftWal, RecoveredState), RaftError> {
    RaftWal::open_with_growth(dir, WalDurability::Fdatasync, SMALL_EXTENT)
}

/// Commits each group in turn and returns the file as it was before the first group and
/// after each one, with every entry written.
fn committed_images(groups: &[&[usize]]) -> (Vec<Vec<u8>>, Vec<LogEntry>) {
    let dir = tempdir("images");
    let path = dir.path().join(WAL_FILE_NAME);
    let (mut wal, _) = open_small(dir.path()).unwrap();
    let mut images = vec![fs::read(&path).unwrap()];
    let mut entries = Vec::new();
    for lens in groups {
        let req = group_of(entries.len() as u64 + 1, lens);
        entries.extend(req.entries.iter().cloned());
        wal.apply_persist_group(&[req]).unwrap();
        images.push(fs::read(&path).unwrap());
    }
    (images, entries)
}

fn recover_image(
    image: &[u8],
) -> (
    tempfile::TempDir,
    Result<(RaftWal, RecoveredState), RaftError>,
) {
    let dir = tempdir("image");
    fs::write(dir.path().join(WAL_FILE_NAME), image).unwrap();
    let opened = open_small(dir.path());
    (dir, opened)
}

/// Calls `check` with every state a crash can leave while `after` is being written over
/// `before`: each sector that differs holds its old or its new bytes, in every combination
/// when at most ten sectors differ and in 2,000 seeded combinations otherwise. With
/// `short`, the file keeps its old length, as when its extension did not reach the disk.
fn for_each_crash_state(
    before: &[u8],
    after: &[u8],
    short: bool,
    mut check: impl FnMut(&[u8], &str),
) -> usize {
    let mut base = before.to_vec();
    base.resize(after.len(), 0);
    let differing: Vec<usize> = (0..after.len().div_ceil(SECTOR))
        .filter(|&k| {
            let range = k * SECTOR..after.len().min((k + 1) * SECTOR);
            base[range.clone()] != after[range]
        })
        .collect();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let states = if differing.len() <= 10 {
        1usize << differing.len()
    } else {
        2_000
    };
    for state in 0..states {
        let mut image = base.clone();
        let mut written = String::new();
        for (bit, &k) in differing.iter().enumerate() {
            let keep_new = if differing.len() <= 10 {
                state >> bit & 1 == 1
            } else {
                next() & 1 == 1
            };
            if keep_new {
                let range = k * SECTOR..after.len().min((k + 1) * SECTOR);
                image[range.clone()].copy_from_slice(&after[range]);
                written.push_str(&format!("{k} "));
            }
        }
        if short {
            image.truncate(before.len());
        }
        check(
            &image,
            &format!("sectors written: [{written}] of {differing:?}, short={short}"),
        );
    }
    states
}

/// The last group in `groups` is interrupted in every way; the groups before it were synced.
fn assert_interrupted_group_recovers(groups: &[&[usize]], short: bool) -> usize {
    let (images, entries) = committed_images(groups);
    let durable = entries.len() - groups[groups.len() - 1].len();
    let before = &images[images.len() - 2];
    let after = &images[images.len() - 1];
    let mut state_no = 0usize;
    for_each_crash_state(before, after, short, |image, what| {
        let (dir, opened) = recover_image(image);
        let (mut wal, rec) = opened.unwrap_or_else(|e| panic!("{what}: {e:?}"));
        let kept = rec.entries.len();
        assert!(kept >= durable, "{what}: lost a synced entry, kept {kept}");
        assert_eq!(rec.entries, entries[..kept], "{what}");

        // Every eighth state also takes a new group and is read back.
        state_no += 1;
        if state_no % 8 == 1 {
            let more = group_of(kept as u64 + 1, &[33, 700]);
            let mut expected = entries[..kept].to_vec();
            expected.extend(more.entries.iter().cloned());
            wal.apply_persist_group(&[more]).unwrap();
            drop(wal);
            let (_, rec) = open_small(dir.path()).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert_eq!(rec.entries, expected, "{what}");
        }
    })
}

#[test]
fn wal_recovers_from_every_sector_subset_of_an_interrupted_group() {
    // Records across sector boundaries, a few sectors.
    let n = assert_interrupted_group_recovers(&[&[40], &[300, 300], &[100, 700, 50, 400]], false);
    assert!((8..=1024).contains(&n), "{n}");
    // One small record in a sector that already holds synced records.
    assert_eq!(assert_interrupted_group_recovers(&[&[40], &[10]], false), 2);
    // About nine sectors, every combination.
    let n = assert_interrupted_group_recovers(&[&[5], &[900, 900, 900, 900, 600]], false);
    assert!((256..=1024).contains(&n), "{n}");
    // Dozens of sectors, sampled.
    let large = [500usize; 40];
    assert_eq!(
        assert_interrupted_group_recovers(&[&[5, 5], &large], false),
        2_000
    );
}

#[test]
fn wal_recovers_from_an_interrupted_group_that_crosses_an_extent() {
    // 32 + (24 + 22 + 3900) = 3978 bytes synced, so the next group crosses the 4096 extent.
    let groups: [&[usize]; 2] = [&[3900], &[100, 200, 300]];
    let (images, _) = committed_images(&groups);
    assert_eq!((images[1].len(), images[2].len()), (4096, 8192));
    assert!(assert_interrupted_group_recovers(&groups, false) >= 4);
    // The same with the file still at its old length.
    assert!(assert_interrupted_group_recovers(&groups, true) >= 4);

    // 32 + (24 + 22 + 4008) = 4086 bytes synced: the next group's first prefix straddles
    // the old end of the file, and the extension did not reach the disk.
    let groups: [&[usize]; 2] = [&[4008], &[100, 200]];
    assert!(assert_interrupted_group_recovers(&groups, true) >= 2);
    let (images, entries) = committed_images(&groups);
    let mut image = images[2][..4096].to_vec();
    assert_eq!(image[4086..4090], REC_MAGIC);
    let (_dir, opened) = recover_image(&image);
    assert_eq!(opened.unwrap().1.entries, entries[..1]);
    // With the whole record inside the file, a mismatch in it is damage.
    image.extend_from_slice(&images[2][4096..4096 + SECTOR]);
    image[4086 + REC_PREFIX_LEN + 3] ^= 0x10;
    let (_dir, opened) = recover_image(&image);
    assert!(matches!(opened, Err(RaftError::Corruption(_))));
}

#[test]
fn wal_refuses_damage_before_a_later_group() {
    let (images, _) = committed_images(&[&[1200, 900], &[60, 70], &[80]]);
    let image = &images[3];
    let refused = |damaged: &[u8], what: &str| {
        let (_dir, opened) = recover_image(damaged);
        match opened {
            Err(RaftError::Corruption(_)) => {}
            Err(other) => panic!("{what}: {other:?}"),
            Ok((_, rec)) => panic!("{what}: opened with {} entries", rec.entries.len()),
        }
    };

    // One bit in each field of a record of the first group and of the second.
    let second_record = WAL_HEADER_LEN + REC_PREFIX_LEN + 22 + 1200;
    let second_group = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
    for record in [WAL_HEADER_LEN, second_record, second_group] {
        assert_eq!(image[record..record + 4], REC_MAGIC);
        for (field, at) in [
            ("magic", 0),
            ("body_len", 4),
            ("crc", 8),
            ("group_start", 12),
            ("prefix_crc", 20),
            ("body", REC_PREFIX_LEN + 3),
        ] {
            let mut damaged = image.clone();
            damaged[record + at] ^= 0x10;
            refused(&damaged, &format!("{field} of the record at {record}"));
        }
    }

    // Each whole sector of the first two groups zeroed.
    let third_group = images[2].iter().rposition(|&b| b != 0).unwrap() + 1;
    for sector in 0..third_group / SECTOR {
        let mut damaged = image.clone();
        damaged[sector * SECTOR..(sector + 1) * SECTOR].fill(0);
        refused(&damaged, &format!("sector {sector} zeroed"));
    }
}

#[test]
fn wal_refuses_a_nonzero_mismatch_in_the_final_group() {
    let (images, _) = committed_images(&[&[60], &[70, 80]]);
    let last_group = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
    for at in [0, 4, 8, 12, 20, REC_PREFIX_LEN + 3] {
        let mut damaged = images[2].clone();
        damaged[last_group + at] ^= 0x10;
        let (_dir, opened) = recover_image(&damaged);
        assert!(
            matches!(opened, Err(RaftError::Corruption(_))),
            "byte {at} of the final group's first record"
        );
    }

    // The group a record names is under the prefix checksum: the second record of the group
    // made to name itself, which the walk would accept as the start of a group, is refused.
    let second = last_group + REC_PREFIX_LEN + 22 + 70;
    let mut damaged = images[2].clone();
    assert_eq!(damaged[second..second + 4], REC_MAGIC);
    assert_eq!(
        damaged[second + 12..second + 20],
        (last_group as u64).to_le_bytes()
    );
    damaged[second + 12..second + 20].copy_from_slice(&(second as u64).to_le_bytes());
    let (_dir, opened) = recover_image(&damaged);
    assert!(matches!(opened, Err(RaftError::Corruption(_))));
}

#[test]
fn wal_refuses_a_valid_record_that_names_a_group_it_cannot_belong_to() {
    let (images, _) = committed_images(&[&[60], &[70]]);
    let image = &images[2];
    let seeds = Seeds::from_salt(&image[24..32]);
    let second = images[1].iter().rposition(|&b| b != 0).unwrap() + 1;
    let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
    let body = image[second + REC_PREFIX_LEN..end].to_vec();

    for (names, refused) in [(second, false), (WAL_HEADER_LEN, false), (second - 1, true)] {
        let ctx = GroupCtx {
            seeds,
            group_start: names as u64,
        };
        let mut rewritten = image[..second].to_vec();
        push_framed_record(&mut rewritten, ctx, &body);
        rewritten.extend_from_slice(&image[end..]);
        assert_eq!(rewritten.len(), image.len());
        let (_dir, opened) = recover_image(&rewritten);
        match opened {
            Err(RaftError::Corruption(msg)) if refused => assert_eq!(
                msg,
                format!(
                    "raft WAL record at offset {second} names a group commit at offset {names}"
                )
            ),
            Ok((_, rec)) if !refused => assert_eq!(rec.entries.len(), 2),
            Err(other) => panic!("names {names}: {other:?}"),
            Ok(_) => panic!("names {names}: opened"),
        }
    }
}

#[test]
fn wal_keeps_reserved_space_across_reopen_and_fills_an_extent_exactly() {
    let dir = tempdir("reserved");
    let path = dir.path().join(WAL_FILE_NAME);
    // 32 + (24 + 22 + 4018) = 4096: the record ends where the extent does.
    let first = group_of(1, &[4018]);
    let second = group_of(2, &[10]);
    {
        let (mut wal, _) = open_small(dir.path()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4096);
        wal.apply_persist_group(std::slice::from_ref(&first))
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4096);
    }
    {
        let (mut wal, rec) = open_small(dir.path()).unwrap();
        assert_eq!(rec.entries, first.entries);
        assert_eq!(fs::metadata(&path).unwrap().len(), 8192);
        wal.apply_persist_group(std::slice::from_ref(&second))
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 8192);
    }
    // A clean shutdown leaves the reserved zeros; reopening neither cuts nor rewrites them.
    let on_disk = fs::read(&path).unwrap();
    let (mut wal, rec) = open_small(dir.path()).unwrap();
    assert_eq!(rec.entries, [first.entries, second.entries].concat());
    assert_eq!(fs::read(&path).unwrap(), on_disk);
    wal.apply_persist_group(&[group_of(3, &[5])]).unwrap();
    drop(wal);
    let (_, rec) = open_small(dir.path()).unwrap();
    assert_eq!(rec.entries.len(), 3);
}

#[test]
fn wal_is_grown_in_extents_only_under_fdatasync() {
    let dir = tempdir("default-growth");
    let path = dir.path().join(WAL_FILE_NAME);
    let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), WAL_EXTENT);
    wal.apply_persist_group(&[group_of(1, &[200])]).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), WAL_EXTENT);

    let dir = tempdir("write-only-growth");
    let path = dir.path().join(WAL_FILE_NAME);
    let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::WriteOnly).unwrap();
    wal.apply_persist_group(&[group_of(1, &[200])]).unwrap();
    assert_eq!(
        fs::metadata(&path).unwrap().len(),
        (WAL_HEADER_LEN + REC_PREFIX_LEN + 22 + 200) as u64
    );
}

#[test]
fn wal_rotation_starts_a_new_file_that_takes_appends_after_a_crash() {
    let dir = tempdir("rotated");
    let path = dir.path().join(WAL_FILE_NAME);
    let cfg = ClusterConfig::voters_only(vec![(1, "127.0.0.1:9001".parse().unwrap())]);
    let hs = HardState {
        term: LeaderTerm(2),
        voted_for: Some(1),
    };
    let snap = Snapshot {
        last_included_index: 2,
        last_included_term: LeaderTerm(1),
        config: cfg,
        data: Arc::from(&b"state"[..]),
    };
    let old_salt = {
        let (mut wal, _) = open_small(dir.path()).unwrap();
        wal.apply_persist_group(&[group_of(1, &[10, 20, 30])])
            .unwrap();
        let old_salt = fs::read(&path).unwrap()[24..32].to_vec();
        wal.apply_persist_group(&[PersistRequest {
            persist_id: 9,
            hard_state: Some(hs),
            truncate_after: None,
            entries: Vec::new(),
            snapshot: Some(snap.clone()),
            snapshot_suffix: vec![make_entry(3, 1, &[0xA5; 30])],
        }])
        .unwrap();
        old_salt
    };
    // Nothing was appended after the rotation: the file is exactly its records.
    let rotated = fs::read(&path).unwrap();
    assert_ne!(rotated[24..32], old_salt[..]);
    assert_ne!(rotated[rotated.len() - 1], 0);

    let (mut wal, rec) = open_small(dir.path()).unwrap();
    assert_eq!(rec.snapshot, Some(snap));
    assert_eq!(rec.entries, vec![make_entry(3, 1, &[0xA5; 30])]);
    assert_eq!(fs::metadata(&path).unwrap().len() % 4096, 0);
    wal.apply_persist_group(&[group_of(4, &[40])]).unwrap();
    drop(wal);
    let (_, rec) = open_small(dir.path()).unwrap();
    assert_eq!(
        rec.entries.iter().map(|e| e.index).collect::<Vec<_>>(),
        [3, 4]
    );
}

#[test]
fn wal_refuses_a_file_of_the_previous_version_by_name() {
    let dir = tempdir("old-version");
    let mut old = Vec::new();
    old.extend_from_slice(&WAL_MAGIC);
    old.extend_from_slice(&3u16.to_le_bytes());
    old.extend_from_slice(&[0u8; 18]);
    fs::write(dir.path().join(WAL_FILE_NAME), &old).unwrap();
    match RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync) {
        Err(RaftError::Corruption(msg)) => {
            assert_eq!(msg, "unsupported raft WAL version: 3");
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("a version 3 WAL was opened"),
    }
}

#[test]
fn wal_does_not_take_another_files_records_for_its_own() {
    // A payload in an unfinished group may hold anything, the records of another WAL
    // included. They are checksummed under that file's salt, so they prove nothing here.
    let (other, _) = committed_images(&[&[90], &[50]]);
    let foreign_start = other[1].iter().rposition(|&b| b != 0).unwrap() + 1;
    let foreign_end = other[2].iter().rposition(|&b| b != 0).unwrap() + 1;
    let foreign = &other[2][foreign_start..foreign_end];
    assert_eq!(foreign[0..4], REC_MAGIC);

    let (images, entries) = committed_images(&[&[40]]);
    let mut image = images[1].clone();
    let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
    assert_ne!(end, foreign_start);
    let at = 2 * SECTOR;
    image[at..at + foreign.len()].copy_from_slice(foreign);

    let (_dir, opened) = recover_image(&image);
    let (_, rec) = opened.unwrap();
    assert_eq!(rec.entries, entries);
}

/// One synced group, then a group of two entries whose first sector never reached the
/// disk; the second entry's payload is `payload`. Returns the image and the synced entry.
fn torn_group_with_payload(payload: &[u8], growth: WalGrowth) -> (Vec<u8>, LogEntry) {
    let dir = tempdir("torn-payload");
    let path = dir.path().join(WAL_FILE_NAME);
    let (mut wal, _) =
        RaftWal::open_with_growth(dir.path(), WalDurability::Fdatasync, growth).unwrap();
    let synced = group_of(1, &[40]);
    wal.apply_persist_group(std::slice::from_ref(&synced))
        .unwrap();
    let end = fs::read(&path)
        .unwrap()
        .iter()
        .rposition(|&b| b != 0)
        .unwrap()
        + 1;
    let mut torn = group_of(2, &[2 * SECTOR]);
    torn.entries.push(make_entry(3, 1, payload));
    wal.apply_persist_group(&[torn]).unwrap();
    let mut image = fs::read(&path).unwrap();
    let first_sector = end.next_multiple_of(SECTOR);
    image[end..first_sector + SECTOR].fill(0);
    (image, synced.entries[0].clone())
}

/// A prefix as someone who knows the format and not the file's salt can make it: the prefix
/// checksum is the plain CRC-32 of the 20 bytes before it.
fn record_like(body_len: u32, group_start: u64) -> [u8; REC_PREFIX_LEN] {
    let mut prefix = [0u8; REC_PREFIX_LEN];
    prefix[0..4].copy_from_slice(&REC_MAGIC);
    prefix[4..8].copy_from_slice(&body_len.to_le_bytes());
    prefix[12..20].copy_from_slice(&group_start.to_le_bytes());
    let crc = crc32_ieee(&prefix[..20]);
    prefix[20..24].copy_from_slice(&crc.to_le_bytes());
    prefix
}

#[test]
fn wal_torn_tail_recovers_whatever_a_payload_holds() {
    let fits = record_like(900_000, 0);
    let past_the_end = record_like(33_000_000, 0);
    // Magic and length only, back to back: each one's group field is the next one's bytes.
    let bare = |body_len: u32| [&REC_MAGIC[..], &body_len.to_le_bytes()[..]].concat();
    let payloads: [Vec<u8>; 7] = [
        vec![0xA5; 40],
        bare(900_000).repeat(5),
        bare(33_000_000).repeat(5),
        fits.repeat(5),
        past_the_end.repeat(5),
        fits.repeat(2_000),
        REC_MAGIC.repeat(10_000),
    ];
    for growth in [WalGrowth::DEFAULT, SMALL_EXTENT] {
        for (i, payload) in payloads.iter().enumerate() {
            let (image, synced) = torn_group_with_payload(payload, growth);
            let dir = tempdir("torn-payload-open");
            fs::write(dir.path().join(WAL_FILE_NAME), &image).unwrap();
            let begun = std::time::Instant::now();
            let (_, rec) = RaftWal::open_with_growth(dir.path(), WalDurability::Fdatasync, growth)
                .unwrap_or_else(|e| panic!("payload {i}: {e:?}"));
            assert_eq!(rec.entries, [synced], "payload {i}");
            assert!(begun.elapsed() < std::time::Duration::from_secs(20));
        }
    }
}

/// One synced group, then a torn group whose surviving sectors are packed with prefixes that
/// each claim a large body inside the file and name an offset a later group could start at.
/// Their checksums are right for the format but not under this file's salt. Read behind
/// each, it is about 3.4 GiB.
fn tail_packed_with_forged_prefixes() -> (Vec<u8>, Vec<LogEntry>) {
    let (images, entries) = committed_images(&[&[40]]);
    let mut image = images[1].clone();
    let end = image.iter().rposition(|&b| b != 0).unwrap() + 1;
    image.resize(1 << 20, 0);
    let start = end.next_multiple_of(SECTOR) + SECTOR;
    let fake = record_like(900_000, start as u64);
    for at in (start..100_000).step_by(REC_PREFIX_LEN) {
        image[at..at + REC_PREFIX_LEN].copy_from_slice(&fake);
    }
    (image, entries)
}

#[test]
fn wal_tail_scan_reads_no_body_behind_a_prefix_this_file_did_not_write() {
    // No forged prefix verifies, so no body is checksummed: the tail is read once and the
    // log opens.
    let (image, entries) = tail_packed_with_forged_prefixes();
    let begun = std::time::Instant::now();
    let (_dir, opened) = recover_image(&image);
    assert_eq!(opened.unwrap().1.entries, entries);
    assert!(begun.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn wal_finds_a_later_group_behind_prefixes_this_file_did_not_write() {
    // The same tail with one record of a later group that this file's writer wrote, at an
    // offset on no boundary: the forged prefixes before it do not hide it.
    let (mut image, _) = tail_packed_with_forged_prefixes();
    let later = 200_151;
    let ctx = GroupCtx {
        seeds: Seeds::from_salt(&image[24..32]),
        group_start: later as u64,
    };
    let mut record = Vec::new();
    encode_truncate_record(&mut record, ctx, 1);
    image[later..later + record.len()].copy_from_slice(&record);
    let (_dir, opened) = recover_image(&image);
    match opened {
        Err(RaftError::Corruption(msg)) => {
            assert!(msg.contains("offset 200151 was written after it"), "{msg}");
        }
        Err(other) => panic!("{other:?}"),
        Ok((_, rec)) => panic!("opened with {} entries", rec.entries.len()),
    }
}

#[test]
fn wal_does_not_take_a_later_prefix_without_its_body_as_evidence() {
    // The record of the test above with its body lost: the prefix still verifies under the
    // file's salt, and the tail is cut as a torn one all the same.
    let (mut image, entries) = tail_packed_with_forged_prefixes();
    let later = 200_151;
    let ctx = GroupCtx {
        seeds: Seeds::from_salt(&image[24..32]),
        group_start: later as u64,
    };
    let mut record = Vec::new();
    encode_truncate_record(&mut record, ctx, 1);
    image[later..later + REC_PREFIX_LEN].copy_from_slice(&record[..REC_PREFIX_LEN]);
    assert!(written_prefix(&image, later, ctx.seeds).is_some());
    let (_dir, opened) = recover_image(&image);
    assert_eq!(opened.unwrap().1.entries, entries);
}

/// The orchestrator's fixture from the review of #2025: the ordinary writer, one synced
/// group, then a group whose first sector is lost, with record-shaped bytes that name
/// offset 512 in the last entry's payload.
#[test]
fn recover_real_torn_group_with_embedded_range_headers() {
    for candidates in [0usize, 4, 5, 8] {
        let dir = tempdir("embedded-range-headers");
        let path = dir.path().join(WAL_FILE_NAME);
        let (mut wal, _) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync).unwrap();
        let synced = group_of(1, &[40]);
        let expected = synced.entries.clone();
        wal.apply_persist_group(&[synced]).unwrap();
        let before = fs::read(&path).unwrap();
        let mut next = group_of(2, &[900, 200]);
        let header = record_like(900_000, 512);
        let (chunks, _) = next.entries[1].payload.as_chunks_mut::<REC_PREFIX_LEN>();
        for bytes in chunks.iter_mut().take(candidates) {
            *bytes = header;
        }
        wal.apply_persist_group(&[next]).unwrap();
        drop(wal);
        let mut after = fs::read(&path).unwrap();
        assert_eq!(before.len(), WAL_EXTENT as usize);
        assert_eq!(before.len(), after.len());
        after[..SECTOR].copy_from_slice(&before[..SECTOR]);
        fs::write(&path, after).unwrap();
        let (_, recovered) = RaftWal::open_and_recover(dir.path(), WalDurability::Fdatasync)
            .unwrap_or_else(|e| panic!("{candidates} embedded headers: {e:?}"));
        assert_eq!(recovered.entries, expected);
    }
}

#[test]
fn wal_refuses_version_2_wal_and_snapshot_at_open_naming_version_found() {
    assert_eq!(WAL_VERSION, 4);
    assert_eq!(SNAP_VERSION, 3);

    // 1. Hand-crafted version 2 `RVLW` WAL header is refused at open and names version 2.
    let wal_dir = tempdir("refuse-wal-v2");
    let mut wal_hdr = [0u8; WAL_HEADER_LEN];
    wal_hdr[0..4].copy_from_slice(&WAL_MAGIC);
    wal_hdr[4..6].copy_from_slice(&2u16.to_le_bytes());
    fs::write(wal_dir.path().join(WAL_FILE_NAME), wal_hdr).unwrap();

    let err = match RaftWal::open_and_recover(wal_dir.path(), WalDurability::Fdatasync) {
        Ok(_) => panic!("v2 WAL must be refused at open"),
        Err(e) => e,
    };
    match err {
        RaftError::Corruption(msg) => {
            assert_eq!(msg, "unsupported raft WAL version: 2");
        }
        other => panic!("expected RaftError::Corruption for v2 WAL, got {other:?}"),
    }

    // 2. Hand-crafted version 2 `RVLS` snapshot header is refused at open and names version 2.
    let snap_dir = tempdir("refuse-snap-v2");
    let payload = [0u8; 40];
    let crc = crc32_ieee(&payload);
    let mut snap_file = Vec::with_capacity(SNAP_HEADER_LEN + payload.len());
    snap_file.extend_from_slice(&SNAP_MAGIC);
    snap_file.extend_from_slice(&2u16.to_le_bytes());
    snap_file.extend_from_slice(&0u16.to_le_bytes());
    snap_file.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    snap_file.extend_from_slice(&crc.to_le_bytes());
    snap_file.extend_from_slice(&0u32.to_le_bytes());
    snap_file.extend_from_slice(&payload);
    fs::write(snap_dir.path().join(SNAP_FILE_NAME), &snap_file).unwrap();

    let err = match RaftWal::open_and_recover(snap_dir.path(), WalDurability::Fdatasync) {
        Ok(_) => panic!("v2 snapshot must be refused at open"),
        Err(e) => e,
    };
    match err {
        RaftError::Corruption(msg) => {
            assert_eq!(msg, "unsupported raft snapshot version: 2");
        }
        other => panic!("expected RaftError::Corruption for v2 snapshot, got {other:?}"),
    }

    // 3. RaftNode::spawn surfaces both refusals as startup errors rather than empty state.
    use crate::raft::node::{BoundRaftNode, NoopStateMachine, RaftConfig, RaftNode};
    for (dir, expected) in [
        (wal_dir.path(), "unsupported raft WAL version: 2"),
        (snap_dir.path(), "unsupported raft snapshot version: 2"),
    ] {
        let bound = BoundRaftNode::<NoopStateMachine>::bind_ephemeral().unwrap();
        let cfg = RaftConfig::new(
            1,
            ClusterConfig::voters_only(vec![(1, bound.addr)]),
            WalDurability::Fdatasync,
            Some(dir.to_path_buf()),
        );
        let spawn_err = match RaftNode::spawn(cfg, NoopStateMachine, Some(bound)) {
            Ok(_) => panic!("RaftNode::spawn must refuse v2 state dir"),
            Err(e) => e,
        };
        match spawn_err {
            RaftError::Corruption(msg) => assert_eq!(msg, expected),
            other => panic!("expected RaftError::Corruption on spawn, got {other:?}"),
        }
    }
}
