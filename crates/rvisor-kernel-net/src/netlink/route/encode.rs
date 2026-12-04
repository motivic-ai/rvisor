//! Netlink route/link/addr/rule message encoding and IP attribute parsing helpers.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC};
use crate::iface::{FibRuleEntry, Interface, InterfaceAddr, RouteEntry};
use crate::netlink::wire::{
    FRA_DST, FRA_PRIORITY, FRA_SRC, FRA_TABLE, IFA_ADDRESS, IFA_FLAGS, IFA_LABEL, IFA_LOCAL,
    IFLA_ADDRESS, IFLA_BROADCAST, IFLA_IFNAME, IFLA_MTU, IFLA_OPERSTATE, IFLA_TXQLEN, IfAddrMsg,
    IfInfoMsg, NLM_F_MULTI, NLMSG_DONE, NLMSG_ERROR, NetlinkMsgBuilder, NlMsgErr, NlMsgHeader,
    RTA_DST, RTA_GATEWAY, RTA_OIF, RTA_PREFSRC, RTA_PRIORITY, RTA_TABLE, RTM_NEWLINK, RTM_NEWRULE,
    RtMsg,
};

/// Maximum bytes packed into a single multi-part response datagram before splitting.
const MAX_DUMP_DATAGRAM_BYTES: usize = 16 * 1024;

pub(super) fn parse_ip_exact(family: u8, bytes: &[u8]) -> Result<IpAddr, Errno> {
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
pub(super) fn parse_route_ip_attr(family: u8, bytes: &[u8]) -> Result<IpAddr, Errno> {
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
        _ => Err(Errno::EOPNOTSUPP),
    }
}

pub(super) fn push_or_flush_batch(batch: &mut Vec<u8>, msg: &[u8], responses: &mut Vec<Vec<u8>>) {
    if !batch.is_empty() && batch.len() + msg.len() > MAX_DUMP_DATAGRAM_BYTES {
        responses.push(core::mem::take(batch));
    }
    batch.extend_from_slice(msg);
}

pub(super) fn encode_newlink(iface: &Interface, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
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

pub(super) fn encode_addr_msg(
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

pub(super) fn encode_route_msg(
    msg_type: u16,
    route: &RouteEntry,
    flags: u16,
    seq: u32,
    pid: u32,
) -> Vec<u8> {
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

pub(super) fn encode_newrule(rule: &FibRuleEntry, flags: u16, seq: u32, pid: u32) -> Vec<u8> {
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
