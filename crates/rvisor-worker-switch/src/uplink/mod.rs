//! Internet egress without privileges: an [`EgressUplink`] that ends each sandbox flow in a
//! userspace TCP stack and opens it again from an ordinary host socket.
//!
//! It holds per-flow state outside the sandbox, so a connection through it does not follow a
//! sandbox that moves to another worker. The uplink that does is a raw L3 one at the edge,
//! behind the same [`EgressUplink`] seam.

mod admission;
mod gateway;
mod tcp;
#[cfg(test)]
mod tests;
mod timers;
mod udp;

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use mio::{Poll, Token, Waker};
use rvisor_protocol::{JobId, ProjectId};

pub use admission::{Admission, Refusal, refused_range};

use crate::nic::NicFrame;
use crate::policy::IpCidr;
use crate::switch::{EgressReturn, EgressUplink, Switch, SwitchError};

const WAKER: Token = Token(0);

/// Bytes of frames one sandbox may have waiting for the gateway thread.
const INBOX_BYTES_PER_SANDBOX: usize = 4 << 20;

/// Configuration of a [`HostSocketUplink`].
#[derive(Clone, Debug)]
pub struct HostUplinkConfig {
    /// Destinations to admit although they are in a refused range (link-local, private,
    /// carrier-grade NAT, multicast, reserved, documentation). Loopback and the host's own
    /// addresses stay refused unless an entry names exactly that address (`/32`, `/128`).
    /// Empty by default: a sandbox reaches public unicast addresses only.
    pub allow: Vec<IpCidr>,
    /// Destinations to refuse besides the built-in ranges, checked before everything else: the
    /// worker's public address behind 1:1 NAT (not bound to an interface, so not seen as the
    /// host's own), and provider addresses outside the refused ranges.
    pub deny: Vec<IpCidr>,
    /// `(dialled, connected)`: a flow a sandbox opens to `dialled` is opened to `connected`
    /// instead, same port, without the range checks. For tests and for exposing one host
    /// service; UDP needs an IPv4 `connected`.
    pub redirects: Vec<(IpAddr, IpAddr)>,
    /// TCP connections plus UDP sockets one sandbox may hold.
    pub max_flows_per_sandbox: usize,
    /// The same for all of one tenant's sandboxes on this worker; at most half of `max_flows`.
    pub max_flows_per_tenant: usize,
    /// UDP sockets (one per source port) one sandbox may hold, within the above.
    pub max_udp_per_sandbox: usize,
    /// The same over all sandboxes; lowered to half the process's descriptor limit.
    pub max_flows: usize,
    /// How long a host connect, and then the sandbox's handshake, may take.
    pub connect_timeout: Duration,
    /// A UDP socket with no datagram either way for this long is closed.
    pub udp_idle_timeout: Duration,
    /// Send buffer of each gateway connection towards its sandbox: what the gateway holds
    /// unacknowledged per flow, and so its bytes in flight.
    pub stack_send_buffer: usize,
    /// `SO_RCVBUF` and `SO_SNDBUF` of every host TCP socket. Fixed, never autotuned: the kernel
    /// holds up to about twice each per flow, and a flow's throughput is at most about that
    /// window over the path's round trip. Values below 4 KiB are raised to it.
    pub host_recv_buffer: usize,
    pub host_send_buffer: usize,
}

impl Default for HostUplinkConfig {
    fn default() -> Self {
        Self {
            allow: Vec::new(),
            deny: Vec::new(),
            redirects: Vec::new(),
            max_flows_per_sandbox: 256,
            max_flows_per_tenant: 2048,
            max_udp_per_sandbox: 64,
            max_flows: 4096,
            connect_timeout: Duration::from_secs(30),
            udp_idle_timeout: Duration::from_secs(60),
            stack_send_buffer: 256 << 10,
            host_recv_buffer: 256 << 10,
            host_send_buffer: 256 << 10,
        }
    }
}

/// Counters of a [`HostSocketUplink`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct HostUplinkStats {
    pub tcp_opened: u64,
    pub tcp_open: u64,
    pub udp_opened: u64,
    pub udp_open: u64,
    /// UDP sockets closed to make room for a new source port at the per-sandbox cap.
    pub udp_evicted: u64,
    /// Flows refused for their destination.
    pub refused_destination: u64,
    /// Flows refused for a flow cap or a failure to get a socket.
    pub refused_capacity: u64,
    /// Host connects that failed or timed out.
    pub connect_failed: u64,
    pub bytes_to_host: u64,
    pub bytes_to_sandbox: u64,
    /// Frames dropped because a sandbox's queue to the gateway thread was full.
    pub inbox_drops: u64,
    /// Frames that are not IPv4 TCP or UDP, or are fragments.
    pub unsupported_frames: u64,
    /// Sandboxes the gateway holds a stack for.
    pub sandboxes: u64,
    /// In-place per-sandbox flow resets processed (e.g., on sandbox rollback).
    pub sandbox_flow_resets: u64,
    /// Flushes that found a sandbox's NIC full and left frames in its gateway stack.
    pub nic_full: u64,
    /// Turns given to open TCP flows.
    pub relay_turns: u64,
    /// Turns that stopped because the gateway stack's send buffer towards a sandbox was full:
    /// the sandbox had not acknowledged or opened its window.
    pub sandbox_send_full: u64,
    /// The latest flow whose send buffer towards its sandbox was full, from its `TCP_INFO`:
    /// congestion window (segments), unacknowledged segments, smoothed RTT (us), send MSS.
    pub send_full_cwnd: u64,
    pub send_full_unacked: u64,
    pub send_full_srtt_us: u64,
    pub send_full_mss: u64,
    /// Turns that stopped because a host socket's send buffer was full.
    pub host_write_full: u64,
    /// Times the gateway thread woke from its wait.
    pub loop_passes: u64,
    /// The flow cap in force: `max_flows`, lowered to half the descriptor limit.
    pub max_flows: u64,
    /// Whether the gateway thread is running. It stops only with the uplink or on a poll error
    /// or panic, after which all egress through it is dropped: alarm on it.
    pub running: bool,
    /// CPU time of the gateway thread, where the host reports it.
    pub cpu_ns: Option<u64>,
}

#[derive(Default)]
struct Counters {
    tcp_opened: AtomicU64,
    tcp_open: AtomicU64,
    udp_opened: AtomicU64,
    udp_open: AtomicU64,
    udp_evicted: AtomicU64,
    refused_destination: AtomicU64,
    refused_capacity: AtomicU64,
    connect_failed: AtomicU64,
    bytes_to_host: AtomicU64,
    bytes_to_sandbox: AtomicU64,
    inbox_drops: AtomicU64,
    unsupported_frames: AtomicU64,
    sandboxes: AtomicU64,
    sandbox_flow_resets: AtomicU64,
    nic_full: AtomicU64,
    relay_turns: AtomicU64,
    sandbox_send_full: AtomicU64,
    host_write_full: AtomicU64,
    send_full_sample: [AtomicU64; 4],
    loop_passes: AtomicU64,
    max_flows: AtomicU64,
    running: AtomicBool,
    thread_id: AtomicU64,
}

enum Msg {
    Frame(JobId, ProjectId, NicFrame),
    Removed(JobId),
    ResetFlows(JobId),
}

#[derive(Default)]
struct Inbox {
    msgs: VecDeque<Msg>,
    queued_bytes: HashMap<JobId, usize>,
}

struct Shared {
    inbox: Mutex<Inbox>,
    waker: Waker,
    stop: AtomicBool,
    counters: Counters,
}

/// The unprivileged uplink: one gateway thread, one event loop, a TCP stack per sandbox that
/// accepts whatever the sandbox dials, and a host socket per flow.
pub struct HostSocketUplink {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl HostSocketUplink {
    /// Start the gateway and make it `switch`'s uplink. The switch holds it; the gateway thread
    /// ends when the last holder drops it (or, once it next wakes, when the switch is gone).
    pub fn attach(
        switch: &Arc<Switch>,
        config: HostUplinkConfig,
    ) -> Result<Arc<Self>, SwitchError> {
        let ret: Weak<dyn EgressReturn> = Arc::<Switch>::downgrade(switch);
        let uplink = Self::spawn(config, ret)
            .map_err(|_| SwitchError::InvalidConfig("cannot start the egress uplink thread"))?;
        switch.set_egress_uplink(Arc::clone(&uplink) as Arc<dyn EgressUplink>)?;
        Ok(uplink)
    }

    /// Start the gateway, returning what it produces for sandboxes through `ret`. The thread
    /// ends when `ret` is gone or the uplink is dropped.
    pub fn spawn(config: HostUplinkConfig, ret: Weak<dyn EgressReturn>) -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let shared = Arc::new(Shared {
            inbox: Mutex::new(Inbox::default()),
            waker: Waker::new(poll.registry(), WAKER)?,
            stop: AtomicBool::new(false),
            counters: Counters::default(),
        });
        let gateway = gateway::Gateway::new(config, Arc::clone(&shared), ret, poll);
        let thread = std::thread::Builder::new()
            .name("rvisor-uplink".to_owned())
            .spawn(move || gateway.run())?;
        Ok(Arc::new(Self {
            shared,
            thread: Mutex::new(Some(thread)),
        }))
    }

    pub fn stats(&self) -> HostUplinkStats {
        let c = &self.shared.counters;
        let get = |v: &AtomicU64| v.load(Ordering::Relaxed);
        HostUplinkStats {
            tcp_opened: get(&c.tcp_opened),
            tcp_open: get(&c.tcp_open),
            udp_opened: get(&c.udp_opened),
            udp_open: get(&c.udp_open),
            udp_evicted: get(&c.udp_evicted),
            refused_destination: get(&c.refused_destination),
            refused_capacity: get(&c.refused_capacity),
            connect_failed: get(&c.connect_failed),
            bytes_to_host: get(&c.bytes_to_host),
            bytes_to_sandbox: get(&c.bytes_to_sandbox),
            inbox_drops: get(&c.inbox_drops),
            unsupported_frames: get(&c.unsupported_frames),
            sandboxes: get(&c.sandboxes),
            sandbox_flow_resets: get(&c.sandbox_flow_resets),
            nic_full: get(&c.nic_full),
            relay_turns: get(&c.relay_turns),
            sandbox_send_full: get(&c.sandbox_send_full),
            host_write_full: get(&c.host_write_full),
            send_full_cwnd: get(&c.send_full_sample[0]),
            send_full_unacked: get(&c.send_full_sample[1]),
            send_full_srtt_us: get(&c.send_full_sample[2]),
            send_full_mss: get(&c.send_full_sample[3]),
            loop_passes: get(&c.loop_passes),
            max_flows: get(&c.max_flows),
            running: c.running.load(Ordering::Acquire),
            cpu_ns: thread_cpu_ns(get(&c.thread_id)),
        }
    }

    /// Whether the gateway thread is alive and accepting frames.
    pub fn is_running(&self) -> bool {
        self.shared.counters.running.load(Ordering::Acquire)
    }

    /// Stop the gateway thread and wait for it to exit. Idempotent; after this returns,
    /// [`Self::is_running`] and `self.stats().running` are `false` and the switch drops
    /// subsequent egress frames.
    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        let _ = self.shared.waker.wake();
        let thread = self.thread.lock().unwrap().take();
        if let Some(thread) = thread
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }

    fn post(&self, msg: Msg) {
        if self.shared.stop.load(Ordering::Acquire) || !self.is_running() {
            return;
        }
        let was_empty = {
            let mut inbox = self.shared.inbox.lock().unwrap();
            if let Msg::Frame(job_id, _, frame) = &msg {
                let queued = inbox.queued_bytes.entry(*job_id).or_default();
                if *queued + frame.payload.len() > INBOX_BYTES_PER_SANDBOX {
                    self.shared
                        .counters
                        .inbox_drops
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                *queued += frame.payload.len();
            }
            let was_empty = inbox.msgs.is_empty();
            inbox.msgs.push_back(msg);
            was_empty
        };
        if was_empty {
            let _ = self.shared.waker.wake();
        }
    }

    fn post_reset_flows(&self, job_id: JobId) {
        if self.shared.stop.load(Ordering::Acquire) || !self.is_running() {
            return;
        }
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox
                .msgs
                .retain(|m| !matches!(m, Msg::Frame(id, _, _) if *id == job_id));
            inbox.queued_bytes.remove(&job_id);
            inbox.msgs.push_back(Msg::ResetFlows(job_id));
        }
        let _ = self.shared.waker.wake();
    }
}

impl EgressUplink for HostSocketUplink {
    fn send(&self, job_id: JobId, tenant_id: ProjectId, frame: NicFrame) {
        self.post(Msg::Frame(job_id, tenant_id, frame));
    }

    fn sandbox_removed(&self, job_id: JobId) {
        self.post(Msg::Removed(job_id));
    }

    fn sandbox_reset_flows(&self, job_id: JobId) {
        self.post_reset_flows(job_id);
    }

    fn is_running(&self) -> bool {
        HostSocketUplink::is_running(self)
    }
}

impl Drop for HostSocketUplink {
    fn drop(&mut self) {
        self.stop();
    }
}

/// On-CPU nanoseconds of thread `tid` of this process, from Linux's `schedstat`.
fn thread_cpu_ns(tid: u64) -> Option<u64> {
    if tid == 0 {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/schedstat")).ok()?;
    stat.split_whitespace().next()?.parse().ok()
}

/// The calling thread's id as `/proc` names it.
fn current_thread_id() -> u64 {
    std::fs::read_link("/proc/thread-self")
        .ok()
        .and_then(|p| p.file_name()?.to_str()?.parse().ok())
        .unwrap_or(0)
}

/// Half the process's soft limit on open descriptors, where the host reports it.
fn descriptor_budget() -> Option<usize> {
    let limits = std::fs::read_to_string("/proc/self/limits").ok()?;
    let line = limits.lines().find(|l| l.starts_with("Max open files"))?;
    let soft: usize = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(soft / 2)
}
