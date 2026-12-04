use super::*;

#[test]
fn sock_type_and_accept4_flag_decoding() {
    let d = decode_sock_type(crate::abi::SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC).unwrap();
    assert_eq!(d.sock_type, crate::abi::SOCK_STREAM);
    assert!(d.nonblock);
    assert!(d.cloexec);

    let d2 = decode_sock_type(crate::abi::SOCK_DGRAM).unwrap();
    assert_eq!(d2.sock_type, crate::abi::SOCK_DGRAM);
    assert!(!d2.nonblock);
    assert!(!d2.cloexec);

    assert_eq!(
        decode_sock_type(crate::abi::SOCK_STREAM | 0x100),
        Err(Errno::EINVAL)
    );
    assert_eq!(
        decode_accept4_flags(SOCK_NONBLOCK | SOCK_CLOEXEC),
        Ok((true, true))
    );
    assert_eq!(decode_accept4_flags(0x40), Err(Errno::EINVAL));
}

#[test]
fn sockaddr_roundtrip_and_truncation() {
    let v4 = LinuxSockAddr::Inet(Ipv4Addr::new(10, 20, 30, 40), 8080);
    let (bytes, full_len) = encode_sockaddr(&v4, 128);
    assert_eq!(full_len, 16);
    assert_eq!(bytes.len(), 16);
    assert_eq!(&bytes[2..4], &8080u16.to_be_bytes());
    assert_eq!(decode_sockaddr(&bytes).unwrap(), v4);

    // Truncated output preserves full untruncated socklen_t!
    let (trunc, trunc_full) = encode_sockaddr(&v4, 6);
    assert_eq!(trunc.len(), 6);
    assert_eq!(trunc_full, 16);

    let v6 = LinuxSockAddr::Inet6(
        Ipv6Addr::new(0xfd00, 0x7276, 0, 0, 0, 0, 0, 1),
        443,
        0x12345,
        2,
    );
    let (b6, l6) = encode_sockaddr(&v6, 128);
    assert_eq!(l6, 28);
    assert_eq!(b6.len(), 28);
    assert_eq!(decode_sockaddr(&b6).unwrap(), v6);

    let un_unbound = LinuxSockAddr::Unix(UnixAddr::Unbound);
    let (bu, lu) = encode_sockaddr(&un_unbound, 128);
    assert_eq!(lu, 2);
    assert_eq!(decode_sockaddr(&bu).unwrap(), un_unbound);

    let un_path = LinuxSockAddr::Unix(UnixAddr::pathname(b"/var/run/test.sock").unwrap());
    let (bp, lp) = encode_sockaddr(&un_path, 128);
    assert_eq!(lp as usize, 2 + b"/var/run/test.sock".len() + 1);
    assert_eq!(*bp.last().unwrap(), 0);
    assert_eq!(decode_sockaddr(&bp).unwrap(), un_path);

    let un_abs = LinuxSockAddr::Unix(UnixAddr::abstract_name(b"my\0abs").unwrap());
    let (ba, la) = encode_sockaddr(&un_abs, 128);
    assert_eq!(la as usize, 3 + b"my\0abs".len());
    assert_eq!(ba[2], 0);
    assert_eq!(decode_sockaddr(&ba).unwrap(), un_abs);

    let nl = LinuxSockAddr::Netlink {
        pid: 4242,
        groups: 0x15,
    };
    let (bn, ln) = encode_sockaddr(&nl, 128);
    assert_eq!(ln, 12);
    assert_eq!(decode_sockaddr(&bn).unwrap(), nl);
}

#[test]
fn iovec_msghdr_and_cmsg_roundtrip() {
    let iov = LinuxIovec {
        iov_base: 0x0000_7fff_1234_5000,
        iov_len: 4096,
    };
    assert_eq!(LinuxIovec::decode(&iov.encode()).unwrap(), iov);

    let mh = LinuxMsgHdr {
        msg_name: 0x1000,
        msg_namelen: 16,
        msg_iov: 0x2000,
        msg_iovlen: 2,
        msg_control: 0x3000,
        msg_controllen: 64,
        msg_flags: 0x40,
    };
    let mh_bytes = mh.encode();
    assert_eq!(mh_bytes.len(), 56);
    assert_eq!(LinuxMsgHdr::decode(&mh_bytes).unwrap(), mh);

    let creds = PeerCredentials::new(123, 1000, 1000);
    let cmsgs = vec![
        LinuxCmsg::Rights(vec![3, 4, 7]),
        LinuxCmsg::Credentials(creds),
    ];
    // Rights(3 fds): hdr(16) + 12 = 28 -> aligned 32. Creds(12 B): hdr(16) + 12 = 28 -> aligned 32. Total = 64.
    let (encoded, truncated) = encode_cmsgs(&cmsgs, 128);
    assert!(!truncated);
    assert_eq!(encoded.len(), 64);
    assert_eq!(decode_cmsgs(&encoded).unwrap(), cmsgs);

    // Tight buffer truncates cleanly and reports truncated == true.
    let (short, was_trunc) = encode_cmsgs(&cmsgs, 24);
    assert!(was_trunc);
    assert_eq!(
        decode_cmsgs(&short).unwrap(),
        vec![LinuxCmsg::Rights(vec![3, 4])]
    );

    // Partial Credentials truncation (CMSG_HDR_LEN <= remaining < 28) matches Linux `put_cmsg`:
    // writes truncated cmsghdr with cmsg_len == remaining + partial payload and sets MSG_CTRUNC.
    let (partial_cred, cred_trunc) = encode_cmsgs(&[LinuxCmsg::Credentials(creds)], 20);
    assert!(cred_trunc);
    assert_eq!(partial_cred.len(), 20);
    let hdr = LinuxCmsgHdr::decode(&partial_cred).unwrap();
    assert_eq!(hdr.cmsg_len, 20);
    assert_eq!(hdr.cmsg_level, SOL_SOCKET);
    assert_eq!(hdr.cmsg_type, SCM_CREDENTIALS);
    assert_eq!(&partial_cred[16..20], &123i32.to_le_bytes());

    // Partial Raw truncation similarly writes truncated cmsghdr + prefix bytes.
    let raw_cmsg = LinuxCmsg::Raw {
        level: 41,
        cmsg_type: 50,
        data: vec![0xAA; 20],
    };
    let (partial_raw, raw_trunc) = encode_cmsgs(&[raw_cmsg], 24);
    assert!(raw_trunc);
    assert_eq!(partial_raw.len(), 24);
    let rhdr = LinuxCmsgHdr::decode(&partial_raw).unwrap();
    assert_eq!(rhdr.cmsg_len, 24);
    assert_eq!(rhdr.cmsg_level, 41);
    assert_eq!(rhdr.cmsg_type, 50);
    assert_eq!(&partial_raw[16..24], &[0xAA; 8]);
}
