use super::*;
use crate::addr::{JobId, SandboxNetworkIdentity};
use crate::netlink::wire::{NLM_F_DUMP, NLM_F_REQUEST, RTM_GETLINK};

#[test]
fn repeated_unread_rtm_getlink_responses_are_bounded_by_rcvbuf() {
    let mut ports = NetlinkPortTable::new();
    let ifaces = InterfaceTable::new_sandbox_default(
        SandboxNetworkIdentity::new_default(JobId::new(1, 1)),
        1500,
    );
    let mut deferred = DeferredActions::new();
    let mut sock = NetlinkSocket::new(SOCK_RAW, NETLINK_ROUTE, WaitToken(1)).unwrap();

    // Build a valid RTM_GETLINK dump request (header + 16-byte ifinfomsg).
    let mut req = vec![0u8; NlMsgHeader::LEN + 16];
    let hdr = NlMsgHeader {
        nlmsg_len: req.len() as u32,
        nlmsg_type: RTM_GETLINK,
        nlmsg_flags: NLM_F_REQUEST | NLM_F_DUMP,
        nlmsg_seq: 1,
        nlmsg_pid: 0,
    };
    req[..NlMsgHeader::LEN].copy_from_slice(&hdr.to_bytes());

    // First legitimate single RTM_GETLINK dump succeeds and can be read without ENOBUFS.
    sock.send(&req, &mut ports, &ifaces, &mut deferred).unwrap();
    assert!(!sock.enobufs_pending);
    let mut buf = [0u8; 4096];
    while sock.recv(&mut buf, MsgFlags::EMPTY).is_ok() {}

    // Repeated unread RTM_GETLINK requests must stay bounded by SO_RCVBUF and set ENOBUFS.
    let rcvbuf_limit = sock.options.rcvbuf as usize;
    for _ in 0..2000 {
        sock.send(&req, &mut ports, &ifaces, &mut deferred).unwrap();
    }
    assert!(
        sock.recv_bytes <= rcvbuf_limit,
        "recv_bytes {} exceeded SO_RCVBUF {}",
        sock.recv_bytes,
        rcvbuf_limit
    );
    assert!(sock.recv_queue.len() <= MAX_NETLINK_RECV_MSGS);
    assert!(sock.enobufs_pending);
    assert_eq!(
        sock.recv(&mut buf, MsgFlags::EMPTY).unwrap_err(),
        Errno::ENOBUFS
    );
}
