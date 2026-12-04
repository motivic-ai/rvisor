//! `RTM_*ROUTE` and `RTM_*RULE` handlers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC};
use crate::iface::{
    FibRuleEntry, InterfaceTable, RT_SCOPE_UNIVERSE, RT_TABLE_MAIN, RTPROT_BOOT, RouteEntry,
    mask_ip_prefix,
};
use crate::netlink::wire::{
    FR_ACT_TO_TBL, FRA_DST, FRA_PRIORITY, FRA_SRC, FRA_TABLE, NLM_F_ACK, NLM_F_CREATE, NLM_F_EXCL,
    NLM_F_MULTI, NLM_F_REPLACE, NlMsgHeader, RTA_DST, RTA_GATEWAY, RTA_OIF, RTA_PREFSRC,
    RTA_PRIORITY, RTA_TABLE, RTM_DELROUTE, RTM_F_CLONED, RTM_NEWROUTE, RTMGRP_IPV4_ROUTE,
    RTMGRP_IPV6_ROUTE, RTN_BLACKHOLE, RTN_MAX, RTN_NAT, RTN_PROHIBIT, RTN_THROW, RTN_UNICAST,
    RTN_UNREACHABLE, RTN_UNSPEC, RTN_XRESOLVE, RTNH_F_ONLINK, RtMsg, parse_rtattrs,
};

use super::encode::{
    build_done_msg, build_error_msg, encode_newrule, encode_route_msg, parse_ip_exact,
    parse_route_ip_attr, push_or_flush_batch,
};

pub(super) fn handle_getroute_dump(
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

pub(super) fn handle_newroute(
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
        responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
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
            Errno::EOPNOTSUPP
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

pub(super) fn handle_delroute(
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
        responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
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

pub(super) fn handle_getroute_single(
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
        responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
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
            responses.push(build_error_msg(req, port_id, -Errno::ENETUNREACH.raw()));
        }
    }
}

pub(super) fn handle_getrule_dump(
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
        return Err(Errno::EOPNOTSUPP);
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

pub(super) fn handle_newrule(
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

pub(super) fn handle_delrule(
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
