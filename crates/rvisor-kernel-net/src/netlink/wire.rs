//! Exact Linux `AF_NETLINK` / `NETLINK_ROUTE` binary wire headers, attributes,
//! and 4-byte `NLMSG_ALIGN` / `NLA_ALIGN` encoding and decoding.

use rvisor_kernel_abi::errno::Errno;

// Netlink protocols (`include/uapi/linux/netlink.h`).
pub const NETLINK_ROUTE: i32 = 0;
pub const NETLINK_KOBJECT_UEVENT: i32 = 15;

// Multicast group bitmasks (`include/uapi/linux/rtnetlink.h`).
pub const RTMGRP_LINK: u32 = 1;
pub const RTMGRP_IPV4_IFADDR: u32 = 0x10;
pub const RTMGRP_IPV4_ROUTE: u32 = 0x40;
pub const RTMGRP_IPV6_IFADDR: u32 = 0x100;
pub const RTMGRP_IPV6_ROUTE: u32 = 0x400;

// Standard netlink control message types.
pub const NLMSG_NOOP: u16 = 1;
pub const NLMSG_ERROR: u16 = 2;
pub const NLMSG_DONE: u16 = 3;
pub const NLMSG_OVERRUN: u16 = 4;
pub const NLMSG_MIN_TYPE: u16 = 16;

// Netlink header flags.
pub const NLM_F_REQUEST: u16 = 0x0001;
pub const NLM_F_MULTI: u16 = 0x0002;
pub const NLM_F_ACK: u16 = 0x0004;
pub const NLM_F_ECHO: u16 = 0x0008;
pub const NLM_F_DUMP_INTR: u16 = 0x0010;
pub const NLM_F_DUMP_FILTERED: u16 = 0x0020;

pub const NLM_F_ROOT: u16 = 0x0100;
pub const NLM_F_MATCH: u16 = 0x0200;
pub const NLM_F_ATOMIC: u16 = 0x0400;
pub const NLM_F_DUMP: u16 = NLM_F_ROOT | NLM_F_MATCH;

// Netlink NEW/SET modifier flags (same bit positions as GET flags in Linux `netlink.h`).
pub const NLM_F_REPLACE: u16 = 0x0100;
pub const NLM_F_EXCL: u16 = 0x0200;
pub const NLM_F_CREATE: u16 = 0x0400;
pub const NLM_F_APPEND: u16 = 0x0800;

// Route netlink message types (`include/uapi/linux/rtnetlink.h`).
pub const RTM_NEWLINK: u16 = 16;
pub const RTM_DELLINK: u16 = 17;
pub const RTM_GETLINK: u16 = 18;
pub const RTM_SETLINK: u16 = 19;
pub const RTM_NEWADDR: u16 = 20;
pub const RTM_DELADDR: u16 = 21;
pub const RTM_GETADDR: u16 = 22;
pub const RTM_NEWROUTE: u16 = 24;
pub const RTM_DELROUTE: u16 = 25;
pub const RTM_GETROUTE: u16 = 26;
pub const RTM_NEWRULE: u16 = 32;
pub const RTM_DELRULE: u16 = 33;
pub const RTM_GETRULE: u16 = 34;

// Route message flags (`include/uapi/linux/rtnetlink.h`).
pub const RTNH_F_ONLINK: u32 = 4;
pub const RTM_F_CLONED: u32 = 0x200;

// Route types (`include/uapi/linux/rtnetlink.h`).
pub const RTN_UNSPEC: u8 = 0;
pub const RTN_UNICAST: u8 = 1;
pub const RTN_LOCAL: u8 = 2;
pub const RTN_BROADCAST: u8 = 3;
pub const RTN_ANYCAST: u8 = 4;
pub const RTN_MULTICAST: u8 = 5;
pub const RTN_BLACKHOLE: u8 = 6;
pub const RTN_UNREACHABLE: u8 = 7;
pub const RTN_PROHIBIT: u8 = 8;
pub const RTN_THROW: u8 = 9;
pub const RTN_NAT: u8 = 10;
pub const RTN_XRESOLVE: u8 = 11;
pub const RTN_MAX: u8 = 11;

// FIB rule actions and attributes (`include/uapi/linux/fib_rules.h`).
pub const FR_ACT_TO_TBL: u8 = 1;
pub const FRA_DST: u16 = 1;
pub const FRA_SRC: u16 = 2;
pub const FRA_PRIORITY: u16 = 6;
pub const FRA_TABLE: u16 = 15;

// Link attributes (`include/uapi/linux/if_link.h`).
pub const IFLA_UNSPEC: u16 = 0;
pub const IFLA_ADDRESS: u16 = 1;
pub const IFLA_BROADCAST: u16 = 2;
pub const IFLA_IFNAME: u16 = 3;
pub const IFLA_MTU: u16 = 4;
pub const IFLA_LINK: u16 = 5;
pub const IFLA_QDISC: u16 = 6;
pub const IFLA_STATS: u16 = 7;
pub const IFLA_TXQLEN: u16 = 13;
pub const IFLA_OPERSTATE: u16 = 16;
pub const IFLA_LINKMODE: u16 = 17;
pub const IFLA_GROUP: u16 = 27;

// Address attributes (`include/uapi/linux/if_addr.h`).
pub const IFA_UNSPEC: u16 = 0;
pub const IFA_ADDRESS: u16 = 1;
pub const IFA_LOCAL: u16 = 2;
pub const IFA_LABEL: u16 = 3;
pub const IFA_BROADCAST: u16 = 4;
pub const IFA_ANYCAST: u16 = 5;
pub const IFA_CACHEINFO: u16 = 6;
pub const IFA_FLAGS: u16 = 8;

// Route attributes (`include/uapi/linux/rtnetlink.h`).
pub const RTA_UNSPEC: u16 = 0;
pub const RTA_DST: u16 = 1;
pub const RTA_SRC: u16 = 2;
pub const RTA_IIF: u16 = 3;
pub const RTA_OIF: u16 = 4;
pub const RTA_GATEWAY: u16 = 5;
pub const RTA_PRIORITY: u16 = 6;
pub const RTA_PREFSRC: u16 = 7;
pub const RTA_METRICS: u16 = 8;
pub const RTA_TABLE: u16 = 15;

// Alignment constants (Linux `NLMSG_ALIGNTO` and `NLA_ALIGNTO` / `RTA_ALIGNTO`).
pub const NLMSG_ALIGNTO: usize = 4;
pub const NLA_ALIGNTO: usize = 4;

/// Round `len` up to the next 4-byte `NLMSG_ALIGN` boundary.
pub const fn nlmsg_align(len: usize) -> usize {
    (len + NLMSG_ALIGNTO - 1) & !(NLMSG_ALIGNTO - 1)
}

/// Round `len` up to the next 4-byte `NLA_ALIGN` / `RTA_ALIGN` boundary.
pub const fn nla_align(len: usize) -> usize {
    (len + NLA_ALIGNTO - 1) & !(NLA_ALIGNTO - 1)
}

/// Linux `struct nlmsghdr` (16 bytes, host byte order = little-endian on arm64/x86-64).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NlMsgHeader {
    pub nlmsg_len: u32,
    pub nlmsg_type: u16,
    pub nlmsg_flags: u16,
    pub nlmsg_seq: u32,
    pub nlmsg_pid: u32,
}

impl NlMsgHeader {
    pub const LEN: usize = 16;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0..4].copy_from_slice(&self.nlmsg_len.to_ne_bytes());
        buf[4..6].copy_from_slice(&self.nlmsg_type.to_ne_bytes());
        buf[6..8].copy_from_slice(&self.nlmsg_flags.to_ne_bytes());
        buf[8..12].copy_from_slice(&self.nlmsg_seq.to_ne_bytes());
        buf[12..16].copy_from_slice(&self.nlmsg_pid.to_ne_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            nlmsg_len: u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]),
            nlmsg_type: u16::from_ne_bytes([buf[4], buf[5]]),
            nlmsg_flags: u16::from_ne_bytes([buf[6], buf[7]]),
            nlmsg_seq: u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]),
            nlmsg_pid: u32::from_ne_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

/// Linux `struct nlmsgerr` (20 bytes: `i32 error` + echoed 16-byte `nlmsghdr`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct NlMsgErr {
    pub error: i32,
    pub msg: NlMsgHeader,
}

impl NlMsgErr {
    pub const LEN: usize = 20;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0..4].copy_from_slice(&self.error.to_ne_bytes());
        buf[4..20].copy_from_slice(&self.msg.to_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            error: i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]),
            msg: NlMsgHeader::from_bytes(&buf[4..20])?,
        })
    }
}

/// Linux `struct ifinfomsg` (16 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IfInfoMsg {
    pub ifi_family: u8,
    pub ifi_pad: u8,
    pub ifi_type: u16,
    pub ifi_index: i32,
    pub ifi_flags: u32,
    pub ifi_change: u32,
}

impl IfInfoMsg {
    pub const LEN: usize = 16;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0] = self.ifi_family;
        buf[1] = self.ifi_pad;
        buf[2..4].copy_from_slice(&self.ifi_type.to_ne_bytes());
        buf[4..8].copy_from_slice(&self.ifi_index.to_ne_bytes());
        buf[8..12].copy_from_slice(&self.ifi_flags.to_ne_bytes());
        buf[12..16].copy_from_slice(&self.ifi_change.to_ne_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            ifi_family: buf[0],
            ifi_pad: buf[1],
            ifi_type: u16::from_ne_bytes([buf[2], buf[3]]),
            ifi_index: i32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]),
            ifi_flags: u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]),
            ifi_change: u32::from_ne_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

/// Linux `struct ifaddrmsg` (8 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct IfAddrMsg {
    pub ifa_family: u8,
    pub ifa_prefixlen: u8,
    pub ifa_flags: u8,
    pub ifa_scope: u8,
    pub ifa_index: u32,
}

impl IfAddrMsg {
    pub const LEN: usize = 8;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0] = self.ifa_family;
        buf[1] = self.ifa_prefixlen;
        buf[2] = self.ifa_flags;
        buf[3] = self.ifa_scope;
        buf[4..8].copy_from_slice(&self.ifa_index.to_ne_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            ifa_family: buf[0],
            ifa_prefixlen: buf[1],
            ifa_flags: buf[2],
            ifa_scope: buf[3],
            ifa_index: u32::from_ne_bytes([buf[4], buf[5], buf[6], buf[7]]),
        })
    }
}

/// Linux `struct rtmsg` (12 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RtMsg {
    pub rtm_family: u8,
    pub rtm_dst_len: u8,
    pub rtm_src_len: u8,
    pub rtm_tos: u8,
    pub rtm_table: u8,
    pub rtm_protocol: u8,
    pub rtm_scope: u8,
    pub rtm_type: u8,
    pub rtm_flags: u32,
}

impl RtMsg {
    pub const LEN: usize = 12;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0] = self.rtm_family;
        buf[1] = self.rtm_dst_len;
        buf[2] = self.rtm_src_len;
        buf[3] = self.rtm_tos;
        buf[4] = self.rtm_table;
        buf[5] = self.rtm_protocol;
        buf[6] = self.rtm_scope;
        buf[7] = self.rtm_type;
        buf[8..12].copy_from_slice(&self.rtm_flags.to_ne_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            rtm_family: buf[0],
            rtm_dst_len: buf[1],
            rtm_src_len: buf[2],
            rtm_tos: buf[3],
            rtm_table: buf[4],
            rtm_protocol: buf[5],
            rtm_scope: buf[6],
            rtm_type: buf[7],
            rtm_flags: u32::from_ne_bytes([buf[8], buf[9], buf[10], buf[11]]),
        })
    }
}

/// Linux `struct rtattr` header (4 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RtAttrHeader {
    pub rta_len: u16,
    pub rta_type: u16,
}

impl RtAttrHeader {
    pub const LEN: usize = 4;

    pub fn to_bytes(self) -> [u8; Self::LEN] {
        let mut buf = [0u8; Self::LEN];
        buf[0..2].copy_from_slice(&self.rta_len.to_ne_bytes());
        buf[2..4].copy_from_slice(&self.rta_type.to_ne_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, Errno> {
        if buf.len() < Self::LEN {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            rta_len: u16::from_ne_bytes([buf[0], buf[1]]),
            rta_type: u16::from_ne_bytes([buf[2], buf[3]]),
        })
    }
}

/// Builder for a single Linux netlink message with 4-byte `NLA_ALIGN` attributes.
#[derive(Debug)]
pub struct NetlinkMsgBuilder {
    buf: Vec<u8>,
}

impl NetlinkMsgBuilder {
    pub fn new(msg_type: u16, flags: u16, seq: u32, pid: u32) -> Self {
        let hdr = NlMsgHeader {
            nlmsg_len: NlMsgHeader::LEN as u32,
            nlmsg_type: msg_type,
            nlmsg_flags: flags,
            nlmsg_seq: seq,
            nlmsg_pid: pid,
        };
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&hdr.to_bytes());
        Self { buf }
    }

    /// Append a fixed payload header (e.g. `ifinfomsg`, `ifaddrmsg`, `rtmsg`, `nlmsgerr`).
    pub fn push_payload(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        let pad = nlmsg_align(self.buf.len()) - self.buf.len();
        self.buf.resize(self.buf.len() + pad, 0);
    }

    /// Append a single `rtattr` (`rta_len = 4 + value.len()`, padded to 4-byte `NLA_ALIGN`).
    pub fn push_attr(&mut self, attr_type: u16, value: &[u8]) {
        let unaligned_len = RtAttrHeader::LEN + value.len();
        let hdr = RtAttrHeader {
            rta_len: unaligned_len as u16,
            rta_type: attr_type,
        };
        self.buf.extend_from_slice(&hdr.to_bytes());
        self.buf.extend_from_slice(value);
        let aligned = nla_align(unaligned_len);
        let pad = aligned - unaligned_len;
        if pad > 0 {
            self.buf.resize(self.buf.len() + pad, 0);
        }
    }

    pub fn push_attr_u8(&mut self, attr_type: u16, value: u8) {
        self.push_attr(attr_type, &[value]);
    }

    pub fn push_attr_u32(&mut self, attr_type: u16, value: u32) {
        self.push_attr(attr_type, &value.to_ne_bytes());
    }

    /// Append a NUL-terminated string attribute (used by `IFLA_IFNAME` and `IFA_LABEL`).
    pub fn push_attr_cstr(&mut self, attr_type: u16, value: &str) {
        let mut bytes = Vec::with_capacity(value.len() + 1);
        bytes.extend_from_slice(value.as_bytes());
        bytes.push(0);
        self.push_attr(attr_type, &bytes);
    }

    /// Finalize `nlmsg_len` and return the complete 4-byte aligned message bytes.
    pub fn finish(mut self) -> Vec<u8> {
        let total_len = self.buf.len() as u32;
        self.buf[0..4].copy_from_slice(&total_len.to_ne_bytes());
        let aligned = nlmsg_align(self.buf.len());
        if aligned > self.buf.len() {
            self.buf.resize(aligned, 0);
        }
        self.buf
    }

    /// Finalize and append this message directly into an aggregate multi-message buffer.
    pub fn finish_into(self, dst: &mut Vec<u8>) {
        let msg = self.finish();
        dst.extend_from_slice(&msg);
    }
}

/// Borrowed netlink message yielded by [`parse_netlink_messages`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ParsedNetlinkMsg<'a> {
    pub header: NlMsgHeader,
    pub payload: &'a [u8],
}

/// Parse one or more 4-byte-aligned netlink messages from a wire buffer.
pub fn parse_netlink_messages(buf: &[u8]) -> Result<Vec<ParsedNetlinkMsg<'_>>, Errno> {
    let mut out = Vec::new();
    let mut offset = 0usize;

    while offset < buf.len() {
        if buf.len() - offset < NlMsgHeader::LEN {
            if out.is_empty() {
                return Err(Errno::EINVAL);
            }
            break;
        }
        let header = NlMsgHeader::from_bytes(&buf[offset..])?;
        let msg_len = header.nlmsg_len as usize;
        if msg_len < NlMsgHeader::LEN || offset + msg_len > buf.len() {
            if out.is_empty() {
                return Err(Errno::EINVAL);
            }
            break;
        }
        let payload = &buf[offset + NlMsgHeader::LEN..offset + msg_len];
        out.push(ParsedNetlinkMsg { header, payload });
        let step = nlmsg_align(msg_len);
        if step == 0 {
            return Err(Errno::EINVAL);
        }
        offset = offset.saturating_add(step);
    }

    Ok(out)
}

/// Borrowed `rtattr` yielded by [`parse_rtattrs`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ParsedRtAttr<'a> {
    pub rta_type: u16,
    pub rta_len: u16,
    pub value: &'a [u8],
}

/// Parse 4-byte `NLA_ALIGN`-padded `rtattr` entries from a netlink attribute tail.
pub fn parse_rtattrs(buf: &[u8]) -> Result<Vec<ParsedRtAttr<'_>>, Errno> {
    let mut out = Vec::new();
    let mut offset = 0usize;

    while offset + RtAttrHeader::LEN <= buf.len() {
        let hdr = RtAttrHeader::from_bytes(&buf[offset..])?;
        let rta_len = hdr.rta_len as usize;
        if rta_len < RtAttrHeader::LEN || offset + rta_len > buf.len() {
            return Err(Errno::EINVAL);
        }
        let value = &buf[offset + RtAttrHeader::LEN..offset + rta_len];
        out.push(ParsedRtAttr {
            rta_type: hdr.rta_type,
            rta_len: hdr.rta_len,
            value,
        });
        let step = nla_align(rta_len);
        if step == 0 {
            return Err(Errno::EINVAL);
        }
        offset = offset.saturating_add(step);
    }

    Ok(out)
}
