//! `RTM_*LINK` handlers (`RTM_GETLINK`, `RTM_NEWLINK`, `RTM_SETLINK`, `RTM_DELLINK`).

use rvisor_kernel_abi::errno::Errno;

use crate::iface::{Interface, InterfaceTable};
use crate::netlink::wire::{
    IFLA_ADDRESS, IFLA_IFNAME, IFLA_MTU, IfInfoMsg, NLM_F_ACK, NLM_F_MULTI, NlMsgHeader,
    RTMGRP_LINK, parse_rtattrs,
};

use super::encode::{build_done_msg, build_error_msg, encode_newlink, push_or_flush_batch};

pub(super) fn handle_getlink_dump(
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

pub(super) fn handle_getlink_single(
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

pub(super) fn handle_setlink(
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

pub(super) fn handle_dellink(
    req: NlMsgHeader,
    payload: &[u8],
    port_id: u32,
    ifaces: &InterfaceTable,
    responses: &mut Vec<Vec<u8>>,
) {
    match resolve_link_target(payload, ifaces) {
        Ok(Some(_iface)) => {
            // Loopback and built-in interfaces cannot be deleted (Linux returns EOPNOTSUPP).
            responses.push(build_error_msg(req, port_id, -Errno::EOPNOTSUPP.raw()));
        }
        Ok(None) => {
            responses.push(build_error_msg(req, port_id, -Errno::ENODEV.raw()));
        }
        Err(err) => {
            responses.push(build_error_msg(req, port_id, -err.raw()));
        }
    }
}
