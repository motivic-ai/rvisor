use super::*;

const IFACE_SNAP_MAGIC: [u8; 4] = *b"RVIF";
const IFACE_SNAP_VERSION: u32 = 1;

impl InterfaceTable {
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
    /// MAC, and IPv6 route entries to `new_job_id`.
    pub fn restore_clone(snap: &InterfaceTableSnapshot, new_job_id: JobId) -> Self {
        let mut table = Self::restore_resume(snap);
        table.renumber_for_clone(new_job_id);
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
        out.extend_from_slice(&self.identity.job_id.to_be_bytes());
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

        let job_id = JobId::from_be_bytes(cur.read_array::<10>()?);
        let private_prefix = Ipv6Prefix48(cur.read_array::<6>()?);
        let control_prefix = Ipv6Prefix48(cur.read_array::<6>()?);
        let local_ipv4 = Ipv4Addr::from(cur.read_array::<4>()?);
        let epoch = SandboxEpoch(cur.read_u64()?);
        let identity =
            SandboxNetworkIdentity::new(job_id, private_prefix, control_prefix, local_ipv4, epoch);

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

struct Cursor<'a>(rvisor_common::bin::BinReader<'a>);

impl<'a> Cursor<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self(rvisor_common::bin::BinReader::new(buf))
    }

    pub(super) fn read_bytes(&mut self, n: usize) -> Result<&'a [u8], SnapshotError> {
        self.0
            .get_slice(n)
            .map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_array<const N: usize>(&mut self) -> Result<[u8; N], SnapshotError> {
        self.0
            .get_exact::<N>()
            .map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_u8(&mut self) -> Result<u8, SnapshotError> {
        self.0.get_u8().map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_u16(&mut self) -> Result<u16, SnapshotError> {
        self.0.get_u16().map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_u32(&mut self) -> Result<u32, SnapshotError> {
        self.0.get_u32().map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_u64(&mut self) -> Result<u64, SnapshotError> {
        self.0.get_u64().map_err(|_| SnapshotError::UnexpectedEof)
    }

    pub(super) fn read_string(&mut self) -> Result<String, SnapshotError> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| SnapshotError::InvalidData("non-UTF-8 interface string"))
    }

    pub(super) fn read_ip(&mut self) -> Result<IpAddr, SnapshotError> {
        match self.read_u8()? {
            4 => Ok(IpAddr::V4(Ipv4Addr::from(self.read_array::<4>()?))),
            6 => Ok(IpAddr::V6(Ipv6Addr::from(self.read_array::<16>()?))),
            _ => Err(SnapshotError::InvalidData("bad IP address tag")),
        }
    }

    pub(super) fn read_opt_ip(&mut self) -> Result<Option<IpAddr>, SnapshotError> {
        match self.read_u8()? {
            0 => Ok(None),
            4 => Ok(Some(IpAddr::V4(Ipv4Addr::from(self.read_array::<4>()?)))),
            6 => Ok(Some(IpAddr::V6(Ipv6Addr::from(self.read_array::<16>()?)))),
            _ => Err(SnapshotError::InvalidData("bad optional IP address tag")),
        }
    }
}
