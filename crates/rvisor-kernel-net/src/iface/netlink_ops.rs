use super::routing::gateway_on_link;
use super::*;

impl InterfaceTable {
    // -------------------------------------------------------------------------
    // NETLINK_ROUTE query and mutation helpers (interior-mutable overlay)
    // -------------------------------------------------------------------------

    pub(super) fn ensure_rt_state<'a>(
        &self,
        guard: &'a mut Option<RtNetlinkState>,
    ) -> &'a mut RtNetlinkState {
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
            .ok_or(Errno::EADDRNOTAVAIL)?;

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
                return Err(Errno::ENETUNREACH);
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
                return Err(Errno::ENETUNREACH);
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
