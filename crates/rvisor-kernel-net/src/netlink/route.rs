//! `NETLINK_ROUTE` message handlers (`RTM_*LINK`, `RTM_*ADDR`, `RTM_*ROUTE`, `RTM_*RULE`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC, net_errno};
use crate::iface::{
    FibRuleEntry, IFA_F_PERMANENT, Interface, InterfaceAddr, InterfaceTable, MAX_IFNAME_LEN,
    RT_SCOPE_UNIVERSE, RT_TABLE_MAIN, RTPROT_BOOT, RouteEntry, mask_ip_prefix,
};
use crate::netlink::wire::{
    FR_ACT_TO_TBL, FRA_DST, FRA_PRIORITY, FRA_SRC, FRA_TABLE, IFA_ADDRESS, IFA_FLAGS, IFA_LABEL,
    IFA_LOCAL, IFLA_ADDRESS, IFLA_BROADCAST, IFLA_IFNAME, IFLA_MTU, IFLA_OPERSTATE, IFLA_TXQLEN,
    IfAddrMsg, IfInfoMsg, NLM_F_ACK, NLM_F_CREATE, NLM_F_DUMP, NLM_F_EXCL, NLM_F_MULTI,
    NLM_F_REPLACE, NLM_F_ROOT, NLMSG_DONE, NLMSG_ERROR, NLMSG_MIN_TYPE, NetlinkMsgBuilder,
    NlMsgErr, NlMsgHeader, ParsedNetlinkMsg, RTA_DST, RTA_GATEWAY, RTA_OIF, RTA_PREFSRC,
    RTA_PRIORITY, RTA_TABLE, RTM_DELADDR, RTM_DELLINK, RTM_DELROUTE, RTM_DELRULE, RTM_F_CLONED,
    RTM_GETADDR, RTM_GETLINK, RTM_GETROUTE, RTM_GETRULE, RTM_NEWADDR, RTM_NEWLINK, RTM_NEWROUTE,
    RTM_NEWRULE, RTM_SETLINK, RTMGRP_IPV4_IFADDR, RTMGRP_IPV4_ROUTE, RTMGRP_IPV6_IFADDR,
    RTMGRP_IPV6_ROUTE, RTMGRP_LINK, RTN_BLACKHOLE, RTN_MAX, RTN_NAT, RTN_PROHIBIT, RTN_THROW,
    RTN_UNICAST, RTN_UNREACHABLE, RTN_UNSPEC, RTN_XRESOLVE, RTNH_F_ONLINK, RtMsg, parse_rtattrs,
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
        RTM_NEWADDR => {
            handle_newaddr(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELADDR => {
            handle_deladdr(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_GETROUTE => {
            if is_dump {
                handle_getroute_dump(hdr, req.payload, port_id, ifaces, responses);
            } else {
                handle_getroute_single(hdr, req.payload, port_id, ifaces, responses);
            }
        }
        RTM_NEWROUTE => {
            handle_newroute(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELROUTE => {
            handle_delroute(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_GETRULE if is_dump => {
            handle_getrule_dump(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_NEWRULE => {
            handle_newrule(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_DELRULE => {
            handle_delrule(hdr, req.payload, port_id, ifaces, responses);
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
    for iface in ifaces.nl_interfaces() {
        let msg = encode_newlink(&iface, NLM_F_MULTI, req.nlmsg_seq, port_id);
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
        ifaces.nl_get_by_index(info.ifi_index as u32)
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
                    found = ifaces.nl_get_by_name(name);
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
            responses.push(encode_newlink(&iface, 0, req.nlmsg_seq, port_id));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        None => {
            responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
        }
    }
}

fn resolve_link_target(
    payload: &[u8],
    ifaces: &InterfaceTable,
) -> Result<Option<Interface>, Errno> {
    let info = IfInfoMsg::from_bytes(payload)?;
    if info.ifi_index > 0 {
        return Ok(ifaces.nl_get_by_index(info.ifi_index as u32));
    }
    if payload.len() > IfInfoMsg::LEN {
        let attrs = parse_rtattrs(&payload[IfInfoMsg::LEN..])?;
        for attr in attrs {
            if attr.rta_type == IFLA_IFNAME {
                let raw = attr.value.split(|&b| b == 0).next().unwrap_or(&[]);
                if let Ok(name) = core::str::from_utf8(raw) {
                    return Ok(ifaces.nl_get_by_name(name));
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
    let Ok(info) = IfInfoMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let attrs = if payload.len() > IfInfoMsg::LEN {
        match parse_rtattrs(&payload[IfInfoMsg::LEN..]) {
            Ok(a) => a,
            Err(err) => {
                responses.push(build_error_msg(req, port_id, -err.raw()));
                return;
            }
        }
    } else {
        Vec::new()
    };

    let ifindex = (info.ifi_index > 0).then_some(info.ifi_index as u32);
    let mut attr_name: Option<&str> = None;
    let mut new_mtu: Option<u32> = None;
    let mut new_mac: Option<[u8; 6]> = None;

    for attr in attrs {
        match attr.rta_type {
            IFLA_IFNAME => {
                let raw = attr.value.split(|&b| b == 0).next().unwrap_or(&[]);
                match core::str::from_utf8(raw) {
                    Ok(s) => attr_name = Some(s),
                    Err(_) => {
                        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                        return;
                    }
                }
            }
            IFLA_MTU => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                new_mtu = Some(u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]));
            }
            IFLA_ADDRESS => {
                if attr.value.len() != 6 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                let mut mac = [0u8; 6];
                mac.copy_from_slice(attr.value);
                new_mac = Some(mac);
            }
            _ => {}
        }
    }

    // When `ifi_index > 0`, `IFLA_IFNAME` is a rename request; otherwise it selects the target link.
    let (lookup_name, new_name) = if ifindex.is_some() {
        (None, attr_name)
    } else {
        (attr_name, None)
    };

    let has_change_request =
        info.ifi_change != 0 || new_name.is_some() || new_mtu.is_some() || new_mac.is_some();

    match ifaces.nl_set_link(
        ifindex,
        lookup_name,
        new_name,
        new_mtu,
        new_mac,
        info.ifi_flags,
        info.ifi_change,
    ) {
        Ok((iface, changed)) => {
            if changed || !has_change_request {
                broadcasts.push((RTMGRP_LINK, encode_newlink(&iface, 0, 0, 0)));
            }
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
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
    for (ifindex, addr) in ifaces.nl_addrs(family_filter) {
        if ifindex_filter != 0 && ifindex != ifindex_filter {
            continue;
        }
        let msg = encode_addr_msg(
            RTM_NEWADDR,
            ifindex,
            &addr,
            NLM_F_MULTI,
            req.nlmsg_seq,
            port_id,
        );
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn handle_newaddr(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
) {
    let Ok(ifa) = IfAddrMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    if ifa.ifa_family != AF_INET as u8 && ifa.ifa_family != AF_INET6 as u8 {
        responses.push(build_error_msg(req, port_id, -net_errno::EOPNOTSUPP.raw()));
        return;
    }
    let Ok(attrs) = parse_rtattrs(&payload[IfAddrMsg::LEN..]) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let mut addr_attr: Option<IpAddr> = None;
    let mut local_attr: Option<IpAddr> = None;
    let mut label_attr: Option<String> = None;
    let mut flags: u32 = u32::from(ifa.ifa_flags) | IFA_F_PERMANENT;

    for attr in attrs {
        match attr.rta_type {
            IFA_ADDRESS => match parse_ip_exact(ifa.ifa_family, attr.value) {
                Ok(ip) => addr_attr = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            IFA_LOCAL => match parse_ip_exact(ifa.ifa_family, attr.value) {
                Ok(ip) => local_attr = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            IFA_LABEL => {
                let raw = attr.value.split(|&b| b == 0).next().unwrap_or(&[]);
                let Ok(s) = core::str::from_utf8(raw) else {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                };
                if s.len() > MAX_IFNAME_LEN {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                label_attr = Some(s.to_string());
            }
            IFA_FLAGS => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                flags = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            _ => {}
        }
    }

    let Some(primary_ip) = local_attr.or(addr_attr) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    let is_v4 = ifa.ifa_family == AF_INET as u8;
    let new_addr = InterfaceAddr {
        addr: addr_attr.unwrap_or(primary_ip),
        local: if is_v4 {
            Some(local_attr.unwrap_or(primary_ip))
        } else {
            local_attr
        },
        prefix_len: ifa.ifa_prefixlen,
        scope: ifa.ifa_scope,
        flags,
        label: label_attr,
    };

    let replace = (req.nlmsg_flags & NLM_F_REPLACE) != 0;
    let excl = (req.nlmsg_flags & NLM_F_EXCL) != 0;

    match ifaces.nl_add_addr(ifa.ifa_index, new_addr, replace, excl) {
        Ok(change) => {
            let (grp, notif_pid, notif_seq) = if is_v4 {
                (RTMGRP_IPV4_IFADDR, port_id, req.nlmsg_seq)
            } else {
                (RTMGRP_IPV6_IFADDR, 0, 0)
            };
            broadcasts.push((
                grp,
                encode_addr_msg(
                    RTM_NEWADDR,
                    change.ifindex,
                    &change.addr,
                    0,
                    notif_seq,
                    notif_pid,
                ),
            ));

            if let Some((prefix_route, had_other)) = change.prefix_route {
                let route_grp = if is_v4 {
                    RTMGRP_IPV4_ROUTE
                } else {
                    RTMGRP_IPV6_ROUTE
                };
                let route_flags = if had_other {
                    NLM_F_CREATE
                } else {
                    NLM_F_EXCL | NLM_F_CREATE
                };
                broadcasts.push((
                    route_grp,
                    encode_route_msg(RTM_NEWROUTE, &prefix_route, route_flags, 0, 0),
                ));
            }

            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_deladdr(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
) {
    let Ok(ifa) = IfAddrMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    if ifa.ifa_family != AF_INET as u8 && ifa.ifa_family != AF_INET6 as u8 {
        responses.push(build_error_msg(req, port_id, -net_errno::EOPNOTSUPP.raw()));
        return;
    }
    let Ok(attrs) = parse_rtattrs(&payload[IfAddrMsg::LEN..]) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let mut addr_attr: Option<IpAddr> = None;
    let mut local_attr: Option<IpAddr> = None;
    for attr in attrs {
        match attr.rta_type {
            IFA_ADDRESS => match parse_ip_exact(ifa.ifa_family, attr.value) {
                Ok(ip) => addr_attr = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            IFA_LOCAL => match parse_ip_exact(ifa.ifa_family, attr.value) {
                Ok(ip) => local_attr = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            _ => {}
        }
    }

    let Some(target_ip) = local_attr.or(addr_attr) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    let is_v4 = ifa.ifa_family == AF_INET as u8;

    match ifaces.nl_del_addr(ifa.ifa_index, target_ip, ifa.ifa_prefixlen) {
        Ok(change) => {
            let (grp, notif_pid, notif_seq) = if is_v4 {
                (RTMGRP_IPV4_IFADDR, port_id, req.nlmsg_seq)
            } else {
                (RTMGRP_IPV6_IFADDR, 0, 0)
            };
            broadcasts.push((
                grp,
                encode_addr_msg(
                    RTM_DELADDR,
                    change.ifindex,
                    &change.addr,
                    0,
                    notif_seq,
                    notif_pid,
                ),
            ));

            if let Some((prefix_route, _)) = change.prefix_route {
                let route_grp = if is_v4 {
                    RTMGRP_IPV4_ROUTE
                } else {
                    RTMGRP_IPV6_ROUTE
                };
                broadcasts.push((
                    route_grp,
                    encode_route_msg(RTM_DELROUTE, &prefix_route, 0, 0, 0),
                ));
            }

            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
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
    for route in ifaces.nl_routes(family_filter) {
        let msg = encode_route_msg(RTM_NEWROUTE, &route, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn handle_newroute(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
) {
    let Ok(rtm) = RtMsg::from_bytes(payload) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };
    if rtm.rtm_family != AF_INET as u8 && rtm.rtm_family != AF_INET6 as u8 {
        responses.push(build_error_msg(req, port_id, -net_errno::EOPNOTSUPP.raw()));
        return;
    }
    if rtm.rtm_type == RTN_UNSPEC || rtm.rtm_type > RTN_MAX {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    }

    let max_prefix = if rtm.rtm_family == AF_INET as u8 {
        32
    } else {
        128
    };
    if rtm.rtm_dst_len > max_prefix {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    }

    let Ok(attrs) = parse_rtattrs(&payload[RtMsg::LEN..]) else {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    };

    let mut dst: Option<IpAddr> = None;
    let mut gateway: Option<IpAddr> = None;
    let mut prefsrc: Option<IpAddr> = None;
    let mut oif: u32 = 0;
    let mut priority: u32 = 0;
    let mut table: u32 = if rtm.rtm_table != 0 {
        u32::from(rtm.rtm_table)
    } else {
        RT_TABLE_MAIN
    };

    for attr in attrs {
        match attr.rta_type {
            RTA_DST => match parse_route_ip_attr(rtm.rtm_family, attr.value) {
                Ok(ip) => dst = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            RTA_GATEWAY => match parse_route_ip_attr(rtm.rtm_family, attr.value) {
                Ok(ip) => gateway = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            RTA_PREFSRC => match parse_route_ip_attr(rtm.rtm_family, attr.value) {
                Ok(ip) => prefsrc = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            RTA_OIF => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                let raw = i32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
                if raw <= 0 {
                    responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
                    return;
                }
                oif = raw as u32;
            }
            RTA_PRIORITY => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                priority = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            RTA_TABLE => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                table = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            _ => {}
        }
    }

    // Reject unsupported route types (and reject types combined with nexthop attrs).
    if matches!(
        rtm.rtm_type,
        RTN_BLACKHOLE | RTN_UNREACHABLE | RTN_PROHIBIT | RTN_THROW | RTN_NAT | RTN_XRESOLVE
    ) {
        let err = if oif != 0 || gateway.is_some() {
            Errno::EINVAL
        } else {
            net_errno::EOPNOTSUPP
        };
        responses.push(build_error_msg(req, port_id, -err.raw()));
        return;
    }

    if rtm.rtm_dst_len > 0 && dst.is_none() {
        responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
        return;
    }

    let normalized_dst = if rtm.rtm_dst_len == 0 {
        None
    } else {
        dst.map(|ip| mask_ip_prefix(ip, rtm.rtm_dst_len))
    };

    let route = RouteEntry {
        family: rtm.rtm_family,
        dst: normalized_dst,
        dst_len: rtm.rtm_dst_len,
        gateway,
        prefsrc,
        oif,
        table,
        protocol: if rtm.rtm_protocol != 0 {
            rtm.rtm_protocol
        } else {
            RTPROT_BOOT
        },
        scope: if rtm.rtm_scope != 0 {
            rtm.rtm_scope
        } else {
            RT_SCOPE_UNIVERSE
        },
        route_type: if rtm.rtm_type != 0 {
            rtm.rtm_type
        } else {
            RTN_UNICAST
        },
        priority,
        flags: rtm.rtm_flags,
    };

    let replace = (req.nlmsg_flags & NLM_F_REPLACE) != 0;
    let onlink = (rtm.rtm_flags & RTNH_F_ONLINK) != 0;

    match ifaces.nl_add_route(route, replace, onlink) {
        Ok((installed, replaced, had_same_dst)) => {
            let grp = if installed.family == AF_INET as u8 {
                RTMGRP_IPV4_ROUTE
            } else {
                RTMGRP_IPV6_ROUTE
            };
            let notif_flags = if replaced {
                NLM_F_REPLACE
            } else if had_same_dst {
                NLM_F_CREATE
            } else {
                NLM_F_EXCL | NLM_F_CREATE
            };
            broadcasts.push((
                grp,
                encode_route_msg(
                    RTM_NEWROUTE,
                    &installed,
                    notif_flags,
                    req.nlmsg_seq,
                    port_id,
                ),
            ));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_delroute(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
    broadcasts: &mut Vec<(u32, Vec<u8>)>,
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

    let mut dst: Option<IpAddr> = None;
    let mut gateway: Option<IpAddr> = None;
    let mut oif: Option<u32> = None;
    let mut priority: Option<u32> = None;
    let mut table: u32 = if rtm.rtm_table != 0 {
        u32::from(rtm.rtm_table)
    } else {
        RT_TABLE_MAIN
    };

    for attr in attrs {
        match attr.rta_type {
            RTA_DST => match parse_route_ip_attr(rtm.rtm_family, attr.value) {
                Ok(ip) => dst = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            RTA_GATEWAY => match parse_route_ip_attr(rtm.rtm_family, attr.value) {
                Ok(ip) => gateway = Some(ip),
                Err(err) => {
                    responses.push(build_error_msg(req, port_id, -err.raw()));
                    return;
                }
            },
            RTA_OIF => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                let raw = i32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
                if raw > 0 {
                    oif = Some(raw as u32);
                }
            }
            RTA_PRIORITY => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                priority = Some(u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]));
            }
            RTA_TABLE => {
                if attr.value.len() < 4 {
                    responses.push(build_error_msg(req, port_id, -Errno::EINVAL.raw()));
                    return;
                }
                table = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            _ => {}
        }
    }

    let normalized_dst = if rtm.rtm_dst_len == 0 {
        None
    } else {
        dst.map(|ip| mask_ip_prefix(ip, rtm.rtm_dst_len))
    };

    match ifaces.nl_del_route(
        rtm.rtm_family,
        normalized_dst,
        rtm.rtm_dst_len,
        table,
        oif,
        gateway,
        priority,
        rtm.rtm_type,
    ) {
        Ok(removed) => {
            let grp = if removed.family == AF_INET as u8 {
                RTMGRP_IPV4_ROUTE
            } else {
                RTMGRP_IPV6_ROUTE
            };
            broadcasts.push((
                grp,
                encode_route_msg(RTM_DELROUTE, &removed, 0, req.nlmsg_seq, port_id),
            ));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_getrule_dump(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    // Support both 1-byte `rtgenmsg` and full 12-byte `fib_rule_hdr` / `rtmsg`.
    let family_filter = payload.first().copied().unwrap_or(AF_UNSPEC as u8);

    let mut batch = Vec::new();
    for rule in ifaces.nl_rules(family_filter) {
        let msg = encode_newrule(&rule, NLM_F_MULTI, req.nlmsg_seq, port_id);
        push_or_flush_batch(&mut batch, &msg, responses);
    }
    if !batch.is_empty() {
        responses.push(batch);
    }
    responses.push(build_done_msg(req.nlmsg_seq, port_id));
}

fn parse_fib_rule(payload: &[u8], is_delete: bool) -> Result<FibRuleEntry, Errno> {
    let hdr = RtMsg::from_bytes(payload)?;
    if hdr.rtm_family != AF_INET as u8 && hdr.rtm_family != AF_INET6 as u8 {
        return Err(net_errno::EOPNOTSUPP);
    }
    let attrs = parse_rtattrs(&payload[RtMsg::LEN..])?;
    let mut table = u32::from(hdr.rtm_table);
    let mut priority: u32 = 0;
    let mut dst: Option<IpAddr> = None;
    let mut src: Option<IpAddr> = None;

    for attr in attrs {
        match attr.rta_type {
            FRA_TABLE => {
                if attr.value.len() < 4 {
                    return Err(Errno::EINVAL);
                }
                table = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            FRA_PRIORITY => {
                if attr.value.len() < 4 {
                    return Err(Errno::EINVAL);
                }
                priority = u32::from_ne_bytes([
                    attr.value[0],
                    attr.value[1],
                    attr.value[2],
                    attr.value[3],
                ]);
            }
            FRA_DST => {
                dst = Some(parse_ip_exact(hdr.rtm_family, attr.value)?);
            }
            FRA_SRC => {
                src = Some(parse_ip_exact(hdr.rtm_family, attr.value)?);
            }
            _ => {}
        }
    }

    Ok(FibRuleEntry {
        family: hdr.rtm_family,
        dst_len: hdr.rtm_dst_len,
        src_len: hdr.rtm_src_len,
        table,
        action: if hdr.rtm_type != 0 || is_delete {
            hdr.rtm_type
        } else {
            FR_ACT_TO_TBL
        },
        priority,
        dst,
        src,
    })
}

fn handle_newrule(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let rule = match parse_fib_rule(payload, false) {
        Ok(r) => r,
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
            return;
        }
    };
    let excl = (req.nlmsg_flags & NLM_F_EXCL) != 0;
    match ifaces.nl_add_rule(rule, excl) {
        Ok(()) => {
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn handle_delrule(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    let rule = match parse_fib_rule(payload, true) {
        Ok(r) => r,
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
            return;
        }
    };
    match ifaces.nl_del_rule(&rule) {
        Ok(()) => {
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}

fn encode_newrule(rule: &FibRuleEntry, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(RTM_NEWRULE, flags, seq, pid);
    // `struct fib_rule_hdr` has the exact same 12-byte layout as `struct rtmsg`.
    let hdr = RtMsg {
        rtm_family: rule.family,
        rtm_dst_len: rule.dst_len,
        rtm_src_len: rule.src_len,
        rtm_tos: 0,
        rtm_table: if rule.table <= 255 {
            rule.table as u8
        } else {
            0
        },
        rtm_protocol: 0,
        rtm_scope: 0,
        rtm_type: rule.action,
        rtm_flags: 0,
    };
    b.push_payload(&hdr.to_bytes());
    b.push_attr_u32(FRA_TABLE, rule.table);
    if rule.priority != 0 {
        b.push_attr_u32(FRA_PRIORITY, rule.priority);
    }
    if let Some(dst) = rule.dst {
        push_ip_attr(&mut b, FRA_DST, dst);
    }
    if let Some(src) = rule.src {
        push_ip_attr(&mut b, FRA_SRC, src);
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

    match ifaces.nl_lookup_route(target) {
        Some(mut resolved) => {
            resolved.dst = Some(target);
            resolved.dst_len = match target {
                IpAddr::V4(_) => 32,
                IpAddr::V6(_) => 128,
            };
            resolved.flags |= RTM_F_CLONED;
            responses.push(encode_route_msg(
                RTM_NEWROUTE,
                &resolved,
                0,
                req.nlmsg_seq,
                port_id,
            ));
            if (req.nlmsg_flags & NLM_F_ACK) != 0 {
                responses.push(build_error_msg(req, port_id, 0));
            }
        }
        None => {
            responses.push(build_error_msg(req, port_id, -net_errno::ENETUNREACH.raw()));
        }
    }
}

fn parse_ip_exact(family: u8, bytes: &[u8]) -> Result<IpAddr, Errno> {
    match u16::from(family) {
        AF_INET if bytes.len() == 4 => Ok(IpAddr::V4(Ipv4Addr::new(
            bytes[0], bytes[1], bytes[2], bytes[3],
        ))),
        AF_INET6 if bytes.len() == 16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Ok(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        _ => Err(Errno::EINVAL),
    }
}

/// Parse `RTA_DST` / `RTA_GATEWAY` / `RTA_PREFSRC` in route mutations.
///
/// Linux's nla policy returns `ERANGE` when an address attribute's length does not match
/// the `rtm_family` address length.
fn parse_route_ip_attr(family: u8, bytes: &[u8]) -> Result<IpAddr, Errno> {
    match u16::from(family) {
        AF_INET if bytes.len() == 4 => Ok(IpAddr::V4(Ipv4Addr::new(
            bytes[0], bytes[1], bytes[2], bytes[3],
        ))),
        AF_INET6 if bytes.len() == 16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Ok(IpAddr::V6(Ipv6Addr::from(octets)))
        }
        AF_INET | AF_INET6 => Err(Errno::ERANGE),
        _ => Err(net_errno::EOPNOTSUPP),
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

fn encode_addr_msg(
    msg_type: u16,
    ifindex: u32,
    addr: &InterfaceAddr,
    flags: u16,
    seq: u32,
    pid: u32,
) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(msg_type, flags, seq, pid);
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

fn encode_route_msg(msg_type: u16, route: &RouteEntry, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
    let mut b = NetlinkMsgBuilder::new(msg_type, flags, seq, pid);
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
