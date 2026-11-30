#![forbid(unsafe_code)]

//! Focused regression tests for Phase 3 Wave 6 `NETLINK_ROUTE` conformance fixes:
//! - `LookupAllAddrOrder` (IPv4 addresses before IPv6 addresses on `RTM_GETADDR` dump)
//! - `RTM_NEWADDR` / `RTM_DELADDR` CRUD (`NLM_F_REPLACE`, `NLM_F_EXCL` -> `EEXIST`,
//!   second delete -> `EADDRNOTAVAIL`)
//! - `AddressMulticastGroup` and `AddressPrefixRouteMulticastGroup` (IPv4 & IPv6)
//! - `RTM_NEWROUTE` / `RTM_DELROUTE` CRUD, validation, gateway checks, and multicast notifications
//! - `RTM_NEWRULE` / `RTM_DELRULE` / `RTM_GETRULE` CRUD (IPv4 & IPv6)
//! - `RTM_SETLINK` state mutation and `LinkMulticastGroupNoop` suppression

use std::net::{Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_net::abi::{
    AF_INET, AF_INET6, AF_UNSPEC, DeferredActions, MsgFlags, SOCK_DGRAM, net_errno,
};
use rvisor_kernel_net::addr::{SandboxId, SandboxNetworkIdentity};
use rvisor_kernel_net::iface::{DEFAULT_ETH0_MTU, InterfaceTable, LO_IFINDEX, RT_TABLE_MAIN};
use rvisor_kernel_net::netlink::NetlinkAddr;
use rvisor_kernel_net::netlink::wire::{
    FR_ACT_TO_TBL, FRA_DST, FRA_PRIORITY, IFA_ADDRESS, IFA_LOCAL, IFLA_IFNAME, IFLA_MTU, IfAddrMsg,
    IfInfoMsg, NETLINK_ROUTE, NLM_F_ACK, NLM_F_CREATE, NLM_F_DUMP, NLM_F_EXCL, NLM_F_REPLACE,
    NLM_F_REQUEST, NLMSG_ERROR, NetlinkMsgBuilder, NlMsgErr, RTA_DST, RTA_GATEWAY, RTA_OIF,
    RTA_PRIORITY, RTM_DELADDR, RTM_DELROUTE, RTM_DELRULE, RTM_GETADDR, RTM_GETLINK, RTM_GETRULE,
    RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE, RTM_NEWRULE, RTM_SETLINK, RTMGRP_IPV4_IFADDR,
    RTMGRP_IPV4_ROUTE, RTMGRP_IPV6_IFADDR, RTMGRP_IPV6_ROUTE, RTMGRP_LINK, RTN_BLACKHOLE, RTN_MAX,
    RTN_UNICAST, RTN_UNREACHABLE, RTN_UNSPEC, RTNH_F_ONLINK, RtMsg, parse_netlink_messages,
    parse_rtattrs,
};
use rvisor_kernel_net::vfs_seam::{NetlinkSocketId, NetlinkTable};

fn test_ifaces() -> InterfaceTable {
    let ident = SandboxNetworkIdentity::new_default(SandboxId::new(1, 77));
    InterfaceTable::new_sandbox_default(ident, DEFAULT_ETH0_MTU)
}

fn recv_error_code(tbl: &mut NetlinkTable, id: NetlinkSocketId) -> i32 {
    let mut rx = vec![0u8; 4096];
    let r = tbl.recv(id, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, NLMSG_ERROR);
    NlMsgErr::from_bytes(msgs[0].payload).unwrap().error
}

fn build_addr_req(
    msg_type: u16,
    flags: u16,
    seq: u32,
    family: u8,
    prefix_len: u8,
    ifindex: u32,
    addr_bytes: &[u8],
) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(msg_type, flags, seq, 0);
    b.push_payload(
        &IfAddrMsg {
            ifa_family: family,
            ifa_prefixlen: prefix_len,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: ifindex,
        }
        .to_bytes(),
    );
    b.push_attr(IFA_LOCAL, addr_bytes);
    b.finish()
}

#[allow(clippy::too_many_arguments)]
fn build_route_req(
    msg_type: u16,
    flags: u16,
    seq: u32,
    family: u8,
    dst_len: u8,
    route_type: u8,
    rtm_flags: u32,
    oif: Option<u32>,
    dst: Option<&[u8]>,
    gw: Option<&[u8]>,
    priority: Option<u32>,
) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(msg_type, flags, seq, 0);
    b.push_payload(
        &RtMsg {
            rtm_family: family,
            rtm_dst_len: dst_len,
            rtm_table: RT_TABLE_MAIN as u8,
            rtm_type: route_type,
            rtm_flags,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    if let Some(idx) = oif {
        b.push_attr_u32(RTA_OIF, idx);
    }
    if let Some(p) = priority {
        b.push_attr_u32(RTA_PRIORITY, p);
    }
    if let Some(d) = dst {
        b.push_attr(RTA_DST, d);
    }
    if let Some(g) = gw {
        b.push_attr(RTA_GATEWAY, g);
    }
    b.finish()
}

#[test]
fn lookup_all_addr_order_is_ipv4_then_ipv6() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let id = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(id, NetlinkAddr::default()).unwrap();

    let mut req = NetlinkMsgBuilder::new(RTM_GETADDR, NLM_F_REQUEST | NLM_F_DUMP, 1, 0);
    req.push_payload(&[AF_UNSPEC as u8]);
    let mut deferred = DeferredActions::new();
    tbl.send(id, &req.finish(), &ifaces, &mut deferred).unwrap();

    let mut rx = vec![0u8; 4096];
    let r = tbl.recv(id, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    let families: Vec<u8> = msgs
        .iter()
        .filter(|m| m.header.nlmsg_type == RTM_NEWADDR)
        .map(|m| IfAddrMsg::from_bytes(m.payload).unwrap().ifa_family)
        .collect();

    assert_eq!(families.len(), 4);
    assert!(
        families.windows(2).all(|w| w[0] <= w[1]),
        "expected IPv4 before IPv6, got {families:?}"
    );
    assert_eq!(
        families,
        vec![AF_INET as u8, AF_INET as u8, AF_INET6 as u8, AF_INET6 as u8]
    );
}

#[test]
fn add_replace_excl_and_remove_addr_with_multicast_and_prefix_route() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    let ctrl_addr = tbl.bind(ctrl, NetlinkAddr::default()).unwrap();

    let v4_addr_sub = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        v4_addr_sub,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_IPV4_IFADDR,
        },
    )
    .unwrap();
    let v4_route_sub = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        v4_route_sub,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_IPV4_ROUTE,
        },
    )
    .unwrap();
    let v6_sub = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        v6_sub,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_IPV6_IFADDR | RTMGRP_IPV6_ROUTE,
        },
    )
    .unwrap();

    let mut deferred = DeferredActions::new();
    let ip = Ipv4Addr::new(10, 0, 1, 1).octets();

    // 1. Create succeeds and notifies RTMGRP_IPV4_IFADDR + RTMGRP_IPV4_ROUTE.
    let add_req = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        12345,
        AF_INET as u8,
        24,
        LO_IFINDEX,
        &ip,
    );
    tbl.send(ctrl, &add_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let mut rx = vec![0u8; 4096];
    let r = tbl.recv(v4_addr_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWADDR);
    assert_eq!(msgs[0].header.nlmsg_pid, ctrl_addr.port_id);
    assert_eq!(msgs[0].header.nlmsg_seq, 12345);
    assert_eq!(msgs[0].header.nlmsg_flags, 0);
    let attrs = parse_rtattrs(&msgs[0].payload[IfAddrMsg::LEN..]).unwrap();
    assert!(
        attrs
            .iter()
            .any(|a| a.rta_type == IFA_ADDRESS && a.value == ip)
    );
    assert!(
        attrs
            .iter()
            .any(|a| a.rta_type == IFA_LOCAL && a.value == ip)
    );

    let r = tbl.recv(v4_route_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWROUTE);
    assert_eq!(msgs[0].header.nlmsg_pid, 0);
    assert_eq!(msgs[0].header.nlmsg_seq, 0);
    assert_eq!(msgs[0].header.nlmsg_flags, NLM_F_EXCL | NLM_F_CREATE);
    let rattrs = parse_rtattrs(&msgs[0].payload[RtMsg::LEN..]).unwrap();
    assert!(
        rattrs
            .iter()
            .any(|a| a.rta_type == RTA_DST && a.value == [10, 0, 1, 0])
    );

    // IPv6 observer receives nothing for IPv4 events.
    assert_eq!(
        tbl.recv(v6_sub, &mut rx, MsgFlags::EMPTY),
        Err(Errno::EAGAIN)
    );

    // 2. Replace existing address succeeds.
    let rep_req = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_REPLACE | NLM_F_ACK,
        12346,
        AF_INET as u8,
        24,
        LO_IFINDEX,
        &ip,
    );
    tbl.send(ctrl, &rep_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
    let _ = tbl.recv(v4_addr_sub, &mut rx, MsgFlags::EMPTY).unwrap();

    // 3. Exclusive create fails with EEXIST.
    let excl_req = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_EXCL | NLM_F_ACK,
        12347,
        AF_INET as u8,
        24,
        LO_IFINDEX,
        &ip,
    );
    tbl.send(ctrl, &excl_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EEXIST.raw());

    // 4. First delete succeeds and broadcasts RTM_DELADDR + prefix RTM_DELROUTE.
    let del_req = build_addr_req(
        RTM_DELADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        12348,
        AF_INET as u8,
        24,
        LO_IFINDEX,
        &ip,
    );
    tbl.send(ctrl, &del_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let r = tbl.recv(v4_addr_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_DELADDR);
    assert_eq!(msgs[0].header.nlmsg_pid, ctrl_addr.port_id);
    assert_eq!(msgs[0].header.nlmsg_seq, 12348);

    let r = tbl.recv(v4_route_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_DELROUTE);
    assert_eq!(msgs[0].header.nlmsg_pid, 0);
    assert_eq!(msgs[0].header.nlmsg_seq, 0);
    assert_eq!(msgs[0].header.nlmsg_flags, 0);

    // 5. Second delete fails with EADDRNOTAVAIL.
    tbl.send(ctrl, &del_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(
        recv_error_code(&mut tbl, ctrl),
        -net_errno::EADDRNOTAVAIL.raw()
    );

    // 6. IPv6 address notifications carry pid=0, seq=0.
    let ip6 = Ipv6Addr::new(0x2001, 0xdb8, 1, 0, 0, 0, 0, 1).octets();
    let add6 = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        99,
        AF_INET6 as u8,
        64,
        LO_IFINDEX,
        &ip6,
    );
    tbl.send(ctrl, &add6, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let r = tbl.recv(v6_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWADDR);
    assert_eq!(msgs[0].header.nlmsg_pid, 0);
    assert_eq!(msgs[0].header.nlmsg_seq, 0);

    let r = tbl.recv(v6_sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWROUTE);
    assert_eq!(msgs[0].header.nlmsg_pid, 0);
    assert_eq!(msgs[0].header.nlmsg_seq, 0);
    assert_eq!(msgs[0].header.nlmsg_flags, NLM_F_EXCL | NLM_F_CREATE);
}

#[test]
fn route_crud_validation_gateway_and_multicast() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    let ctrl_addr = tbl.bind(ctrl, NetlinkAddr::default()).unwrap();
    let sub = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        sub,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_IPV4_ROUTE | RTMGRP_IPV6_ROUTE,
        },
    )
    .unwrap();
    let mut deferred = DeferredActions::new();
    let mut rx = vec![0u8; 4096];

    // Add IPv4 route, duplicate -> EEXIST, delete -> OK, second delete -> ESRCH.
    let dst4 = Ipv4Addr::new(192, 0, 2, 0).octets();
    let add4 = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE,
        55,
        AF_INET as u8,
        24,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        Some(&dst4),
        None,
        Some(999),
    );
    tbl.send(ctrl, &add4, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let r = tbl.recv(sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWROUTE);
    assert_eq!(msgs[0].header.nlmsg_pid, ctrl_addr.port_id);
    assert_eq!(msgs[0].header.nlmsg_seq, 55);
    assert_eq!(msgs[0].header.nlmsg_flags, NLM_F_EXCL | NLM_F_CREATE);

    tbl.send(ctrl, &add4, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EEXIST.raw());

    let del4 = build_route_req(
        RTM_DELROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        56,
        AF_INET as u8,
        24,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        Some(&dst4),
        None,
        Some(999),
    );
    tbl.send(ctrl, &del4, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let r = tbl.recv(sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_DELROUTE);
    assert_eq!(msgs[0].header.nlmsg_pid, ctrl_addr.port_id);
    assert_eq!(msgs[0].header.nlmsg_seq, 56);
    assert_eq!(msgs[0].header.nlmsg_flags, 0);

    tbl.send(ctrl, &del4, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::ESRCH.raw());

    // Validation checks:
    // 1. Unsupported family -> EOPNOTSUPP.
    let bad_fam = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        1,
        AF_UNSPEC as u8,
        0,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        None,
        None,
        None,
    );
    tbl.send(ctrl, &bad_fam, &ifaces, &mut deferred).unwrap();
    assert_eq!(
        recv_error_code(&mut tbl, ctrl),
        -net_errno::EOPNOTSUPP.raw()
    );

    // 2. Family/attr length mismatch -> ERANGE.
    let mismatch = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        2,
        AF_INET6 as u8,
        64,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        Some(&dst4),
        None,
        None,
    );
    tbl.send(ctrl, &mismatch, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::ERANGE.raw());

    // 3. RTN_UNSPEC / RTN_MAX + 1 -> EINVAL.
    for bad_type in [RTN_UNSPEC, RTN_MAX + 1] {
        let req = build_route_req(
            RTM_NEWROUTE,
            NLM_F_REQUEST | NLM_F_ACK,
            3,
            AF_INET as u8,
            24,
            bad_type,
            0,
            Some(LO_IFINDEX),
            Some(&dst4),
            None,
            None,
        );
        tbl.send(ctrl, &req, &ifaces, &mut deferred).unwrap();
        assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EINVAL.raw());
    }

    // 4. Reject type without nexthop -> EOPNOTSUPP; with nexthop -> EINVAL.
    let unsup_type = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        4,
        AF_INET as u8,
        24,
        RTN_UNREACHABLE,
        0,
        None,
        Some(&dst4),
        None,
        None,
    );
    tbl.send(ctrl, &unsup_type, &ifaces, &mut deferred).unwrap();
    assert_eq!(
        recv_error_code(&mut tbl, ctrl),
        -net_errno::EOPNOTSUPP.raw()
    );

    let reject_with_oif = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        5,
        AF_INET as u8,
        24,
        RTN_BLACKHOLE,
        0,
        Some(LO_IFINDEX),
        Some(&dst4),
        None,
        None,
    );
    tbl.send(ctrl, &reject_with_oif, &ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EINVAL.raw());

    // 5. Off-link gateway without RTNH_F_ONLINK -> ENETUNREACH; with RTNH_F_ONLINK -> OK.
    let offlink_gw = Ipv4Addr::new(198, 51, 100, 1).octets();
    let gw_fail = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE,
        6,
        AF_INET as u8,
        24,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        Some(&dst4),
        Some(&offlink_gw),
        None,
    );
    tbl.send(ctrl, &gw_fail, &ifaces, &mut deferred).unwrap();
    assert_eq!(
        recv_error_code(&mut tbl, ctrl),
        -net_errno::ENETUNREACH.raw()
    );

    let gw_onlink = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE,
        7,
        AF_INET as u8,
        24,
        RTN_UNICAST,
        RTNH_F_ONLINK,
        Some(LO_IFINDEX),
        Some(&dst4),
        Some(&offlink_gw),
        None,
    );
    tbl.send(ctrl, &gw_onlink, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    // 6. IPv6 link-local gateway succeeds on-link, and IPv6 delete ignores rtm_type.
    let dst6 = Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0).octets();
    let ll_gw = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1).octets();
    let add6 = build_route_req(
        RTM_NEWROUTE,
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE,
        8,
        AF_INET6 as u8,
        64,
        RTN_UNICAST,
        0,
        Some(LO_IFINDEX),
        Some(&dst6),
        Some(&ll_gw),
        None,
    );
    tbl.send(ctrl, &add6, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let del6_wrong_type = build_route_req(
        RTM_DELROUTE,
        NLM_F_REQUEST | NLM_F_ACK,
        9,
        AF_INET6 as u8,
        64,
        RTN_BLACKHOLE,
        0,
        Some(LO_IFINDEX),
        Some(&dst6),
        Some(&ll_gw),
        None,
    );
    tbl.send(ctrl, &del6_wrong_type, &ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
}

#[test]
fn fib_rule_add_excl_dump_and_delete() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(ctrl, NetlinkAddr::default()).unwrap();
    let mut deferred = DeferredActions::new();

    let dst4 = Ipv4Addr::new(192, 0, 2, 0).octets();
    let build_rule = |msg_type: u16, flags: u16| {
        let mut b = NetlinkMsgBuilder::new(msg_type, flags, 77, 0);
        b.push_payload(
            &RtMsg {
                rtm_family: AF_INET as u8,
                rtm_dst_len: 24,
                rtm_table: 99,
                rtm_type: FR_ACT_TO_TBL,
                ..RtMsg::default()
            }
            .to_bytes(),
        );
        b.push_attr_u32(FRA_PRIORITY, 12345);
        b.push_attr(FRA_DST, &dst4);
        b.finish()
    };

    let add_req = build_rule(RTM_NEWRULE, NLM_F_REQUEST | NLM_F_EXCL | NLM_F_ACK);
    tbl.send(ctrl, &add_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    // Duplicate exclusive create -> EEXIST.
    tbl.send(ctrl, &add_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EEXIST.raw());

    // Dump includes our custom rule.
    let mut dump_req = NetlinkMsgBuilder::new(RTM_GETRULE, NLM_F_REQUEST | NLM_F_DUMP, 78, 0);
    dump_req.push_payload(&[AF_INET as u8]);
    tbl.send(ctrl, &dump_req.finish(), &ifaces, &mut deferred)
        .unwrap();
    let mut rx = vec![0u8; 4096];
    let r = tbl.recv(ctrl, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert!(msgs.iter().any(|m| {
        m.header.nlmsg_type == RTM_NEWRULE && RtMsg::from_bytes(m.payload).unwrap().rtm_table == 99
    }));
    let _done = tbl.recv(ctrl, &mut rx, MsgFlags::EMPTY).unwrap();

    // First delete succeeds, second fails with ENOENT.
    let del_req = build_rule(RTM_DELRULE, NLM_F_REQUEST | NLM_F_ACK);
    tbl.send(ctrl, &del_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    tbl.send(ctrl, &del_req, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::ENOENT.raw());
}

#[test]
fn setlink_noop_suppresses_broadcast_and_mtu_change_emits_broadcast() {
    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(ctrl, NetlinkAddr::default()).unwrap();
    let sub = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(
        sub,
        NetlinkAddr {
            port_id: 0,
            groups: RTMGRP_LINK,
        },
    )
    .unwrap();
    let mut deferred = DeferredActions::new();
    let mut rx = vec![0u8; 4096];

    // 1. Noop rename ("lo" -> "lo") emits ACK but NO RTM_NEWLINK broadcast.
    let mut noop = NetlinkMsgBuilder::new(RTM_SETLINK, NLM_F_REQUEST | NLM_F_ACK, 1, 0);
    noop.push_payload(
        &IfInfoMsg {
            ifi_index: LO_IFINDEX as i32,
            ..IfInfoMsg::default()
        }
        .to_bytes(),
    );
    noop.push_attr_cstr(IFLA_IFNAME, "lo");
    tbl.send(ctrl, &noop.finish(), &ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
    assert_eq!(tbl.recv(sub, &mut rx, MsgFlags::EMPTY), Err(Errno::EAGAIN));

    // 2. Real MTU update emits RTM_NEWLINK broadcast and persists on RTM_GETLINK.
    let mut mtu_req = NetlinkMsgBuilder::new(RTM_SETLINK, NLM_F_REQUEST | NLM_F_ACK, 2, 0);
    mtu_req.push_payload(
        &IfInfoMsg {
            ifi_index: LO_IFINDEX as i32,
            ..IfInfoMsg::default()
        }
        .to_bytes(),
    );
    mtu_req.push_attr_u32(IFLA_MTU, 65546);
    tbl.send(ctrl, &mtu_req.finish(), &ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);

    let r = tbl.recv(sub, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    assert_eq!(msgs[0].header.nlmsg_type, RTM_NEWLINK);
    let attrs = parse_rtattrs(&msgs[0].payload[IfInfoMsg::LEN..]).unwrap();
    let mtu = attrs.iter().find(|a| a.rta_type == IFLA_MTU).unwrap();
    assert_eq!(u32::from_ne_bytes(mtu.value.try_into().unwrap()), 65546);

    let mut getlink = NetlinkMsgBuilder::new(RTM_GETLINK, NLM_F_REQUEST, 3, 0);
    getlink.push_payload(
        &IfInfoMsg {
            ifi_index: LO_IFINDEX as i32,
            ..IfInfoMsg::default()
        }
        .to_bytes(),
    );
    tbl.send(ctrl, &getlink.finish(), &ifaces, &mut deferred)
        .unwrap();
    let r = tbl.recv(ctrl, &mut rx, MsgFlags::EMPTY).unwrap();
    let msgs = parse_netlink_messages(&rx[..r.bytes]).unwrap();
    let attrs = parse_rtattrs(&msgs[0].payload[IfInfoMsg::LEN..]).unwrap();
    let mtu = attrs.iter().find(|a| a.rta_type == IFLA_MTU).unwrap();
    assert_eq!(u32::from_ne_bytes(mtu.value.try_into().unwrap()), 65546);
}

#[test]
fn oversized_ifa_label_and_truncated_u32_attrs_return_einval() {
    use rvisor_kernel_net::iface::MAX_IFNAME_LEN;
    use rvisor_kernel_net::netlink::wire::{IFA_FLAGS, IFA_LABEL};

    let ifaces = test_ifaces();
    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(ctrl, NetlinkAddr::default()).unwrap();
    let mut deferred = DeferredActions::new();

    // Oversized IFA_LABEL (> MAX_IFNAME_LEN) must be rejected with EINVAL.
    let mut b = NetlinkMsgBuilder::new(RTM_NEWADDR, NLM_F_REQUEST | NLM_F_ACK, 1, 0);
    b.push_payload(
        &IfAddrMsg {
            ifa_family: AF_INET as u8,
            ifa_prefixlen: 32,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: LO_IFINDEX,
        }
        .to_bytes(),
    );
    let ip = Ipv4Addr::new(10, 44, 0, 1).octets();
    b.push_attr(IFA_ADDRESS, &ip);
    b.push_attr(IFA_LOCAL, &ip);
    let long_label = "a".repeat(MAX_IFNAME_LEN + 1);
    b.push_attr(IFA_LABEL, long_label.as_bytes());
    tbl.send(ctrl, &b.finish(), &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EINVAL.raw());

    // Truncated IFA_FLAGS (< 4 bytes) must also return EINVAL.
    let mut b2 = NetlinkMsgBuilder::new(RTM_NEWADDR, NLM_F_REQUEST | NLM_F_ACK, 2, 0);
    b2.push_payload(
        &IfAddrMsg {
            ifa_family: AF_INET as u8,
            ifa_prefixlen: 32,
            ifa_flags: 0,
            ifa_scope: 0,
            ifa_index: LO_IFINDEX,
        }
        .to_bytes(),
    );
    b2.push_attr(IFA_ADDRESS, &ip);
    b2.push_attr(IFA_LOCAL, &ip);
    b2.push_attr(IFA_FLAGS, &[1u8, 2u8]);
    tbl.send(ctrl, &b2.finish(), &ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::EINVAL.raw());
}

#[test]
fn netlink_overlay_enforces_capacity_caps_and_survives_clone_and_partial_eq() {
    use rvisor_kernel_net::iface::{MAX_NL_ADDRS_PER_IFACE, MAX_NL_RULES};

    let mut ifaces = test_ifaces();
    let baseline = ifaces.clone();
    assert_eq!(ifaces, baseline);

    let mut tbl = NetlinkTable::new();
    let ctrl = tbl.create(SOCK_DGRAM, NETLINK_ROUTE).unwrap();
    tbl.bind(ctrl, NetlinkAddr::default()).unwrap();
    let mut deferred = DeferredActions::new();

    // Mutating via RTM_NEWADDR makes `ifaces != baseline` and survives `renumber_for_clone`.
    let custom_ip = Ipv4Addr::new(10, 77, 1, 1);
    let add = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        1,
        AF_INET as u8,
        24,
        LO_IFINDEX,
        &custom_ip.octets(),
    );
    tbl.send(ctrl, &add, &ifaces, &mut deferred).unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
    assert_ne!(ifaces, baseline);
    assert_eq!(InterfaceTable::restore_resume(&ifaces.snapshot()), ifaces);

    ifaces.renumber_for_clone(SandboxId::new(2, 99));
    assert!(
        ifaces
            .nl_addrs(AF_INET as u8)
            .iter()
            .any(|(idx, a)| *idx == LO_IFINDEX && a.addr == std::net::IpAddr::V4(custom_ip)),
        "netlink-added address must survive renumber_for_clone"
    );

    // Filling addresses on `lo` past MAX_NL_ADDRS_PER_IFACE returns ENOSPC.
    let cap_ifaces = test_ifaces();
    let existing = cap_ifaces
        .nl_addrs(AF_UNSPEC as u8)
        .iter()
        .filter(|(idx, _)| *idx == LO_IFINDEX)
        .count();
    for i in 0..(MAX_NL_ADDRS_PER_IFACE - existing) {
        let ip = Ipv4Addr::new(10, 120, (i / 250) as u8, ((i % 250) + 1) as u8).octets();
        let req = build_addr_req(
            RTM_NEWADDR,
            NLM_F_REQUEST | NLM_F_ACK,
            10 + i as u32,
            AF_INET as u8,
            32,
            LO_IFINDEX,
            &ip,
        );
        tbl.send(ctrl, &req, &cap_ifaces, &mut deferred).unwrap();
        assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
    }
    let overflow_ip = Ipv4Addr::new(10, 121, 0, 1).octets();
    let overflow_req = build_addr_req(
        RTM_NEWADDR,
        NLM_F_REQUEST | NLM_F_ACK,
        9999,
        AF_INET as u8,
        32,
        LO_IFINDEX,
        &overflow_ip,
    );
    tbl.send(ctrl, &overflow_req, &cap_ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::ENOSPC.raw());

    // Filling FIB rules past MAX_NL_RULES returns ENOSPC.
    let existing_rules = cap_ifaces.nl_rules(AF_UNSPEC as u8).len();
    for i in 0..(MAX_NL_RULES - existing_rules) {
        let mut r =
            NetlinkMsgBuilder::new(RTM_NEWRULE, NLM_F_REQUEST | NLM_F_ACK, 2000 + i as u32, 0);
        r.push_payload(
            &RtMsg {
                rtm_family: AF_INET as u8,
                rtm_table: 100,
                rtm_type: 1,
                ..RtMsg::default()
            }
            .to_bytes(),
        );
        r.push_attr_u32(FRA_PRIORITY, 1000 + i as u32);
        tbl.send(ctrl, &r.finish(), &cap_ifaces, &mut deferred)
            .unwrap();
        assert_eq!(recv_error_code(&mut tbl, ctrl), 0);
    }
    let mut overflow_rule = NetlinkMsgBuilder::new(RTM_NEWRULE, NLM_F_REQUEST | NLM_F_ACK, 9998, 0);
    overflow_rule.push_payload(
        &RtMsg {
            rtm_family: AF_INET as u8,
            rtm_table: 100,
            rtm_type: 1,
            ..RtMsg::default()
        }
        .to_bytes(),
    );
    overflow_rule.push_attr_u32(FRA_PRIORITY, 9999);
    tbl.send(ctrl, &overflow_rule.finish(), &cap_ifaces, &mut deferred)
        .unwrap();
    assert_eq!(recv_error_code(&mut tbl, ctrl), -Errno::ENOSPC.raw());
}
