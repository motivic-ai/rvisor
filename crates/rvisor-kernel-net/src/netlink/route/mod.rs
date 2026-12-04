//! `NETLINK_ROUTE` message handlers (`RTM_*LINK`, `RTM_*ADDR`, `RTM_*ROUTE`, `RTM_*RULE`).

mod addr;
mod encode;
mod fib;
mod link;

use rvisor_kernel_abi::errno::Errno;

use crate::iface::InterfaceTable;
use crate::netlink::wire::{
    NLM_F_ACK, NLM_F_DUMP, NLM_F_ROOT, NLMSG_MIN_TYPE, ParsedNetlinkMsg, RTM_DELADDR, RTM_DELLINK,
    RTM_DELROUTE, RTM_DELRULE, RTM_GETADDR, RTM_GETLINK, RTM_GETROUTE, RTM_GETRULE, RTM_NEWADDR,
    RTM_NEWLINK, RTM_NEWROUTE, RTM_NEWRULE, RTM_SETLINK,
};

pub use encode::{build_done_msg, build_error_msg};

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
                link::handle_getlink_dump(hdr, port_id, ifaces, responses);
            } else {
                link::handle_getlink_single(hdr, req.payload, port_id, ifaces, responses);
            }
        }
        RTM_NEWLINK | RTM_SETLINK => {
            link::handle_setlink(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELLINK => {
            link::handle_dellink(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_GETADDR => {
            if is_dump {
                addr::handle_getaddr_dump(hdr, req.payload, port_id, ifaces, responses);
            } else {
                responses.push(build_error_msg(hdr, port_id, -Errno::EOPNOTSUPP.raw()));
            }
        }
        RTM_NEWADDR => {
            addr::handle_newaddr(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELADDR => {
            addr::handle_deladdr(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_GETROUTE => {
            if is_dump {
                fib::handle_getroute_dump(hdr, req.payload, port_id, ifaces, responses);
            } else {
                fib::handle_getroute_single(hdr, req.payload, port_id, ifaces, responses);
            }
        }
        RTM_NEWROUTE => {
            fib::handle_newroute(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_DELROUTE => {
            fib::handle_delroute(hdr, req.payload, port_id, ifaces, responses, broadcasts);
        }
        RTM_GETRULE if is_dump => {
            fib::handle_getrule_dump(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_NEWRULE => {
            fib::handle_newrule(hdr, req.payload, port_id, ifaces, responses);
        }
        RTM_DELRULE => {
            fib::handle_delrule(hdr, req.payload, port_id, ifaces, responses);
        }
        _ => {
            responses.push(build_error_msg(hdr, port_id, -Errno::EOPNOTSUPP.raw()));
        }
    }
}
