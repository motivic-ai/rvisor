use super::*;

fn first_nonces(g: &NonceGenerator, n: usize) -> std::collections::HashSet<[u8; AEAD_NONCE_LEN]> {
    (0..n).map(|_| g.next_prefix(0).nonce()).collect()
}

#[test]
fn switch_instances_under_one_key_never_reuse_a_nonce() {
    let a = first_nonces(&NonceGenerator::new(), 1000);
    let b = first_nonces(&NonceGenerator::new(), 1000);
    assert!(a.is_disjoint(&b));
}

#[test]
fn header_v2_only_round_trip_and_v1_rejection() {
    assert!(!is_supported_tunnel_version(0));
    assert!(!is_supported_tunnel_version(1));
    assert!(is_supported_tunnel_version(TUNNEL_PROTOCOL_VERSION));
    assert!(!is_supported_tunnel_version(3));

    let hdr = TunnelHeader::data(
        JobId::new(7, 42),
        999,
        PlacementEpoch(12),
        1,
        1,
        TunnelFlags::EGRESS_RETURN,
        128,
    );
    let raw = hdr.encode().unwrap();
    assert_eq!(raw.len(), 48);
    assert_eq!(TunnelHeader::decode(&raw).unwrap(), hdr);

    // v1 and other non-v2 versions must be rejected on both encode and decode.
    for bad_ver in [0u8, 1, 3] {
        let mut bad_hdr = hdr;
        bad_hdr.version = bad_ver;
        assert!(matches!(
            bad_hdr.encode(),
            Err(TunnelError::UnsupportedVersion(v)) if v == bad_ver
        ));
        let mut bad_raw = raw;
        bad_raw[4] = bad_ver;
        assert!(matches!(
            TunnelHeader::decode(&bad_raw),
            Err(TunnelError::UnsupportedVersion(v)) if v == bad_ver
        ));
    }
}

#[test]
fn inter_region_aead_round_trip_and_tamper_rejection() {
    let crypto = TunnelCrypto {
        inter_region_key: [0x42u8; 32],
        inter_region_key_id: 3,
        intra_region_key: Some([0x11u8; 32]),
    };
    let nonce_gen = NonceGenerator::new();
    let hdr = TunnelHeader::data(
        JobId::new(2, 55),
        100,
        PlacementEpoch(3),
        1,
        2,
        TunnelFlags::NONE,
        0,
    );
    let payload = b"secret cross-region inner ip packet";
    let wire = encode_tunnel_datagram(hdr, payload, &crypto, &nonce_gen).unwrap();
    assert_eq!(
        wire.len(),
        TunnelHeader::WIRE_LEN + AEAD_ENVELOPE_OVERHEAD + payload.len()
    );
    let (dec_hdr, dec_payload) = decode_tunnel_datagram(&wire, 2, &crypto).unwrap();
    assert!(dec_hdr.flags.contains(TunnelFlags::ENCRYPTED));
    assert_eq!(dec_hdr.network_id, 100);
    assert_eq!(dec_hdr.job_id, JobId::new(2, 55));
    assert_eq!(dec_payload, payload);

    // Tampering with AAD (network_id byte at offset 24) must fail authentication!
    let mut tampered_aad = wire.clone();
    tampered_aad[24] ^= 0x01;
    assert!(matches!(
        decode_tunnel_datagram(&tampered_aad, 2, &crypto),
        Err(TunnelError::AuthenticationFailed)
    ));

    // Tampering with AEAD envelope prefix (key_id/seq at offset 56) must fail authentication!
    let mut tampered_prefix = wire.clone();
    tampered_prefix[56] ^= 0x01;
    assert!(matches!(
        decode_tunnel_datagram(&tampered_prefix, 2, &crypto),
        Err(TunnelError::AuthenticationFailed)
    ));

    // Tampering with ciphertext must fail authentication!
    let mut tampered_ct = wire.clone();
    tampered_ct[TunnelHeader::WIRE_LEN + AeadEnvelopePrefix::WIRE_LEN] ^= 0x80;
    assert!(matches!(
        decode_tunnel_datagram(&tampered_ct, 2, &crypto),
        Err(TunnelError::AuthenticationFailed)
    ));
}

#[test]
fn intra_region_hmac_and_moved_and_unknown_sandbox_round_trip() {
    let crypto = TunnelCrypto {
        inter_region_key: [0x42u8; 32],
        inter_region_key_id: 0,
        intra_region_key: Some([0x11u8; 32]),
    };
    let nonce_gen = NonceGenerator::new();

    let moved = MovedPayload {
        new_worker_id: 42,
        new_epoch: PlacementEpoch(9),
        new_region_id: 2,
        new_worker_addr: "127.0.0.1:54321".parse().unwrap(),
    };
    let bytes = moved.encode();
    assert_eq!(bytes.len(), 40);
    assert_eq!(MovedPayload::decode(&bytes).unwrap(), moved);

    let moved_hdr = TunnelHeader::moved(JobId::new(3, 999), 50, PlacementEpoch(9), 1, 1);
    let wire = encode_tunnel_datagram(moved_hdr, &bytes, &crypto, &nonce_gen).unwrap();
    assert_eq!(
        wire.len(),
        TunnelHeader::WIRE_LEN + MovedPayload::WIRE_LEN + HMAC_TRAILER_LEN
    );
    let (dec_hdr, dec_body) = decode_tunnel_datagram(&wire, 1, &crypto).unwrap();
    assert_eq!(dec_hdr.msg_type, TunnelMessageType::Moved);
    assert!(dec_hdr.flags.contains(TunnelFlags::AUTHENTICATED));
    assert_eq!(MovedPayload::decode(&dec_body).unwrap(), moved);

    let unk =
        encode_unknown_sandbox_frame(JobId::new(3, 999), 50, PlacementEpoch(9), 1, 1).unwrap();
    let dec_unk = TunnelHeader::decode(&unk).unwrap();
    assert_eq!(dec_unk.msg_type, TunnelMessageType::UnknownSandbox);
    assert_eq!(dec_unk.payload_len, 0);
}

#[cfg(target_os = "linux")]
fn read_linux_sysctl_usize(path: &str) -> Option<usize> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[test]
fn udp_tunnel_transport_scales_socket_buffers_to_4mib_default() {
    let transport =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind UdpTunnelTransport");
    let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
    assert!(eff_recv > 0, "expected non-zero effective SO_RCVBUF");
    assert!(eff_send > 0, "expected non-zero effective SO_SNDBUF");

    #[cfg(target_os = "linux")]
    {
        const DEFAULT_212K: usize = 212 * 1024;
        if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
            let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(rmem_max);
            assert!(
                eff_recv >= expected_min,
                "expected effective SO_RCVBUF ({eff_recv}) >= min(4 MiB, rmem_max={rmem_max}) = {expected_min}"
            );
            if rmem_max > DEFAULT_212K {
                assert!(
                    eff_recv > DEFAULT_212K,
                    "expected effective SO_RCVBUF ({eff_recv}) to exceed default 212 KiB"
                );
            }
        }
        if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
            let expected_min = DEFAULT_UDP_SOCKET_BUF_BYTES.min(wmem_max);
            assert!(
                eff_send >= expected_min,
                "expected effective SO_SNDBUF ({eff_send}) >= min(4 MiB, wmem_max={wmem_max}) = {expected_min}"
            );
            if wmem_max > DEFAULT_212K {
                assert!(
                    eff_send > DEFAULT_212K,
                    "expected effective SO_SNDBUF ({eff_send}) to exceed default 212 KiB"
                );
            }
        }
    }
}

#[test]
fn udp_tunnel_transport_custom_and_clamped_buffer_sizes_never_fail() {
    let transport =
        UdpTunnelTransport::bind_with_buffer_sizes("127.0.0.1:0".parse().unwrap(), 0, 0)
            .expect("bind with OS default buffers")
            .with_socket_buffer_sizes(1024 * 1024, 512 * 1024);
    let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
    assert!(eff_recv > 0);
    assert!(eff_send > 0);

    #[cfg(target_os = "linux")]
    {
        if let Some(rmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/rmem_max") {
            assert!(eff_recv >= (1024 * 1024).min(rmem_max));
        }
        if let Some(wmem_max) = read_linux_sysctl_usize("/proc/sys/net/core/wmem_max") {
            assert!(eff_send >= (512 * 1024).min(wmem_max));
        }
    }

    // Requesting an oversized buffer must be best-effort and never fail bind.
    let huge = UdpTunnelTransport::bind_with_buffer_sizes(
        "127.0.0.1:0".parse().unwrap(),
        512 * 1024 * 1024,
        512 * 1024 * 1024,
    )
    .expect("oversized SO_RCVBUF/SO_SNDBUF request must degrade gracefully");
    let (huge_recv, huge_send) = huge.effective_socket_buffer_sizes();
    assert!(huge_recv > 0);
    assert!(huge_send > 0);
}

#[cfg(target_os = "linux")]
fn fd_is_nonblocking(fd: BorrowedFd<'_>) -> bool {
    // O_NONBLOCK is 0o4000 on Linux x86_64 and aarch64 (asm-generic/fcntl.h).
    const O_NONBLOCK: u64 = 0o4000;
    let path = format!("/proc/self/fdinfo/{}", fd.as_raw_fd());
    let contents = std::fs::read_to_string(&path).expect("read /proc/self/fdinfo");
    let raw = contents
        .lines()
        .find_map(|line| line.strip_prefix("flags:"))
        .expect("flags line in /proc/self/fdinfo")
        .trim();
    let flags = u64::from_str_radix(raw, 8).expect("octal flags in /proc/self/fdinfo");
    (flags & O_NONBLOCK) != 0
}

fn assert_fd_nonblocking(fd: BorrowedFd<'_>, expected: bool, msg: &str) {
    #[cfg(target_os = "linux")]
    assert_eq!(fd_is_nonblocking(fd), expected, "{msg}");
    #[cfg(not(target_os = "linux"))]
    let _ = (fd, expected, msg);
}

#[test]
fn udp_tunnel_transport_from_socket_and_handover_socket() {
    let raw = UdpSocket::bind("127.0.0.1:0").expect("bind raw UdpSocket");
    let expected_addr = raw.local_addr().unwrap();
    let (before_recv, before_send) = configure_udp_socket_buffers(&raw, 64 * 1024, 96 * 1024);
    assert_fd_nonblocking(raw.as_fd(), false, "fresh UdpSocket must start blocking");
    let transport = UdpTunnelTransport::from_socket(raw).expect("from_socket");
    assert_eq!(transport.local_addr(), expected_addr);
    let fd = transport.handover_socket().expect("handover_socket");
    assert_fd_nonblocking(fd, true, "from_socket must set O_NONBLOCK");
    let (eff_recv, eff_send) = transport.effective_socket_buffer_sizes();
    assert!(eff_recv > 0);
    assert!(eff_send > 0);
    assert_eq!((eff_recv, eff_send), (before_recv, before_send));
    assert_eq!(SockRef::from(&fd).recv_buffer_size().unwrap(), before_recv);
    assert_eq!(SockRef::from(&fd).send_buffer_size().unwrap(), before_send);
    let mut buf = [0u8; 64];
    assert!(transport.try_recv_from(&mut buf).unwrap().is_none());
}

#[test]
fn udp_tunnel_transport_from_socket_rejects_invalid_descriptors_without_mutating() {
    // 1. Bound TCP listener (SOCK_STREAM, not SOCK_DGRAM).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TcpListener");
    assert_fd_nonblocking(listener.as_fd(), false, "TcpListener must start blocking");
    let tcp_dup = listener
        .as_fd()
        .try_clone_to_owned()
        .expect("dup TcpListener fd");
    let err = UdpTunnelTransport::from_socket(UdpSocket::from(tcp_dup))
        .err()
        .expect("from_socket must reject SOCK_STREAM");
    assert!(
        matches!(err, TunnelError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput),
        "expected InvalidInput for TCP listener, got {err:?}"
    );
    assert_fd_nonblocking(
        listener.as_fd(),
        false,
        "rejected TcpListener must keep its blocking flag",
    );

    // 2. Unbound UDP socket (SOCK_DGRAM, local port 0).
    let unbound = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .expect("create unbound UDP socket");
    assert_fd_nonblocking(
        unbound.as_fd(),
        false,
        "unbound UDP socket must start blocking",
    );
    let unbound_dup = unbound
        .as_fd()
        .try_clone_to_owned()
        .expect("dup unbound UDP fd");
    let err = UdpTunnelTransport::from_socket(UdpSocket::from(unbound_dup))
        .err()
        .expect("from_socket must reject unbound UDP socket");
    assert!(
        matches!(err, TunnelError::Io(ref e) if e.kind() == io::ErrorKind::InvalidInput),
        "expected InvalidInput for unbound UDP socket, got {err:?}"
    );
    assert_fd_nonblocking(
        unbound.as_fd(),
        false,
        "rejected unbound UDP socket must keep its blocking flag",
    );

    // 3. Non-socket descriptor (pipe reader).
    let (pipe_reader, _pipe_writer) = std::io::pipe().expect("create pipe");
    assert_fd_nonblocking(
        pipe_reader.as_fd(),
        false,
        "pipe reader must start blocking",
    );
    let pipe_dup = pipe_reader
        .as_fd()
        .try_clone_to_owned()
        .expect("dup pipe reader fd");
    let err = UdpTunnelTransport::from_socket(UdpSocket::from(pipe_dup))
        .err()
        .expect("from_socket must reject non-socket pipe fd");
    assert!(
        matches!(err, TunnelError::Io(_)),
        "expected Io error for pipe fd, got {err:?}"
    );
    assert_fd_nonblocking(
        pipe_reader.as_fd(),
        false,
        "rejected pipe fd must keep its blocking flag",
    );
}

#[test]
fn replay_window_rejects_duplicates_and_accepts_out_of_order_in_window() {
    let mut w = ReplayWindow::new();
    assert!(w.check(10));
    assert!(w.accept(10));
    assert!(!w.check(10));
    assert!(!w.accept(10));

    // Out-of-order within 128-packet window is accepted once.
    assert!(w.check(5));
    assert!(w.accept(5));
    assert!(!w.check(5));
    assert!(!w.accept(5));

    // Advancing by 200 expires seq 10 and seq 72 (210 - 72 = 138 >= 128), keeps 83 (210 - 83 = 127).
    assert!(w.accept(210));
    assert!(!w.check(10));
    assert!(!w.check(82));
    assert!(w.check(83));
    assert!(w.accept(83));
    assert!(!w.check(83));
}

#[test]
fn tunnel_replay_table_bounds_senders_and_allows_unsequenced_zero() {
    let mut table = TunnelReplayTable::new();
    let k0 = TunnelReplayKey {
        src_region_id: 2,
        key_id: 0,
        nonce_salt: 1,
    };
    // Unsequenced seq == 0 is allowed without polluting state.
    assert!(table.check(k0, 0));
    assert!(table.accept(k0, 0));
    assert!(table.check(k0, 0));
    assert!(table.is_empty());

    // Fill beyond MAX_TUNNEL_REPLAY_SENDERS and verify table remains bounded.
    for salt in 0..(MAX_TUNNEL_REPLAY_SENDERS as u32 + 32) {
        let key = TunnelReplayKey {
            src_region_id: 2,
            key_id: 0,
            nonce_salt: salt,
        };
        assert!(table.accept(key, 1));
        assert!(table.len() <= MAX_TUNNEL_REPLAY_SENDERS);
    }
    assert_eq!(table.len(), MAX_TUNNEL_REPLAY_SENDERS);
}
