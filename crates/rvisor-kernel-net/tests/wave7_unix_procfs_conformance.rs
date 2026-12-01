#![forbid(unsafe_code)]

//! Phase 3 Wave 7a conformance regression tests for `AF_UNIX` (`src/unix/`)
//! and `/proc/net` (`src/procfs.rs`).

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{
    DeferredActions, FdHandle, MsgFlags, PeerCredentials, Readiness, SOL_SOCKET, net_errno,
};
use rvisor_kernel_net::procfs::format_proc_net_tcp;
use rvisor_kernel_net::unix::UnixTable;
use rvisor_kernel_net::unix::types::{RecvControlLimit, SendControl, UnixAddr, UnixSockType};

const SO_ERROR: i32 = 4;

fn test_creds() -> PeerCredentials {
    PeerCredentials {
        pid: 100,
        uid: 1000,
        gid: 1000,
    }
}

#[test]
fn unix_stream_bound_sender_addr_coalesced_and_peer_close() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    // Case 1: sender sends while unbound, then binds, then sends again (coalesced).
    let srv = table.socket(UnixSockType::Stream, creds).unwrap();
    let srv_addr = UnixAddr::pathname(b"/tmp/wave7-coalesce-srv.sock").unwrap();
    table.bind(srv, srv_addr.clone()).unwrap();
    table.listen(srv, 4, creds).unwrap();

    let cli = table.socket(UnixSockType::Stream, creds).unwrap();
    table.connect(cli, &srv_addr, creds, &mut deferred).unwrap();
    let (acc, acc_peer) = table.accept(srv, &mut deferred).unwrap();
    assert!(acc_peer.is_unbound());

    table
        .send(cli, b"hello ", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    let cli_addr = UnixAddr::pathname(b"/tmp/wave7-coalesce-cli.sock").unwrap();
    table.bind(cli, cli_addr.clone()).unwrap();
    table
        .send(cli, b"world", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();

    let mut buf = [0u8; 32];
    let out = table
        .recv(acc, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..out.bytes], b"hello world");
    assert_eq!(out.src_addr, cli_addr);

    // Case 2: sender sends while unbound, binds, and closes before receiver reads.
    let cli2 = table.socket(UnixSockType::Stream, creds).unwrap();
    table
        .connect(cli2, &srv_addr, creds, &mut deferred)
        .unwrap();
    let (acc2, _) = table.accept(srv, &mut deferred).unwrap();
    table
        .send(cli2, b"after-close", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();
    let cli2_addr = UnixAddr::abstract_name(b"wave7-cli2-bound").unwrap();
    table.bind(cli2, cli2_addr.clone()).unwrap();
    table.close(cli2, &mut deferred).unwrap();

    let out2 = table
        .recv(acc2, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..out2.bytes], b"after-close");
    assert_eq!(out2.src_addr, cli2_addr);

    table.close(cli, &mut deferred).unwrap();
    table.close(acc, &mut deferred).unwrap();
    table.close(acc2, &mut deferred).unwrap();
    table.close(srv, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_connect_and_dgram_send_wrong_type_abstract_vs_pathname() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    // Abstract SOCK_STREAM listener vs SOCK_SEQPACKET & SOCK_DGRAM clients -> ECONNREFUSED.
    let abs_stream = table.socket(UnixSockType::Stream, creds).unwrap();
    let abs_addr = UnixAddr::abstract_name(b"wave7-wrong-type-abs").unwrap();
    table.bind(abs_stream, abs_addr.clone()).unwrap();

    let seq_cli = table.socket(UnixSockType::SeqPacket, creds).unwrap();
    assert_eq!(
        table.connect(seq_cli, &abs_addr, creds, &mut deferred),
        Err(net_errno::ECONNREFUSED)
    );

    let dgram_cli = table.socket(UnixSockType::Dgram, creds).unwrap();
    assert_eq!(
        table.connect(dgram_cli, &abs_addr, creds, &mut deferred),
        Err(net_errno::ECONNREFUSED)
    );
    assert_eq!(
        table.sendmsg(
            dgram_cli,
            b"ping",
            Some(&abs_addr),
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        ),
        Err(net_errno::ECONNREFUSED)
    );

    // Pathname SOCK_STREAM vs SOCK_SEQPACKET & SOCK_DGRAM -> EPROTOTYPE.
    let path_stream = table.socket(UnixSockType::Stream, creds).unwrap();
    let path_addr = UnixAddr::pathname(b"/tmp/wave7-wrong-type-path.sock").unwrap();
    table.bind(path_stream, path_addr.clone()).unwrap();

    assert_eq!(
        table.connect(seq_cli, &path_addr, creds, &mut deferred),
        Err(net_errno::EPROTOTYPE)
    );
    assert_eq!(
        table.connect(dgram_cli, &path_addr, creds, &mut deferred),
        Err(net_errno::EPROTOTYPE)
    );
    assert_eq!(
        table.sendmsg(
            dgram_cli,
            b"ping",
            Some(&path_addr),
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        ),
        Err(net_errno::EPROTOTYPE)
    );

    for id in [abs_stream, path_stream, seq_cli, dgram_cli] {
        table.close(id, &mut deferred).unwrap();
    }
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_stream_listener_close_resets_unaccepted_clients() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    let srv = table.socket(UnixSockType::Stream, creds).unwrap();
    let addr = UnixAddr::abstract_name(b"wave7-listener-close").unwrap();
    table.bind(srv, addr.clone()).unwrap();
    table.listen(srv, 8, creds).unwrap();

    // Two pending unaccepted clients.
    let c1 = table.socket(UnixSockType::Stream, creds).unwrap();
    let c2 = table.socket(UnixSockType::Stream, creds).unwrap();
    table.connect(c1, &addr, creds, &mut deferred).unwrap();
    table.connect(c2, &addr, creds, &mut deferred).unwrap();

    // Close listener without accepting either connection.
    deferred.clear();
    table.close(srv, &mut deferred).unwrap();

    // Both clients observe ERR + HUP + IN readiness.
    for c in [c1, c2] {
        let ready = table.poll_readiness(c).unwrap();
        assert!(ready.contains(Readiness::ERR), "expected ERR in {ready:?}");
        assert!(ready.contains(Readiness::HUP), "expected HUP in {ready:?}");
        assert!(ready.contains(Readiness::IN), "expected IN in {ready:?}");
    }

    // c1 reads first -> ECONNRESET, which also clears SO_ERROR.
    let mut buf = [0u8; 16];
    assert_eq!(
        table.recv(c1, &mut buf, MsgFlags::EMPTY, &mut deferred),
        Err(net_errno::ECONNRESET)
    );
    let mut err_buf = [0u8; 4];
    let n = table
        .getsockopt(c1, SOL_SOCKET, SO_ERROR, &mut err_buf)
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(err_buf), 0);
    // Subsequent recv returns EOF (0).
    let eof = table
        .recv(c1, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(eof.bytes, 0);

    // c2 checks SO_ERROR first -> ECONNRESET, which clears peer_reset.
    let n = table
        .getsockopt(c2, SOL_SOCKET, SO_ERROR, &mut err_buf)
        .unwrap();
    assert_eq!(n, 4);
    assert_eq!(i32::from_ne_bytes(err_buf), net_errno::ECONNRESET.0);
    let eof2 = table
        .recv(c2, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(eof2.bytes, 0);

    table.close(c1, &mut deferred).unwrap();
    table.close(c2, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_autobind_assigns_5_hex_abstract_name_and_skips_in_use() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    let s1 = table.socket(UnixSockType::Stream, creds).unwrap();
    table.bind(s1, UnixAddr::Unbound).unwrap();
    let a1 = table.getsockname(s1).unwrap();
    let name1 = match &a1 {
        UnixAddr::Abstract(n) => n.clone(),
        other => panic!("expected abstract autobind address, got {other:?}"),
    };
    assert_eq!(name1.len(), 5);
    assert!(
        name1
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)),
        "expected 5 lowercase hex digits, got {:?}",
        String::from_utf8_lossy(&name1)
    );

    // Binding another socket to the autobound name must fail with EADDRINUSE.
    let s2 = table.socket(UnixSockType::Stream, creds).unwrap();
    assert_eq!(table.bind(s2, a1.clone()), Err(net_errno::EADDRINUSE));

    // Re-autobinding an already-bound socket is a no-op and preserves its address.
    table.bind(s1, UnixAddr::Unbound).unwrap();
    assert_eq!(table.getsockname(s1).unwrap(), a1);

    // Autobinding s2 allocates a distinct 5-hex-digit abstract name.
    table.bind(s2, UnixAddr::Unbound).unwrap();
    let a2 = table.getsockname(s2).unwrap();
    assert_ne!(a1, a2);
    assert!(matches!(a2, UnixAddr::Abstract(ref n) if n.len() == 5));

    // Connect works against the autobound listener.
    table.listen(s1, 4, creds).unwrap();
    let cli = table.socket(UnixSockType::Stream, creds).unwrap();
    table.connect(cli, &a1, creds, &mut deferred).unwrap();
    let (acc, _) = table.accept(s1, &mut deferred).unwrap();

    for id in [s1, s2, cli, acc] {
        table.close(id, &mut deferred).unwrap();
    }
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_dgram_accept_returns_eopnotsupp() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    let dg = table.socket(UnixSockType::Dgram, creds).unwrap();
    assert_eq!(table.accept(dg, &mut deferred), Err(net_errno::EOPNOTSUPP));

    let st = table.socket(UnixSockType::Stream, creds).unwrap();
    assert_eq!(table.accept(st, &mut deferred), Err(Errno::EINVAL));

    table.close(dg, &mut deferred).unwrap();
    table.close(st, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_seqpacket_unconnected_sendto_returns_enotconn() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    let srv = table.socket(UnixSockType::SeqPacket, creds).unwrap();
    let addr = UnixAddr::abstract_name(b"wave7-seqpacket-srv").unwrap();
    table.bind(srv, addr.clone()).unwrap();
    table.listen(srv, 4, creds).unwrap();

    let cli = table.socket(UnixSockType::SeqPacket, creds).unwrap();
    assert_eq!(
        table.sendmsg(
            cli,
            b"hello",
            Some(&addr),
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        ),
        Err(net_errno::ENOTCONN)
    );
    assert_eq!(
        table.sendmsg(
            cli,
            b"hello",
            None,
            SendControl::default(),
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        ),
        Err(net_errno::ENOTCONN)
    );

    table.close(cli, &mut deferred).unwrap();
    table.close(srv, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn unix_stream_zero_length_scm_rights_discarded_and_no_coalesce_after_fd() {
    let table = UnixTable::new();
    let creds = test_creds();
    let mut deferred = DeferredActions::new();

    let (a, b) = table.socketpair(UnixSockType::Stream, creds).unwrap();
    let passed_unix = table.socket(UnixSockType::Dgram, creds).unwrap();
    let foreign_fd = FdHandle::foreign(77, 3);

    // 1) Zero-length SOCK_STREAM send with SCM_RIGHTS discards FDs and enqueues nothing.
    let n0 = table
        .sendmsg(
            a,
            b"",
            None,
            SendControl {
                rights: vec![FdHandle::unix(passed_unix), foreign_fd],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    assert_eq!(n0, 0);
    assert_eq!(table.ref_counts(passed_unix).unwrap().inflight_refs, 0);
    assert_eq!(deferred.released_fds, vec![foreign_fd]);
    deferred.clear();

    // Subsequent plain send is read immediately without seeing a 0-byte message first.
    table
        .send(
            a,
            b"0123456789abcdefghij",
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    let mut buf = [0u8; 32];
    let r = table
        .recv(b, &mut buf, MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r.bytes], b"0123456789abcdefghij");
    assert!(r.rights.is_empty());

    // 2) Reads are NOT coalesced after an FD-bearing chunk (both peek and consume).
    table
        .sendmsg(
            a,
            b"0123456789",
            None,
            SendControl {
                rights: vec![FdHandle::unix(passed_unix)],
                creds: None,
            },
            MsgFlags::EMPTY,
            creds,
            &mut deferred,
        )
        .unwrap();
    table
        .send(a, b"abcdefghij", MsgFlags::EMPTY, creds, &mut deferred)
        .unwrap();

    let peek = table
        .recvmsg(
            b,
            &mut buf[..20],
            MsgFlags::PEEK,
            RecvControlLimit::default(),
            &mut deferred,
        )
        .unwrap();
    assert_eq!(&buf[..peek.bytes], b"0123456789");
    assert_eq!(peek.rights, vec![FdHandle::unix(passed_unix)]);
    // Close the extra fd_ref created by MSG_PEEK.
    table.close(passed_unix, &mut deferred).unwrap();

    let r1 = table
        .recvmsg(
            b,
            &mut buf[..20],
            MsgFlags::EMPTY,
            RecvControlLimit::default(),
            &mut deferred,
        )
        .unwrap();
    assert_eq!(&buf[..r1.bytes], b"0123456789");
    assert_eq!(r1.rights, vec![FdHandle::unix(passed_unix)]);

    let r2 = table
        .recv(b, &mut buf[..20], MsgFlags::EMPTY, &mut deferred)
        .unwrap();
    assert_eq!(&buf[..r2.bytes], b"abcdefghij");
    assert!(r2.rights.is_empty());

    // Close both refs to passed_unix and the pair.
    assert!(!table.close(passed_unix, &mut deferred).unwrap());
    assert!(table.close(passed_unix, &mut deferred).unwrap());
    table.close(a, &mut deferred).unwrap();
    table.close(b, &mut deferred).unwrap();
    assert_eq!(table.live_count(), 0);
}

#[test]
fn proc_net_tcp_header_matches_linux_exact_padding() {
    let expected = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode                                                     \n";
    assert_eq!(expected.len(), 150);
    assert_eq!(format_proc_net_tcp(&[]), expected);
}
