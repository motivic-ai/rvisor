use super::*;

impl RouteEntry {
    pub(super) fn matches_dst(&self, target: IpAddr) -> bool {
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

impl InterfaceTable {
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
}

pub(super) fn gateway_on_link(iface: &Interface, gw: IpAddr) -> bool {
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
