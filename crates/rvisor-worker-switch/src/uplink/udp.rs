//! UDP NAT and host socket relay for [`super::gateway::Gateway`].

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::Ordering;
use std::time::Instant;

use mio::net::UdpSocket;
use mio::{Interest, Token};
use rvisor_protocol::JobId;

use super::admission::admits;
use super::gateway::{FlowId, Gateway};
use crate::address::build_ipv4_udp_packet;
use crate::nic::NicFrame;

const UDP_DATAGRAMS_PER_TURN: usize = 64;
/// Destinations one UDP socket remembers; replies from any other source are dropped.
const UDP_PEERS: usize = 32;

pub(super) struct UdpFlow {
    pub(super) sock: UdpSocket,
    pub(super) token: Token,
    /// `(dialled, connected)` per destination this source has sent to.
    pub(super) peers: VecDeque<(SocketAddrV4, SocketAddr)>,
    pub(super) last_active: Instant,
}

impl Gateway {
    pub(super) fn on_udp(
        &mut self,
        job: JobId,
        src: SocketAddrV4,
        dst: SocketAddrV4,
        payload: &[u8],
        now: Instant,
    ) {
        let known = self
            .sandboxes
            .get(&job)
            .is_some_and(|sb| sb.udp.contains_key(&src));
        let target = if !known {
            // Check destination and capacity admission BEFORE evicting any existing UDP socket.
            let target = match self.admission.resolve(IpAddr::V4(*dst.ip())) {
                Ok(ip) => SocketAddr::new(ip, dst.port()),
                Err(_) => return self.count(|c| &c.refused_destination),
            };
            if self.config.max_udp_per_sandbox == 0 {
                return self.count(|c| &c.refused_capacity);
            }
            let Some(mut h) = self.holdings(job, true) else {
                return;
            };
            let at_udp_cap = h
                .sandbox_udp
                .is_some_and(|n| n >= self.config.max_udp_per_sandbox);
            if at_udp_cap {
                // Evicting the sandbox's idlest UDP socket frees one slot for this sandbox/tenant.
                h.total = h.total.saturating_sub(1);
                h.tenant = h.tenant.saturating_sub(1);
                h.sandbox = h.sandbox.saturating_sub(1);
                if let Some(n) = &mut h.sandbox_udp {
                    *n = n.saturating_sub(1);
                }
            }
            if !admits(&self.config, h) {
                return self.count(|c| &c.refused_capacity);
            }
            if at_udp_cap {
                self.evict_idlest_udp(job);
            }
            let token = self.next_token();
            let sock = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).and_then(
                |mut sock| {
                    self.poll
                        .registry()
                        .register(&mut sock, token, Interest::READABLE)?;
                    Ok(sock)
                },
            );
            let Ok(sock) = sock else {
                return self.count(|c| &c.refused_capacity);
            };
            self.tokens.insert(token, (job, FlowId::Udp(src)));
            self.flows += 1;
            self.count(|c| &c.udp_opened);
            self.counters().udp_open.fetch_add(1, Ordering::Relaxed);
            self.sandbox(job).udp.insert(
                src,
                UdpFlow {
                    sock,
                    token,
                    peers: VecDeque::from([(dst, target)]),
                    last_active: now,
                },
            );
            Some(target)
        } else {
            None
        };
        let admission = &self.admission;
        let flow = self
            .sandboxes
            .get_mut(&job)
            .and_then(|sb| sb.udp.get_mut(&src))
            .unwrap();
        let target = match target {
            Some(t) => t,
            None => match flow.peers.iter().find(|(dialled, _)| *dialled == dst) {
                Some(&(_, target)) => target,
                None => match admission.resolve(IpAddr::V4(*dst.ip())) {
                    Ok(ip) => {
                        let target = SocketAddr::new(ip, dst.port());
                        if flow.peers.len() == UDP_PEERS {
                            flow.peers.pop_front();
                        }
                        flow.peers.push_back((dst, target));
                        target
                    }
                    Err(_) => return self.count(|c| &c.refused_destination),
                },
            },
        };
        flow.last_active = now;
        if flow.sock.send_to(payload, target).is_ok() {
            self.counters()
                .bytes_to_host
                .fetch_add(payload.len() as u64, Ordering::Relaxed);
        }
    }

    pub(super) fn udp_readable(&mut self, job: JobId, src: SocketAddrV4, now: Instant) {
        let Some(flow) = self
            .sandboxes
            .get_mut(&job)
            .and_then(|sb| sb.udp.get_mut(&src))
        else {
            return;
        };
        let mut replies = Vec::new();
        let mut reads = 0;
        for _ in 0..UDP_DATAGRAMS_PER_TURN {
            let Ok((n, from)) = flow.sock.recv_from(&mut self.scratch) else {
                break;
            };
            reads += 1;
            if let Some(&(dialled, _)) = flow.peers.iter().find(|(_, target)| *target == from) {
                flow.last_active = now;
                replies.push(build_ipv4_udp_packet(
                    *dialled.ip(),
                    *src.ip(),
                    dialled.port(),
                    src.port(),
                    &self.scratch[..n],
                ));
                self.shared
                    .counters
                    .bytes_to_sandbox
                    .fetch_add(n as u64, Ordering::Relaxed);
            }
        }
        if reads == UDP_DATAGRAMS_PER_TURN {
            // Edge-triggered: ask for the readiness again instead of draining one socket dry.
            let (token, registry) = (flow.token, self.poll.registry());
            let _ = registry.reregister(&mut flow.sock, token, Interest::READABLE);
        }
        for reply in replies {
            self.deliver(job, NicFrame::new_ip(reply));
        }
    }

    /// Close the UDP socket of `job` that has been idle longest, to make room for a new source
    /// port: a guest that takes a fresh port per request keeps working at its cap.
    fn evict_idlest_udp(&mut self, job: JobId) {
        let Some(sb) = self.sandboxes.get_mut(&job) else {
            return;
        };
        let Some(&src) = sb
            .udp
            .iter()
            .min_by_key(|(_, f)| f.last_active)
            .map(|(k, _)| k)
        else {
            return;
        };
        let mut flow = sb.udp.remove(&src).unwrap();
        let _ = self.poll.registry().deregister(&mut flow.sock);
        self.tokens.remove(&flow.token);
        self.flows -= 1;
        self.counters().udp_open.fetch_sub(1, Ordering::Relaxed);
        self.count(|c| &c.udp_evicted);
    }
}
