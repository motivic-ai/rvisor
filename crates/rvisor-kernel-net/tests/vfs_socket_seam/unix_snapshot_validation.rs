use super::unix_snapshot::new_restored_net_sandbox;
use super::*;

#[test]
fn unix_snapshot_refuses_non_listening_abstract_states() {
    let assert_refused = |sb: &TestSandbox, expected_fd: u32, expected_substr: &str| {
        let err = rvisor_kernel_fs::VfsSnapshot::capture(
            &sb.vfs,
            &sb.thread,
            &[(1, sb.fs_ctx)],
            &[(1, &sb.fds)],
        )
        .unwrap_err();
        match err {
            rvisor_kernel_fs::VfsSnapshotError::UnsupportedFileKind { kind, fd, detail } => {
                assert_eq!(kind, rvisor_kernel_fs::FileKind::UNIX_SOCKET);
                assert_eq!(fd, Some(expected_fd));
                assert!(
                    detail.contains(expected_substr),
                    "expected detail containing {expected_substr:?}, got {detail:?}"
                );
            }
            other => panic!("expected UnsupportedFileKind, got {other:?}"),
        }
    };

    // 1. Connected pair (socketpair).
    {
        let sb = TestSandbox::new(710);
        let (a, b) = sb
            .net
            .socketpair(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                AF_UNIX as i32,
                SOCK_SEQPACKET,
                0,
            )
            .unwrap();
        assert_refused(&sb, a, "connected");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
    }

    // 2. Listening abstract socket with a pending connection in accept queue.
    {
        let sb = TestSandbox::new(711);
        let listener = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                AF_UNIX as i32,
                SOCK_SEQPACKET,
                0,
            )
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"pending-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        let client = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                AF_UNIX as i32,
                SOCK_SEQPACKET,
                0,
            )
            .unwrap();
        sb.net
            .connect(&sb.vfs, &sb.thread, &sb.fds, client, &addr)
            .unwrap();
        assert_refused(&sb, listener, "pending connections");
        sb.vfs.close(&sb.thread, &sb.fds, client).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 3. Path-bound listening socket.
    {
        let sb = TestSandbox::new(712);
        let listener = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::pathname(b"/sock_test").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        assert_refused(&sb, listener, "path-bound");
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 4. Datagram socket (bound to abstract name).
    {
        let sb = TestSandbox::new(713);
        let dgram = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_DGRAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"dgram-sock").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, dgram, &addr)
            .unwrap();
        assert_refused(&sb, dgram, "datagram");
        sb.vfs.close(&sb.thread, &sb.fds, dgram).unwrap();
    }

    // 5. Unbound socket.
    {
        let sb = TestSandbox::new(714);
        let sock = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        assert_refused(&sb, sock, "unbound");
        sb.vfs.close(&sb.thread, &sb.fds, sock).unwrap();
    }

    // 6. Bound abstract socket not listening.
    {
        let sb = TestSandbox::new(715);
        let sock = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                AF_UNIX as i32,
                SOCK_SEQPACKET,
                0,
            )
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"bound-not-listening").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, sock, &addr)
            .unwrap();
        assert_refused(&sb, sock, "non-listening");
        sb.vfs.close(&sb.thread, &sb.fds, sock).unwrap();
    }

    // 7. Listening abstract socket in flight over SCM_RIGHTS via VFS seam (FileDescription inflight_count > 0).
    {
        let sb = TestSandbox::new(716);
        let listener = sb
            .net
            .socket(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                AF_UNIX as i32,
                SOCK_SEQPACKET,
                0,
            )
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"inflight-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        let (a, b) = sb
            .net
            .socketpair(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        sb.net
            .sendmsg(
                &sb.vfs,
                &sb.thread,
                &sb.fds,
                a,
                b"x",
                None,
                &SendMsgControl {
                    rights_fds: vec![listener as i32],
                    creds: None,
                    ..SendMsgControl::default()
                },
                MsgFlags::EMPTY,
                PeerCredentials::default(),
            )
            .unwrap();
        assert_refused(&sb, listener, "in flight");
        sb.vfs.close(&sb.thread, &sb.fds, a).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, b).unwrap();
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 8. Listening abstract socket in flight over SCM_RIGHTS in UnixTable (ep.refs.inflight_refs > 0).
    {
        let table = rvisor_kernel_net::unix::UnixTable::new();
        let listener = table
            .socket(
                rvisor_kernel_net::unix::types::UnixSockType::SeqPacket,
                PeerCredentials::default(),
            )
            .unwrap();
        table
            .bind(
                listener,
                UnixAddr::abstract_name(b"table-inflight").unwrap(),
            )
            .unwrap();
        table
            .listen(listener, 4, PeerCredentials::default())
            .unwrap();
        let (a, b) = table
            .socketpair(
                rvisor_kernel_net::unix::types::UnixSockType::Stream,
                PeerCredentials::default(),
            )
            .unwrap();
        let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
        table
            .sendmsg(
                a,
                b"x",
                None,
                rvisor_kernel_net::unix::types::SendControl {
                    rights: vec![rvisor_kernel_net::abi::FdHandle::unix(listener)],
                    creds: None,
                },
                MsgFlags::EMPTY,
                PeerCredentials::default(),
                &mut deferred,
            )
            .unwrap();
        let err = table
            .capture_listening_abstract_snapshot(listener)
            .unwrap_err();
        assert!(err.contains("in flight"), "unexpected err: {err}");
        let _ = table.close(a, &mut deferred);
        let _ = table.close(b, &mut deferred);
        let _ = table.close(listener, &mut deferred);
    }

    // 9. Listening abstract socket with shutdown applied (SHUT_RD and SHUT_WR).
    for (seq, how) in [(717, ShutdownHow::Read), (718, ShutdownHow::Write)] {
        let sb = TestSandbox::new(seq);
        let listener = sb
            .net
            .socket(&sb.vfs, &sb.thread, &sb.fds, AF_UNIX as i32, SOCK_STREAM, 0)
            .unwrap();
        let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"shut-listener").unwrap());
        sb.net
            .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
            .unwrap();
        sb.net
            .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
            .unwrap();
        sb.net
            .shutdown(&sb.vfs, &sb.thread, &sb.fds, listener, how)
            .unwrap();
        assert_refused(&sb, listener, "shutdown");
        sb.vfs.close(&sb.thread, &sb.fds, listener).unwrap();
    }

    // 10. Listening abstract socket with active blocker pin.
    {
        let table = rvisor_kernel_net::unix::UnixTable::new();
        let listener = table
            .socket(
                rvisor_kernel_net::unix::types::UnixSockType::Stream,
                PeerCredentials::default(),
            )
            .unwrap();
        table
            .bind(
                listener,
                UnixAddr::abstract_name(b"pinned-listener").unwrap(),
            )
            .unwrap();
        table
            .listen(listener, 4, PeerCredentials::default())
            .unwrap();
        let pin = table.pin_blocker_guard(listener).unwrap();
        let err = table
            .capture_listening_abstract_snapshot(listener)
            .unwrap_err();
        assert!(err.contains("blocker pins"), "unexpected err: {err}");
        let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
        pin.release(&mut deferred).unwrap();
        let _ = table.close(listener, &mut deferred);
    }
}

#[test]
fn unix_snapshot_rejects_corrupt_or_truncated_record() {
    let sb = TestSandbox::new(720);
    let listener = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"corrupt-test").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    sb.net
        .setsockopt(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            listener,
            SOL_SOCKET,
            16,
            &1i32.to_ne_bytes(),
        )
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
        .unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    let orig_data = match &snap.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { file_kind, data } => {
            assert_eq!(*file_kind, rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw());
            data.clone()
        }
        other => panic!("expected Opaque target, got {other:?}"),
    };

    // Every truncated prefix must fail (empty at decode, non-empty at restore).
    for len in 0..orig_data.len() {
        let mut mutated = snap.clone();
        mutated.open_files[0].target = rvisor_kernel_fs::OpenFileTarget::Opaque {
            file_kind: rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw(),
            data: orig_data[..len].to_vec(),
        };
        if len == 0 {
            match rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()) {
                Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                    assert!(
                        msg.contains("invalid opaque file payload length 0"),
                        "unexpected empty-payload err: {msg}"
                    );
                }
                other => panic!("expected Corrupt for empty payload, got {other:?}"),
            }
        } else {
            let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()).unwrap();
            let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(721);
            match decoded.restore(&vfs2, &thread2) {
                Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                    assert!(
                        msg.contains("unexpected end of snapshot buffer"),
                        "unexpected truncated err for len={len}: {msg}"
                    );
                }
                Err(other) => panic!("expected Corrupt for len={len}, got {other:?}"),
                Ok(_) => panic!("expected Corrupt for len={len}, got Ok"),
            }
            assert_eq!(net2.unix().live_count(), 0);
        }
    }

    assert_eq!(&orig_data[..4], b"UXL1");
    let opt_off = 9 + 4 + b"corrupt-test".len() + 12 + 1 + 12;
    assert_eq!(orig_data.len(), opt_off + 54);

    let mut bad_magic = orig_data.clone();
    bad_magic[0] ^= 0xFF;
    let mut bad_type = orig_data.clone();
    bad_type[4] = 9;
    let mut zero_backlog = orig_data.clone();
    zero_backlog[5..9].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_backlog = orig_data.clone();
    huge_backlog[5..9].copy_from_slice(&99_999u32.to_le_bytes());
    let mut zero_name = Vec::new();
    zero_name.extend_from_slice(&orig_data[..9]);
    zero_name.extend_from_slice(&0u32.to_le_bytes());
    zero_name.extend_from_slice(&orig_data[9 + 4 + b"corrupt-test".len()..]);
    let mut oversized_name = Vec::new();
    oversized_name.extend_from_slice(&orig_data[..9]);
    oversized_name.extend_from_slice(&108u32.to_le_bytes());
    oversized_name.extend_from_slice(&[b'x'; 108]);
    oversized_name.extend_from_slice(&orig_data[9 + 4 + b"corrupt-test".len()..]);
    let mut bad_opt_flags = orig_data.clone();
    bad_opt_flags[opt_off..opt_off + 2].copy_from_slice(&(1u16 << 15).to_le_bytes());
    let mut bad_sndbuf = orig_data.clone();
    bad_sndbuf[opt_off + 2..opt_off + 6].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_sndbuf = orig_data.clone();
    huge_sndbuf[opt_off + 2..opt_off + 6]
        .copy_from_slice(&(rvisor_kernel_net::sockopt::MAX_SO_BUF + 1).to_le_bytes());
    let mut bad_rcvbuf = orig_data.clone();
    bad_rcvbuf[opt_off + 6..opt_off + 10].copy_from_slice(&0u32.to_le_bytes());
    let mut huge_rcvbuf = orig_data.clone();
    huge_rcvbuf[opt_off + 6..opt_off + 10]
        .copy_from_slice(&(rvisor_kernel_net::sockopt::MAX_SO_BUF + 1).to_le_bytes());
    let mut bad_rcvtimeo = orig_data.clone();
    bad_rcvtimeo[opt_off + 14..opt_off + 22].copy_from_slice(&(-1i64).to_le_bytes());
    let mut bad_sndtimeo = orig_data.clone();
    bad_sndtimeo[opt_off + 38..opt_off + 46].copy_from_slice(&1_000_000i64.to_le_bytes());
    let mut bad_rcvlowat = orig_data.clone();
    bad_rcvlowat[opt_off + 46..opt_off + 50].copy_from_slice(&0i32.to_le_bytes());
    let mut bad_last_error = orig_data.clone();
    bad_last_error[opt_off + 50..opt_off + 54].copy_from_slice(&(-1i32).to_le_bytes());
    let mut with_trailing = orig_data.clone();
    with_trailing.push(0);

    for (bad, expected) in [
        (bad_magic, "invalid snapshot magic header"),
        (
            bad_type,
            "invalid snapshot data: invalid listening Unix socket type",
        ),
        (
            zero_backlog,
            "invalid snapshot data: invalid listening Unix socket backlog",
        ),
        (
            huge_backlog,
            "invalid snapshot data: invalid listening Unix socket backlog",
        ),
        (
            zero_name,
            "invalid snapshot data: invalid listening Unix socket abstract name length",
        ),
        (
            oversized_name,
            "invalid snapshot data: invalid listening Unix socket abstract name length",
        ),
        (
            bad_opt_flags,
            "invalid snapshot data: unknown Unix socket option flag bits",
        ),
        (
            bad_sndbuf,
            "invalid snapshot data: invalid Unix socket SO_SNDBUF",
        ),
        (
            huge_sndbuf,
            "invalid snapshot data: invalid Unix socket SO_SNDBUF",
        ),
        (
            bad_rcvbuf,
            "invalid snapshot data: invalid Unix socket SO_RCVBUF",
        ),
        (
            huge_rcvbuf,
            "invalid snapshot data: invalid Unix socket SO_RCVBUF",
        ),
        (
            bad_rcvtimeo,
            "invalid snapshot data: invalid Unix socket SO_RCVTIMEO",
        ),
        (
            bad_sndtimeo,
            "invalid snapshot data: invalid Unix socket SO_SNDTIMEO",
        ),
        (
            bad_rcvlowat,
            "invalid snapshot data: invalid Unix socket SO_RCVLOWAT",
        ),
        (
            bad_last_error,
            "invalid snapshot data: invalid Unix socket SO_ERROR",
        ),
        (
            with_trailing,
            "invalid snapshot data: trailing bytes in listening Unix socket record",
        ),
    ] {
        let mut mutated = snap.clone();
        mutated.open_files[0].target = rvisor_kernel_fs::OpenFileTarget::Opaque {
            file_kind: rvisor_kernel_fs::FileKind::UNIX_SOCKET.raw(),
            data: bad,
        };
        let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&mutated.encode()).unwrap();
        let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(722);
        match decoded.restore(&vfs2, &thread2) {
            Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
                assert_eq!(msg, expected);
            }
            Err(other) => panic!("expected Corrupt({expected:?}), got {other:?}"),
            Ok(_) => panic!("expected Corrupt({expected:?}), got Ok"),
        }
        assert_eq!(net2.unix().live_count(), 0);
    }

    // Duplicate abstract name in two OFDs must fail restore, roll back the first socket,
    // and leave the abstract name free for a fresh bind.
    let mut dup_snap = snap.clone();
    dup_snap.open_files.push(dup_snap.open_files[0].clone());
    dup_snap.fd_tables[0]
        .entries
        .push(rvisor_kernel_fs::FdEntrySnapshot {
            fd: listener + 1,
            ofd_id: 1,
            fd_flags: 0,
        });
    let decoded = rvisor_kernel_fs::VfsSnapshot::decode(&dup_snap.encode()).unwrap();
    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(723);
    match decoded.restore(&vfs2, &thread2) {
        Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
            assert!(
                msg.contains("duplicate abstract Unix socket name in snapshot"),
                "unexpected dup err: {msg}"
            );
        }
        Err(other) => panic!("expected Corrupt for duplicate abstract name, got {other:?}"),
        Ok(_) => panic!("expected Corrupt for duplicate abstract name, got Ok"),
    }
    assert_eq!(net2.unix().live_count(), 0);
    let fds2 = FdTable::new(64);
    let fresh = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, &fds2, fresh, &addr).unwrap();
    vfs2.close_all_fds(&thread2, &fds2);
    assert_eq!(net2.unix().live_count(), 0);

    // Duplicate abstract name against an existing listener must fail restore while
    // leaving the existing listener holding the name and accepting connections.
    let decoded_valid = rvisor_kernel_fs::VfsSnapshot::decode(&snap.encode()).unwrap();
    let (_d3, vfs3, thread3, net3) = new_restored_net_sandbox(724);
    let fds3 = FdTable::new(64);
    let existing = net3
        .socket(&vfs3, &thread3, &fds3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.bind(&vfs3, &thread3, &fds3, existing, &addr).unwrap();
    net3.listen(&vfs3, &thread3, &fds3, existing, 4).unwrap();
    match decoded_valid.restore(&vfs3, &thread3) {
        Err(rvisor_kernel_fs::VfsSnapshotError::Corrupt(msg)) => {
            assert!(
                msg.contains("duplicate abstract Unix socket name in snapshot"),
                "unexpected pre-existing dup err: {msg}"
            );
        }
        Err(other) => panic!("expected Corrupt for pre-existing duplicate name, got {other:?}"),
        Ok(_) => panic!("expected Corrupt for pre-existing duplicate name, got Ok"),
    }
    assert_eq!(net3.unix().live_count(), 1);
    assert_eq!(net3.unix().snapshot().slots.len(), 2);
    // The unused slot allocated for the rejected duplicate restore must be returned
    // to the free list and reused by the next allocation (index 1, without growing slots).
    let reused = net3
        .unix()
        .socket(
            rvisor_kernel_net::unix::types::UnixSockType::Stream,
            PeerCredentials::default(),
        )
        .unwrap();
    assert_eq!(reused.index, 1);
    assert_eq!(net3.unix().snapshot().slots.len(), 2);
    let mut deferred = rvisor_kernel_net::abi::DeferredActions::new();
    net3.unix().close(reused, &mut deferred).unwrap();
    assert_eq!(net3.unix().live_count(), 1);
    assert_eq!(
        net3.getsockname(&vfs3, &thread3, &fds3, existing).unwrap(),
        addr
    );
    let client = net3
        .socket(&vfs3, &thread3, &fds3, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net3.connect(&vfs3, &thread3, &fds3, client, &addr).unwrap();
    let (_accepted, _) = net3.accept4(&vfs3, &thread3, &fds3, existing, 0).unwrap();
    vfs3.close_all_fds(&thread3, &fds3);
    assert_eq!(net3.unix().live_count(), 0);
    assert_eq!(held_lock_count(), 0);
}

#[test]
fn unix_snapshot_abort_open_releases_endpoint_and_name() {
    let sb = TestSandbox::new(728);
    let listener = sb
        .net
        .socket(
            &sb.vfs,
            &sb.thread,
            &sb.fds,
            AF_UNIX as i32,
            SOCK_SEQPACKET,
            0,
        )
        .unwrap();
    let addr = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"abort-open-test").unwrap());
    sb.net
        .bind(&sb.vfs, &sb.thread, &sb.fds, listener, &addr)
        .unwrap();
    sb.net
        .listen(&sb.vfs, &sb.thread, &sb.fds, listener, 4)
        .unwrap();

    let snap = rvisor_kernel_fs::VfsSnapshot::capture(
        &sb.vfs,
        &sb.thread,
        &[(1, sb.fs_ctx)],
        &[(1, &sb.fds)],
    )
    .unwrap();
    let payload = match &snap.open_files[0].target {
        rvisor_kernel_fs::OpenFileTarget::Opaque { data, .. } => data.clone(),
        other => panic!("expected Opaque target, got {other:?}"),
    };

    let (_d2, vfs2, thread2, net2) = new_restored_net_sandbox(729);
    let ops = vfs2
        .ops_registry()
        .get(rvisor_kernel_fs::FileKind::UNIX_SOCKET)
        .expect("UNIX_SOCKET FileOps registered");
    let (backend_id, backend_aux) = ops.snapshot_restore(&thread2, &payload).unwrap();
    assert_eq!(net2.unix().live_count(), 1);

    let fds2 = FdTable::new(64);
    let probe = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    assert_eq!(
        net2.bind(&vfs2, &thread2, &fds2, probe, &addr),
        Err(Errno::EADDRINUSE)
    );
    vfs2.close(&thread2, &fds2, probe).unwrap();
    assert_eq!(net2.unix().live_count(), 1);

    ops.abort_open(&thread2, backend_id, backend_aux);
    assert_eq!(net2.unix().live_count(), 0);
    let fresh = net2
        .socket(&vfs2, &thread2, &fds2, AF_UNIX as i32, SOCK_SEQPACKET, 0)
        .unwrap();
    net2.bind(&vfs2, &thread2, &fds2, fresh, &addr).unwrap();
    vfs2.close_all_fds(&thread2, &fds2);
    assert_eq!(net2.unix().live_count(), 0);
    assert_eq!(held_lock_count(), 0);
}
