//! The worker's virtual switch: one in-process [`Switch`] per worker, each sandbox
//! registered at spawn from what the control plane sent, its shared-memory NIC
//! handed to the warden on `--nic-socket`, and unregistered on every exit path.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::net::Ipv4Addr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{JobId, PlacementEpoch, TenantId, WorkerId};
use rvisor_worker_switch::{
    AliasDirectory, DnsError, EgressBlock, EgressPolicy, InMemoryAliasDirectory,
    InMemoryLocationDirectory, LocationLookup, MonotonicClock, NicPort, RateLimits,
    SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, UdpTunnelTransport,
    UpstreamResolver, derive_subkey,
};

const NIC_HANDOVER_TIMEOUT: Duration = Duration::from_secs(5);
const SWITCH_IDLE_SLEEP: Duration = Duration::from_micros(100);

/// `--net*` flags of the worker personality.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetConfig {
    /// Interim: the worker is not told a sandbox's tenant, so every sandbox on this
    /// worker is placed in this one tenant. This is not tenant isolation.
    pub tenant_id: TenantId,
    /// Egress port blocks handed out one per sandbox (single machine: no port-block group).
    pub egress_blocks: Vec<(Ipv4Addr, u16, u16)>,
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
    socket: PathBuf,
}

pub struct WorkerNet {
    switch: Arc<Switch>,
    clock: Arc<WorkerClock>,
    tenant_id: TenantId,
    free_blocks: Mutex<Vec<EgressBlock>>,
    pool_configured: bool,
    attached: Mutex<HashMap<JobId, Attached>>,
    stop: Arc<AtomicBool>,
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
        let config = SwitchConfig::new(
            worker_id,
            region_id,
            tunnel_key,
            derive_subkey(&tunnel_key, b"rvisor-worker switch policy tokens"),
        );
        let transport = UdpTunnelTransport::bind("127.0.0.1:0".parse().expect("literal"))
            .map_err(|e| io::Error::other(format!("switch tunnel bind: {e}")))?;
        let clock = Arc::new(WorkerClock(Instant::now()));
        let switch = Switch::new(
            config,
            Arc::new(transport),
            Arc::new(InMemoryLocationDirectory::new()) as Arc<dyn LocationLookup>,
            Arc::new(InMemoryAliasDirectory::new()) as Arc<dyn AliasDirectory>,
            Arc::new(NoUpstream) as Arc<dyn UpstreamResolver>,
            Arc::clone(&clock) as Arc<dyn MonotonicClock>,
            None,
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        let switch = Arc::new(switch);
        let stop = Arc::new(AtomicBool::new(false));
        let (sw, st) = (Arc::clone(&switch), Arc::clone(&stop));
        thread::Builder::new()
            .name("worker-switch".into())
            .spawn(move || sw.run_until(&st, SWITCH_IDLE_SLEEP))?;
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
            clock,
            tenant_id: cfg.tenant_id,
            free_blocks: Mutex::new(free_blocks),
            pool_configured: !cfg.egress_blocks.is_empty(),
            attached: Mutex::new(HashMap::new()),
            stop,
        })
    }

    /// Interim seam: the tenant of a sandbox is the worker's configured tenant.
    fn tenant_of(&self, _job_id: JobId) -> TenantId {
        self.tenant_id
    }

    /// Register `job_id` and send its NIC to the warden listening on `nic_socket`.
    /// Must run before the start message, which is when the warden takes the NIC.
    pub fn attach(
        &self,
        job_id: JobId,
        epoch: PlacementEpoch,
        lease_deadline: Instant,
        nic_socket: &Path,
    ) -> Result<(), String> {
        let block = self.take_block()?;
        let tenant_id = self.tenant_of(job_id);
        let registered = (|| {
            let sock = UnixStream::connect(nic_socket)
                .map_err(|e| format!("connect warden NIC socket: {e}"))?;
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
                    dedicated_ingress_ips: Vec::new(),
                    egress_policy: EgressPolicy::deny_all(),
                    rate_limits: RateLimits::UNLIMITED,
                    nic: Arc::clone(&port) as Arc<dyn NicPort>,
                    imported_state: None,
                })
                .map_err(|e| format!("register sandbox on switch: {e}"))?;
            Ok(port)
        })();
        match registered {
            Ok(port) => {
                let attached = Attached {
                    port,
                    block,
                    socket: nic_socket.to_path_buf(),
                };
                self.lock_attached().insert(job_id, attached);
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
        let _ = std::fs::remove_file(&a.socket);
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
        self.stop.store(true, Ordering::Release);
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
