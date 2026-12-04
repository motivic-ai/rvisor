#![forbid(unsafe_code)]

//! RVTN v2 tunnel between a worker `Switch` and an `EdgeUdpNode`, measured across two hosts,
//! with native UDP and TCP between the same two hosts in the same run as the baseline.
//!
//! Single host (both roles in one process over loopback):
//! ```sh
//! cargo bench -p rvisor-infra-edge --bench multihost_tunnel
//! ```
//! Two hosts (start in either order; see `BENCHMARKS.md`):
//! ```sh
//! RVISOR_NET_ROLE=switch RVISOR_LISTEN=0.0.0.0:<port> cargo bench -p rvisor-infra-edge --bench multihost_tunnel
//! RVISOR_NET_ROLE=edge RVISOR_NET_PEER_ADDR=<switch ip>:<port> cargo bench -p rvisor-infra-edge --bench multihost_tunnel
//! ```
//! The switch host runs the worker `Switch` (busy-polled) and a guest that echoes every frame
//! or blasts on command. The edge host runs `EdgeUdpNode` and the internet peer, which reaches
//! the edge over the edge host's own address, and drives the run over one TCP control
//! connection. Every address after the first comes from that connection, and nothing printed
//! contains one.

use std::collections::HashSet;
use std::env;
use std::fmt::Display;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_edge::port_blocks::{
    AllocatorPortBlockLookup, PoolConfig, PoolId, PortBlockAllocator,
};
use rvisor_infra_edge::router::{
    DEFAULT_TUNNEL_RX_BATCH, DEFAULT_TUNNEL_RX_THREADS, EdgeRouter, EdgeRouterConfig, EdgeUdpNode,
    InMemoryDirectory, LookupResult, SandboxLocation,
};
use rvisor_kernel_net::wire::NicFrameMeta;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    DEFAULT_UDP_SOCKET_BUF_BYTES, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, IpCidr, MockUpstreamResolver, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, SystemMonotonicClock,
    TunnelTransport, UdpTunnelTransport, WardenShmNicHandle, build_ipv4_udp_packet,
    configure_udp_socket_buffers,
};

const INTRA_KEY: [u8; 32] = [0x7A; 32];
const REGION: u16 = 1;
const WORKER: u64 = 1;
const NETWORK_ID: u64 = 201;
const JOB: JobId = JobId::new(1, 202);
const SHARED_IP: Ipv4Addr = Ipv4Addr::new(198, 51, 100, 11);
const PEER_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 51);
const PEER_PORT: u16 = 4000;
const IP_UDP_HDR: usize = 28;
const RTT_PAYLOAD: usize = 64;
// Inner 1292 B + 48 B RVTN header + 32 B HMAC + 28 B outer IP/UDP = 1400 B on the wire.
const BULK_PAYLOAD: usize = 1264;
const TUNNEL_OUTER: usize = BULK_PAYLOAD + 2 * IP_UDP_HDR + 80;
const TCP_CHUNK: usize = 64 * 1024;

const CONNECT_DEADLINE: Duration = Duration::from_secs(600);
const ACCEPT_DEADLINE: Duration = Duration::from_secs(900);
const IDLE_DEADLINE: Duration = Duration::from_secs(300);
const PHASE_DEADLINE: Duration = Duration::from_secs(120);
const RTT_TIMEOUT: Duration = Duration::from_millis(200);
const POLL: Duration = Duration::from_millis(50);
const SPIN_IDLE: Duration = Duration::from_millis(10);
const DRAIN_DEADLINE: Duration = Duration::from_secs(10);

type Res<T> = Result<T, String>;

trait Ctx<T> {
    fn ctx(self, what: &str) -> Res<T>;
}

impl<T, E: Display> Ctx<T> for Result<T, E> {
    fn ctx(self, what: &str) -> Res<T> {
        self.map_err(|e| format!("{what}: {e}"))
    }
}

fn main() -> ExitCode {
    let role = env::var("RVISOR_NET_ROLE").unwrap_or_default();
    let result = Params::from_env().and_then(|p| match role.as_str() {
        "" => single_host(&p),
        "switch" => env_addr("RVISOR_LISTEN")
            .and_then(|a| TcpListener::bind(a).ctx("bind RVISOR_LISTEN"))
            .and_then(serve_switch),
        "edge" => env_addr("RVISOR_NET_PEER_ADDR").and_then(|a| drive(a, "multi-host", &p)),
        other => Err(format!("unknown RVISOR_NET_ROLE `{other}` (switch|edge)")),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("multihost_tunnel: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn env_addr(name: &str) -> Res<SocketAddr> {
    let v = env::var(name).map_err(|_| format!("{name} must be set to <ip>:<port>"))?;
    v.parse()
        .map_err(|_| format!("{name} is not an <ip>:<port>"))
}

fn env_num(name: &str, default: u64) -> Res<u64> {
    let n = match env::var(name) {
        Ok(v) => v
            .parse()
            .map_err(|_| format!("{name} is not a number: `{v}`"))?,
        Err(_) => default,
    };
    if n == 0 {
        return Err(format!("{name} must be at least 1"));
    }
    Ok(n)
}

fn single_host(p: &Params) -> Res<()> {
    let listener = TcpListener::bind("127.0.0.1:0").ctx("bind loopback control")?;
    let addr = listener.local_addr().ctx("control addr")?;
    let server = thread::spawn(move || serve_switch(listener));
    let driven = drive(addr, "single-host loopback", p);
    let served = server
        .join()
        .map_err(|_| "switch role panicked".to_owned())?;
    driven.and(served)
}

fn udp_socket(ip: IpAddr) -> Res<UdpSocket> {
    let s = UdpSocket::bind((ip, 0)).ctx("bind udp")?;
    configure_udp_socket_buffers(
        &s,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
        DEFAULT_UDP_SOCKET_BUF_BYTES,
    );
    Ok(s)
}

fn bufs(s: &UdpSocket) -> (usize, usize) {
    configure_udp_socket_buffers(s, 0, 0)
}

fn host_mtu(ip: IpAddr) -> usize {
    let read = |path: String| std::fs::read_to_string(path).unwrap_or_default();
    if ip.is_loopback() {
        return read("/sys/class/net/lo/mtu".to_owned())
            .trim()
            .parse()
            .unwrap_or(0);
    }
    let Ok(dir) = std::fs::read_dir("/sys/class/net") else {
        return 0;
    };
    dir.flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "lo" && read(format!("/sys/class/net/{n}/operstate")).trim() != "down")
        .filter_map(|n| read(format!("/sys/class/net/{n}/mtu")).trim().parse().ok())
        .min()
        .unwrap_or(0)
}

// Cumulative kernel drop counters of every UDP socket bound to `port` (all of a
// `SO_REUSEPORT` group), summed over /proc/net/udp{,6}; `None` if no socket is found.
fn udp_drops(port: u16) -> Option<u64> {
    udp_drops_and_sockets(port).map(|(d, _)| d)
}

fn udp_drops_and_sockets(port: u16) -> Option<(u64, usize)> {
    let want = format!(":{port:04X}");
    let drops: Vec<u64> = ["/proc/net/udp", "/proc/net/udp6"]
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|text| {
            text.lines()
                .skip(1)
                .filter_map(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    f.get(1)?.ends_with(&want).then(|| f.last()?.parse().ok())?
                })
                .collect::<Vec<u64>>()
        })
        .collect();
    (!drops.is_empty()).then(|| (drops.iter().sum(), drops.len()))
}

const SWITCH_THREAD: &str = "bench-switch";
const EDGE_TUNNEL_THREAD: &str = "rvisor-edge-tun";
// /proc reports utime and stime in USER_HZ ticks, 100 per second on Linux.
const TICK_MS: u64 = 10;

// User + system CPU of this process's threads whose name starts with `prefix`, in ms.
fn thread_cpu_ms(prefix: &str) -> u64 {
    let Ok(dir) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    dir.flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("stat")).ok())
        .filter_map(|stat| {
            let (head, tail) = stat.rsplit_once(')')?;
            let name = head.split_once('(')?.1;
            let f: Vec<&str> = tail.split_whitespace().collect();
            let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
            name.starts_with(prefix).then_some(ticks * TICK_MS)
        })
        .sum()
}

// Busy (non-idle, non-iowait) CPU of the whole host from /proc/stat, in ms.
fn host_busy_ms() -> u64 {
    let stat = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    let f: Vec<u64> = stat
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    let total: u64 = f.iter().take(8).sum();
    let idle = f.get(3).copied().unwrap_or(0) + f.get(4).copied().unwrap_or(0);
    (total - idle) * TICK_MS
}

fn env_flag(name: &str, default: bool) -> Res<bool> {
    match env::var(name).as_deref() {
        Err(_) => Ok(default),
        Ok("0") => Ok(false),
        Ok("1") => Ok(true),
        Ok(v) => Err(format!("{name} must be 0 or 1, got `{v}`")),
    }
}

struct Ctl {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Ctl {
    fn new(conn: TcpStream) -> Res<Self> {
        conn.set_nodelay(true).ctx("control nodelay")?;
        conn.set_read_timeout(Some(IDLE_DEADLINE))
            .ctx("control timeout")?;
        let reader = BufReader::new(conn.try_clone().ctx("control clone")?);
        Ok(Self {
            reader,
            writer: conn,
        })
    }

    fn send(&mut self, line: &str) -> Res<()> {
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .ctx("control write")
    }

    fn recv(&mut self) -> Res<String> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Err("control connection closed".to_owned()),
            Ok(_) => Ok(line.trim().to_owned()),
            Err(e) => Err(format!("control read: {e}")),
        }
    }

    fn call(&mut self, line: &str, expect: &str, n: usize) -> Res<Vec<u64>> {
        self.send(line)?;
        fields(&self.recv()?, expect, n)
    }

    fn call_within(
        &mut self,
        line: &str,
        expect: &str,
        n: usize,
        limit: Duration,
    ) -> Res<Vec<u64>> {
        self.writer
            .set_read_timeout(Some(limit))
            .ctx("control timeout")?;
        let r = self.call(line, expect, n);
        self.writer
            .set_read_timeout(Some(IDLE_DEADLINE))
            .ctx("control timeout")?;
        r
    }
}

fn fields(line: &str, expect: &str, n: usize) -> Res<Vec<u64>> {
    let mut it = line.split_whitespace();
    if it.next() != Some(expect) {
        return Err(format!("expected `{expect}`, got `{line}`"));
    }
    let v: Vec<u64> = it.filter_map(|f| f.parse().ok()).collect();
    if v.len() != n {
        return Err(format!(
            "expected {n} numbers after `{expect}`, got `{line}`"
        ));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------
// Switch role
// ---------------------------------------------------------------------------

fn accept_with_deadline(listener: &TcpListener, deadline: Duration) -> Res<TcpStream> {
    listener.set_nonblocking(true).ctx("listener nonblocking")?;
    let end = Instant::now() + deadline;
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).ctx("stream blocking")?;
                return Ok(s);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > end {
                    return Err(format!("no connection within {}s", deadline.as_secs()));
                }
                thread::sleep(POLL);
            }
            Err(e) => return Err(format!("accept: {e}")),
        }
    }
}

fn serve_switch(listener: TcpListener) -> Res<()> {
    println!(
        "role=switch waiting up to {}s for the edge",
        ACCEPT_DEADLINE.as_secs()
    );
    let conn = accept_with_deadline(&listener, ACCEPT_DEADLINE)?;
    let local_ip = conn.local_addr().ctx("local addr")?.ip();
    let edge_ip = conn.peer_addr().ctx("peer addr")?.ip();
    let mut ctl = Ctl::new(conn)?;
    let hello = fields(&ctl.recv()?, "HELLO", 5)?;
    let edge_tunnel = SocketAddr::new(edge_ip, hello[0] as u16);
    let (port_base, port_len) = (hello[1] as u16, hello[2] as u16);
    let (tunnel_gso, event_loop) = (hello[3] == 1, hello[4] == 1);

    let mut cfg = SwitchConfig::new(WORKER, REGION, [0x5A; 32], [0xC3; 32]);
    cfg.tunnel_tx_gso = tunnel_gso;
    cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
    cfg.edge_addrs.insert(REGION, edge_tunnel);
    cfg.default_edge_addr = Some(edge_tunnel);
    cfg.authenticated_edges.insert(edge_tunnel);
    let transport =
        UdpTunnelTransport::bind(SocketAddr::new(local_ip, 0)).ctx("bind switch tunnel")?;
    let tunnel_port = transport.local_addr().port();
    let kernel_gso = u8::from(transport.gso_enabled());
    let (tun_rcv, tun_snd) = transport.effective_socket_buffer_sizes();
    let switch = Switch::new(
        cfg,
        Arc::new(transport),
        Arc::new(InMemoryLocationDirectory::new()),
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(SystemMonotonicClock::new()),
        None,
    )
    .ctx("switch")?;
    let (port, guest_nic) = SharedMemNicPort::pair().ctx("shm nic pair")?;
    switch
        .register_sandbox(SandboxRegistration {
            job_id: JOB,
            tenant_id: 1,
            network_id: NETWORK_ID,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![EgressBlock {
                region_id: REGION,
                public_ipv4: SHARED_IP,
                port_base,
                port_len,
            }],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::allow_cidrs([IpCidr::v4(
                Ipv4Addr::new(203, 0, 113, 0),
                24,
            )]),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(port) as Arc<dyn NicPort>,
            imported_state: None,
        })
        .ctx("register sandbox")?;

    let udp_echo = udp_socket(local_ip)?;
    udp_echo.set_nonblocking(true).ctx("echo nonblocking")?;
    let tcp = TcpListener::bind((local_ip, 0)).ctx("bind tcp")?;
    tcp.set_nonblocking(true).ctx("tcp nonblocking")?;
    let udp_port = udp_echo.local_addr().ctx("echo addr")?.port();
    let tcp_port = tcp.local_addr().ctx("tcp addr")?.port();

    let stop = AtomicBool::new(false);
    let (guest_tx, guest_rx) = mpsc::channel();
    thread::scope(|s| {
        let stop = &stop;
        let switch = &switch;
        // Busy poll by default, as `run_until(stop, Duration::ZERO)` did when the first numbers
        // were recorded; `RVISOR_NET_SWITCH_LOOP=run` runs production's `Switch::run`.
        let dataplane = thread::Builder::new()
            .name(SWITCH_THREAD.into())
            .spawn_scoped(s, move || {
                if event_loop {
                    switch.run();
                } else {
                    while !stop.load(Ordering::Relaxed) {
                        switch.poll_once();
                    }
                }
            })
            .ctx("spawn switch thread")?;
        s.spawn(move || guest_loop(guest_nic, port_base, guest_rx, stop));
        s.spawn(|| udp_echo_loop(&udp_echo, stop));
        s.spawn(|| tcp_loop(&tcp, stop));
        let r = (|| {
            ctl.send(&format!(
                "READY {tunnel_port} {udp_port} {tcp_port} {tun_rcv} {tun_snd} {} {kernel_gso}",
                host_mtu(local_ip)
            ))?;
            switch_commands(&mut ctl, switch, local_ip, edge_ip, &guest_tx)
        })();
        stop.store(true, Ordering::Release);
        switch.stop();
        let _ = dataplane.join();
        r
    })?;
    println!("role=switch done");
    Ok(())
}

fn switch_commands(
    ctl: &mut Ctl,
    switch: &Switch,
    local_ip: IpAddr,
    edge_ip: IpAddr,
    guest: &Sender<(u64, Sender<u64>)>,
) -> Res<()> {
    loop {
        let line = ctl.recv()?;
        let mut it = line.split_whitespace();
        match it.next() {
            Some("UDP_BULK") => {
                let v = fields(&line, "UDP_BULK", 2)?;
                let dst = SocketAddr::new(edge_ip, v[0] as u16);
                let sent = blast_udp(local_ip, dst, v[1])?;
                ctl.send(&format!("DONE {sent} {sent} 0"))?;
            }
            Some("TUN_BULK") => {
                let secs = fields(&line, "TUN_BULK", 1)?[0];
                let before = switch.stats().tunnel_tx_datagrams;
                let cpu_before = thread_cpu_ms(SWITCH_THREAD);
                let (tx, rx) = mpsc::channel();
                guest.send((secs, tx)).ctx("guest gone")?;
                let sent = rx
                    .recv_timeout(Duration::from_secs(secs) + DRAIN_DEADLINE)
                    .ctx("guest blast")?;
                let mut after = switch.stats().tunnel_tx_datagrams;
                let drain_end = Instant::now() + DRAIN_DEADLINE;
                while Instant::now() < drain_end {
                    thread::sleep(POLL);
                    let now = switch.stats().tunnel_tx_datagrams;
                    if now == after {
                        break;
                    }
                    after = now;
                }
                let cpu = thread_cpu_ms(SWITCH_THREAD) - cpu_before;
                ctl.send(&format!("DONE {sent} {} {cpu}", after - before))?;
            }
            Some("BYE") => return ctl.send("BYE"),
            _ => return Err(format!("unknown command `{line}`")),
        }
    }
}

fn guest_loop(
    mut nic: WardenShmNicHandle,
    port_base: u16,
    cmds: Receiver<(u64, Sender<u64>)>,
    stop: &AtomicBool,
) {
    let bulk = build_ipv4_udp_packet(
        SHARED_IP,
        PEER_IP,
        port_base,
        PEER_PORT,
        &[0xA5; BULK_PAYLOAD],
    );
    let mut buf = Vec::with_capacity(65_824);
    while !stop.load(Ordering::Acquire) {
        if let Ok((secs, reply)) = cmds.try_recv() {
            let _ = reply.send(guest_blast(&mut nic, &bulk, secs));
            continue;
        }
        match nic.try_recv_into(&mut buf) {
            Ok(_) if buf.len() >= IP_UDP_HDR => {
                swap_ipv4_udp(&mut buf);
                while let Err(e) = nic.tx_send_meta(NicFrameMeta::new(0, 0, buf.len() as u32), &buf)
                {
                    if !e.is_would_block() || stop.load(Ordering::Acquire) {
                        return;
                    }
                    std::hint::spin_loop();
                }
            }
            Ok(_) => {}
            Err(e) if e.is_would_block() => std::hint::spin_loop(),
            Err(_) => return,
        }
    }
}

// Swapping both addresses and both ports leaves the IPv4 and UDP checksums valid.
fn swap_ipv4_udp(pkt: &mut [u8]) {
    for i in 0..4 {
        pkt.swap(12 + i, 16 + i);
    }
    for i in 0..2 {
        pkt.swap(20 + i, 22 + i);
    }
}

fn guest_blast(nic: &mut WardenShmNicHandle, pkt: &[u8], secs: u64) -> u64 {
    let meta = NicFrameMeta::new(0, 0, pkt.len() as u32);
    let end = Instant::now() + Duration::from_secs(secs);
    let mut sent = 0u64;
    loop {
        for _ in 0..64 {
            match nic.tx_send_meta(meta, pkt) {
                Ok(()) => sent += 1,
                Err(e) if e.is_would_block() => std::hint::spin_loop(),
                Err(_) => return sent,
            }
        }
        if Instant::now() >= end {
            return sent;
        }
    }
}

// Spins like the switch and guest while traffic flows; sleeps only after SPIN_IDLE without any.
fn udp_echo_loop(sock: &UdpSocket, stop: &AtomicBool) {
    let mut buf = [0u8; 2048];
    let mut last = Instant::now();
    while !stop.load(Ordering::Acquire) {
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let _ = sock.send_to(&buf[..n], src);
                last = Instant::now();
            }
            Err(_) => idle(last),
        }
    }
}

fn idle(last: Instant) {
    if last.elapsed() < SPIN_IDLE {
        std::hint::spin_loop();
    } else {
        thread::sleep(Duration::from_millis(1));
    }
}

fn spin_read_exact(s: &mut TcpStream, buf: &mut [u8]) -> std::io::Result<()> {
    let (mut got, mut last) = (0, Instant::now());
    while got < buf.len() {
        match s.read(&mut buf[got..]) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                got += n;
                last = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if last.elapsed() > IDLE_DEADLINE {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                idle(last);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn blast_udp(local_ip: IpAddr, dst: SocketAddr, secs: u64) -> Res<u64> {
    let sock = udp_socket(local_ip)?;
    let payload = [0xA5u8; BULK_PAYLOAD];
    let end = Instant::now() + Duration::from_secs(secs);
    let mut sent = 0u64;
    loop {
        for _ in 0..64 {
            if sock.send_to(&payload, dst).is_ok() {
                sent += 1;
            }
        }
        if Instant::now() >= end {
            return Ok(sent);
        }
    }
}

fn tcp_loop(listener: &TcpListener, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((s, _)) => {
                let _ = serve_tcp(s);
            }
            Err(_) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

fn serve_tcp(mut s: TcpStream) -> std::io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(IDLE_DEADLINE))?;
    s.set_write_timeout(Some(PHASE_DEADLINE))?;
    let mut mode = [0u8; 5];
    s.read_exact(&mut mode)?;
    let arg = u32::from_le_bytes([mode[1], mode[2], mode[3], mode[4]]);
    match mode[0] {
        b'E' => {
            s.set_nonblocking(true)?;
            let mut buf = [0u8; RTT_PAYLOAD];
            while spin_read_exact(&mut s, &mut buf).is_ok() {
                let mut sent = 0;
                while sent < buf.len() {
                    match s.write(&buf[sent..]) {
                        Ok(n) => sent += n,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::hint::spin_loop()
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        b'B' => {
            let chunk = vec![0xA5u8; TCP_CHUNK];
            let end = Instant::now() + Duration::from_secs(u64::from(arg));
            while Instant::now() < end {
                s.write_all(&chunk)?;
            }
        }
        _ => {}
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Edge role (drives the run)
// ---------------------------------------------------------------------------

fn connect_with_deadline(addr: SocketAddr, deadline: Duration) -> Res<TcpStream> {
    let end = Instant::now() + deadline;
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() > end => {
                return Err(format!(
                    "switch unreachable after {}s: {e}",
                    deadline.as_secs()
                ));
            }
            Err(_) => thread::sleep(Duration::from_millis(500)),
        }
    }
}

struct Params {
    trials: usize,
    rounds: usize,
    warmup: usize,
    bulk_secs: u64,
    tunnel_gso: bool,
    switch_run: bool,
    tunnel_rx_gro: bool,
    internet_tx_gso: bool,
}

impl Params {
    fn from_env() -> Res<Self> {
        let rounds = env_num("RVISOR_NET_RTT_ROUNDS", 10_000)? as usize;
        let bulk_secs = env_num("RVISOR_NET_BULK_SECS", 2)?;
        if bulk_secs > 60 {
            return Err("RVISOR_NET_BULK_SECS must be at most 60".to_owned());
        }
        Ok(Self {
            trials: env_num("RVISOR_NET_TRIALS", 3)? as usize,
            rounds,
            warmup: rounds / 10,
            bulk_secs,
            tunnel_gso: env_flag(
                "RVISOR_NET_TUNNEL_GSO",
                SwitchConfig::new(0, 0, [0; 32], [0; 32]).tunnel_tx_gso,
            )?,
            switch_run: match env::var("RVISOR_NET_SWITCH_LOOP").as_deref() {
                Err(_) | Ok("spin") => false,
                Ok("run") => true,
                Ok(v) => {
                    return Err(format!(
                        "RVISOR_NET_SWITCH_LOOP must be spin or run, got `{v}`"
                    ));
                }
            },
            tunnel_rx_gro: env_flag(
                "RVISOR_EDGE_TUNNEL_RX_GRO",
                EdgeRouterConfig::default().tunnel_rx_gro,
            )?,
            internet_tx_gso: env_flag(
                "RVISOR_EDGE_INTERNET_TX_GSO",
                EdgeRouterConfig::default().internet_tx_gso,
            )?,
        })
    }
}

#[derive(Clone, Copy)]
struct Rtt {
    p50_us: f64,
    p99_us: f64,
    lost: u64,
}

#[derive(Clone, Copy)]
struct Bulk {
    gbps: f64,
    sent: u64,
    on_wire: u64,
    received: u64,
    switch_cpu_ms: u64,
}

#[derive(Default)]
struct Trials {
    rtt: [Vec<Rtt>; 3],
    bulk: [Vec<Bulk>; 3],
    cpu: Vec<[f64; 2]>,
}

const COLS: [&str; 3] = ["native UDP", "tunnel (RVTN v2 HMAC)", "native TCP"];

fn drive(switch_ctl: SocketAddr, mode: &str, p: &Params) -> Res<()> {
    println!("=== multihost_tunnel: Switch <-> EdgeUdpNode RVTN v2 tunnel vs native UDP/TCP ===");
    println!(
        "mode={mode} trials={} rtt_rounds={} warmup={} bulk_secs={} rtt_payload={RTT_PAYLOAD}B bulk_payload={BULK_PAYLOAD}B tunnel_outer={TUNNEL_OUTER}B cpus={}",
        p.trials,
        p.rounds,
        p.warmup,
        p.bulk_secs,
        thread::available_parallelism().map_or(0, |n| n.get()),
    );
    println!(
        "role=edge connecting to the switch (deadline {}s)",
        CONNECT_DEADLINE.as_secs()
    );
    let conn = connect_with_deadline(switch_ctl, CONNECT_DEADLINE)?;
    let local_ip = conn.local_addr().ctx("local addr")?.ip();
    let switch_ip = switch_ctl.ip();
    let mut ctl = Ctl::new(conn)?;

    let mut alloc = PortBlockAllocator::new(PoolConfig::default()).ctx("allocator")?;
    alloc
        .register_address(PoolId::Shared, SHARED_IP, REGION)
        .ctx("register shared ip")?;
    let grant = alloc
        .allocate_block(PoolId::Shared, JOB, 1_000)
        .ctx("allocate block")?;
    let lookup = Arc::new(AllocatorPortBlockLookup(Arc::new(RwLock::new(alloc))));
    let dir = Arc::new(InMemoryDirectory::new(1024, 64));
    let tunnel_rx_batch = env_num(
        "RVISOR_EDGE_TUNNEL_RX_BATCH",
        DEFAULT_TUNNEL_RX_BATCH as u64,
    )? as usize;
    let tunnel_rx_threads = env_num(
        "RVISOR_EDGE_TUNNEL_RX_THREADS",
        DEFAULT_TUNNEL_RX_THREADS as u64,
    )? as usize;
    println!(
        "edge tunnel_rx_batch={tunnel_rx_batch} tunnel_rx_threads={tunnel_rx_threads} tunnel_rx_gro={} internet_tx_gso={}; switch tunnel_tx_gso={} loop={}",
        u8::from(p.tunnel_rx_gro),
        u8::from(p.internet_tx_gso),
        u8::from(p.tunnel_gso),
        if p.switch_run { "run" } else { "spin" }
    );
    let router = EdgeRouter::new(
        EdgeRouterConfig {
            local_region_id: REGION,
            shared_egress_ips: HashSet::from([SHARED_IP]),
            intra_region_key: Some(INTRA_KEY),
            tunnel_rx_batch,
            tunnel_rx_threads,
            tunnel_rx_gro: p.tunnel_rx_gro,
            internet_tx_gso: p.internet_tx_gso,
            ..EdgeRouterConfig::default()
        },
        dir.clone(),
        lookup,
        dir.clone(),
    );
    let peer = udp_socket(local_ip)?;
    let any = SocketAddr::new(local_ip, 0);
    let edge = EdgeUdpNode::spawn(
        router,
        any,
        any,
        any,
        Some(peer.local_addr().ctx("peer addr")?),
    )
    .ctx("spawn EdgeUdpNode")?;

    let ready = ctl.call(
        &format!(
            "HELLO {} {} {} {} {}",
            edge.tunnel_addr().port(),
            grant.first_port(),
            grant.port_count,
            u8::from(p.tunnel_gso),
            u8::from(p.switch_run)
        ),
        "READY",
        7,
    )?;
    println!(
        "kernel: switch UDP_SEGMENT {}, edge UDP_GRO {}",
        if ready[6] == 1 {
            "available"
        } else {
            "refused"
        },
        if !p.tunnel_rx_gro {
            "not requested"
        } else if edge.tunnel_rx_gro_enabled() {
            "on"
        } else {
            "refused"
        }
    );
    let tunnel = SocketAddr::new(switch_ip, ready[0] as u16);
    let udp_echo = SocketAddr::new(switch_ip, ready[1] as u16);
    let tcp = SocketAddr::new(switch_ip, ready[2] as u16);
    dir.set_location(
        JOB,
        LookupResult::Found(SandboxLocation {
            job_id: JOB,
            worker_id: WORKER,
            worker_addr: tunnel,
            epoch: PlacementEpoch(1),
            network_id: NETWORK_ID,
            region_id: REGION,
        }),
    );
    let (edge_rcv, edge_snd) = edge.effective_socket_buffer_sizes();
    let (peer_rcv, peer_snd) = bufs(&peer);
    println!(
        "socket buffers rcv/snd bytes (kernel-reported): edge {edge_rcv}/{edge_snd}, switch tunnel {}/{}, peer {peer_rcv}/{peer_snd}",
        ready[3], ready[4]
    );
    let all_bufs = [
        edge_rcv,
        edge_snd,
        peer_rcv,
        peer_snd,
        ready[3] as usize,
        ready[4] as usize,
    ];
    // Linux reports twice the granted size, so an unclamped 4 MiB request reads back as 8 MiB.
    if all_bufs
        .iter()
        .any(|&b| b < 2 * DEFAULT_UDP_SOCKET_BUF_BYTES)
    {
        println!(
            "WARNING: a socket buffer was clamped below the {DEFAULT_UDP_SOCKET_BUF_BYTES} B production request; raise net.core.rmem_max and net.core.wmem_max to at least {DEFAULT_UDP_SOCKET_BUF_BYTES}"
        );
    }
    let (edge_mtu, switch_mtu) = (host_mtu(local_ip), ready[5] as usize);
    println!(
        "mtu: edge host {edge_mtu}, switch host {switch_mtu} (lo if loopback, else smallest up non-loopback interface); tunnel bulk datagram {TUNNEL_OUTER} B, native UDP bulk datagram {} B",
        BULK_PAYLOAD + IP_UDP_HDR
    );
    if edge_mtu.min(switch_mtu) < TUNNEL_OUTER {
        println!(
            "WARNING: an MTU is below the {TUNNEL_OUTER} B tunnel bulk datagram; the tunnel column will be IP-fragmented and native UDP will not"
        );
    }

    let client = udp_socket(local_ip)?;
    let inet = edge.internet_addr();
    let shared_port = grant.first_port();
    let mut all = Trials::default();
    for t in 1..=p.trials {
        println!("--- trial {t}/{} ---", p.trials);
        let rtt = [
            udp_rtt(&client, udp_echo, p, 0, |seq| {
                let mut b = vec![0x5A; RTT_PAYLOAD];
                b[..8].copy_from_slice(&seq.to_le_bytes());
                b
            })?,
            udp_rtt(&peer, inet, p, IP_UDP_HDR, |seq| {
                let mut b = [0x5A; RTT_PAYLOAD];
                b[..8].copy_from_slice(&seq.to_le_bytes());
                build_ipv4_udp_packet(PEER_IP, SHARED_IP, PEER_PORT, shared_port, &b)
            })?,
            tcp_rtt(tcp, p)?,
        ];
        for (i, r) in rtt.iter().enumerate() {
            println!(
                "  rtt {RTT_PAYLOAD} B  {:<22} p50={:8.2} us  p99={:8.2} us  n={}  timeouts={}",
                COLS[i], r.p50_us, r.p99_us, p.rounds, r.lost
            );
            all.rtt[i].push(*r);
        }
        let native_rx = udp_socket(local_ip)?;
        let native_port = native_rx.local_addr().ctx("bulk addr")?.port();
        let peer_port = peer.local_addr().ctx("peer addr")?.port();
        let tunnel_port = edge.tunnel_addr().port();
        let drops_before = [
            udp_drops(native_port),
            udp_drops(tunnel_port),
            udp_drops(peer_port),
        ];
        let native = udp_bulk(
            &mut ctl,
            &native_rx,
            &format!("UDP_BULK {native_port} {}", p.bulk_secs),
            BULK_PAYLOAD,
            p.bulk_secs,
        )?;
        let (edge_cpu0, host0) = (thread_cpu_ms(EDGE_TUNNEL_THREAD), host_busy_ms());
        let tunnel = udp_bulk(
            &mut ctl,
            &peer,
            &format!("TUN_BULK {}", p.bulk_secs),
            BULK_PAYLOAD + IP_UDP_HDR,
            p.bulk_secs,
        )?;
        let edge_cpu = thread_cpu_ms(EDGE_TUNNEL_THREAD) - edge_cpu0;
        let host_cpu = host_busy_ms() - host0;
        let bulk = [native, tunnel, tcp_bulk(tcp, p.bulk_secs)?];
        for (i, b) in bulk.iter().enumerate() {
            let loss = if b.sent == 0 {
                String::new()
            } else {
                format!(
                    "  sent={}  on_wire={}  received={}  loss={:.2}%",
                    b.sent,
                    b.on_wire,
                    b.received,
                    100.0 * (b.sent.saturating_sub(b.received)) as f64 / b.sent as f64
                )
            };
            println!(
                "  bulk switch->edge  {:<22} goodput={:7.3} Gbit/s{loss}",
                COLS[i], b.gbps
            );
            all.bulk[i].push(*b);
        }
        let d = |i: usize, port| match (drops_before[i], udp_drops(port)) {
            (Some(a), Some(b)) => (b - a).to_string(),
            _ => "n/a".to_owned(),
        };
        let tunnel_socks = udp_drops_and_sockets(tunnel_port).map_or(0, |(_, n)| n);
        let per_gb = |ms: u64, datagrams: u64| {
            ms as f64 / 1e3 / (datagrams as f64 * BULK_PAYLOAD as f64 / 1e9)
        };
        println!(
            "  cpu tunnel bulk: switch thread {} ms = {:.2} s/GB sent, edge tunnel reactors {edge_cpu} ms = {:.2} s/GB received, edge host busy {host_cpu} ms (all processes)",
            tunnel.switch_cpu_ms,
            per_gb(tunnel.switch_cpu_ms, tunnel.on_wire),
            per_gb(edge_cpu, tunnel.received),
        );
        all.cpu.push([
            per_gb(tunnel.switch_cpu_ms, tunnel.on_wire),
            per_gb(edge_cpu, tunnel.received),
        ]);
        println!(
            "  kernel rcvbuf drops this trial (/proc/net/udp): native UDP receiver {}, edge tunnel socket {} (sum of {tunnel_socks} sockets{}), tunnel peer socket {}",
            d(0, native_port),
            d(1, tunnel_port),
            if edge.tunnel_rx_gro_enabled() {
                "; under UDP_GRO one drop can be a whole coalesced receive, read loss="
            } else {
                ""
            },
            d(2, peer_port)
        );
    }
    ctl.call("BYE", "BYE", 0)?;

    println!("=== summary over {} trials: median [min-max] ===", p.trials);
    for i in 0..3 {
        let p50: Vec<f64> = all.rtt[i].iter().map(|r| r.p50_us).collect();
        let p99: Vec<f64> = all.rtt[i].iter().map(|r| r.p99_us).collect();
        println!(
            "  rtt {RTT_PAYLOAD} B  {:<22} p50 {} us  p99 {} us",
            COLS[i],
            spread(&p50),
            spread(&p99)
        );
    }
    for i in 0..3 {
        let g: Vec<f64> = all.bulk[i].iter().map(|b| b.gbps).collect();
        println!(
            "  bulk switch->edge  {:<22} goodput {} Gbit/s",
            COLS[i],
            spread(&g)
        );
    }
    let loss: Vec<f64> = all.bulk[1]
        .iter()
        .map(|b| 100.0 * b.sent.saturating_sub(b.received) as f64 / b.sent.max(1) as f64)
        .collect();
    println!("  bulk switch->edge  tunnel loss % {}", spread(&loss));
    for (i, side) in [
        "switch thread s/GB sent",
        "edge tunnel reactors s/GB received",
    ]
    .iter()
    .enumerate()
    {
        let v: Vec<f64> = all.cpu.iter().map(|c| c[i]).collect();
        println!("  cpu tunnel bulk {side:<35} {}", spread(&v));
    }
    let m = edge.metrics();
    println!("edge metrics: {m:?}");
    println!("role=edge done");
    Ok(())
}

fn spread(v: &[f64]) -> String {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    if s.is_empty() {
        return "-".to_owned();
    }
    format!("{:.2} [{:.2}-{:.2}]", s[s.len() / 2], s[0], s[s.len() - 1])
}

fn percentile_us(sorted_ns: &[u64], pct: f64) -> f64 {
    let idx = (((sorted_ns.len() - 1) as f64) * pct).round() as usize;
    sorted_ns[idx] as f64 / 1_000.0
}

fn rtt_from(mut ns: Vec<u64>, lost: u64) -> Rtt {
    ns.sort_unstable();
    Rtt {
        p50_us: percentile_us(&ns, 0.50),
        p99_us: percentile_us(&ns, 0.99),
        lost,
    }
}

fn udp_rtt(
    sock: &UdpSocket,
    dst: SocketAddr,
    p: &Params,
    seq_at: usize,
    build: impl Fn(u64) -> Vec<u8>,
) -> Res<Rtt> {
    sock.set_read_timeout(Some(RTT_TIMEOUT))
        .ctx("rtt timeout")?;
    let mut buf = [0u8; 2048];
    let mut samples = Vec::with_capacity(p.rounds);
    let mut lost = 0u64;
    let end = Instant::now() + PHASE_DEADLINE;
    for i in 0..(p.warmup + p.rounds) as u64 {
        let pkt = build(i);
        let seq = &pkt[seq_at..seq_at + 8];
        loop {
            if Instant::now() > end {
                return Err(format!(
                    "udp rtt: phase deadline after {} samples, {lost} timeouts",
                    samples.len()
                ));
            }
            let t0 = Instant::now();
            sock.send_to(&pkt, dst).ctx("rtt send")?;
            let got = loop {
                match sock.recv(&mut buf) {
                    Ok(n) if n == pkt.len() && &buf[seq_at..seq_at + 8] == seq => break true,
                    Ok(_) => {}
                    Err(_) => break false,
                }
            };
            if got {
                if i >= p.warmup as u64 {
                    samples.push(t0.elapsed().as_nanos() as u64);
                }
                break;
            }
            lost += 1;
        }
    }
    Ok(rtt_from(samples, lost))
}

fn tcp_rtt(dst: SocketAddr, p: &Params) -> Res<Rtt> {
    let mut s = TcpStream::connect_timeout(&dst, Duration::from_secs(10)).ctx("tcp connect")?;
    s.set_nodelay(true).ctx("nodelay")?;
    s.set_read_timeout(Some(Duration::from_secs(10)))
        .ctx("tcp timeout")?;
    s.write_all(b"E\0\0\0\0").ctx("tcp mode")?;
    let msg = [0x5Au8; RTT_PAYLOAD];
    let mut back = [0u8; RTT_PAYLOAD];
    let mut samples = Vec::with_capacity(p.rounds);
    let end = Instant::now() + PHASE_DEADLINE;
    for i in 0..p.warmup + p.rounds {
        if Instant::now() > end {
            return Err(format!(
                "tcp rtt: phase deadline after {} samples",
                samples.len()
            ));
        }
        let t0 = Instant::now();
        s.write_all(&msg).ctx("tcp rtt write")?;
        s.read_exact(&mut back).ctx("tcp rtt read")?;
        if i >= p.warmup {
            samples.push(t0.elapsed().as_nanos() as u64);
        }
    }
    Ok(rtt_from(samples, 0))
}

fn udp_bulk(ctl: &mut Ctl, sock: &UdpSocket, cmd: &str, len: usize, secs: u64) -> Res<Bulk> {
    sock.set_read_timeout(Some(Duration::from_millis(100)))
        .ctx("bulk timeout")?;
    let done = AtomicBool::new(false);
    let end = Instant::now() + Duration::from_secs(secs) + PHASE_DEADLINE;
    thread::scope(|s| {
        let rx = s.spawn(|| {
            let mut buf = [0u8; 2048];
            let (mut n, mut first, mut last) = (0u64, None, Instant::now());
            while Instant::now() < end {
                match sock.recv(&mut buf) {
                    Ok(m) if m == len => {
                        last = Instant::now();
                        first.get_or_insert(last);
                        n += 1;
                    }
                    Ok(_) => {}
                    Err(_) if done.load(Ordering::Acquire) => break,
                    Err(_) => {}
                }
            }
            (n, first.map_or(Duration::ZERO, |f| last - f))
        });
        let reply = ctl.call_within(cmd, "DONE", 3, Duration::from_secs(secs) + PHASE_DEADLINE);
        done.store(true, Ordering::Release);
        let (received, span) = rx.join().map_err(|_| "bulk receiver panicked".to_owned())?;
        let reply = reply?;
        let (sent, on_wire, switch_cpu_ms) = (reply[0], reply[1], reply[2]);
        if received == 0 {
            return Err(format!("`{cmd}`: nothing received ({sent} sent)"));
        }
        Ok(Bulk {
            gbps: gbps(received * BULK_PAYLOAD as u64, span),
            sent,
            on_wire,
            received,
            switch_cpu_ms,
        })
    })
}

fn tcp_bulk(dst: SocketAddr, secs: u64) -> Res<Bulk> {
    let mut s = TcpStream::connect_timeout(&dst, Duration::from_secs(10)).ctx("tcp connect")?;
    s.set_read_timeout(Some(PHASE_DEADLINE))
        .ctx("tcp timeout")?;
    let mut mode = [b'B', 0, 0, 0, 0];
    mode[1..].copy_from_slice(&(secs as u32).to_le_bytes());
    s.write_all(&mode).ctx("tcp mode")?;
    let mut buf = vec![0u8; 256 * 1024];
    let (mut bytes, mut first) = (0u64, None);
    loop {
        let n = s.read(&mut buf).ctx("tcp bulk read")?;
        if n == 0 {
            break;
        }
        first.get_or_insert_with(Instant::now);
        bytes += n as u64;
    }
    let span = first.map_or(Duration::ZERO, |f: Instant| f.elapsed());
    Ok(Bulk {
        gbps: gbps(bytes, span),
        sent: 0,
        on_wire: 0,
        received: 0,
        switch_cpu_ms: 0,
    })
}

fn gbps(bytes: u64, span: Duration) -> f64 {
    if span.is_zero() {
        return 0.0;
    }
    bytes as f64 * 8.0 / span.as_secs_f64() / 1e9
}
