#![forbid(unsafe_code)]

//! Focused regression tests for Phase 2 Step 8 Wave 5 `net-sockets` conformance fixes:
//! - Netlink dump `NLMSG_DONE` separate-datagram framing (`RecvmsgTrunc`)
//! - Netlink control messages `< NLMSG_MIN_TYPE` ignored (`ControlMessageIgnored`)
//! - Netlink `RTM_GETROUTE` single lookup (`RTM_F_CLONED`, host prefix, oversized dst,
//!   family mismatch, unsupported family)
//! - Netlink `RTM_GETRULE` dump (`RTM_NEWRULE` + `NLMSG_DONE`)
//! - Netlink `RTMGRP_LINK` multicast notification + `SO_RCVBUF` `ENOBUFS` overflow + `SO_PASSCRED`
//! - TCP `TCP_LINGER2` and sub-4-byte `getsockopt` truncation (`IntegerOptGetsockoptSmallBuffer`)

use std::net::{Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_UNSPEC, DeferredActions, IPPROTO_TCP, MsgFlags, SOCK_DGRAM, SOL_SOCKET,
    WaitToken, net_errno,
};
use rvisor_kernel_net::addr::{SandboxId, SandboxNetworkIdentity};
use rvisor_kernel_net::iface::{DEFAULT_ETH0_MTU, InterfaceTable};
use rvisor_kernel_net::netlink::wire::{
    FR_ACT_TO_TBL, IfInfoMsg, NETLINK_ROUTE, NLM_F_DUMP, NLM_F_MULTI, NLM_F_REQUEST, NLMSG_DONE,
    NLMSG_ERROR, NetlinkMsgBuilder, NlMsgErr, RTA_DST, RTM_F_CLONED, RTM_GETADDR, RTM_GETLINK,
    RTM_GETROUTE, RTM_GETRULE, RTM_NEWLINK, RTM_NEWROUTE, RTM_NEWRULE, RTM_SETLINK, RTMGRP_LINK,
    RtMsg, parse_netlink_messages, parse_rtattrs,
};
use rvisor_kernel_net::netlink::{NetlinkAddr, NetlinkPortTable, NetlinkSocket};
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{TCP_LINGER2, TCP_QUICKACK};
use rvisor_kernel_net::vfs_seam::NetlinkTable;

fn test_ifaces() -> InterfaceTable {
    let ident = SandboxNetworkIdentity::new_default(SandboxId::new(1, 42));
    InterfaceTable::new_sandbox_default(ident, DEFAULT_ETH0_MTU)
}

#[test]
fn netlink_dump_emits_separate_done_datagram_for_recvmsg_trunc() {
    let ifaces = test_ifaces();
    let mut ports = NetlinkPortTable::new();
    let mut sock = NetlinkSocket::new(SOCK_DGRAM, NETLINK_ROUTE, WaitToken(1)).unwrap();
    sock.bind(NetlinkAddr::default(), &mut ports).unwrap();

    let mut req = NetlinkMsgBuilder::new(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 7, 0);
    req.push_payload(&[AF_UNSPEC as u8]);
    let mut deferred = DeferredActions::new();
    sock.send(&req.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();

    // First recv with 0-len buffer + MSG_TRUNC returns the data datagram length.
    let mut empty = [];
    let first = sock.recv(&mut empty, MsgFlags::TRUNC).unwrap();
    assert!(first.flags.contains(MsgFlags::TRUNC));
    assert!(first.bytes > 20);

    // Second recv returns the separate NLMSG_DONE datagram (20 bytes).
    let second = sock.recv(&mut empty, MsgFlags::TRUNC).unwrap();
    assert!(second.flags.contains(MsgFlags::TRUNC));
    assert_eq!(second.bytes, 20);
    assert_ne!(first.bytes, second.bytes);

    // Queue is now empty.
    assert_eq!(sock.recv(&mut empty, MsgFlags::TRUNC), Err(Errno::EAGAIN));
}

#[test]
fn netlink_control_message_is_ignored_before_route_request() {
    let ifaces = test_ifaces();
    let mut ports = NetlinkPortTable::new();
    let mut sock = NetlinkSocket::new(SOCK_DGRAM, NETLINK_ROUTE, WaitToken(2)).unwrap();
    sock.bind(NetlinkAddr::default(), &mut ports).unwrap();

    let mut wire = NetlinkMsgBuilder::new(NLMSG_DONE, 0, 42, 0).finish();
    let mut getlink = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST | NLM_F_DUMP, 42, 0);
    getlink.push_payload(&IfInfoMsg::default().to_bytes());
    wire.extend_from_slice(&getlink.finish());

    let mut deferred = DeferredActions::new();
    sock.send(&wire, &mut ports, &ifaces, &mut deferred)
        .unwrap();

    let mut rx = vec![0u8; 4096];
    let first = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..first.bytes]).unwrap();
    assert!(!msgs.is_empty());
    assert!(msgs.iter().all(|m| m.header.nlmsg_type == RTM_NEWLINK));
}

#[test]
fn netlink_getroute_single_cloned_oversized_mismatch_and_unsupported() {
    let ifaces = test_ifaces();
    let mut ports = NetlinkPortTable::new();
    let mut sock = NetlinkSocket::new(SOCK_DGRAM, NETLINK_ROUTE, WaitToken(3)).unwrap();
    sock.bind(NetlinkAddr::default(), &mut ports).unwrap();
    let mut deferred = DeferredActions::new();
    let mut rx = vec![0u8; 4096];

    // 1. IPv4 loopback lookup -> RTM_NEWROUTE with dst_len=32, RTM_F_CLONED, dst=127.0.0.2.
    let mut req = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST, 1, 0);
    req.push_payload(
        &RtMsg {
            rtm_family: AF_INET as u8,
            rtm_dst_len: 32,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    req.push_attr(RTA_DST, &Ipv4Addr::new(127, 0, 0, 2).octets());
    sock.send(&req.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWROUTE);
    let rtm = RtMsg::from_bytes(msgs[0].payload).unwrap();
    assert_eq!(rtm.rtm_family, AF_INET as u8);
    assert_eq!(rtm.rtm_dst_len, 32);
    assert_eq!(rtm.rtm_flags & RTM_F_CLONED, RTM_F_CLONED);
    let attrs = parse_rtattrs(&msgs[0].payload[RtMsg::LEN..]).unwrap();
    let dst = attrs.iter().find(|a| a.rta_type == RTA_DST).unwrap();
    assert_eq!(dst.value, &[127, 0, 0, 2]);

    // 2. Oversized IPv6 destination (17 bytes) succeeds using first 16 bytes.
    let mut req_v6 = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST, 2, 0);
    req_v6.push_payload(
        &RtMsg {
            rtm_family: AF_INET6 as u8,
            rtm_dst_len: 128,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    let mut oversized = [0u8; 17];
    oversized[..16].copy_from_slice(&Ipv6Addr::LOCALHOST.octets());
    oversized[16] = 0xab;
    req_v6.push_attr(RTA_DST, &oversized);
    sock.send(&req_v6.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWROUTE);
    let rtm = RtMsg::from_bytes(msgs[0].payload).unwrap();
    assert_eq!(rtm.rtm_dst_len, 128);

    // 3. Family mismatch: AF_INET6 with 4-byte dst -> -EINVAL.
    let mut req_short = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST, 3, 0);
    req_short.push_payload(
        &RtMsg {
            rtm_family: AF_INET6 as u8,
            rtm_dst_len: 128,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    req_short.push_attr(RTA_DST, &Ipv4Addr::new(127, 0, 0, 2).octets());
    sock.send(&req_short.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, NLMSG_ERROR);
    assert_eq!(
        NlMsgErr::from_bytes(msgs[0].payload).unwrap().error,
        -Errno::EINVAL.raw()
    );

    // 4. Unsupported family AF_UNSPEC -> -EOPNOTSUPP.
    let mut req_unsup = NetlinkMsgBuilder::new(RTM_GETROUTE, NLM_F_REQUEST, 4, 0);
    req_unsup.push_payload(
        &RtMsg {
            rtm_family: AF_UNSPEC as u8,
            rtm_dst_len: 32,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    req_unsup.push_attr(RTA_DST, &Ipv4Addr::new(127, 0, 0, 2).octets());
    sock.send(&req_unsup.finish(), &mut ports, &ifaces, &mut deferred)
        .unwrap();
    let r = sock.recv(&mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, NLMSG_ERROR);
    assert_eq!(
        NlMsgErr::from_bytes(msgs[0].payload).unwrap().error,
        -net_errno::EOPNOTSUPP.raw()
    );
}

#[test]
fn netlink_getrule_dump_and_multicast_enobufs() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let sub_id = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        sub_id,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_LINK,
        },
    )
    .unwrap();
    // Set minimal SO_RCVBUF on subscriber so repeated RTM_SETLINK overflows it.
    tbl.setsockopt(
        sub_id,
        SOL_SOCKET,
        8, /* SO_RCVBUF */
        &512i32.to_ne_bytes(),
    )
    .unwrap();
    tbl.setsockopt(
        sub_id,
        SOL_SOCKET,
        16, /* SO_PASSCRED */
        &1i32.to_ne_bytes(),
    )
    .unwrap();
    assert!(tbl.passcred_enabled(sub_id));

    let ctrl_id = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(ctrl_id, NetlinkAddr::default()).unwrap();
    let mut deferred = DeferredActions::new();
    let mut rx = vec![0u8; 4096];

    // RTM_GETRULE dump emits RTM_NEWRULE + separate NLMSG_DONE.
    let mut rule_req = NetlinkMsgBuilder::new(RTM_GETRULE, NLM_F_REQUEST | NLM_F_DUMP, 99, 0);
    rule_req.push_payload(&RtMsg::default().to_bytes());
    tbl.send(ctrl_id, &rule_req.finish(), &ifaces, &mut deferred)
        .unwrap();
    let r = tbl.recv(ctrl_id, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert!(!msgs.is_empty());
    for m in &msgs {
        assert_eq!(m.header.nlmsg_type, RTM_NEWRULE);
        assert_eq!(m.header.nlmsg_flags & NLM_F_MULTI, NLM_F_MULTI);
        let hdr = RtMsg::from_bytes(m.payload).unwrap();
        assert_eq!(hdr.rtm_type, FR_ACT_TO_TBL);
    }
    let r_done = tbl.recv(ctrl_id, &mut rx, MsgFlags::EMPTY).unwrap();
    let done_msgs = parse_netlink_messages(&rx[..r_done.bytes]).unwrap();
    assert_eq!(done_msgs[0].header.nlmsg_type, NLMSG_DONE);

    // Flood RTM_SETLINK on lo (ifindex 1) until subscriber overflows with ENOBUFS.
    let mut setlink = NetlinkMsgBuilder::new(RTM_SETLINK, NLM_F_REQUEST, 100, 0);
    setlink.push_payload(
        &IfInfoMsg {
            ifi_index: 1,
            ..IfInfoMsg::default()
        }
        .to_bytes(),
    );
    let setlink_wire = setlink.finish();
    for _ in 0..128 {
        tbl.send(ctrl_id, &setlink_wire, &ifaces, &mut deferred)
            .unwrap();
    }
    assert_eq!(
        tbl.recv(sub_id, &mut rx, MsgFlags::EMPTY),
        Err(net_errno::ENOBUFS)
    );
}

#[test]
fn tcp_linger2_and_small_buffer_getsockopt_truncation() {
    let stack = NetStack::new_default(SandboxId::new(1, 55));
    let sock = stack.tcp_socket(AF_INET).unwrap();

    // Default TCP_LINGER2 is 60s.
    let mut buf4 = [0u8; 4];
    assert_eq!(
        stack
            .tcp_getsockopt(sock, IPPROTO_TCP, TCP_LINGER2, &mut buf4, 0)
            .unwrap(),
        4
    );
    assert_eq!(i32::from_ne_bytes(buf4), 60);

    // Negative -> -1, zero -> 60, above-max -> 60, valid -> exact.
    for &(input, expected) in &[(-1234i32, -1i32), (0, 60), (200, 60), (45, 45)] {
        stack
            .tcp_setsockopt(sock, IPPROTO_TCP, TCP_LINGER2, &input.to_ne_bytes(), 0)
            .unwrap();
        stack
            .tcp_getsockopt(sock, IPPROTO_TCP, TCP_LINGER2, &mut buf4, 0)
            .unwrap();
        assert_eq!(i32::from_ne_bytes(buf4), expected);
    }

    // Sub-4-byte getsockopt truncates cleanly for all integer IPPROTO_TCP options.
    let int_opts = [
        1, // TCP_NODELAY
        2, // TCP_MAXSEG
        3, // TCP_CORK
        4, // TCP_KEEPIDLE
        5, // TCP_KEEPINTVL
        6, // TCP_KEEPCNT
        7, // TCP_SYNCNT
        TCP_LINGER2,
        9,  // TCP_DEFER_ACCEPT
        10, // TCP_WINDOW_CLAMP
        TCP_QUICKACK,
        18, // TCP_USER_TIMEOUT
    ];
    for opt in int_opts {
        let mut full = [0u8; 4];
        assert_eq!(
            stack
                .tcp_getsockopt(sock, IPPROTO_TCP, opt, &mut full, 0)
                .unwrap(),
            4
        );
        let mut small = [0xcdu8; 4];
        assert_eq!(
            stack
                .tcp_getsockopt(sock, IPPROTO_TCP, opt, &mut small[..1], 0)
                .unwrap(),
            1
        );
        assert_eq!(small[0], full[0]);
        assert_eq!(small[1], 0xcd);
    }
}
