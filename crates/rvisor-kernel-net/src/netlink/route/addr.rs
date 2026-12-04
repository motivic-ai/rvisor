//! `RTM_*ADDR` handlers (`RTM_GETADDR`, `RTM_NEWADDR`, `RTM_DELADDR`).

use std::net::IpAddr;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC};
use crate::iface::{IFA_F_PERMANENT, InterfaceAddr, InterfaceTable, MAX_IFNAME_LEN};
use crate::netlink::wire::{
    IFA_ADDRESS, IFA_FLAGS, IFA_LABEL, IFA_LOCAL, IfAddrMsg, NLM_F_ACK, NLM_F_CREATE, NLM_F_EXCL,
    NLM_F_MULTI, NLM_F_REPLACE, NlMsgHeader, RTM_DELADDR, RTM_DELROUTE, RTM_NEWADDR, RTM_NEWROUTE,
    RTMGRP_IPV4_IFADDR, RTMGRP_IPV4_ROUTE, RTMGRP_IPV6_IFADDR, RTMGRP_IPV6_ROUTE, parse_rtattrs,
};

use super::encode::{
    build_done_msg, build_error_msg, encode_addr_msg, encode_route_msg, parse_ip_exact,
    push_or_flush_batch,
};

pub(super) fn handle_getaddr_dump(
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

pub(super) fn handle_newaddr(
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
        responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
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

pub(super) fn handle_deladdr(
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
        responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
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
