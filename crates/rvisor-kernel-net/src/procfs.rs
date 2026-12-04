//! `/proc/net/*` and `/proc/sys/net/*` Linux-compatible formatters and sysctl
//! tunables for `rvisor-kernel-fs` attribute-file integration.

use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rvisor_kernel_abi::errno::Errno;

use crate::abi::AF_INET;
use crate::iface::{Interface, RT_TABLE_MAIN, RouteEntry};
use crate::tcp::{CongestionAlgo, TcpProcEntry};
use crate::udp::UdpProcEntry;
use crate::unix::types::{UnixAddr, UnixProcEntry};
use crate::wire::ip::IpAddrBytes;

/// Per-interface RX/TX counters exposed via `/proc/net/dev`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct InterfaceCounters {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errs: u64,
    pub rx_drop: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errs: u64,
    pub tx_drop: u64,
}

/// Network stack sysctl tunables (`/proc/sys/net/*`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SysctlConfig {
    /// Maximum socket receive buffer size (`net.core.rmem_max`).
    pub rmem_max: u32,
    /// Maximum socket send buffer size (`net.core.wmem_max`).
    pub wmem_max: u32,
    /// `[min, default, max]` TCP receive buffer sizes in bytes (`net.ipv4.tcp_rmem`).
    pub tcp_rmem: [u32; 3],
    /// `[min, default, max]` TCP send buffer sizes in bytes (`net.ipv4.tcp_wmem`).
    pub tcp_wmem: [u32; 3],
    /// Default TCP congestion control algorithm (`net.ipv4.tcp_congestion_control`).
    pub tcp_congestion_control: CongestionAlgo,
    /// Enable RFC 2018/6675 SACK (`net.ipv4.tcp_sack`).
    pub tcp_sack: bool,
    /// Enable RFC 7323 Timestamps & PAWS (`net.ipv4.tcp_timestamps`).
    pub tcp_timestamps: bool,
    /// Enable RFC 7323 Window Scaling (`net.ipv4.tcp_window_scaling`).
    pub tcp_window_scaling: bool,
    /// Enable stateless SYN cookies under SYN-queue overflow (`net.ipv4.tcp_syncookies`).
    pub tcp_syncookies: bool,
    /// RFC 3168 Explicit Congestion Notification mode (`net.ipv4.tcp_ecn`: 0=off, 1=on, 2=passive).
    pub tcp_ecn: u8,
    /// Ephemeral local port range `[low, high]` (`net.ipv4.ip_local_port_range`).
    pub ip_local_port_range: (u16, u16),
    /// Maximum listen backlog cap (`net.core.somaxconn`).
    pub somaxconn: u32,
}

impl Default for SysctlConfig {
    fn default() -> Self {
        Self {
            rmem_max: 4 * 1024 * 1024,
            wmem_max: 4 * 1024 * 1024,
            tcp_rmem: [4096, 131_072, 4 * 1024 * 1024],
            tcp_wmem: [4096, 16_384, 4 * 1024 * 1024],
            tcp_congestion_control: CongestionAlgo::Cubic,
            tcp_sack: true,
            tcp_timestamps: true,
            tcp_window_scaling: true,
            tcp_syncookies: true,
            tcp_ecn: 0,
            ip_local_port_range: (32_768, 60_999),
            somaxconn: 4096,
        }
    }
}

impl SysctlConfig {
    fn normalize_key(path: &str) -> String {
        let stripped = path
            .trim()
            .trim_start_matches("/proc/sys/")
            .trim_start_matches('/');
        stripped.replace('.', "/")
    }

    /// Read a `/proc/sys/net/*` sysctl value as a Linux newline-terminated string.
    pub fn get_sysctl(&self, path: &str) -> Option<String> {
        match Self::normalize_key(path).as_str() {
            "net/core/rmem_max" => Some(format!("{}\n", self.rmem_max)),
            "net/core/wmem_max" => Some(format!("{}\n", self.wmem_max)),
            "net/ipv4/tcp_rmem" => Some(format!(
                "{}\t{}\t{}\n",
                self.tcp_rmem[0], self.tcp_rmem[1], self.tcp_rmem[2]
            )),
            "net/ipv4/tcp_wmem" => Some(format!(
                "{}\t{}\t{}\n",
                self.tcp_wmem[0], self.tcp_wmem[1], self.tcp_wmem[2]
            )),
            "net/ipv4/tcp_congestion_control" => {
                Some(format!("{}\n", self.tcp_congestion_control.as_str()))
            }
            "net/ipv4/tcp_available_congestion_control" => Some("cubic reno\n".to_owned()),
            "net/ipv4/tcp_sack" => Some(format!("{}\n", u8::from(self.tcp_sack))),
            "net/ipv4/tcp_timestamps" => Some(format!("{}\n", u8::from(self.tcp_timestamps))),
            "net/ipv4/tcp_window_scaling" => {
                Some(format!("{}\n", u8::from(self.tcp_window_scaling)))
            }
            "net/ipv4/tcp_syncookies" => Some(format!("{}\n", u8::from(self.tcp_syncookies))),
            "net/ipv4/tcp_ecn" => Some(format!("{}\n", self.tcp_ecn)),
            "net/ipv4/ip_local_port_range" => Some(format!(
                "{}\t{}\n",
                self.ip_local_port_range.0, self.ip_local_port_range.1
            )),
            "net/core/somaxconn" => Some(format!("{}\n", self.somaxconn)),
            _ => None,
        }
    }

    /// Write a `/proc/sys/net/*` sysctl value with Linux validation rules.
    pub fn set_sysctl(&mut self, path: &str, value: &str) -> Result<(), Errno> {
        let v = value.trim();
        match Self::normalize_key(path).as_str() {
            "net/core/rmem_max" => {
                let val: u32 = v.parse().map_err(|_| Errno::EINVAL)?;
                if val < crate::sockopt::MIN_SO_RCVBUF {
                    return Err(Errno::EINVAL);
                }
                self.rmem_max = val;
                Ok(())
            }
            "net/core/wmem_max" => {
                let val: u32 = v.parse().map_err(|_| Errno::EINVAL)?;
                if val < crate::sockopt::MIN_SO_SNDBUF {
                    return Err(Errno::EINVAL);
                }
                self.wmem_max = val;
                Ok(())
            }
            "net/ipv4/tcp_rmem" => {
                let parts = parse_u32_triple(v)?;
                if parts[0] < 4096 || parts[0] > parts[1] || parts[1] > parts[2] {
                    return Err(Errno::EINVAL);
                }
                self.tcp_rmem = parts;
                Ok(())
            }
            "net/ipv4/tcp_wmem" => {
                let parts = parse_u32_triple(v)?;
                if parts[0] < 4096 || parts[0] > parts[1] || parts[1] > parts[2] {
                    return Err(Errno::EINVAL);
                }
                self.tcp_wmem = parts;
                Ok(())
            }
            "net/ipv4/tcp_congestion_control" => {
                self.tcp_congestion_control = CongestionAlgo::parse_name(v).ok_or(Errno::ENOENT)?;
                Ok(())
            }
            "net/ipv4/tcp_sack" => {
                self.tcp_sack = parse_bool_int(v)?;
                Ok(())
            }
            "net/ipv4/tcp_timestamps" => {
                self.tcp_timestamps = parse_bool_int(v)?;
                Ok(())
            }
            "net/ipv4/tcp_window_scaling" => {
                self.tcp_window_scaling = parse_bool_int(v)?;
                Ok(())
            }
            "net/ipv4/tcp_syncookies" => {
                self.tcp_syncookies = parse_bool_int(v)?;
                Ok(())
            }
            "net/ipv4/tcp_ecn" => {
                let val: u8 = v.parse().map_err(|_| Errno::EINVAL)?;
                if val > 2 {
                    return Err(Errno::EINVAL);
                }
                self.tcp_ecn = val;
                Ok(())
            }
            "net/ipv4/ip_local_port_range" => {
                let mut iter = v.split_whitespace();
                let lo: u16 = iter
                    .next()
                    .ok_or(Errno::EINVAL)?
                    .parse()
                    .map_err(|_| Errno::EINVAL)?;
                let hi: u16 = iter
                    .next()
                    .ok_or(Errno::EINVAL)?
                    .parse()
                    .map_err(|_| Errno::EINVAL)?;
                if lo < 1024 || lo > hi {
                    return Err(Errno::EINVAL);
                }
                self.ip_local_port_range = (lo, hi);
                Ok(())
            }
            "net/core/somaxconn" => {
                let val: u32 = v.parse().map_err(|_| Errno::EINVAL)?;
                if val == 0 {
                    return Err(Errno::EINVAL);
                }
                self.somaxconn = val;
                Ok(())
            }
            _ => Err(Errno::ENOENT),
        }
    }
}

fn parse_bool_int(v: &str) -> Result<bool, Errno> {
    match v.parse::<i32>().map_err(|_| Errno::EINVAL)? {
        0 => Ok(false),
        1 | 2 => Ok(true),
        _ => Err(Errno::EINVAL),
    }
}

fn parse_u32_triple(v: &str) -> Result<[u32; 3], Errno> {
    let vals: Vec<u32> = v
        .split_whitespace()
        .map(|s| s.parse::<u32>().map_err(|_| Errno::EINVAL))
        .collect::<Result<_, _>>()?;
    if vals.len() != 3 {
        return Err(Errno::EINVAL);
    }
    Ok([vals[0], vals[1], vals[2]])
}

/// Format an IPv4 address in Linux `/proc/net/*` host-byte-order hex (`AABBCCDD` LE on x86/arm64).
fn fmt_ipv4_hex_le(ip: &IpAddrBytes) -> String {
    let o = ip.v4_octets();
    let word = u32::from_le_bytes(o);
    format!("{word:08X}")
}

/// Format an IPv6 address in Linux `/proc/net/*6` format (four 32-bit LE hex words).
fn fmt_ipv6_hex_le(ip: &IpAddrBytes) -> String {
    let b = if ip.version == 6 {
        ip.bytes
    } else if ip.version == 4 {
        IpAddrBytes::to_ipv6_mapped(Ipv4Addr::from(ip.v4_octets())).bytes
    } else {
        [0u8; 16]
    };
    let w0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
    let w1 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
    let w2 = u32::from_le_bytes([b[8], b[9], b[10], b[11]]);
    let w3 = u32::from_le_bytes([b[12], b[13], b[14], b[15]]);
    format!("{w0:08X}{w1:08X}{w2:08X}{w3:08X}")
}

/// Format `/proc/net/tcp` (IPv4 TCP sockets & listeners).
pub fn format_proc_net_tcp(entries: &[TcpProcEntry]) -> String {
    let mut out = String::from(
        "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode                                                     \n",
    );
    let mut sl = 0usize;
    for e in entries {
        if e.ip_version != 4 {
            continue;
        }
        let l_hex = fmt_ipv4_hex_le(&e.local_ip);
        let r_hex = fmt_ipv4_hex_le(&e.remote_ip);
        let st = e.state.to_linux_state();
        let inode = if e.inode != 0 {
            e.inode
        } else {
            ((e.handle.shard as u64) << 32) | ((e.handle.index as u64) + 1000)
        };
        let _ = writeln!(
            out,
            "{sl:4}: {l_hex}:{lp:04X} {r_hex}:{rp:04X} {st:02X} {tx:08X}:{rx:08X} 00:00000000 {ret:08X}     0        0 {inode} 1 0000000000000000 {rto} 4 0 10 -1",
            lp = e.local_port,
            rp = e.remote_port,
            tx = e.tx_queue,
            rx = e.rx_queue,
            ret = e.retransmits,
            rto = (e.rto_us / 10_000).max(20),
        );
        sl += 1;
    }
    out
}

/// Format `/proc/net/tcp6` (IPv6 TCP sockets & listeners).
pub fn format_proc_net_tcp6(entries: &[TcpProcEntry]) -> String {
    let mut out = String::from(
        "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n",
    );
    let mut sl = 0usize;
    for e in entries {
        if e.ip_version != 6 {
            continue;
        }
        let l_hex = fmt_ipv6_hex_le(&e.local_ip);
        let r_hex = fmt_ipv6_hex_le(&e.remote_ip);
        let st = e.state.to_linux_state();
        let inode = if e.inode != 0 {
            e.inode
        } else {
            ((e.handle.shard as u64) << 32) | ((e.handle.index as u64) + 2000)
        };
        let _ = writeln!(
            out,
            "{sl:4}: {l_hex}:{lp:04X} {r_hex}:{rp:04X} {st:02X} {tx:08X}:{rx:08X} 00:00000000 {ret:08X}     0        0 {inode} 1 0000000000000000 {rto} 4 0 10 -1",
            lp = e.local_port,
            rp = e.remote_port,
            tx = e.tx_queue,
            rx = e.rx_queue,
            ret = e.retransmits,
            rto = (e.rto_us / 10_000).max(20),
        );
        sl += 1;
    }
    out
}

/// Format `/proc/net/udp` (IPv4 UDP sockets).
pub fn format_proc_net_udp(entries: &[UdpProcEntry]) -> String {
    let mut out = String::from(
        "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops            \n",
    );
    let mut sl = 0usize;
    for e in entries {
        if e.ip_version != 4 {
            continue;
        }
        let l_hex = fmt_ipv4_hex_le(&e.local_ip);
        let r_hex = fmt_ipv4_hex_le(&e.remote_ip);
        let st: u8 = if e.connected { 1 } else { 7 };
        let inode = if e.inode != 0 {
            e.inode
        } else {
            (e.id.index as u64) + 3000
        };
        let _ = writeln!(
            out,
            "{sl:4}: {l_hex}:{lp:04X} {r_hex}:{rp:04X} {st:02X} 00000000:{rx:08X} 00:00000000 00000000     0        0 {inode} 2 0000000000000000 0",
            lp = e.local_port,
            rp = e.remote_port,
            rx = e.rx_queue,
        );
        sl += 1;
    }
    out
}

/// Format `/proc/net/udp6` (IPv6 UDP sockets).
pub fn format_proc_net_udp6(entries: &[UdpProcEntry]) -> String {
    let mut out = String::from(
        "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n",
    );
    let mut sl = 0usize;
    for e in entries {
        if e.ip_version != 6 {
            continue;
        }
        let l_hex = fmt_ipv6_hex_le(&e.local_ip);
        let r_hex = fmt_ipv6_hex_le(&e.remote_ip);
        let st: u8 = if e.connected { 1 } else { 7 };
        let inode = if e.inode != 0 {
            e.inode
        } else {
            (e.id.index as u64) + 4000
        };
        let _ = writeln!(
            out,
            "{sl:4}: {l_hex}:{lp:04X} {r_hex}:{rp:04X} {st:02X} 00000000:{rx:08X} 00:00000000 00000000     0        0 {inode} 2 0000000000000000 0",
            lp = e.local_port,
            rp = e.remote_port,
            rx = e.rx_queue,
        );
        sl += 1;
    }
    out
}

/// Format `/proc/net/dev` (per-interface packet and byte counters).
pub fn format_proc_net_dev(
    interfaces: &[Interface],
    counters: &[(u32, InterfaceCounters)],
) -> String {
    let mut out = String::from(
        "Inter-|   Receive                                                |  Transmit\n\
         \x20face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
    );
    for iface in interfaces {
        let c = counters
            .iter()
            .find(|(idx, _)| *idx == iface.index)
            .map(|(_, c)| *c)
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "{:>6}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}",
            iface.name,
            c.rx_bytes,
            c.rx_packets,
            c.rx_errs,
            c.rx_drop,
            0,
            0,
            0,
            0,
            c.tx_bytes,
            c.tx_packets,
            c.tx_errs,
            c.tx_drop,
            0,
            0,
            0,
            0
        );
    }
    out
}

/// Format `/proc/net/route` (IPv4 main routing table).
pub fn format_proc_net_route(routes: &[RouteEntry], interfaces: &[Interface]) -> String {
    let mut out = String::from(
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n",
    );
    for r in routes {
        if r.family != AF_INET as u8 || r.table != RT_TABLE_MAIN {
            continue;
        }
        let iface = interfaces.iter().find(|i| i.index == r.oif);
        let name = iface.map(|i| i.name.as_str()).unwrap_or("eth0");
        let mtu = iface.map(|i| i.mtu).unwrap_or(1500);
        let dst_v4 = match r.dst {
            Some(IpAddr::V4(v4)) => u32::from_le_bytes(v4.octets()),
            _ => 0,
        };
        let gw_v4 = match r.gateway {
            Some(IpAddr::V4(v4)) => u32::from_le_bytes(v4.octets()),
            _ => 0,
        };
        let mask_be: u32 = if r.dst_len == 0 {
            0
        } else if r.dst_len >= 32 {
            u32::MAX
        } else {
            !0u32 << (32 - r.dst_len)
        };
        let mask_le = u32::from_le_bytes(mask_be.to_be_bytes());
        let flags: u16 = 0x0001 | if gw_v4 != 0 { 0x0002 } else { 0 };
        let _ = writeln!(
            out,
            "{name}\t{dst_v4:08X}\t{gw_v4:08X}\t{flags:04X}\t0\t0\t{}\t{mask_le:08X}\t{mtu}\t0\t0",
            r.priority
        );
    }
    let _ = Ipv6Addr::LOCALHOST;
    out
}

/// Format `/proc/net/unix` (AF_UNIX stream, datagram, and seqpacket sockets).
pub fn format_proc_net_unix(entries: &[UnixProcEntry]) -> String {
    let mut out = String::from("Num       RefCount Protocol Flags    Type St Inode Path\n");
    for e in entries {
        let num = ((e.id.generation as u64) << 32) | (e.id.index as u64);
        match &e.local_addr {
            UnixAddr::Unbound => {
                let _ = writeln!(
                    out,
                    "{num:016x}: {rc:08X} {proto:08X} {flags:08X} {ty:04X} {st:02X} {ino}",
                    rc = e.ref_count,
                    proto = e.protocol,
                    flags = e.flags,
                    ty = e.sock_type,
                    st = e.state,
                    ino = e.inode,
                );
            }
            UnixAddr::Pathname(p) => {
                let path_str = String::from_utf8_lossy(p);
                let _ = writeln!(
                    out,
                    "{num:016x}: {rc:08X} {proto:08X} {flags:08X} {ty:04X} {st:02X} {ino} {path_str}",
                    rc = e.ref_count,
                    proto = e.protocol,
                    flags = e.flags,
                    ty = e.sock_type,
                    st = e.state,
                    ino = e.inode,
                );
            }
            UnixAddr::Abstract(name) => {
                let name_str = String::from_utf8_lossy(name);
                let _ = writeln!(
                    out,
                    "{num:016x}: {rc:08X} {proto:08X} {flags:08X} {ty:04X} {st:02X} {ino} @{name_str}",
                    rc = e.ref_count,
                    proto = e.protocol,
                    flags = e.flags,
                    ty = e.sock_type,
                    st = e.state,
                    ino = e.inode,
                );
            }
        }
    }
    out
}
