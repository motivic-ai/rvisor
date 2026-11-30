//! `NETLINK_ROUTE` message handlers (`RTM_GETLINK`, `RTM_GETADDR`, `RTM_GETROUTE`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC, net_errno};
use crate::iface::{Interface, InterfaceAddr, InterfaceTable, RouteEntry};
use crate::netlink::wire::{
    FR_ACT_TO_TBL, FRA_PRIORITY, FRA_TABLE, IFA_ADDRESS, IFA_FLAGS, IFA_LABEL, IFA_LOCAL,
    IFLA_ADDRESS, IFLA_BROADCAST, IFLA_IFNAME, IFLA_MTU, IFLA_OPERSTATE, IFLA_TXQLEN, IfAddrMsg,
    IfInfoMsg, NLM_F_ACK, NLM_F_DUMP, NLM_F_MULTI, NLM_F_ROOT, NLMSG_DONE, NLMSG_ERROR,
    NLMSG_MIN_TYPE, NetlinkMsgBuilder, NlMsgErr, NlMsgHeader, ParsedNetlinkMsg, RTA_DST,
    RTA_GATEWAY, RTA_OIF, RTA_PREFSRC, RTA_PRIORITY, RTA_TABLE, RTM_DELLINK, RTM_F_CLONED,
    RTM_GETADDR, RTM_GETLINK, RTM_GETROUTE, RTM_GETRULE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE,
    RTM_NEWRULE, RTM_SETLINK, RTMGRP_LINK, RtMsg, parse_rtattrs,
};

/// Maximum bytes packed into a single multi-part response datagram before splitting.
const MAX_DUMP_DATAGRAM_BYTES: usize = 16 * 1024;

/// Process one parsed `NETLINK_ROUTE` request and append response datagrams to `responses`.
pub fn dispatch_route_message(
    req: &ParsedNetlinkMsg<'_>,
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let mut broadcasts = Vec::new();
    dispatch_route_message_with_broadcasts(req, port_id, ifaces, responses, &mut broadcasts);
}

/// Process one parsed `NETLINK_ROUTE` request, appending unicast responses to `responses`
/// and multicast notifications `(group_mask, msg)` to `broadcasts`.
pub fn dispatch_route_message_with_broadcasts(
    req: &ParsedNetlinkMsg<'_>,
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
) {
    let hdr = req.header;
    let is_dump = (hdr.nlmsg_flags & NLM_F_DUMP) == NLM_F_DUMP
        || (hdr.nlmsg_flags & NLM_F_ROOT) == NLM_F_ROOT;

    match hdr.nlmsg_type {
        t if t < NLMSG_MIN_TYPE => {
            // Linux `netlink_rcv_skb` ignores all control messages (< NLMSG_MIN_TYPE),
            // emitting only an ACK if `NLM_F_ACK` was requested.
            if (hdr.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(hdr, port_id, 0));
            }
        }
        RTM_GETLINK => {
            if is_dump {
                handle_getlink_dump(hdr, port_id, ifaces, responses);
            } else {
                handle_getlink_single(hdr, req.payload, port_id, ifaces, responses);
            }
        }
        RTM_NEWLINK | RTM_SETLINK => {
            handle_setlink(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELLINK => {
            handle_dellink(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_GETADDR => {
            if is_dump {
                handle_getaddr_dump(hdr, req.payload, port_id, ifaces, responses);
            } else {
                responses.push(build_error_msg(hdr, port_id, -net_errno::EOPNOTSUPP.raw()));
            }
        }
        RTM_GETROUTE => {
            if is_dump {
                handle_getroute_dump(hdr, req.payload, port_id, ifaces, responses);
            } else {
                handle_getroute_single(hdr, req.payload, port_id, ifaces, responses);
            }
        }
        RTM_GETRULE if is_dump => {
            handle_getrule_dump(hdr, req.payload, port_id, responses);
        }
        _ => {
            responses.push(build_error_msg(hdr, port_id, -net_errno::EOPNOTSUPP.raw()));
        }
    }
}

fn handle_getlink_dump(
    req: NlMsgHeader,
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let mut batch = Vec::new();
    for iface in ifaces.interfaces() {
        let msg = encode_newlink(iface, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn handle_getlink_single(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let Ok(info) = IfInfoMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let target = if info.ifi_index > 0 {
        ifaces.get_by_index(info.ifi_index as u32)
    } else if payload.len() > IfInfoMsg::LEN {
        let Ok(attrs) = parse_rtattrs(&payload[IfInfoMsg::LEN..]) else {
            responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
            return;
        };
        let mut found = None;
        for attr in attrs {
            if attr.rta_type == IFLA_IFNAME {
                let raw = attr.value.split(|&b| b == 0).next().unwrap_or(&[]);
                if let Ok(name) = core::str::from_utf8(raw) {
                    found = ifaces.get_by_name(name);
                }
                break;
            }
        }
        found
    } else {
        None
    };

    match target {
        Some(iface) => {
            responses.push(encode_newlink(iface, 0, req.nlmsg_seq, port_id));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        None => {
            responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
        }
    }
}

fn resolve_link_target<'a>(
    payload: &[u8],
    ifaces: &'a InterfaceTable,
) -> Result<Option<&'a Interface>, Errno> {
    let info = IfInfoMsg::from_bytes(payload)?;
    if info.ifi_index > 0 {
        return Ok(ifaces.get_by_index(info.ifi_index as u32));
    }
    if payload.len() > IfInfoMsg::LEN {
        let attrs = parse_rtattrs(&payload[IfInfoMsg::LEN..])?;
        for attr in attrs {
            if attr.rta_type == IFLA_IFNAME {
                let raw = attr.value.split(|&b| b == 0).next().unwrap_or(&[]);
                if let Ok(name) = core::str::from_utf8(raw) {
                    return Ok(ifaces.get_by_name(name));
                }
                break;
            }
        }
    }
    Ok(None)
}

fn handle_setlink(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
) {
    match resolve_link_target(payload, ifaces) {
        Ok(Some(iface)) => {
            broadcasts.push((RTMGRP_LINK, encode_newlink(iface, 0, 0, 0)));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Ok(None) => {
            responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_dellink(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    match resolve_link_target(payload, ifaces) {
        Ok(Some(_iface)) => {
            // Loopback and built-in interfaces cannot be deleted (Linux returns EOPNOTSUPP).
            responses.push(build_error_msg(req, port_id, -net_errno::EOPNOTSUPP.raw()));
        }
        Ok(None) => {
            responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_getaddr_dump(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    // Support both 1-byte `rtgenmsg` (glibc/musl `getifaddrs`) and full 8-byte `ifaddrmsg`.
    let family_filter = payload.first().copied().unwrap_or(AF_UNSPEC as u8);
    let ifindex_filter = if payload.len() >= IfAddrMsg::LEN {
        IfAddrMsg::from_bytes(payload)
            .map(|m| m.ifa_index)
            .unwrap_or(0)
    } else {
        0
    };

    let mut batch = Vec::new();
    for (ifindex, addr) in ifaces.iter_addrs(family_filter) {
        if ifindex_filter != 0 && ifindex != ifindex_filter {
            continue;
        }
        let msg = encode_newaddr(ifindex, addr, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn handle_getroute_dump(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    // Support both 1-byte `rtgenmsg` and full 12-byte `rtmsg`.
    let family_filter = payload.first().copied().unwrap_or(AF_UNSPEC as u8);

    let mut batch = Vec::new();
    for route in ifaces.iter_routes(family_filter) {
        let msg = encode_newroute(route, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn handle_getrule_dump(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    responses: &mut Vec<Vec<u8>>,
) {
    // Support both 1-byte `rtgenmsg` and full 12-byte `fib_rule_hdr` / `rtmsg`.
    let family_filter = payload.first().copied().unwrap_or(AF_UNSPEC as u8);

    // Standard Linux default FIB rules: local (0 -> table 255), main (32766 -> table 254),
    // and default (32767 -> table 253 for IPv4).
    const DEFAULT_RULES: &[(u8, u8, u32)] = &[
        (AF_INET as u8, 255, 0),
        (AF_INET as u8, 254, 32766),
        (AF_INET as u8, 253, 32767),
        (AF_INET6 as u8, 255, 0),
        (AF_INET6 as u8, 254, 32766),
    ];

    let mut batch = Vec::new();
    for &(family, table, priority) in DEFAULT_RULES {
        if family_filter != AF_UNSPEC as u8 && family_filter != family {
            continue;
        }
        let msg = encode_newrule(family, table, priority, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn encode_newrule(family: u8, table: u8, priority: u32, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(RTM_NEWRULE, flags, seq, pid);
    // `struct fib_rule_hdr` has the exact same 12-byte layout as `struct rtmsg`.
    let hdr = RtMsg {
        rtm_family: family,
        rtm_dst_len: 0,
        rtm_src_len: 0,
        rtm_tos: 0,
        rtm_table: table,
        rtm_protocol: 0,
        rtm_scope: 0,
        rtm_type: FR_ACT_TO_TBL,
        rtm_flags: 0,
    };
    b.push_payload(&hdr.to_bytes());
    b.push_attr_u32(FRA_TABLE, u32::from(table));
    if priority != 0 {
        b.push_attr_u32(FRA_PRIORITY, priority);
    }
    b.finish()
}

fn handle_getroute_single(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let Ok(rtm) = RtMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    if rtm.rtm_family != AF_INET as u8 && rtm.rtm_family != AF_INET6 as u8 {
        responses.push(build_error_msg(req, port_id, -net_errno::EOPNOTSUPP.raw()));
        return;
    }
    let Ok(attrs) = parse_rtattrs(&payload[RtMsg::LEN..]) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let mut dst_ip: Option<IpAddr> = None;
    for attr in attrs {
        if attr.rta_type == RTA_DST {
            dst_ip = match u16::from(rtm.rtm_family) {
                AF_INET if attr.value.len() >= 4 => Some(IpAddr::V4(Ipv4Addr::new(
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ))),
                AF_INET6 if attr.value.len() >= 16 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&attr.value[..16]);
                    Some(IpAddr::V6(Ipv6Addr::from(octets)))
                }
                _ => {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
            };
            break;
        }
    }

    let Some(target) = dst_ip else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    match ifaces.lookup_route(target) {
        Some(route) => {
            let mut resolved = route.clone();
            resolved.dst = Some(target);
            resolved.dst_len = match target {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            resolved.flags |= RTM_F_CLONED;
            responses.push(encode_newroute(&resolved, 0, req.nlmsg_seq, port_id));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        None => {
            responses.push(build_error_msg(req, port_id, -net_errno::ENETUNREACH.raw()));
        }
    }
}

fn push_or_flush_batch(batch: &mut Vec<u8>, msg: &[u8], responses: &mut Vec<Vec<u8>>) {
    if !batch.is_empty() && batch.len() + msg.len() > MAX_DUMP_DATAGRAM_BYTES {
        responses.push(core::mem::take(batch));
    }
    batch.extend_from_slice(msg);
}

fn encode_newlink(iface: &Interface, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(RTM_NEWLINK, flags, seq, pid);
    let info = IfInfoMsg {
        ifi_family: AF_UNSPEC as u8,
        ifi_pad: 0,
        ifi_type: iface.arp_type,
        ifi_index: iface.index as i32,
        ifi_flags: iface.flags,
        ifi_change: 0,
    };
    b.push_payload(&info.to_bytes());
    b.push_attr_cstr(IFLA_IFNAME, &iface.name);
    b.push_attr_u32(IFLA_TXQLEN, iface.txqlen);
    b.push_attr_u8(IFLA_OPERSTATE, iface.operstate);
    b.push_attr_u32(IFLA_MTU, iface.mtu);
    b.push_attr(IFLA_ADDRESS, &iface.mac);
    b.push_attr(IFLA_BROADCAST, &iface.broadcast);
    b.finish()
}

fn encode_newaddr(ifindex: u32, addr: &InterfaceAddr, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(RTM_NEWADDR, flags, seq, pid);
    let hdr = IfAddrMsg {
        ifa_family: addr.family(),
        ifa_prefixlen: addr.prefix_len,
        ifa_flags: (addr.flags & 0xff) as u8,
        ifa_scope: addr.scope,
        ifa_index: ifindex,
    };
    b.push_payload(&hdr.to_bytes());

    push_ip_attr(&mut b, IFA_ADDRESS, addr.addr);
    if let Some(local) = addr.local {
        push_ip_attr(&mut b, IFA_LOCAL, local);
    }
    if let Some(label) = &addr.label {
        b.push_attr_cstr(IFA_LABEL, label);
    }
    b.push_attr_u32(IFA_FLAGS, addr.flags);
    b.finish()
}

fn encode_newroute(route: &RouteEntry, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(RTM_NEWROUTE, flags, seq, pid);
    let rtm = RtMsg {
        rtm_family: route.family,
        rtm_dst_len: route.dst_len,
        rtm_src_len: 0,
        rtm_tos: 0,
        rtm_table: if route.table <= 255 {
            route.table as u8
        } else {
            0
        },
        rtm_protocol: route.protocol,
        rtm_scope: route.scope,
        rtm_type: route.route_type,
        rtm_flags: route.flags,
    };
    b.push_payload(&rtm.to_bytes());
    b.push_attr_u32(RTA_TABLE, route.table);
    if let Some(dst) = route.dst
        && route.dst_len > 0
    {
        push_ip_attr(&mut b, RTA_DST, dst);
    }
    if let Some(prefsrc) = route.prefsrc {
        push_ip_attr(&mut b, RTA_PREFSRC, prefsrc);
    }
    if let Some(gw) = route.gateway {
        push_ip_attr(&mut b, RTA_GATEWAY, gw);
    }
    b.push_attr_u32(RTA_OIF, route.oif);
    if route.priority != 0 {
        b.push_attr_u32(RTA_PRIORITY, route.priority);
    }
    b.finish()
}

fn push_ip_attr(b: &mut NetlinkMsgBuilder, attr_type: u16, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => b.push_attr(attr_type, &v4.octets()),
        IpAddr::V6(v6) => b.push_attr(attr_type, &v6.octets()),
    }
}

pub fn build_done_msg(seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(NLMSG_DONE, NLM_F_MULTI, seq, pid);
    b.push_payload(&0i32.to_ne_bytes());
    b.finish()
}

pub fn build_error_msg(orig: NlMsgHeader, pid: u32, error: i32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(NLMSG_ERROR, 0, orig.nlmsg_seq, pid);
    let err = NlMsgErr { error, msg: orig };
    b.push_payload(&err.to_bytes());
    b.finish()
}
