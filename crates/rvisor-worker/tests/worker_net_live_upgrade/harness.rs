use std::collections::VecDeque;
use std::fs;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_net::abi::{AF_INET6, Errno};
use rvisor_kernel_net::addr::JobId as NetJobId;
use rvisor_kernel_net::stack::NetStack;
use rvisor_kernel_net::tcp::{SocketAddr as NetSocketAddr, TcpSocketId, TcpState};
use rvisor_kernel_net::wire::{CapturedFrame, NicFrameMeta as NetNicMeta, VecTxSink};
use rvisor_protocol::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch};
use rvisor_ring::NicFrameMeta as RingNicMeta;
use rvisor_worker::live_upgrade::{HandoverEnvelope, HandoverJobRecord};
use rvisor_worker::net::{NetConfig, WorkerNet};
use rvisor_worker_switch::{
    NonceGenerator, ShmNicError, TunnelCrypto, TunnelFlags, TunnelHeader, WardenNicDriver,
    WardenNicPumpConfig, WardenShmNicHandle, WardenShmNicPump, build_ipv6_tcp_packet,
    encode_tunnel_datagram, intra_region_mac_key, tcp_flags,
};

pub(crate) struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub(crate) fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-worker-net-upgrade-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[inline]
const fn ring_meta_to_net(m: RingNicMeta) -> NetNicMeta {
    NetNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

#[inline]
const fn net_meta_to_ring(m: NetNicMeta) -> RingNicMeta {
    RingNicMeta::new(m.flags, m.gso_mss, m.payload_len)
}

pub(crate) struct NetStackNicDriver {
    stack: Arc<NetStack>,
    epoch: Instant,
    pending_tx: Mutex<VecDeque<CapturedFrame>>,
}

impl NetStackNicDriver {
    fn new(stack: Arc<NetStack>) -> Self {
        Self {
            stack,
            epoch: Instant::now(),
            pending_tx: Mutex::new(VecDeque::new()),
        }
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

impl WardenNicDriver for NetStackNicDriver {
    fn process_rx_batch(&self, frames: &[(RingNicMeta, &[u8])]) {
        if frames.is_empty() {
            return;
        }
        let now_us = self.now_us();
        let batch: Vec<(NetNicMeta, &[u8])> = frames
            .iter()
            .map(|&(meta, bytes)| (ring_meta_to_net(meta), bytes))
            .collect();
        let _ = self.stack.process_rx_batch(&batch, now_us);
    }

    fn drain_tx_batch(
        &self,
        emit: &mut dyn FnMut(RingNicMeta, &[u8]) -> Result<(), ShmNicError>,
    ) -> usize {
        let now_us = self.now_us();
        let mut sink = VecTxSink::new();
        let _ = self.stack.drain_tx_batch(&mut sink, now_us);

        let mut pending = self.pending_tx.lock().unwrap_or_else(|e| e.into_inner());
        pending.extend(sink.frames);

        let mut emitted = 0usize;
        while let Some(frame) = pending.pop_front() {
            let meta = net_meta_to_ring(frame.meta);
            match emit(meta, &frame.bytes) {
                Ok(()) => emitted += 1,
                Err(_) => {
                    pending.push_front(frame);
                    break;
                }
            }
        }
        emitted
    }

    fn poll_timers(&self) {
        let now_us = self.now_us();
        let _ = self.stack.poll_timers(now_us);
    }

    fn next_timer_wait(&self) -> Option<Duration> {
        Some(Duration::from_millis(5))
    }
}

pub(crate) struct AttachedSandbox {
    pub(crate) job_id: JobId,
    ipv6: Ipv6Addr,
    driver: Arc<NetStackNicDriver>,
    pub(crate) pump: WardenShmNicPump,
}

/// Every sandbox of these tests is in one mesh: a job's home network is its own, so two of
/// them reach each other only through a mesh both are in.
const TEST_MESH: u64 = rvisor_protocol::MESH_ID_BIT | 1;

pub(crate) fn attach_live_sandbox(
    net: &WorkerNet,
    tmp: &Path,
    job_id: JobId,
    epoch: PlacementEpoch,
    lease_deadline: Instant,
    net_policy: Option<&[u8]>,
) -> AttachedSandbox {
    let sock_path = tmp.join(format!("warden-{}-{}.nic", job_id.shard, job_id.sequence));
    let listener = UnixListener::bind(&sock_path).expect("bind warden nic socket");
    let me = std::process::id();

    let accept_thread = thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept worker nic connection");
        WardenShmNicHandle::attach_from_peer_default(&stream).expect("attach shm nic handle")
    });

    net.attach(
        job_id,
        None,
        0,
        [TEST_MESH, 0, 0, 0],
        epoch,
        lease_deadline,
        &sock_path,
        me,
        net_policy,
    )
    .expect("WorkerNet::attach");
    let handle = accept_thread.join().expect("join warden accept thread");

    let stack = Arc::new(NetStack::new_default(NetJobId::new(
        job_id.shard,
        job_id.sequence,
    )));
    let driver = Arc::new(NetStackNicDriver::new(Arc::clone(&stack)));
    let pump = WardenShmNicPump::spawn(
        handle,
        Arc::clone(&driver) as Arc<dyn WardenNicDriver>,
        WardenNicPumpConfig::default(),
    )
    .expect("spawn WardenShmNicPump");

    AttachedSandbox {
        job_id,
        ipv6: net.sandbox_ipv6(job_id),
        driver,
        pump,
    }
}

pub(crate) fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    pred()
}

pub(crate) fn establish_tcp(
    client: &AttachedSandbox,
    server: &AttachedSandbox,
    server_port: u16,
) -> (TcpSocketId, TcpSocketId) {
    let listen_sock = server.driver.stack.tcp_socket(AF_INET6).unwrap();
    let bind_addr = NetSocketAddr::v6(server.ipv6.octets(), server_port);
    server
        .driver
        .stack
        .tcp_bind(listen_sock, bind_addr)
        .unwrap();
    server.driver.stack.tcp_listen(listen_sock, 16).unwrap();

    let client_sock = client.driver.stack.tcp_socket(AF_INET6).unwrap();
    let _ = client
        .driver
        .stack
        .tcp_connect(client_sock, bind_addr, client.driver.now_us())
        .unwrap();
    client.pump.wake_tx();

    let mut accepted = None;
    let ok = wait_until(Duration::from_secs(5), || {
        if accepted.is_none()
            && let Ok((sock, _)) = server.driver.stack.tcp_accept(listen_sock)
        {
            accepted = Some(sock);
        }
        client.pump.wake_tx();
        server.pump.wake_tx();
        accepted.is_some()
            && client.driver.stack.tcp_state(client_sock) == Some(TcpState::Established)
    });
    assert!(ok, "TCP handshake did not establish within timeout");
    (client_sock, accepted.unwrap())
}

pub(crate) fn transfer_stream(
    tx: &AttachedSandbox,
    tx_sock: TcpSocketId,
    rx: &AttachedSandbox,
    rx_sock: TcpSocketId,
    payload: &[u8],
) -> Vec<u8> {
    let mut sent = 0usize;
    let mut received = Vec::with_capacity(payload.len());
    let mut tmp = vec![0u8; 16 * 1024];

    let ok = wait_until(Duration::from_secs(10), || {
        if sent < payload.len() {
            match tx
                .driver
                .stack
                .tcp_send(tx_sock, &payload[sent..], tx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    sent += n;
                    tx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => {
                    tx.pump.wake_tx();
                }
                Err(e) => panic!("unexpected tcp_send error: {e:?}"),
            }
        }
        loop {
            match rx
                .driver
                .stack
                .tcp_recv(rx_sock, &mut tmp, false, rx.driver.now_us())
            {
                Ok((n, _)) if n > 0 => {
                    received.extend_from_slice(&tmp[..n]);
                    rx.pump.wake_tx();
                }
                Ok(_) | Err(Errno::EAGAIN) => break,
                Err(e) => panic!("unexpected tcp_recv error: {e:?}"),
            }
        }
        sent == payload.len() && received.len() == payload.len()
    });
    assert!(
        ok,
        "stream transfer timed out: sent={sent}/{}, received={}/{}",
        payload.len(),
        received.len(),
        payload.len()
    );
    received
}

pub(crate) fn deterministic_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x: u32 = u32::from(seed).wrapping_mul(0x9e37_79b1) ^ 0x1234_5678;
    for _ in 0..len {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push((x >> 24) as u8);
    }
    out
}

pub(crate) fn test_net_config() -> NetConfig {
    NetConfig {
        tenant_id: 42,
        egress_blocks: vec![
            (Ipv4Addr::new(198, 51, 100, 10), 10_000, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 11_024, 1024),
            (Ipv4Addr::new(198, 51, 100, 10), 12_048, 1024),
        ],
        egress_uplink: rvisor_worker::EgressUplinkMode::None,
        egress_uplink_allow: Vec::new(),
        egress_uplink_deny: Vec::new(),
        ..NetConfig::default()
    }
}

pub(crate) fn send_test_tunnel_datagram(dst: SocketAddr, region_id: u16, tunnel_key: [u8; 32]) {
    let crypto = TunnelCrypto {
        inter_region_key: tunnel_key,
        inter_region_key_id: 0,
        intra_region_key: None,
    };
    let nonce_gen = NonceGenerator::new();
    let hdr = TunnelHeader::unknown_sandbox(
        JobId::new(9, 999),
        42,
        PlacementEpoch(1),
        region_id.wrapping_add(1),
        region_id,
    );
    let datagram =
        encode_tunnel_datagram(hdr, &[], &crypto, &nonce_gen).expect("encode tunnel datagram");
    let sender = UdpSocket::bind("127.0.0.1:0").expect("bind test tunnel sender");
    sender
        .send_to(&datagram, dst)
        .expect("send test tunnel datagram");
}

pub(crate) fn sample_envelope(worker_id: u64, job_a: JobId, job_b: JobId) -> HandoverEnvelope {
    HandoverEnvelope {
        worker_id,
        lease_term: LeaseTerm(7),
        highest_leader_term: LeaderTerm(19),
        worker_binary_version: 2026_1130,
        listen_fd_count: 1,
        standby_switch_fd_count: 0, // populated automatically by execute_handover_with_net
        jobs: vec![
            HandoverJobRecord {
                job_id: job_a,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: std::process::id(),
                fd_count: 1,
            },
            HandoverJobRecord {
                job_id: job_b,
                attempt: 1,
                epoch: 1,
                runtime_is_bare: false,
                warden_pid: std::process::id(),
                fd_count: 1,
            },
        ],
    }
}

pub(crate) const EDGE_IP: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x7276, 3, 0, 0, 0, 0, 1);

pub(crate) fn edge_socket() -> UdpSocket {
    UdpSocket::bind("127.0.0.1:0").unwrap()
}

pub(crate) fn edge_crypto(key: [u8; 32]) -> TunnelCrypto {
    TunnelCrypto {
        intra_region_key: Some(intra_region_mac_key(&key)),
        inter_region_key: key,
        inter_region_key_id: 0,
    }
}

pub(crate) fn send_edge_syn(
    edge: &UdpSocket,
    net: &WorkerNet,
    job: JobId,
    dst_region: u16,
    flags: TunnelFlags,
    key: [u8; 32],
) -> Vec<u8> {
    let syn = build_ipv6_tcp_packet(
        EDGE_IP,
        net.sandbox_ipv6(job),
        40000,
        8080,
        1,
        0,
        tcp_flags::SYN,
        65535,
        &[],
    );
    let header = TunnelHeader::data(
        job,
        42,
        PlacementEpoch(1),
        net.switch().region_id(),
        dst_region,
        flags,
        syn.len() as u32,
    );
    let wire =
        encode_tunnel_datagram(header, &syn, &edge_crypto(key), &NonceGenerator::new()).unwrap();
    edge.send_to(&wire, net.tunnel_addr()).unwrap();
    syn
}
