//! The worker's virtual switch: one in-process [`Switch`] per worker, each sandbox
//! registered at spawn from what the control plane sent, its shared-memory NIC
//! handed to the warden on `--nic-socket`, and unregistered on every exit path.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, TenantId, WorkerId};
use rvisor_worker_switch::{
    AliasDirectory, DedicatedIngressIp, DnsError, EgressBlock, EgressPolicy, HostSocketUplink,
    HostUplinkConfig, InMemoryAliasDirectory, InMemoryLocationDirectory, IpCidr, LocationLookup,
    MonotonicClock, NicPort, RateLimits, SandboxRegistration, SharedMemNicPort, Switch,
    SwitchConfig, SystemUpstreamResolver, UdpTunnelTransport, UpstreamResolver, derive_subkey,
};

const NIC_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
/// Fixed local IPv4 address assigned to every sandbox's `eth0` (`rvisor-kernel-net::DEFAULT_LOCAL_IPV4`).
const SANDBOX_LOCAL_IPV4: Ipv4Addr = Ipv4Addr::new(100, 64, 0, 2);

/// How internet-bound packets leave the worker's virtual switch (`--egress-uplink`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum EgressUplinkMode {
    /// No uplink: external egress stays denied unless an edge tunnel carries it.
    #[default]
    None,
    /// Unprivileged host-socket uplink (`HostSocketUplink`): terminates sandbox flows
    /// in a userspace TCP/UDP gateway and opens ordinary host sockets.
    Host,
}

impl EgressUplinkMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "host" => Some(Self::Host),
            _ => None,
        }
    }
}

/// `--net*` and `--egress-uplink*` flags of the worker personality.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetConfig {
    /// Tenant of a sandbox whose spawn push names none (a control plane older than
    /// `SPAWN_TENANT_PROTOCOL_VERSION`).
    pub tenant_id: TenantId,
    /// Egress port blocks handed out one per sandbox (single machine: no port-block group).
    pub egress_blocks: Vec<(Ipv4Addr, u16, u16)>,
    /// Internet egress uplink mode (`--egress-uplink <none|host>`).
    pub egress_uplink: EgressUplinkMode,
    /// Additional CIDRs permitted by the host-socket uplink (`--egress-uplink-allow <cidr>`),
    /// layered on top of `HostSocketUplink`'s default SSRF guardrails.
    pub egress_uplink_allow: Vec<IpCidr>,
    /// Additional CIDRs denied by the host-socket uplink (`--egress-uplink-deny <cidr>`),
    /// checked before `egress_uplink_allow` and built-in rules.
    pub egress_uplink_deny: Vec<IpCidr>,
}

/// The NIC socket a warden started with `--nic-socket` listens on, beside its control socket.
pub fn nic_socket_path(control_socket: &Path) -> PathBuf {
    control_socket.with_extension("nic")
}

/// `--nic-socket` for a warden started on `control_socket`, when the worker has a switch.
pub fn warden_nic_args(enabled: bool, control_socket: &Path) -> Vec<OsString> {
    if !enabled {
        return Vec::new();
    }
    vec![
        "--nic-socket".into(),
        nic_socket_path(control_socket).into(),
    ]
}

struct Attached {
    port: Arc<SharedMemNicPort>,
    block: Option<EgressBlock>,
}

pub struct WorkerNet {
    switch: Arc<Switch>,
    switch_thread: Mutex<Option<JoinHandle<()>>>,
    uplink: Mutex<Option<Arc<HostSocketUplink>>>,
    clock: Arc<WorkerClock>,
    region_id: u16,
    tenant_id: TenantId,
    egress_uplink: EgressUplinkMode,
    egress_uplink_allow: Vec<IpCidr>,
    free_blocks: Mutex<Vec<EgressBlock>>,
    pool_configured: bool,
    attached: Mutex<HashMap<JobId, Attached>>,
}

impl WorkerNet {
    /// Build the worker's switch and start its dataplane loop. This is the one place
    /// a `SwitchConfig` is made, and where an egress uplink plugs in.
    pub fn start(
        cfg: &NetConfig,
        worker_id: WorkerId,
        region_id: u16,
        tunnel_key: [u8; 32],
    ) -> io::Result<Self> {
        let mut config = SwitchConfig::new(
            worker_id,
            region_id,
            tunnel_key,
            derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
        );
        if cfg.egress_uplink == EgressUplinkMode::Host {
            config.special_egress_allow = cfg.egress_uplink_allow.clone();
        }
        let transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().expect("literal"))
            .map_err(|e| io::Error::other(format!("switch tunnel bind: {e}")))?;
        let upstream_dns: Arc<dyn UpstreamResolver> = match cfg.egress_uplink {
            EgressUplinkMode::None => Arc::new(NoUpstream),
            EgressUplinkMode::Host => {
                match SystemUpstreamResolver::from_resolv_conf(Duration::from_secs(2)) {
                    Ok(resolver) => Arc::new(resolver),
                    Err(_) => Arc::new(NoUpstream),
                }
            }
        };
        let clock = Arc::new(WorkerClock(Instant::now()));
        let switch = Switch::new(
            config,
            Arc::new(transport),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            upstream_dns,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        let switch = Arc::new(switch);
        let uplink = match cfg.egress_uplink {
            EgressUplinkMode::None => None,
            EgressUplinkMode::Host => {
                let uplink_cfg = HostUplinkConfig {
                    allow: cfg.egress_uplink_allow.clone(),
                    deny: cfg.egress_uplink_deny.clone(),
                    ..HostUplinkConfig::default()
                };
                Some(
                    HostSocketUplink::attach(&switch, uplink_cfg)
                        .map_err(|e| io::Error::other(format!("attach host egress uplink: {e}")))?,
                )
            }
        };
        let sw = Arc::clone(&switch);
        let switch_thread = thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run())?;
        let free_blocks = cfg
            .egress_blocks
            .iter()
            .rev()
            .map(|&(public_ipv4, port_base, port_len)| EgressBlock {
                region_id,
                public_ipv4,
                port_base,
                port_len,
            })
            .collect();
        Ok(Self {
            switch,
            switch_thread: Mutex::new(Some(switch_thread)),
            uplink: Mutex::new(uplink),
            clock,
            region_id,
            tenant_id: cfg.tenant_id,
            egress_uplink: cfg.egress_uplink,
            egress_uplink_allow: cfg.egress_uplink_allow.clone(),
            free_blocks: Mutex::new(free_blocks),
            pool_configured: !cfg.egress_blocks.is_empty(),
            attached: Mutex::new(HashMap::new()),
        })
    }

    /// The tenant the control plane named for the job, or `--net-tenant` on a session
    /// older than `SPAWN_TENANT_PROTOCOL_VERSION`, which names none.
    fn tenant_of(&self, pushed: Option<TenantId>) -> TenantId {
        pushed.unwrap_or(self.tenant_id)
    }

    fn sandbox_egress_policy(&self) -> EgressPolicy {
        match self.egress_uplink {
            EgressUplinkMode::None => EgressPolicy::deny_all(),
            EgressUplinkMode::Host => {
                let mut cidrs = Vec::with_capacity(self.egress_uplink_allow.len() + 2);
                cidrs.extend_from_slice(&self.egress_uplink_allow);
                cidrs.push(IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0));
                cidrs.push(IpCidr::v6(Ipv6Addr::UNSPECIFIED, 0));
                EgressPolicy::allow_cidrs(cidrs)
            }
        }
    }

    fn sandbox_dedicated_ingress_ips(&self) -> Vec<DedicatedIngressIp> {
        match self.egress_uplink {
            EgressUplinkMode::None => Vec::new(),
            EgressUplinkMode::Host => vec![DedicatedIngressIp {
                region_id: self.region_id,
                ip: IpAddr::V4(SANDBOX_LOCAL_IPV4),
            }],
        }
    }

    /// Register `job_id` and send its NIC to the warden (process `warden_pid`) listening on
    /// `nic_socket`. Must run before the start message, which is when the warden takes the NIC.
    pub fn attach(
        &self,
        job_id: JobId,
        tenant_id: Option<TenantId>,
        epoch: PlacementEpoch,
        lease_deadline: Instant,
        nic_socket: &Path,
        warden_pid: u32,
    ) -> Result<(), String> {
        let block = self.take_block()?;
        let tenant_id = self.tenant_of(tenant_id);
        let registered = (|| {
            let sock = connect_by(nic_socket, Instant::now() + NIC_HANDOVER_TIMEOUT)
                .map_err(|e| format!("connect warden NIC socket: {e}"))?;
            let peer = rvisor_ring::peer_cred(&sock)
                .map_err(|e| format!("warden NIC socket peer credentials: {e}"))?;
            if peer.pid as u32 != warden_pid {
                return Err(format!(
                    "warden NIC socket is held by pid {}, not by the warden (pid {warden_pid})",
                    peer.pid
                ));
            }
            let _ = sock.set_write_timeout(Some(NIC_HANDOVER_TIMEOUT));
            let port = Arc::new(
                SharedMemNicPort::send_to_peer_default(&sock)
                    .map_err(|e| format!("hand NIC to warden: {e}"))?,
            );
            self.switch
                .register_sandbox(SandboxRegistration {
                    job_id,
                    tenant_id,
                    network_id: tenant_id,
                    epoch,
                    lease_deadline_ms: self.clock.ms_at(lease_deadline),
                    egress_blocks: block.into_iter().collect(),
                    dedicated_ingress_ips: self.sandbox_dedicated_ingress_ips(),
                    egress_policy: self.sandbox_egress_policy(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .map_err(|e| format!("register sandbox on switch: {e}"))?;
            Ok(port)
        })();
        match registered {
            Ok(port) => {
                self.lock_attached()
                    .insert(job_id, Attached { port, block });
                Ok(())
            }
            Err(err) => {
                self.return_block(block);
                Err(err)
            }
        }
    }

    /// Undo [`Self::attach`]; a no-op for a job that was never attached.
    pub fn detach(&self, job_id: JobId) {
        let Some(a) = self.lock_attached().remove(&job_id) else {
            return;
        };
        self.switch.unregister_sandbox(job_id);
        a.port.close();
        self.return_block(a.block);
    }

    /// Move every attached sandbox's switch-side lease fence to `deadline`.
    pub fn renew(&self, deadline: Instant) {
        let ms = self.clock.ms_at(deadline);
        let jobs: Vec<JobId> = self.lock_attached().keys().copied().collect();
        for job_id in jobs {
            let _ = self.switch.update_lease_deadline(job_id, ms);
        }
    }

    pub fn stop(&self) {
        self.switch.stop();
        if let Some(t) = self
            .switch_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = t.join();
        }
        let _ = self.uplink.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    fn take_block(&self) -> Result<Option<EgressBlock>, String> {
        let block = self.lock_blocks().pop();
        if block.is_none() && self.pool_configured {
            return Err("no free egress port block in --net-egress-block pool".into());
        }
        Ok(block)
    }

    fn return_block(&self, block: Option<EgressBlock>) {
        if let Some(b) = block {
            self.lock_blocks().push(b);
        }
    }

    fn lock_blocks(&self) -> std::sync::MutexGuard<'_, Vec<EgressBlock>> {
        self.free_blocks.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_attached(&self) -> std::sync::MutexGuard<'_, HashMap<JobId, Attached>> {
        self.attached.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for WorkerNet {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Connect to `path` without blocking past `deadline`, even when the listener's accept
/// queue is full (a blocking `connect` would wait there with no bound).
fn connect_by(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let addr = SocketAddrUnix::new(path)?;
    loop {
        let flags = SocketFlags::NONBLOCK | SocketFlags::CLOEXEC;
        let fd = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None)?;
        match rustix::net::connect(&fd, &addr) {
            Ok(()) => {
                let sock = UnixStream::from(fd);
                sock.set_nonblocking(false)?;
                return Ok(sock);
            }
            Err(rustix::io::Errno::AGAIN) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// The switch's clock, anchored where lease `Instant`s can be converted onto it.
struct WorkerClock(Instant);

impl WorkerClock {
    fn ms_at(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.0).as_millis()).unwrap_or(u64::MAX)
    }
}

impl MonotonicClock for WorkerClock {
    fn now_ms(&self) -> u64 {
        self.ms_at(Instant::now())
    }
}

/// No resolver for names outside `rvisor.internal` until egress exists.
struct NoUpstream;

impl UpstreamResolver for NoUpstream {
    fn resolve(&self, _query: &[u8], _qname: &str, _qtype: u16) -> Result<Vec<u8>, DnsError> {
        Err(DnsError::UpstreamFailure("no upstream resolver".into()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    use rvisor_worker_switch::WardenShmNicHandle;

    use super::*;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_dir(label: &str) -> TempDir {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-worker-net-{label}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    #[test]
    fn the_nic_goes_only_to_the_warden_pid_the_worker_started() {
        let tmp = temp_dir("peer");
        let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
        let path = tmp.0.join("w.nic");
        let listener = UnixListener::bind(&path).unwrap();
        let lease = Instant::now() + Duration::from_secs(60);
        let me = std::process::id();

        let err = net
            .attach(
                JobId::new(1, 1),
                None,
                PlacementEpoch(1),
                lease,
                &path,
                me + 1,
            )
            .unwrap_err();
        assert!(err.contains("not by the warden"), "{err}");
        let (mut impostor, _) = listener.accept().unwrap();
        impostor
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            impostor.read(&mut [0u8; 64]).unwrap(),
            0,
            "no NIC to an impostor"
        );

        net.attach(JobId::new(1, 2), None, PlacementEpoch(1), lease, &path, me)
            .unwrap();
        let (warden, _) = listener.accept().unwrap();
        WardenShmNicHandle::attach_from_peer_default(&warden).expect("NIC for the warden");
        net.detach(JobId::new(1, 2));
        net.stop();
    }

    #[test]
    fn a_full_accept_queue_fails_the_attach_by_the_deadline() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};

        let tmp = temp_dir("queue");
        let net = WorkerNet::start(&NetConfig::default(), 1, 0, [7; 32]).unwrap();
        let path = tmp.0.join("w.nic");
        let listener = rustix::net::socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::CLOEXEC,
            None,
        )
        .unwrap();
        rustix::net::bind(&listener, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        rustix::net::listen(&listener, 1).unwrap();
        let mut queued = Vec::new();
        loop {
            match connect_by(&path, Instant::now()) {
                Ok(s) => {
                    queued.push(s);
                    assert!(queued.len() < 100, "the accept queue never filled");
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("unexpected connect error while filling accept queue: {e}"),
            }
        }

        let start = Instant::now();
        let lease = start + Duration::from_secs(60);
        let job = JobId::new(1, 3);
        let err = net
            .attach(
                job,
                None,
                PlacementEpoch(1),
                lease,
                &path,
                std::process::id(),
            )
            .unwrap_err();
        let took = start.elapsed();
        assert!(err.contains("connect warden NIC socket"), "{err}");
        assert!(
            took >= NIC_HANDOVER_TIMEOUT && took < NIC_HANDOVER_TIMEOUT + Duration::from_secs(5),
            "attach took {took:?}"
        );
        assert!(net.lock_attached().is_empty());
        assert_eq!(net.switch.registered_sandbox_count(), 0);
        drop(queued);
        drop(listener);
        net.stop();
    }

    #[test]
    fn host_egress_uplink_attaches_and_stops_cleanly() {
        let cfg = NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec!["127.0.0.1/32".parse().unwrap()],
            egress_uplink_deny: vec!["10.0.0.0/8".parse().unwrap()],
            ..NetConfig::default()
        };
        let net = WorkerNet::start(&cfg, 1, 0, [9; 32]).unwrap();
        let uplink = net
            .uplink
            .lock()
            .unwrap()
            .as_ref()
            .expect("host uplink attached")
            .clone();
        assert!(uplink.stats().running);
        net.stop();
        // Once both `WorkerNet` and the local `Arc` drop, the gateway thread stops and joins.
        drop(net);
        assert!(Arc::strong_count(&uplink) == 1);
        drop(uplink);
    }
}
