use super::*;

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-vol-log-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

#[test]
fn wal_append_replay_compact_and_reopen() {
    let dir = temp_dir("reopen");
    {
        let log = LocalWalVolumeLog::open(dir.path()).expect("open wal");
        assert_eq!(log.leader_term(), LeaderTerm(1));
        assert_eq!(log.last_index(), 0);
        assert_eq!(log.append(b"cmd-1").unwrap(), 1);
        assert_eq!(log.append(b"cmd-2").unwrap(), 2);
        assert_eq!(log.advance_term(), LeaderTerm(2));
        assert_eq!(log.append(b"cmd-3").unwrap(), 3);

        let entries = log.replay_from(2).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].index, 2);
        assert_eq!(entries[0].term, LeaderTerm(1));
        assert_eq!(entries[1].index, 3);
        assert_eq!(entries[1].term, LeaderTerm(2));
    }

    // Reopen and verify all entries and term survived.
    {
        let log = LocalWalVolumeLog::open(dir.path()).expect("reopen wal");
        assert_eq!(log.leader_term(), LeaderTerm(2));
        assert_eq!(log.last_index(), 3);
        let all = log.replay_from(1).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].payload, b"cmd-1");
        assert_eq!(all[2].payload, b"cmd-3");

        // Compact up to 2, then append 4.
        log.compact_up_to(2).unwrap();
        assert_eq!(log.replay_from(1).unwrap().len(), 1);
        assert_eq!(log.append(b"cmd-4").unwrap(), 4);
    }

    // Reopen after compaction and verify continuity.
    {
        let log = LocalWalVolumeLog::open(dir.path()).expect("reopen compacted wal");
        assert_eq!(log.leader_term(), LeaderTerm(2));
        assert_eq!(log.last_index(), 4);
        assert_eq!(log.compacted_up_to(), 2);
        let remaining = log.replay_from(1).unwrap();
        assert_eq!(remaining.len(), 2);
        assert_eq!(remaining[0].index, 3);
        assert_eq!(remaining[1].index, 4);
        assert_eq!(log.append(b"cmd-5").unwrap(), 5);
    }
}

#[test]
fn wal_detects_crc_corruption() {
    let dir = temp_dir("corrupt");
    {
        let log = LocalWalVolumeLog::open(dir.path()).unwrap();
        log.append(b"hello-world").unwrap();
    }
    let wal_path = dir.path().join("volume.wal");
    let mut bytes = fs::read(&wal_path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0x55;
    fs::write(&wal_path, &bytes).unwrap();

    let err = LocalWalVolumeLog::open(dir.path()).unwrap_err();
    assert!(matches!(err, VolumeError::CorruptLog(_)));
}

#[test]
fn map_raft_error_covers_all_variants() {
    assert!(matches!(
        map_raft_error(RaftError::NotLeader {
            leader_hint: Some(2),
            current_term: LeaderTerm(4),
        }),
        VolumeError::NotLeader {
            leader_hint: Some(ref h),
            term: LeaderTerm(4),
        } if h == "node-2"
    ));
    assert!(matches!(
        map_raft_error(RaftError::StaleLeaderTerm {
            expected: LeaderTerm(2),
            actual: LeaderTerm(5),
        }),
        VolumeError::NotLeader {
            leader_hint: None,
            term: LeaderTerm(5),
        }
    ));
    assert!(matches!(
        map_raft_error(RaftError::Timeout),
        VolumeError::Io(ref e) if e.kind() == ErrorKind::TimedOut
    ));
    assert!(matches!(
        map_raft_error(RaftError::OutcomeUnknown {
            leader_hint: Some(3),
            current_term: LeaderTerm(6),
        }),
        VolumeError::Io(ref e) if e.kind() == ErrorKind::TimedOut
    ));
    assert!(matches!(
        map_raft_error(RaftError::Corruption("bad crc".into())),
        VolumeError::CorruptLog(ref m) if m == "bad crc"
    ));
    assert!(matches!(
        map_raft_error(RaftError::InvalidConfig("bad cfg".into())),
        VolumeError::InvalidArgument(ref m) if m == "bad cfg"
    ));
    assert!(matches!(
        map_raft_error(RaftError::Io("disk full".into())),
        VolumeError::Io(_)
    ));
    assert!(matches!(
        map_raft_error(RaftError::NodeStopped),
        VolumeError::Io(_)
    ));
}
