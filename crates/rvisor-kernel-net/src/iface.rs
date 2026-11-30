//! Interface and routing table for a sandbox (`lo`, `eth0`, IPv4/IPv6 addresses and routes).
//!
//! All state is plain owned data supporting mutable updates, deterministic binary
//! snapshot/restore, and clone renumbering (assigning a new [`SandboxId`] updates
//! `eth0`'s IPv6 address, MAC, and routes while preserving loopback and the fixed
//! local IPv4 address).

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::RwLock;

use rvisor_kernel_abi::errno::Errno;

use crate::abi::{AF_INET, AF_INET6, AF_UNSPEC, SandboxEpoch, SnapshotError, net_errno};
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

/// Mask `ip` to its `prefix_len`-bit network prefix.
pub fn mask_ip_prefix(ip: IpAddr, prefix_len: u8) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => {
            if prefix_len == 0 {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else if prefix_len >= 32 {
                IpAddr::V4(v4)
            } else {
                let mask = !0u32 << (32 - prefix_len);
                IpAddr::V4(Ipv4Addr::from(u32::from(v4) & mask))
            }
        }
        IpAddr::V6(v6) => {
            if prefix_len == 0 {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            } else if prefix_len >= 128 {
                IpAddr::V6(v6)
            } else {
                let mask = !0u128 << (128 - prefix_len);
                IpAddr::V6(Ipv6Addr::from(u128::from(v6) & mask))
            }
        }
    }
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

/// Default Linux FIB rules (`local`, `main`, and IPv4 `default`).
pub fn default_fib_rules() -> Vec<FibRuleEntry> {
    vec![
        FibRuleEntry {
            family: AF_INET as u8,
            dst_len: 0,
            src_len: 0,
            table: 255,
            action: 1, // FR_ACT_TO_TBL
            priority: 0,
            dst: None,
            src: None,
        },
        FibRuleEntry {
            family: AF_INET as u8,
            dst_len: 0,
            src_len: 0,
            table: 254,
            action: 1,
            priority: 32766,
            dst: None,
            src: None,
        },
        FibRuleEntry {
            family: AF_INET as u8,
            dst_len: 0,
            src_len: 0,
            table: 253,
            action: 1,
            priority: 32767,
            dst: None,
            src: None,
        },
        FibRuleEntry {
            family: AF_INET6 as u8,
            dst_len: 0,
            src_len: 0,
            table: 255,
            action: 1,
            priority: 0,
            dst: None,
            src: None,
        },
        FibRuleEntry {
            family: AF_INET6 as u8,
            dst_len: 0,
            src_len: 0,
            table: 254,
            action: 1,
            priority: 32766,
            dst: None,
            src: None,
        },
    ]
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
        self.with_materialized_mut(|this| {
            if this.get_by_index(route.oif).is_none() {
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
            if this.routes.iter().any(|r| {
                r.family == route.family
                    && r.dst == route.dst
                    && r.dst_len == route.dst_len
                    && r.table == route.table
                    && r.priority == route.priority
            }) {
                return Err(Errno::EEXIST);
            }
            this.routes.push(route);
            this.generation += 1;
            Ok(())
        })
    }

    pub fn remove_route(
        &mut self,
        family: u8,
        dst: Option<IpAddr>,
        dst_len: u8,
        table: u32,
    ) -> Result<(), Errno> {
        self.with_materialized_mut(|this| {
            let pos = this
                .routes
                .iter()
                .position(|r| {
                    r.family == family && r.dst == dst && r.dst_len == dst_len && r.table == table
                })
                .ok_or(Errno::ESRCH)?;
            this.routes.remove(pos);
            this.generation += 1;
            Ok(())
        })
    }

    /// Remove every route in `table` that leaves through interface `oif`.
    pub fn remove_routes_via(&mut self, oif: u32, table: u32) {
        self.with_materialized_mut(|this| {
            let before = this.routes.len();
            this.routes.retain(|r| !(r.oif == oif && r.table == table));
            if this.routes.len() != before {
                this.generation += 1;
            }
        });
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
    /// rewrites IPv6 routes referencing the old sandbox IPv6 address, preserves loopback,
    /// fixed local IPv4, and any netlink-configured addresses/routes/rules, and bumps the
    /// sandbox epoch.
    pub fn renumber_for_clone(&mut self, new_sandbox_id: SandboxId) {
        self.with_materialized_mut(|this| {
            let old_ipv6 = this.identity.ipv6_addr;
            this.identity.renumber_for_clone(new_sandbox_id);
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

    /// Capture a plain-data snapshot of the interface and routing table.
    ///
    /// Netlink-mutated interfaces, addresses, and routes are included in the snapshot;
    /// custom FIB policy rules (`RTM_NEWRULE`) are transient and reset to the default
    /// rule set on restore.
    pub fn snapshot(&self) -> InterfaceTableSnapshot {
        let guard = self.rt_state.read().unwrap();
        let (interfaces, routes) = match guard.as_ref() {
            Some(st) => (st.interfaces.clone(), st.routes.clone()),
            None => (self.interfaces.clone(), self.routes.clone()),
        };
        InterfaceTableSnapshot {
            identity: self.identity,
            interfaces,
            routes,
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
            rt_state: RwLock::new(None),
        }
    }

    /// Restore in Clone mode: restores all interfaces and routes, then renumbers `eth0` IPv6,
    /// MAC, and IPv6 route entries to `new_sandbox_id`.
    pub fn restore_clone(snap: &InterfaceTableSnapshot, new_sandbox_id: SandboxId) -> Self {
        let mut table = Self::restore_resume(snap);
        table.renumber_for_clone(new_sandbox_id);
        table
    }

    // -------------------------------------------------------------------------
    // NETLINK_ROUTE query and mutation helpers (interior-mutable overlay)
    // -------------------------------------------------------------------------

    fn ensure_rt_state<'a>(&self, guard: &'a mut Option<RtNetlinkState>) -> &'a mut RtNetlinkState {
        guard.get_or_insert_with(|| RtNetlinkState {
            interfaces: self.interfaces.clone(),
            routes: self.routes.clone(),
            rules: default_fib_rules(),
        })
    }

    /// Snapshot of all interfaces visible to `NETLINK_ROUTE`, sorted by ascending index.
    pub fn nl_interfaces(&self) -> Vec<Interface> {
        let guard = self.rt_state.read().unwrap();
        let mut list = match guard.as_ref() {
            Some(st) => st.interfaces.clone(),
            None => self.interfaces.clone(),
        };
        list.sort_by_key(|i| i.index);
        list
    }

    pub fn nl_get_by_index(&self, index: u32) -> Option<Interface> {
        let guard = self.rt_state.read().unwrap();
        let slice = match guard.as_ref() {
            Some(st) => st.interfaces.as_slice(),
            None => self.interfaces.as_slice(),
        };
        slice.iter().find(|i| i.index == index).cloned()
    }

    pub fn nl_get_by_name(&self, name: &str) -> Option<Interface> {
        let guard = self.rt_state.read().unwrap();
        let slice = match guard.as_ref() {
            Some(st) => st.interfaces.as_slice(),
            None => self.interfaces.as_slice(),
        };
        slice.iter().find(|i| i.name == name).cloned()
    }

    /// Snapshot of addresses visible to `NETLINK_ROUTE`, ordered IPv4-first then IPv6.
    pub fn nl_addrs(&self, family_filter: u8) -> Vec<(u32, InterfaceAddr)> {
        let guard = self.rt_state.read().unwrap();
        let slice = match guard.as_ref() {
            Some(st) => st.interfaces.as_slice(),
            None => self.interfaces.as_slice(),
        };
        let mut out = Vec::new();
        if family_filter == AF_UNSPEC as u8 {
            for &fam in &[AF_INET as u8, AF_INET6 as u8] {
                for iface in slice {
                    for addr in &iface.addrs {
                        if addr.family() == fam {
                            out.push((iface.index, addr.clone()));
                        }
                    }
                }
            }
        } else {
            for iface in slice {
                for addr in &iface.addrs {
                    if addr.family() == family_filter {
                        out.push((iface.index, addr.clone()));
                    }
                }
            }
        }
        out
    }

    pub fn nl_routes(&self, family_filter: u8) -> Vec<RouteEntry> {
        let guard = self.rt_state.read().unwrap();
        let slice = match guard.as_ref() {
            Some(st) => st.routes.as_slice(),
            None => self.routes.as_slice(),
        };
        slice
            .iter()
            .filter(|r| family_filter == AF_UNSPEC as u8 || r.family == family_filter)
            .cloned()
            .collect()
    }

    pub fn nl_lookup_route(&self, target: IpAddr) -> Option<RouteEntry> {
        let guard = self.rt_state.read().unwrap();
        let slice = match guard.as_ref() {
            Some(st) => st.routes.as_slice(),
            None => self.routes.as_slice(),
        };
        slice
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
            .cloned()
    }

    pub fn nl_rules(&self, family_filter: u8) -> Vec<FibRuleEntry> {
        let guard = self.rt_state.read().unwrap();
        let rules: Vec<FibRuleEntry> = match guard.as_ref() {
            Some(st) => st.rules.clone(),
            None => default_fib_rules(),
        };
        rules
            .into_iter()
            .filter(|r| family_filter == AF_UNSPEC as u8 || r.family == family_filter)
            .collect()
    }

    /// Apply link attribute updates (`RTM_SETLINK` / `RTM_NEWLINK`).
    ///
    /// Returns `(updated_interface, changed)` where `changed` is `true` iff at least one
    /// requested field differed from the interface's previous value.
    #[allow(clippy::too_many_arguments)]
    pub fn nl_set_link(
        &self,
        ifindex: Option<u32>,
        lookup_name: Option<&str>,
        new_name: Option<&str>,
        new_mtu: Option<u32>,
        new_mac: Option<[u8; 6]>,
        ifi_flags: u32,
        ifi_change: u32,
    ) -> Result<(Interface, bool), Errno> {
        if let Some(mtu) = new_mtu
            && mtu < 68
        {
            return Err(Errno::EINVAL);
        }
        if let Some(name) = new_name
            && (name.is_empty() || name.len() > MAX_IFNAME_LEN || name.contains('\0'))
        {
            return Err(Errno::EINVAL);
        }

        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        let pos = if let Some(idx) = ifindex {
            st.interfaces.iter().position(|i| i.index == idx)
        } else if let Some(name) = lookup_name {
            st.interfaces.iter().position(|i| i.name == name)
        } else {
            None
        }
        .ok_or(Errno::ENODEV)?;

        if let Some(name) = new_name
            && st
                .interfaces
                .iter()
                .enumerate()
                .any(|(i, iface)| i != pos && iface.name == name)
        {
            return Err(Errno::EEXIST);
        }

        let iface = &mut st.interfaces[pos];
        let mut changed = false;

        if ifi_change != 0 {
            let updated_flags = (iface.flags & !ifi_change) | (ifi_flags & ifi_change);
            if updated_flags != iface.flags {
                iface.flags = updated_flags;
                if (iface.flags & IFF_LOOPBACK) == 0 {
                    iface.operstate = if (iface.flags & IFF_UP) != 0 {
                        IF_OPER_UP
                    } else {
                        IF_OPER_DOWN
                    };
                }
                changed = true;
            }
        }

        if let Some(name) = new_name
            && iface.name != name
        {
            iface.name = name.to_string();
            changed = true;
        }

        if let Some(mtu) = new_mtu
            && iface.mtu != mtu
        {
            iface.mtu = mtu;
            changed = true;
        }

        if let Some(mac) = new_mac
            && iface.mac != mac
        {
            iface.mac = mac;
            changed = true;
        }

        Ok((iface.clone(), changed))
    }

    /// Add or replace an interface address via `RTM_NEWADDR`, also installing its
    /// implied on-link prefix route when newly added.
    pub fn nl_add_addr(
        &self,
        ifindex: u32,
        addr: InterfaceAddr,
        replace: bool,
        excl: bool,
    ) -> Result<NlAddrChange, Errno> {
        let max_prefix = match addr.addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        if addr.prefix_len > max_prefix {
            return Err(Errno::EINVAL);
        }

        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        let iface = st
            .interfaces
            .iter_mut()
            .find(|i| i.index == ifindex)
            .ok_or(Errno::ENODEV)?;

        if let Some(existing) = iface
            .addrs
            .iter_mut()
            .find(|a| a.addr == addr.addr && a.prefix_len == addr.prefix_len)
        {
            if replace && !excl {
                *existing = addr.clone();
                return Ok(NlAddrChange {
                    ifindex,
                    addr,
                    prefix_route: None,
                });
            }
            return Err(Errno::EEXIST);
        }

        if iface.addrs.len() >= MAX_NL_ADDRS_PER_IFACE {
            return Err(Errno::ENOSPC);
        }

        // Check implied kernel prefix route capacity atomically before mutating `iface.addrs`.
        let family = addr.family();
        let needs_prefix_route = if addr.prefix_len > 0 {
            let prefix = mask_ip_prefix(addr.addr, addr.prefix_len);
            !st.routes.iter().any(|r| {
                r.family == family
                    && r.dst == Some(prefix)
                    && r.dst_len == addr.prefix_len
                    && r.oif == ifindex
                    && r.table == RT_TABLE_MAIN
            })
        } else {
            false
        };
        if needs_prefix_route && st.routes.len() >= MAX_NL_ROUTES {
            return Err(Errno::ENOSPC);
        }

        iface.addrs.push(addr.clone());

        // Install implied kernel prefix route if prefix_len > 0 and not already present on this link.
        let mut prefix_route = None;
        if needs_prefix_route {
            let prefix = mask_ip_prefix(addr.addr, addr.prefix_len);
            let had_other = st.routes.iter().any(|r| {
                r.family == family
                    && r.dst == Some(prefix)
                    && r.dst_len == addr.prefix_len
                    && r.table == RT_TABLE_MAIN
            });
            let is_v4 = matches!(addr.addr, IpAddr::V4(_));
            let route = RouteEntry {
                family,
                dst: Some(prefix),
                dst_len: addr.prefix_len,
                gateway: None,
                prefsrc: if is_v4 { Some(addr.addr) } else { None },
                oif: ifindex,
                table: RT_TABLE_MAIN,
                protocol: RTPROT_KERNEL,
                scope: if is_v4 {
                    RT_SCOPE_LINK
                } else {
                    RT_SCOPE_UNIVERSE
                },
                route_type: RTN_UNICAST,
                priority: if is_v4 { 0 } else { 256 },
                flags: 0,
            };
            st.routes.push(route.clone());
            prefix_route = Some((route, had_other));
        }

        Ok(NlAddrChange {
            ifindex,
            addr,
            prefix_route,
        })
    }

    /// Delete an interface address via `RTM_DELADDR`, removing its implied kernel prefix
    /// route if no other address on the interface shares that prefix.
    pub fn nl_del_addr(
        &self,
        ifindex: u32,
        addr: IpAddr,
        prefix_len: u8,
    ) -> Result<NlAddrChange, Errno> {
        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        let iface = st
            .interfaces
            .iter_mut()
            .find(|i| i.index == ifindex)
            .ok_or(Errno::ENODEV)?;

        let pos = iface
            .addrs
            .iter()
            .position(|a| a.addr == addr && a.prefix_len == prefix_len)
            .ok_or(net_errno::EADDRNOTAVAIL)?;

        let removed = iface.addrs.remove(pos);
        let family = removed.family();
        let prefix = mask_ip_prefix(removed.addr, removed.prefix_len);

        let still_has_prefix = removed.prefix_len > 0
            && iface.addrs.iter().any(|a| {
                a.family() == family
                    && a.prefix_len == removed.prefix_len
                    && mask_ip_prefix(a.addr, a.prefix_len) == prefix
            });

        let mut prefix_route = None;
        if removed.prefix_len > 0
            && !still_has_prefix
            && let Some(rpos) = st.routes.iter().position(|r| {
                r.family == family
                    && r.dst == Some(prefix)
                    && r.dst_len == removed.prefix_len
                    && r.oif == ifindex
                    && r.table == RT_TABLE_MAIN
                    && r.protocol == RTPROT_KERNEL
            })
        {
            let removed_route = st.routes.remove(rpos);
            prefix_route = Some((removed_route, false));
        }

        Ok(NlAddrChange {
            ifindex,
            addr: removed,
            prefix_route,
        })
    }

    /// Add or replace a route via `RTM_NEWROUTE`.
    ///
    /// Returns `(installed_route, replaced, had_same_dst_route)`.
    pub fn nl_add_route(
        &self,
        mut route: RouteEntry,
        replace: bool,
        onlink: bool,
    ) -> Result<(RouteEntry, bool, bool), Errno> {
        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        // Resolve or validate OIF and gateway reachability.
        if route.oif == 0 {
            let Some(gw) = route.gateway else {
                return Err(Errno::ENODEV);
            };
            let mut candidates: Vec<&Interface> = st.interfaces.iter().collect();
            candidates.sort_by_key(|i| i.index);
            let matched = candidates
                .into_iter()
                .find(|iface| gateway_on_link(iface, gw));
            let Some(iface) = matched else {
                return Err(net_errno::ENETUNREACH);
            };
            route.oif = iface.index;
        } else {
            let iface = st
                .interfaces
                .iter()
                .find(|i| i.index == route.oif)
                .ok_or(Errno::ENODEV)?;
            if let Some(gw) = route.gateway
                && !onlink
                && !gateway_on_link(iface, gw)
            {
                return Err(net_errno::ENETUNREACH);
            }
        }

        // Check for existing route matching key.
        let exact_pos = st.routes.iter().position(|r| {
            r.family == route.family
                && r.dst == route.dst
                && r.dst_len == route.dst_len
                && r.table == route.table
                && r.priority == route.priority
                && r.oif == route.oif
        });
        if let Some(pos) = exact_pos {
            if replace {
                st.routes[pos] = route.clone();
                return Ok((route, true, true));
            }
            return Err(Errno::EEXIST);
        }

        if replace
            && let Some(pos) = st.routes.iter().position(|r| {
                r.family == route.family
                    && r.dst == route.dst
                    && r.dst_len == route.dst_len
                    && r.table == route.table
                    && r.priority == route.priority
            })
        {
            st.routes[pos] = route.clone();
            return Ok((route, true, true));
        }

        if st.routes.len() >= MAX_NL_ROUTES {
            return Err(Errno::ENOSPC);
        }
        let had_same_dst = st.routes.iter().any(|r| {
            r.family == route.family
                && r.dst == route.dst
                && r.dst_len == route.dst_len
                && r.table == route.table
        });
        st.routes.push(route.clone());
        Ok((route, false, had_same_dst))
    }

    /// Remove the first route matching the `RTM_DELROUTE` criteria.
    #[allow(clippy::too_many_arguments)]
    pub fn nl_del_route(
        &self,
        family: u8,
        dst: Option<IpAddr>,
        dst_len: u8,
        table: u32,
        oif: Option<u32>,
        gateway: Option<IpAddr>,
        priority: Option<u32>,
        route_type: u8,
    ) -> Result<RouteEntry, Errno> {
        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        let pos = st
            .routes
            .iter()
            .position(|r| {
                if r.family != family || r.dst_len != dst_len || r.table != table {
                    return false;
                }
                if dst_len > 0 && r.dst != dst {
                    return false;
                }
                if let Some(want_oif) = oif
                    && want_oif != 0
                    && r.oif != want_oif
                {
                    return false;
                }
                if let Some(want_gw) = gateway
                    && r.gateway != Some(want_gw)
                {
                    return false;
                }
                if let Some(want_prio) = priority
                    && r.priority != want_prio
                {
                    return false;
                }
                // Linux ignores `rtm_type` on IPv6 route deletion, but checks it on IPv4 when non-zero.
                !(family == AF_INET as u8 && route_type != RTN_UNSPEC && r.route_type != route_type)
            })
            .ok_or(Errno::ESRCH)?;

        Ok(st.routes.remove(pos))
    }

    /// Add a FIB rule via `RTM_NEWRULE`.
    pub fn nl_add_rule(&self, rule: FibRuleEntry, excl: bool) -> Result<(), Errno> {
        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        if st.rules.iter().any(|r| r == &rule) {
            if excl {
                return Err(Errno::EEXIST);
            }
            return Ok(());
        }
        if st.rules.len() >= MAX_NL_RULES {
            return Err(Errno::ENOSPC);
        }
        st.rules.push(rule);
        st.rules.sort_by_key(|r| (r.family, r.priority));
        Ok(())
    }

    /// Delete a FIB rule via `RTM_DELRULE`.
    pub fn nl_del_rule(&self, rule: &FibRuleEntry) -> Result<(), Errno> {
        let mut guard = self.rt_state.write().unwrap();
        let st = self.ensure_rt_state(&mut guard);

        let pos = st
            .rules
            .iter()
            .position(|r| {
                r.family == rule.family
                    && r.dst_len == rule.dst_len
                    && r.src_len == rule.src_len
                    && (rule.table == 0 || r.table == rule.table)
                    && (rule.action == 0 || r.action == rule.action)
                    && (rule.priority == 0 || r.priority == rule.priority)
                    && (rule.dst.is_none() || r.dst == rule.dst)
                    && (rule.src.is_none() || r.src == rule.src)
            })
            .ok_or(Errno::ENOENT)?;

        st.rules.remove(pos);
        Ok(())
    }
}

fn gateway_on_link(iface: &Interface, gw: IpAddr) -> bool {
    if let IpAddr::V6(v6) = gw {
        // IPv6 link-local unicast (`fe80::/10`) is always on-link.
        let seg0 = v6.segments()[0];
        if (seg0 & 0xffc0) == 0xfe80 {
            return true;
        }
    }
    let gw_family = match gw {
        IpAddr::V4(_) => AF_INET as u8,
        IpAddr::V6(_) => AF_INET6 as u8,
    };
    iface.addrs.iter().any(|a| {
        a.family() == gw_family
            && a.prefix_len > 0
            && mask_ip_prefix(a.addr, a.prefix_len) == mask_ip_prefix(gw, a.prefix_len)
    })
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
