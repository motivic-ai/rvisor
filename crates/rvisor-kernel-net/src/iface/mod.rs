//! Interface and routing table for a sandbox (`lo`, `eth0`, IPv4/IPv6 addresses and routes).
//!
//! All state is plain owned data supporting mutable updates, deterministic binary
//! snapshot/restore, and clone renumbering (assigning a new [`JobId`] updates
//! `eth0`'s IPv6 address, MAC, and routes while preserving loopback and the fixed
//! local IPv4 address).

mod netlink_ops;
mod routing;
mod snapshot;

pub use routing::{default_fib_rules, mask_ip_prefix};
pub use snapshot::InterfaceTableSnapshot;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::RwLock;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC, SandboxEpoch, SnapshotError};
use crate::addr::{
    DEFAULT_LOCAL_IPV4_PREFIX_LEN, DEFAULT_PRIVATE_IPV6_PREFIX_LEN, Ipv6Prefix48, JobId,
    LOOPBACK_IPV4, LOOPBACK_IPV4_PREFIX_LEN, LOOPBACK_IPV6, LOOPBACK_IPV6_PREFIX_LEN,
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

/// A FIB policy routing rule entry (`RTM_GETRULE` / `RTM_NEWRULE` / `RTM_DELRULE`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FibRuleEntry {
    pub family: u8,
    pub dst_len: u8,
    pub src_len: u8,
    pub table: u32,
    pub action: u8,
    pub priority: u32,
    pub dst: Option<IpAddr>,
    pub src: Option<IpAddr>,
}

/// Outcome of a netlink address add/remove operation, including any implied prefix route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NlAddrChange {
    pub ifindex: u32,
    pub addr: InterfaceAddr,
    pub prefix_route: Option<(RouteEntry, bool)>,
}

/// Per-interface cap on guest-added `NETLINK_ROUTE` addresses (`RTM_NEWADDR`).
pub const MAX_NL_ADDRS_PER_IFACE: usize = 256;
/// Per-sandbox cap on `NETLINK_ROUTE` routing table entries (`RTM_NEWROUTE` / implied prefix routes).
pub const MAX_NL_ROUTES: usize = 4096;
/// Per-sandbox cap on `NETLINK_ROUTE` FIB policy rules (`RTM_NEWRULE`).
pub const MAX_NL_RULES: usize = 256;

/// Interior-mutable `NETLINK_ROUTE` state overlay so `&InterfaceTable` callers can perform
/// link/address/route/rule mutations without altering the fast-path `&[Interface]`/`&[RouteEntry]` API.
#[derive(Clone, Debug, Eq, PartialEq)]
struct RtNetlinkState {
    interfaces: Vec<Interface>,
    routes: Vec<RouteEntry>,
    rules: Vec<FibRuleEntry>,
}

/// Per-sandbox interface, address, and routing table.
pub struct InterfaceTable {
    identity: SandboxNetworkIdentity,
    interfaces: Vec<Interface>,
    routes: Vec<RouteEntry>,
    next_ifindex: u32,
    generation: u64,
    rt_state: RwLock<Option<RtNetlinkState>>,
}

impl Clone for InterfaceTable {
    fn clone(&self) -> Self {
        let rt = self.rt_state.read().unwrap().clone();
        Self {
            identity: self.identity,
            interfaces: self.interfaces.clone(),
            routes: self.routes.clone(),
            next_ifindex: self.next_ifindex,
            generation: self.generation,
            rt_state: RwLock::new(rt),
        }
    }
}

impl fmt::Debug for InterfaceTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InterfaceTable")
            .field("identity", &self.identity)
            .field("interfaces", &self.interfaces)
            .field("routes", &self.routes)
            .field("next_ifindex", &self.next_ifindex)
            .field("generation", &self.generation)
            .finish()
    }
}

impl PartialEq for InterfaceTable {
    fn eq(&self, other: &Self) -> bool {
        if core::ptr::eq(self, other) {
            return true;
        }
        if self.identity != other.identity
            || self.next_ifindex != other.next_ifindex
            || self.generation != other.generation
        {
            return false;
        }
        // Acquire both `rt_state` read guards in canonical address order to avoid AB-BA deadlock.
        let (a_guard, b_guard) = if (self as *const Self as usize) < (other as *const Self as usize)
        {
            let a = self.rt_state.read().unwrap();
            let b = other.rt_state.read().unwrap();
            (a, b)
        } else {
            let b = other.rt_state.read().unwrap();
            let a = self.rt_state.read().unwrap();
            (a, b)
        };
        let (a_ifaces, a_routes) = match a_guard.as_ref() {
            Some(st) => (&st.interfaces, &st.routes),
            None => (&self.interfaces, &self.routes),
        };
        let (b_ifaces, b_routes) = match b_guard.as_ref() {
            Some(st) => (&st.interfaces, &st.routes),
            None => (&other.interfaces, &other.routes),
        };
        if a_ifaces != b_ifaces || a_routes != b_routes {
            return false;
        }
        match (a_guard.as_ref(), b_guard.as_ref()) {
            (Some(a), Some(b)) => a.rules == b.rules,
            (Some(a), None) => a.rules == default_fib_rules(),
            (None, Some(b)) => default_fib_rules() == b.rules,
            (None, None) => true,
        }
    }
}

impl Eq for InterfaceTable {}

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
            rt_state: RwLock::new(None),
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

    /// Materialize any `NETLINK_ROUTE` overlay into `self.interfaces` / `self.routes` before
    /// running an `&mut self` mutation, preserving any non-default FIB rules afterward.
    fn with_materialized_mut<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved_rules = if let Some(st) = self.rt_state.get_mut().unwrap().take() {
            self.interfaces = st.interfaces;
            self.routes = st.routes;
            if st.rules != default_fib_rules() {
                Some(st.rules)
            } else {
                None
            }
        } else {
            None
        };
        let out = f(self);
        if let Some(rules) = saved_rules {
            *self.rt_state.get_mut().unwrap() = Some(RtNetlinkState {
                interfaces: self.interfaces.clone(),
                routes: self.routes.clone(),
                rules,
            });
        }
        out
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
        self.with_materialized_mut(|this| {
            if name.is_empty() || name.len() > MAX_IFNAME_LEN || name.contains('\0') {
                return Err(Errno::EINVAL);
            }
            if this.get_by_name(&name).is_some() {
                return Err(Errno::EEXIST);
            }
            let index = this.next_ifindex;
            this.next_ifindex = this.next_ifindex.checked_add(1).ok_or(Errno::ENOSPC)?;
            this.interfaces.push(Interface {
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
            this.generation += 1;
            Ok(index)
        })
    }

    /// Remove an interface and any routes pointing to it.
    pub fn remove_interface(&mut self, index: u32) -> Result<Interface, Errno> {
        self.with_materialized_mut(|this| {
            let pos = this
                .interfaces
                .iter()
                .position(|iface| iface.index == index)
                .ok_or(Errno::ENODEV)?;
            let removed = this.interfaces.remove(pos);
            this.routes.retain(|r| r.oif != index);
            this.generation += 1;
            Ok(removed)
        })
    }

    pub fn set_mtu(&mut self, index: u32, mtu: u32) -> Result<(), Errno> {
        if mtu < 68 {
            return Err(Errno::EINVAL);
        }
        self.with_materialized_mut(|this| {
            let iface = this.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
            iface.mtu = mtu;
            this.generation += 1;
            Ok(())
        })
    }

    pub fn set_flags(&mut self, index: u32, flags: u32) -> Result<(), Errno> {
        self.with_materialized_mut(|this| {
            let iface = this.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
            iface.flags = flags;
            if (flags & IFF_LOOPBACK) == 0 {
                iface.operstate = if (flags & IFF_UP) != 0 {
                    IF_OPER_UP
                } else {
                    IF_OPER_DOWN
                };
            }
            this.generation += 1;
            Ok(())
        })
    }

    pub fn add_addr(&mut self, index: u32, addr: InterfaceAddr) -> Result<(), Errno> {
        let max_prefix = match addr.addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if addr.prefix_len > max_prefix {
            return Err(Errno::EINVAL);
        }
        self.with_materialized_mut(|this| {
            let iface = this.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
            if iface
                .addrs
                .iter()
                .any(|a| a.addr == addr.addr && a.prefix_len == addr.prefix_len)
            {
                return Err(Errno::EEXIST);
            }
            iface.addrs.push(addr);
            this.generation += 1;
            Ok(())
        })
    }

    pub fn remove_addr(&mut self, index: u32, addr: IpAddr, prefix_len: u8) -> Result<(), Errno> {
        self.with_materialized_mut(|this| {
            let iface = this.get_by_index_mut(index).ok_or(Errno::ENODEV)?;
            let pos = iface
                .addrs
                .iter()
                .position(|a| a.addr == addr && a.prefix_len == prefix_len)
                .ok_or(Errno::ENOENT)?;
            iface.addrs.remove(pos);
            this.generation += 1;
            Ok(())
        })
    }

    /// Iterate `(ifindex, &InterfaceAddr)` filtered by `family` (`AF_UNSPEC` matches all).
    ///
    /// Matches Linux's `RTM_GETADDR` dump ordering: all IPv4 (`AF_INET`) addresses
    /// in interface order, followed by all IPv6 (`AF_INET6`) addresses in interface order.
    pub fn iter_addrs(&self, family_filter: u8) -> Vec<(u32, &InterfaceAddr)> {
        let mut out = Vec::new();
        if family_filter == AF_UNSPEC as u8 {
            for &fam in &[AF_INET as u8, AF_INET6 as u8] {
                for iface in &self.interfaces {
                    for addr in &iface.addrs {
                        if addr.family() == fam {
                            out.push((iface.index, addr));
                        }
                    }
                }
            }
        } else {
            for iface in &self.interfaces {
                for addr in &iface.addrs {
                    if addr.family() == family_filter {
                        out.push((iface.index, addr));
                    }
                }
            }
        }
        out
    }

    /// Renumber `eth0` and routing table entries for a cloned sandbox.
    ///
    /// Updates `eth0`'s sandbox IPv6 address and MAC address to match `new_job_id`,
    /// rewrites IPv6 routes referencing the old sandbox IPv6 address, preserves loopback,
    /// fixed local IPv4, and any netlink-configured addresses/routes/rules, and bumps the
    /// sandbox epoch.
    pub fn renumber_for_clone(&mut self, new_job_id: JobId) {
        self.with_materialized_mut(|this| {
            let old_ipv6 = this.identity.ipv6_addr;
            this.identity.renumber_for_clone(new_job_id);
            let new_ipv6 = this.identity.ipv6_addr;
            let new_mac = this.identity.mac;

            if let Some(eth0) = this.get_by_index_mut(ETH0_IFINDEX) {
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

            for route in &mut this.routes {
                if route.prefsrc == Some(IpAddr::V6(old_ipv6)) {
                    route.prefsrc = Some(IpAddr::V6(new_ipv6));
                }
                if route.dst == Some(IpAddr::V6(old_ipv6)) {
                    route.dst = Some(IpAddr::V6(new_ipv6));
                }
            }

            this.generation += 1;
        });
    }
}
