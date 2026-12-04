use super::*;

#[test]
fn raft_rpc_round_trips_all_variants() {
    let cfg = ClusterConfig {
        voters: vec![1, 2, 3],
        learners: vec![4],
        addrs: vec![
            (1, "127.0.0.1:1001".parse().unwrap()),
            (2, "[::1]:1002".parse().unwrap()),
            (3, "127.0.0.1:1003".parse().unwrap()),
            (4, "127.0.0.1:1004".parse().unwrap()),
        ],
    };
    let messages = vec![
        RaftRpc::PreVote {
            next_term: LeaderTerm(4),
            candidate_id: 2,
            last_log_index: 99,
            last_log_term: LeaderTerm(3),
        },
        RaftRpc::PreVoteResp {
            term: LeaderTerm(4),
            from: 1,
            vote_granted: true,
        },
        RaftRpc::RequestVote {
            term: LeaderTerm(5),
            candidate_id: 3,
            last_log_index: 100,
            last_log_term: LeaderTerm(4),
            force: false,
        },
        RaftRpc::RequestVote {
            term: LeaderTerm(6),
            candidate_id: 2,
            last_log_index: 101,
            last_log_term: LeaderTerm(5),
            force: true,
        },
        RaftRpc::TimeoutNow {
            term: LeaderTerm(5),
            from: 1,
        },
        RaftRpc::RequestVoteResp {
            term: LeaderTerm(5),
            from: 2,
            vote_granted: false,
        },
        RaftRpc::AppendEntries {
            term: LeaderTerm(5),
            leader_id: 3,
            prev_log_index: 10,
            prev_log_term: LeaderTerm(4),
            leader_commit: 9,
            read_ctx: 42,
            entries: vec![
                LogEntry {
                    index: 11,
                    term: LeaderTerm(5),
                    kind: EntryKind::Noop,
                    payload: Vec::new(),
                },
                LogEntry {
                    index: 12,
                    term: LeaderTerm(5),
                    kind: EntryKind::Normal,
                    payload: b"hello".to_vec(),
                },
                LogEntry {
                    index: 13,
                    term: LeaderTerm(5),
                    kind: EntryKind::ConfChange,
                    payload: cfg.encode(),
                },
            ],
        },
        RaftRpc::AppendEntriesResp {
            term: LeaderTerm(5),
            from: 1,
            success: true,
            match_index: 13,
            conflict_term: LeaderTerm(0),
            conflict_index: 0,
            read_ctx: 42,
            stopped: false,
        },
        RaftRpc::InstallSnapshot {
            term: LeaderTerm(6),
            leader_id: 3,
            last_included_index: 50,
            last_included_term: LeaderTerm(5),
            config: cfg.clone(),
            offset: 0,
            done: true,
            data: vec![0xAA; 128],
        },
        RaftRpc::InstallSnapshot {
            term: LeaderTerm(6),
            leader_id: 3,
            last_included_index: 50,
            last_included_term: LeaderTerm(5),
            config: cfg.clone(),
            offset: 0,
            done: false,
            data: vec![0xBB; 64],
        },
        RaftRpc::InstallSnapshot {
            term: LeaderTerm(6),
            leader_id: 3,
            last_included_index: 50,
            last_included_term: LeaderTerm(5),
            config: cfg,
            offset: 64,
            done: true,
            data: vec![0xCC; 64],
        },
        RaftRpc::InstallSnapshotResp {
            term: LeaderTerm(6),
            from: 4,
            success: true,
            match_index: 50,
            next_offset: 0,
        },
        RaftRpc::InstallSnapshotResp {
            term: LeaderTerm(6),
            from: 4,
            success: true,
            match_index: 0,
            next_offset: 4096,
        },
    ];

    for msg in messages {
        let mut wire = Vec::new();
        write_raft_frame(&mut wire, &msg).expect("encode");
        let decoded = read_raft_frame(&mut &wire[..]).expect("decode");
        assert_eq!(decoded, msg);
    }
}

#[test]
fn frame_of_the_previous_wire_version_is_refused() {
    let rpc = RaftRpc::RequestVote {
        term: LeaderTerm(1),
        candidate_id: 1,
        last_log_index: 0,
        last_log_term: LeaderTerm(0),
        force: false,
    };
    let mut frame = rpc.encode_frame().expect("encode");
    assert_eq!(frame[4..6], 3u16.to_le_bytes());
    assert_eq!(read_raft_frame(&mut &frame[..]).expect("decode"), rpc);

    frame[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(matches!(
        read_raft_frame(&mut &frame[..]),
        Err(RaftWireError::Wire(WireError::UnsupportedVersion(2)))
    ));
}

#[test]
fn legacy_single_chunk_install_snapshot_opcodes_are_refused() {
    for legacy_opcode in [7u16, 8u16] {
        let err = RaftRpc::decode_payload(legacy_opcode, &[]).unwrap_err();
        assert!(matches!(
            err,
            WireError::InvalidDiscriminant {
                field: "raft.msg_type",
                value
            } if value == u64::from(legacy_opcode)
        ));
    }
}

#[test]
fn truncated_max_payload_header_fails_eof_without_oom() {
    let hdr = RaftFrameHeader {
        version: RAFT_WIRE_VERSION,
        msg_type: MSG_APPEND_ENTRIES,
        payload_len: MAX_RAFT_FRAME_PAYLOAD,
    };
    let mut bytes = hdr.encode().to_vec();
    bytes.extend_from_slice(&[0u8; 16]);
    let err = read_raft_frame(&mut &bytes[..]).unwrap_err();
    assert!(matches!(
        err,
        RaftWireError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
    ));
}

#[test]
fn zero_copy_append_entries_matches_standard_encoder() {
    let entries = vec![
        LogEntry {
            index: 1,
            term: LeaderTerm(2),
            kind: EntryKind::Normal,
            payload: vec![1, 2, 3, 4],
        },
        LogEntry {
            index: 2,
            term: LeaderTerm(2),
            kind: EntryKind::Noop,
            payload: Vec::new(),
        },
    ];
    let fast = RaftRpc::encode_append_entries_from_iter(
        LeaderTerm(2),
        1,
        0,
        LeaderTerm(0),
        0,
        7,
        entries.iter(),
        entries.len(),
        4,
    )
    .unwrap();
    let std_msg = RaftRpc::AppendEntries {
        term: LeaderTerm(2),
        leader_id: 1,
        prev_log_index: 0,
        prev_log_term: LeaderTerm(0),
        leader_commit: 0,
        read_ctx: 7,
        entries,
    };
    assert_eq!(fast, std_msg.encode_frame().unwrap());
}

#[test]
fn cluster_config_validation_rejects_invalid_inputs_and_remove_prunes_addrs() {
    let addr1: SocketAddr = "127.0.0.1:9001".parse().unwrap();
    let addr2: SocketAddr = "127.0.0.1:9002".parse().unwrap();

    assert!(ClusterConfig::try_voters_only(vec![]).is_err());
    assert!(ClusterConfig::try_voters_only(vec![(0, addr1)]).is_err());
    assert!(ClusterConfig::try_voters_only(vec![(1, addr1), (1, addr2)]).is_err());

    // Wire decode must reject empty voters, zero IDs, duplicate voters/learners, and overlap.
    let invalid_cfgs = [
        ClusterConfig {
            voters: vec![],
            learners: vec![],
            addrs: vec![],
        },
        ClusterConfig {
            voters: vec![0, 1],
            learners: vec![],
            addrs: vec![(1, addr1)],
        },
        ClusterConfig {
            voters: vec![1, 1],
            learners: vec![],
            addrs: vec![(1, addr1)],
        },
        ClusterConfig {
            voters: vec![1],
            learners: vec![0],
            addrs: vec![(1, addr1)],
        },
        ClusterConfig {
            voters: vec![1],
            learners: vec![2, 2],
            addrs: vec![(1, addr1), (2, addr2)],
        },
        ClusterConfig {
            voters: vec![1],
            learners: vec![1],
            addrs: vec![(1, addr1)],
        },
        ClusterConfig {
            voters: vec![1],
            learners: vec![],
            addrs: vec![(0, addr1)],
        },
    ];
    for bad in invalid_cfgs {
        let encoded = bad.encode();
        assert!(
            ClusterConfig::decode(&encoded).is_err(),
            "must reject invalid ClusterConfig: {bad:?}"
        );
    }

    // RemoveVoter must prune the removed voter from both voters and addrs.
    let cfg = ClusterConfig::voters_only(vec![(1, addr1), (2, addr2)]);
    let after = cfg
        .apply_change(&ConfChange::RemoveVoter { node_id: 2 })
        .expect("remove voter 2");
    assert_eq!(after.voters, vec![1]);
    assert!(after.addr_of(2).is_none());
    assert_eq!(after.addr_of(1), Some(addr1));
}
