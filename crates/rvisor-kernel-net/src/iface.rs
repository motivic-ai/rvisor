//! Interface and routing table for a sandbox (`lo`, `eth0`, IPv4/IPv6 addresses and routes).
//!
//! All state is plain owned data supporting mutable updates, deterministic binary
//! snapshot/restore, and clone renumbering (assigning a new [`SandboxId`] updates
//! `eth0`'s IPv6 address, MAC, and routes while preserving loopback and the fixed
//! local IPv4 address).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC, SandboxEpoch, SnapshotError};
use crate::addr::{
    DEFAULT_LOCAL_IPV4_PREFIX_LEN, DEFAULT_PRIVATE_IPV6_PREFIX_LEN, Ipv6Prefix48, LOOPBACK_IPV4,
    LOOPBACK_IPV4_PREFIX_LEN, LOOPBACK_IPV6, LOOPBACK_IPV6_PREFIX_LEN, SandboxId,
    SandboxNetworkIdentity,
};

// Standard interface indices.
pub const LO_IFINDEX: u32 = 1;
pub const ETH0_IFINDEX: u32 = 2;

// Standard interface MTUs and queue lengths.
pub const DEFAULT_LO_MTU: u32 = 65536;
pub const DEFAULT_ETH0_MTU: u32 = 1500;
pub const DEFAULT_TXQLEN: u32 = 1000;

/// Maximum Linux interface name length excluding trailing NUL (`IFNAMSIZ - 1`).
pub const MAX_IFNAME_LEN: usize = 15;

// Linux `IFF_*` flags (`include/uapi/linux/if.h`).
pub const IFF_UP: u32 = 1 << 0;
pub const IFF_BROADCAST: u32 = 1 << 1;
pub const IFF_LOOPBACK: u32 = 1 << 3;
pub const IFF_RUNNING: u32 = 1 << 6;
pub const IFF_MULTICAST: u32 = 1 << 12;
pub const IFF_LOWER_UP: u32 = 1 << 16;

// Linux `ARPHRD_*` hardware types (`include/uapi/linux/if_arp.h`).
pub const ARPHRD_ETHER: u16 = 1;
pub const ARPHRD_LOOPBACK: u16 = 772;

// Linux `IF_OPER_*` operational states (`include/uapi/linux/if.h`).
pub const IF_OPER_UNKNOWN: u8 = 0;
pub const IF_OPER_DOWN: u8 = 2;
pub const IF_OPER_UP: u8 = 6;

// Linux `IFA_F_*` address flags (`include/uapi/linux/if_addr.h`).
pub const IFA_F_PERMANENT: u32 = 0x80;

// Linux route tables (`include/uapi/linux/rtnetlink.h`).
pub const RT_TABLE_UNSPEC: u32 = 0;
pub const RT_TABLE_MAIN: u32 = 254;
pub const RT_TABLE_LOCAL: u32 = 255;

// Linux route protocols (`include/uapi/linux/rtnetlink.h`).
pub const RTPROT_UNSPEC: u8 = 0;
pub const RTPROT_KERNEL: u8 = 2;
pub const RTPROT_BOOT: u8 = 3;
pub const RTPROT_STATIC: u8 = 4;

// Linux address/route scopes (`include/uapi/linux/rtnetlink.h`).
pub const RT_SCOPE_UNIVERSE: u8 = 0;
pub const RT_SCOPE_LINK: u8 = 253;
pub const RT_SCOPE_HOST: u8 = 254;

// Linux route types (`include/uapi/linux/rtnetlink.h`).
pub const RTN_UNSPEC: u8 = 0;
pub const RTN_UNICAST: u8 = 1;
pub const RTN_LOCAL: u8 = 2;
pub const RTN_BROADCAST: u8 = 3;

const IFACE_SNAP_MAGIC: [u8; 4] = *b"RVIF";
const IFACE_SNAP_VERSION: u32 = 1;

/// An IPv4 or IPv6 address configured on an interface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceAddr {
    pub addr: IpAddr,
    pub local: Option<IpAddr>,
    pub prefix_len: u8,
    pub scope: u8,
    pub flags: u32,
    pub label: Option<String>,
}

impl InterfaceAddr {
    pub fn family(&self) -> u8 {
        match self.addr {
            IpAddr::V4(_) => AF_INET as u8,
            IpAddr::V6(_) => AF_INET6 as u8,
        }
    }
}

/// Network interface description stored in [`InterfaceTable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Interface {
    pub index: u32,
    pub name: String,
    pub mtu: u32,
    pub flags: u32,
    pub arp_type: u16,
    pub mac: [u8; 6],
    pub broadcast: [u8; 6],
    pub operstate: u8,
    pub txqlen: u32,
    pub addrs: Vec<InterfaceAddr>,
}

/// IPv4 or IPv6 routing table entry.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RouteEntry {
    pub family: u8,
    /// Destination prefix (`None` when `dst_len == 0`, i.e., default route).
    pub dst: Option<IpAddr>,
    pub dst_len: u8,
    pub gateway: Option<IpAddr>,
    pub prefsrc: Option<IpAddr>,
    pub oif: u32,
    pub table: u32,
    pub protocol: u8,
    pub scope: u8,
    pub route_type: u8,
    pub priority: u32,
    pub flags: u32,
}

impl RouteEntry {
    fn matches_dst(&self, target: IpAddr) -> bool {
        match (self.family as u16, self.dst, target) {
            (AF_INET, None, IpAddr::V4(_)) => self.dst_len == 0,
            (AF_INET, Some(IpAddr::V4(net)), IpAddr::V4(ip)) => {
                if self.dst_len == 0 {
                    true
                } else if self.dst_len >= 32 {
                    net == ip
                } else {
                    let mask = !0u32 << (32 - self.dst_len);
                    (u32::from(net) & mask) == (u32::from(ip) & mask)
                }
            }
            (AF_INET6, None, IpAddr::V6(_)) => self.dst_len == 0,
            (AF_INET6, Some(IpAddr::V6(net)), IpAddr::V6(ip)) => {
                if self.dst_len == 0 {
                    true
                } else if self.dst_len >= 128 {
                    net == ip
                } else {
                    let mask = !0u128 << (128 - self.dst_len);
                    (u128::from(net) & mask) == (u128::from(ip) & mask)
                }
            }
            _ => false,
        }
    }
}

/// Per-sandbox interface, address, and routing table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceTable {
    identity: SandboxNetworkIdentity,
    interfaces: Vec<Interface>,
    routes: Vec<RouteEntry>,
    next_ifindex: u32,
    generation: u64,
}

impl InterfaceTable {
    /// Construct the standard sandbox interface and routing table (`lo` + `eth0`).
    pub fn new_sandbox_default(identity: SandboxNetworkIdentity, eth0_mtu: u32) -> Self {
        let mtu = if eth0_mtu == 0 {
            DEFAULT_ETH0_MTU
        } else {
            eth0_mtu
        };

        let lo = Interface {
            index: LO_IFINDEX,
            name: String::from("lo"),
            mtu: DEFAULT_LO_MTU,
            flags: IFF_UP | IFF_LOOPBACK | IFF_RUNNING,
            arp_type: ARPHRD_LOOPBACK,
            mac: [0; 6],
            broadcast: [0; 6],
            operstate: IF_OPER_UNKNOWN,
            txqlen: DEFAULT_TXQLEN,
            addrs: vec![
                InterfaceAddr {
                    addr: IpAddr::V4(LOOPBACK_IPV4),
                    local: Some(IpAddr::V4(LOOPBACK_IPV4)),
                    prefix_len: LOOPBACK_IPV4_PREFIX_LEN,
                    scope: RT_SCOPE_HOST,
                    flags: IFA_F_PERMANENT,
                    label: Some(String::from("lo")),
                },
                InterfaceAddr {
                    addr: IpAddr::V6(LOOPBACK_IPV6),
                    local: None,
                    prefix_len: LOOPBACK_IPV6_PREFIX_LEN,
                    scope: RT_SCOPE_HOST,
                    flags: IFA_F_PERMANENT,
                    label: None,
                },
            ],
        };

        let eth0 = Interface {
            index: ETH0_IFINDEX,
            name: String::from("eth0"),
            mtu,
            flags: IFF_UP | IFF_BROADCAST | IFF_RUNNING | IFF_MULTICAST,
            arp_type: ARPHRD_ETHER,
            mac: identity.mac,
            broadcast: [0xff; 6],
            operstate: IF_OPER_UP,
            txqlen: DEFAULT_TXQLEN,
            addrs: vec![
                InterfaceAddr {
                    addr: IpAddr::V4(identity.local_ipv4),
                    local: Some(IpAddr::V4(identity.local_ipv4)),
                    prefix_len: DEFAULT_LOCAL_IPV4_PREFIX_LEN,
                    scope: RT_SCOPE_UNIVERSE,
                    flags: IFA_F_PERMANENT,
                    label: Some(String::from("eth0")),
                },
                InterfaceAddr {
                    addr: IpAddr::V6(identity.ipv6_addr),
                    local: None,
                    prefix_len: DEFAULT_PRIVATE_IPV6_PREFIX_LEN,
                    scope: RT_SCOPE_UNIVERSE,
                    flags: IFA_F_PERMANENT,
                    label: None,
                },
            ],
        };

        let routes = vec![
            // IPv4 default egress route on eth0 (stack translates fixed local IPv4 onto egress port block).
            RouteEntry {
                family: AF_INET as u8,
                dst: None,
                dst_len: 0,
                gateway: None,
                prefsrc: Some(IpAddr::V4(identity.local_ipv4)),
                oif: ETH0_IFINDEX,
                table: RT_TABLE_MAIN,
                protocol: RTPROT_BOOT,
                scope: RT_SCOPE_LINK,
                route_type: RTN_UNICAST,
                priority: 0,
                flags: 0,
            },
            // IPv4 loopback local route.
            RouteEntry {
                family: AF_INET as u8,
                dst: Some(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 0))),
                dst_len: LOOPBACK_IPV4_PREFIX_LEN,
                gateway: None,
                prefsrc: Some(IpAddr::V4(LOOPBACK_IPV4)),
                oif: LO_IFINDEX,
                table: RT_TABLE_LOCAL,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_HOST,
                route_type: RTN_LOCAL,
                priority: 0,
                flags: 0,
            },
            // IPv4 local host address route on eth0.
            RouteEntry {
                family: AF_INET as u8,
                dst: Some(IpAddr::V4(identity.local_ipv4)),
                dst_len: 32,
                gateway: None,
                prefsrc: Some(IpAddr::V4(identity.local_ipv4)),
                oif: ETH0_IFINDEX,
                table: RT_TABLE_LOCAL,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_HOST,
                route_type: RTN_LOCAL,
                priority: 0,
                flags: 0,
            },
            // IPv6 private sandbox fabric /48 on-link route on eth0.
            RouteEntry {
                family: AF_INET6 as u8,
                dst: Some(IpAddr::V6(identity.private_prefix.network_addr())),
                dst_len: DEFAULT_PRIVATE_IPV6_PREFIX_LEN,
                gateway: None,
                prefsrc: Some(IpAddr::V6(identity.ipv6_addr)),
                oif: ETH0_IFINDEX,
                table: RT_TABLE_MAIN,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_UNIVERSE,
                route_type: RTN_UNICAST,
                priority: 256,
                flags: 0,
            },
            // IPv6 default route on eth0.
            RouteEntry {
                family: AF_INET6 as u8,
                dst: None,
                dst_len: 0,
                gateway: None,
                prefsrc: Some(IpAddr::V6(identity.ipv6_addr)),
                oif: ETH0_IFINDEX,
                table: RT_TABLE_MAIN,
                protocol: RTPROT_BOOT,
                scope: RT_SCOPE_UNIVERSE,
                route_type: RTN_UNICAST,
                priority: 1024,
                flags: 0,
            },
            // IPv6 loopback local route.
            RouteEntry {
                family: AF_INET6 as u8,
                dst: Some(IpAddr::V6(LOOPBACK_IPV6)),
                dst_len: LOOPBACK_IPV6_PREFIX_LEN,
                gateway: None,
                prefsrc: None,
                oif: LO_IFINDEX,
                table: RT_TABLE_LOCAL,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_HOST,
                route_type: RTN_LOCAL,
                priority: 0,
                flags: 0,
            },
            // IPv6 sandbox host local route on eth0.
            RouteEntry {
                family: AF_INET6 as u8,
                dst: Some(IpAddr::V6(identity.ipv6_addr)),
                dst_len: 128,
                gateway: None,
                prefsrc: None,
                oif: ETH0_IFINDEX,
                table: RT_TABLE_LOCAL,
                protocol: RTPROT_KERNEL,
                scope: RT_SCOPE_HOST,
                route_type: RTN_LOCAL,
                priority: 0,
                flags: 0,
            },
        ];

        Self {
            identity,
            interfaces: vec![lo, eth0],
            routes,
            next_ifindex: ETH0_IFINDEX + 1,
            generation: 1,
        }
    }

    pub fn identity(&self) -> SandboxNetworkIdentity {
        self.identity
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn interfaces(&self) -> &[Interface] {
        &self.interfaces
    }

    pub fn get_by_index(&self, index: u32) -> Option<&Interface> {
        self.interfaces.iter().find(|iface| iface.index == index)
    }

    pub fn get_by_index_mut(&mut self, index: u32) -> Option<&mut Interface> {
        self.interfaces
            .iter_mut()
            .find(|iface| iface.index == index)
    }

    pub fn get_by_name(&self, name: &str) -> Option<&Interface> {
        self.interfaces.iter().find(|iface| iface.name == name)
    }

    /// Add a new interface and return its assigned interface index.
    pub fn add_interface(
        &mut self,
        name: impl Into<String>,
        mtu: u32,
        flags: u32,
        arp_type: u16,
        mac: [u8; 6],
        broadcast: [u8; 6],
    ) -> Result<u32, Errno> {
        let name = name.into();
        if name.is_empty() || name.len() > MAX_IFNAME_LEN || name.contains('\0') {
            return Err(Errno::EINVAL);
        }
        if self.get_by_name(&name).is_some() {
            return Err(Errno::EEXIST);
        }
        let index = self.next_ifindex;
        self.next_ifindex = self.next_ifindex.checked_add(1).ok_or(Errno::ENOSPC)?;
        self.interfaces.push(Interface {
            index,
            name,
            mtu,
            flags,
            arp_type,
            mac,
            broadcast,
            operstate: if (flags & IFF_UP) != 0 {
                IF_OPER_UP
            } else {
                IF_OPER_DOWN
            },
            txqlen: DEFAULT_TXQLEN,
            addrs: Vec::new(),
        });
        self.generation += 1;
        Ok(index)
    }

    /// Remove an interface and any routes pointing to it.
    pub fn remove_interface(&mut self, index: u32) -> Result<Interface, Errno> {
        let pos = self
            .interfaces
            .iter()
            .position(|iface| iface.index == index)
            .ok_or(Errno::ENODEV)?;
        let removed = self.interfaces.remove(pos);
        self.routes.retain(|r| r.oif != index);
        self.generation += 1;
        Ok(removed)
    }

    pub fn set_mtu(&mut self, index: u32, mtu: u32) -> Result<(), Errno> {
        if mtu < 68 {
            return Err(Errno::EINVAL);
        }
        let iface = self.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
        iface.mtu = mtu;
        self.generation += 1;
        Ok(())
    }

    pub fn set_flags(&mut self, index: u32, flags: u32) -> Result<(), Errno> {
        let iface = self.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
        iface.flags = flags;
        if (flags & IFF_LOOPBACK) == 0 {
            iface.operstate = if (flags & IFF_UP) != 0 {
                IF_OPER_UP
            } else {
                IF_OPER_DOWN
            };
        }
        self.generation += 1;
        Ok(())
    }

    pub fn add_addr(&mut self, index: u32, addr: InterfaceAddr) -> Result<(), Errno> {
        let max_prefix = match addr.addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if addr.prefix_len > max_prefix {
            return Err(Errno::EINVAL);
        }
        let iface = self.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
        if iface
            .addrs
            .iter()
            .any(|a| a.addr == addr.addr && a.prefix_len == addr.prefix_len)
        {
            return Err(Errno::EEXIST);
        }
        iface.addrs.push(addr);
        self.generation += 1;
        Ok(())
    }

    pub fn remove_addr(&mut self, index: u32, addr: IpAddr, prefix_len: u8) -> Result<(), Errno> {
        let iface = self.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
        let pos = iface
            .addrs
            .iter()
            .position(|a| a.addr == addr && a.prefix_len == prefix_len)
            .ok_or(Errno::ENOENT)?;
        iface.addrs.remove(pos);
        self.generation += 1;
        Ok(())
    }

    /// Iterate `(ifindex, &InterfaceAddr)` filtered by `family` (`AF_UNSPEC` matches all).
    pub fn iter_addrs(&self, family_filter: u8) -> Vec<(u32, &InterfaceAddr)> {
        let mut out = Vec::new();
        for iface in &self.interfaces {
            for addr in &iface.addrs {
                if family_filter == AF_UNSPEC as u8 || addr.family() == family_filter {
                    out.push((iface.index, addr));
                }
            }
        }
        out
    }

    pub fn routes(&self) -> &[RouteEntry] {
        &self.routes
    }

    pub fn iter_routes(&self, family_filter: u8) -> Vec<&RouteEntry> {
        self.routes
            .iter()
            .filter(|r| family_filter == AF_UNSPEC as u8 || r.family == family_filter)
            .collect()
    }

    pub fn add_route(&mut self, route: RouteEntry) -> Result<(), Errno> {
        if self.get_by_index(route.oif).is_none() {
            return Err(Errno::ENODEV);
        }
        let max_len = match route.family as u16 {
            AF_INET => 32,
            AF_INET6 => 128,
            _ => return Err(Errno::EINVAL),
        };
        if route.dst_len > max_len {
            return Err(Errno::EINVAL);
        }
        if self.routes.iter().any(|r| {
            r.family == route.family
                && r.dst == route.dst
                && r.dst_len == route.dst_len
                && r.table == route.table
                && r.priority == route.priority
        }) {
            return Err(Errno::EEXIST);
        }
        self.routes.push(route);
        self.generation += 1;
        Ok(())
    }

    pub fn remove_route(
        &mut self,
        family: u8,
        dst: Option<IpAddr>,
        dst_len: u8,
        table: u32,
    ) -> Result<(), Errno> {
        let pos = self
            .routes
            .iter()
            .position(|r| {
                r.family == family && r.dst == dst && r.dst_len == dst_len && r.table == table
            })
            .ok_or(Errno::ESRCH)?;
        self.routes.remove(pos);
        self.generation += 1;
        Ok(())
    }

    /// Remove every route in `table` that leaves through interface `oif`.
    pub fn remove_routes_via(&mut self, oif: u32, table: u32) {
        let before = self.routes.len();
        self.routes.retain(|r| !(r.oif == oif && r.table == table));
        if self.routes.len() != before {
            self.generation += 1;
        }
    }

    /// Longest-prefix match route lookup (prefers `RT_TABLE_LOCAL` over `RT_TABLE_MAIN`,
    /// then longest `dst_len`, then lowest `priority`).
    pub fn lookup_route(&self, target: IpAddr) -> Option<&RouteEntry> {
        self.routes
            .iter()
            .filter(|r| r.matches_dst(target))
            .max_by(|a, b| {
                let a_local = u8::from(a.table == RT_TABLE_LOCAL);
                let b_local = u8::from(b.table == RT_TABLE_LOCAL);
                a_local
                    .cmp(&b_local)
                    .then_with(|| a.dst_len.cmp(&b.dst_len))
                    .then_with(|| b.priority.cmp(&a.priority))
            })
    }

    /// Renumber `eth0` and routing table entries for a cloned sandbox.
    ///
    /// Updates `eth0`'s sandbox IPv6 address and MAC address to match `new_sandbox_id`,
    /// rewrites IPv6 routes referencing the old sandbox IPv6 address, preserves loopback
    /// and the fixed local IPv4 address, and bumps the sandbox epoch.
    pub fn renumber_for_clone(&mut self, new_sandbox_id: SandboxId) {
        let old_ipv6 = self.identity.ipv6_addr;
        self.identity.renumber_for_clone(new_sandbox_id);
        let new_ipv6 = self.identity.ipv6_addr;
        let new_mac = self.identity.mac;

        if let Some(eth0) = self.get_by_index_mut(ETH0_IFINDEX) {
            eth0.mac = new_mac;
            for addr in &mut eth0.addrs {
                if addr.addr == IpAddr::V6(old_ipv6) {
                    addr.addr = IpAddr::V6(new_ipv6);
                }
                if addr.local == Some(IpAddr::V6(old_ipv6)) {
                    addr.local = Some(IpAddr::V6(new_ipv6));
                }
            }
        }

        for route in &mut self.routes {
            if route.prefsrc == Some(IpAddr::V6(old_ipv6)) {
                route.prefsrc = Some(IpAddr::V6(new_ipv6));
            }
            if route.dst == Some(IpAddr::V6(old_ipv6)) {
                route.dst = Some(IpAddr::V6(new_ipv6));
            }
        }

        self.generation += 1;
    }

    /// Capture a plain-data snapshot of the interface and routing table.
    pub fn snapshot(&self) -> InterfaceTableSnapshot {
        InterfaceTableSnapshot {
            identity: self.identity,
            interfaces: self.interfaces.clone(),
            routes: self.routes.clone(),
            next_ifindex: self.next_ifindex,
            generation: self.generation,
        }
    }

    /// Restore in Resume mode (exact sandbox identity, IPv6, MAC, epoch, and routes preserved).
    pub fn restore_resume(snap: &InterfaceTableSnapshot) -> Self {
        Self {
            identity: snap.identity,
            interfaces: snap.interfaces.clone(),
            routes: snap.routes.clone(),
            next_ifindex: snap.next_ifindex,
            generation: snap.generation,
        }
    }

    /// Restore in Clone mode: restores all interfaces and routes, then renumbers `eth0` IPv6,
    /// MAC, and IPv6 route entries to `new_sandbox_id`.
    pub fn restore_clone(snap: &InterfaceTableSnapshot, new_sandbox_id: SandboxId) -> Self {
        let mut table = Self::restore_resume(snap);
        table.renumber_for_clone(new_sandbox_id);
        table
    }
}

/// Serializable plain-data snapshot of [`InterfaceTable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceTableSnapshot {
    pub identity: SandboxNetworkIdentity,
    pub interfaces: Vec<Interface>,
    pub routes: Vec<RouteEntry>,
    pub next_ifindex: u32,
    pub generation: u64,
}

impl InterfaceTableSnapshot {
    /// Deterministically encode this snapshot into little-endian bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(&IFACE_SNAP_MAGIC);
        out.extend_from_slice(&IFACE_SNAP_VERSION.to_le_bytes());
        out.extend_from_slice(&self.identity.sandbox_id.to_be_bytes());
        out.extend_from_slice(&self.identity.private_prefix.octets());
        out.extend_from_slice(&self.identity.control_prefix.octets());
        out.extend_from_slice(&self.identity.local_ipv4.octets());
        out.extend_from_slice(&self.identity.epoch.raw().to_le_bytes());
        out.extend_from_slice(&self.next_ifindex.to_le_bytes());
        out.extend_from_slice(&self.generation.to_le_bytes());

        out.extend_from_slice(&(self.interfaces.len() as u32).to_le_bytes());
        for iface in &self.interfaces {
            out.extend_from_slice(&iface.index.to_le_bytes());
            encode_str(&mut out, &iface.name);
            out.extend_from_slice(&iface.mtu.to_le_bytes());
            out.extend_from_slice(&iface.flags.to_le_bytes());
            out.extend_from_slice(&iface.arp_type.to_le_bytes());
            out.extend_from_slice(&iface.mac);
            out.extend_from_slice(&iface.broadcast);
            out.push(iface.operstate);
            out.extend_from_slice(&iface.txqlen.to_le_bytes());

            out.extend_from_slice(&(iface.addrs.len() as u32).to_le_bytes());
            for addr in &iface.addrs {
                encode_ip(&mut out, addr.addr);
                encode_opt_ip(&mut out, addr.local);
                out.push(addr.prefix_len);
                out.push(addr.scope);
                out.extend_from_slice(&addr.flags.to_le_bytes());
                match &addr.label {
                    Some(lbl) => {
                        out.push(1);
                        encode_str(&mut out, lbl);
                    }
                    None => out.push(0),
                }
            }
        }

        out.extend_from_slice(&(self.routes.len() as u32).to_le_bytes());
        for r in &self.routes {
            out.push(r.family);
            encode_opt_ip(&mut out, r.dst);
            out.push(r.dst_len);
            encode_opt_ip(&mut out, r.gateway);
            encode_opt_ip(&mut out, r.prefsrc);
            out.extend_from_slice(&r.oif.to_le_bytes());
            out.extend_from_slice(&r.table.to_le_bytes());
            out.push(r.protocol);
            out.push(r.scope);
            out.push(r.route_type);
            out.extend_from_slice(&r.priority.to_le_bytes());
            out.extend_from_slice(&r.flags.to_le_bytes());
        }

        out
    }

    /// Decode a snapshot produced by [`Self::encode`].
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut cur = Cursor::new(bytes);
        let magic = cur.read_array::<4>()?;
        if magic != IFACE_SNAP_MAGIC {
            return Err(SnapshotError::BadMagic);
        }
        let version = cur.read_u32()?;
        if version != IFACE_SNAP_VERSION {
            return Err(SnapshotError::UnsupportedVersion(version));
        }

        let sandbox_id = SandboxId::from_be_bytes(cur.read_array::<10>()?);
        let private_prefix = Ipv6Prefix48(cur.read_array::<6>()?);
        let control_prefix = Ipv6Prefix48(cur.read_array::<6>()?);
        let local_ipv4 = Ipv4Addr::from(cur.read_array::<4>()?);
        let epoch = SandboxEpoch(cur.read_u64()?);
        let identity = SandboxNetworkIdentity::new(
            sandbox_id,
            private_prefix,
            control_prefix,
            local_ipv4,
            epoch,
        );

        let next_ifindex = cur.read_u32()?;
        let generation = cur.read_u64()?;

        let iface_count = cur.read_u32()? as usize;
        let mut interfaces = Vec::with_capacity(iface_count.min(1024));
        for _ in 0..iface_count {
            let index = cur.read_u32()?;
            let name = cur.read_string()?;
            let mtu = cur.read_u32()?;
            let flags = cur.read_u32()?;
            let arp_type = cur.read_u16()?;
            let mac = cur.read_array::<6>()?;
            let broadcast = cur.read_array::<6>()?;
            let operstate = cur.read_u8()?;
            let txqlen = cur.read_u32()?;

            let addr_count = cur.read_u32()? as usize;
            let mut addrs = Vec::with_capacity(addr_count.min(64));
            for _ in 0..addr_count {
                let addr = cur.read_ip()?;
                let local = cur.read_opt_ip()?;
                let prefix_len = cur.read_u8()?;
                let scope = cur.read_u8()?;
                let addr_flags = cur.read_u32()?;
                let label = match cur.read_u8()? {
                    0 => None,
                    1 => Some(cur.read_string()?),
                    _ => return Err(SnapshotError::InvalidData("bad label tag")),
                };
                addrs.push(InterfaceAddr {
                    addr,
                    local,
                    prefix_len,
                    scope,
                    flags: addr_flags,
                    label,
                });
            }

            interfaces.push(Interface {
                index,
                name,
                mtu,
                flags,
                arp_type,
                mac,
                broadcast,
                operstate,
                txqlen,
                addrs,
            });
        }

        let route_count = cur.read_u32()? as usize;
        let mut routes = Vec::with_capacity(route_count.min(1024));
        for _ in 0..route_count {
            let family = cur.read_u8()?;
            let dst = cur.read_opt_ip()?;
            let dst_len = cur.read_u8()?;
            let gateway = cur.read_opt_ip()?;
            let prefsrc = cur.read_opt_ip()?;
            let oif = cur.read_u32()?;
            let table = cur.read_u32()?;
            let protocol = cur.read_u8()?;
            let scope = cur.read_u8()?;
            let route_type = cur.read_u8()?;
            let priority = cur.read_u32()?;
            let flags = cur.read_u32()?;
            routes.push(RouteEntry {
                family,
                dst,
                dst_len,
                gateway,
                prefsrc,
                oif,
                table,
                protocol,
                scope,
                route_type,
                priority,
                flags,
            });
        }

        Ok(Self {
            identity,
            interfaces,
            routes,
            next_ifindex,
            generation,
        })
    }
}

fn encode_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

fn encode_ip(out: &mut Vec<u8>, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            out.push(4);
            out.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            out.push(6);
            out.extend_from_slice(&v6.octets());
        }
    }
}

fn encode_opt_ip(out: &mut Vec<u8>, ip: Option<IpAddr>) {
    match ip {
        None => out.push(0),
        Some(addr) => encode_ip(out, addr),
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or(SnapshotError::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(SnapshotError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        let slice = self.read_bytes(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }

    fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_array::<1>()?[0])
    }

    fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        Ok(u16::from_le_bytes(self.read_array::<2>()?))
    }

    fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        Ok(u32::from_le_bytes(self.read_array::<4>()?))
    }

    fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        Ok(u64::from_le_bytes(self.read_array::<8>()?))
    }

    fn read_string(&mut self) -> Result<String, SnapshotError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| SnapshotError::InvalidData("non-UTF-8 interface string"))
    }

    fn read_ip(&mut self) -> Result<IpAddr, SnapshotError> {
        match self.read_u8()? {
            4 => Ok(IpAddr::V4(Ipv4Addr::from(self.read_array::<4>()?))),
            6 => Ok(IpAddr::V6(Ipv6Addr::from(self.read_array::<16>()?))),
            _ => Err(SnapshotError::InvalidData("bad IP address tag")),
        }
    }

    fn read_opt_ip(&mut self) -> Result<Option<IpAddr>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            4 => Ok(Some(IpAddr::V4(Ipv4Addr::from(self.read_array::<4>()?)))),
            6 => Ok(Some(IpAddr::V6(Ipv6Addr::from(self.read_array::<16>()?)))),
            _ => Err(SnapshotError::InvalidData("bad optional IP address tag")),
        }
    }
}
