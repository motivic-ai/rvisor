use std::collections::HashMap;
use std::net::IpAddr;

use rvisor_protocol::{JobId, TenantId};

use crate::address::{
    TransportMeta, build_ipv4_tcp_packet, build_ipv4_udp_packet, build_ipv6_tcp_packet,
    build_ipv6_udp_packet, tcp_flags,
};
use crate::location::{MeshNames, MeshSet};
use crate::policy::{EgressPolicy, LearnedAllowance};

use super::proxy::build_error_response;
use super::{DnsMessage, DnsProxy, DnsProxyOutcome, RCODE_SERVFAIL};

// ============================================================================
// UDP/53 & TCP/53 Packet-Level DNS Responder (in-switch)
// ============================================================================

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct TcpDnsKey {
    client_ip: IpAddr,
    server_ip: IpAddr,
    client_port: u16,
}

struct TcpDnsSession {
    server_seq: u32,
    client_next_seq: u32,
    rx_buf: Vec<u8>,
}

/// Result of processing one inbound TCP/53 packet through [`TcpDnsTable`].
#[derive(Clone, Debug, Default)]
pub struct TcpDnsOutcome {
    /// Response IP packets to enqueue back to the sandbox.
    pub replies: Vec<Vec<u8>>,
    /// Newly learned `(dst_ip, domain, expires_at_ms)` allowances.
    pub learned_allowances: Vec<LearnedAllowance>,
    /// Number of queries in this packet that hit an ambiguous internal short alias.
    pub ambiguous_aliases: u64,
    /// Number of queries in this packet answered `SERVFAIL` because a needed job location was
    /// pending.
    pub pending_servfails: u64,
}

/// Lightweight per-sandbox TCP/53 responder so guests using TCP DNS (RFC 1035 §4.2.2
/// 2-byte length-prefixed queries) talk directly to the switch's [`DnsProxy`].
#[derive(Default)]
pub struct TcpDnsTable {
    sessions: HashMap<TcpDnsKey, TcpDnsSession>,
    next_isn: u32,
}

impl TcpDnsTable {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            next_isn: 0x1000_0000,
        }
    }

    /// Handle one inbound TCP/53 IP packet from a sandbox and return response IP packet(s),
    /// newly learned allowances, and ambiguous-alias query count.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_tcp_packet<F>(
        &mut self,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        proxy: &DnsProxy<'_>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        resolve_sandbox_network: F,
    ) -> TcpDnsOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
    {
        self.handle_tcp_packet_with_pending(
            parsed,
            raw_pkt,
            proxy,
            None,
            tenant_id,
            environment_id,
            network_id,
            mesh_ids,
            mesh_names,
            policy,
            now_ms,
            false,
            resolve_sandbox_network,
            |_, _| {},
            || false,
        )
    }

    /// Like [`Self::handle_tcp_packet`], calling `take_pending()` after each query; if it
    /// returns `true` (a needed alias or job location was pending) and the query did not already
    /// decide an ambiguous alias, the query is answered with `SERVFAIL` instead of a negative
    /// answer and counted in [`TcpDnsOutcome::pending_servfails`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_tcp_packet_with_pending<F, A, P>(
        &mut self,
        parsed: &crate::address::ParsedIpPacket,
        raw_pkt: &[u8],
        proxy: &DnsProxy<'_>,
        requester: Option<JobId>,
        tenant_id: TenantId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        allow_alias_pending: bool,
        resolve_sandbox_network: F,
        on_alias_pending: A,
        mut take_pending: P,
    ) -> TcpDnsOutcome
    where
        F: Fn(JobId) -> Option<(TenantId, u32, u64, MeshSet)>,
        A: Fn(u64, &str),
        P: FnMut() -> bool,
    {
        let TransportMeta::Tcp {
            src_port,
            dst_port: 53,
            seq,
            flags,
            payload_offset,
            payload_len,
            ..
        } = parsed.transport
        else {
            return TcpDnsOutcome::default();
        };

        let key = TcpDnsKey {
            client_ip: parsed.src_ip,
            server_ip: parsed.dst_ip,
            client_port: src_port,
        };

        if (flags & tcp_flags::RST) != 0 {
            self.sessions.remove(&key);
            return TcpDnsOutcome::default();
        }

        if (flags & tcp_flags::SYN) != 0 {
            let isn = self.next_isn;
            self.next_isn = self.next_isn.wrapping_add(64_000);
            let client_next = seq.wrapping_add(1);
            self.sessions.insert(
                key,
                TcpDnsSession {
                    server_seq: isn.wrapping_add(1),
                    client_next_seq: client_next,
                    rx_buf: Vec::new(),
                },
            );
            let syn_ack = build_tcp_reply(
                parsed.dst_ip,
                parsed.src_ip,
                53,
                src_port,
                isn,
                client_next,
                tcp_flags::SYN | tcp_flags::ACK,
                &[],
            );
            return TcpDnsOutcome {
                replies: vec![syn_ack],
                learned_allowances: Vec::new(),
                ambiguous_aliases: 0,
                pending_servfails: 0,
            };
        }

        let Some(sess) = self.sessions.get_mut(&key) else {
            return TcpDnsOutcome::default();
        };

        let mut replies = Vec::new();
        let mut all_learned = Vec::new();
        let mut ambiguous_aliases = 0u64;
        let mut pending_servfails = 0u64;

        if payload_len > 0 {
            let data = &raw_pkt[payload_offset..payload_offset + payload_len];
            // Accept in-order bytes (simple stream append for switch-local TCP/53)
            if seq == sess.client_next_seq && sess.rx_buf.len() + data.len() <= 8192 {
                sess.rx_buf.extend_from_slice(data);
                sess.client_next_seq = sess.client_next_seq.wrapping_add(data.len() as u32);
            }

            // Process all complete 2-byte length-prefixed DNS messages.
            while sess.rx_buf.len() >= 2 {
                let msg_len = u16::from_be_bytes([sess.rx_buf[0], sess.rx_buf[1]]) as usize;
                if sess.rx_buf.len() < 2 + msg_len {
                    break;
                }
                let query_wire = sess.rx_buf[2..2 + msg_len].to_vec();
                sess.rx_buf.drain(..2 + msg_len);

                let mut outcome = proxy.handle_query_with_pending(
                    &query_wire,
                    requester,
                    tenant_id,
                    environment_id,
                    network_id,
                    mesh_ids,
                    mesh_names,
                    policy,
                    now_ms,
                    allow_alias_pending,
                    &resolve_sandbox_network,
                    &on_alias_pending,
                );
                if take_pending() && !outcome.ambiguous_alias {
                    let (id, question) = match DnsMessage::parse(&query_wire) {
                        Ok(req) => (req.id, req.questions.into_iter().next()),
                        Err(_) => (0, None),
                    };
                    outcome = DnsProxyOutcome {
                        response_wire: build_error_response(id, question, RCODE_SERVFAIL),
                        learned_allowances: Vec::new(),
                        ambiguous_alias: false,
                    };
                    pending_servfails += 1;
                }
                all_learned.extend(outcome.learned_allowances);
                ambiguous_aliases += u64::from(outcome.ambiguous_alias);

                let mut tcp_payload = Vec::with_capacity(2 + outcome.response_wire.len());
                tcp_payload.extend_from_slice(&(outcome.response_wire.len() as u16).to_be_bytes());
                tcp_payload.extend_from_slice(&outcome.response_wire);

                let pkt = build_tcp_reply(
                    parsed.dst_ip,
                    parsed.src_ip,
                    53,
                    src_port,
                    sess.server_seq,
                    sess.client_next_seq,
                    tcp_flags::ACK | tcp_flags::PSH,
                    &tcp_payload,
                );
                sess.server_seq = sess.server_seq.wrapping_add(tcp_payload.len() as u32);
                replies.push(pkt);
            }
        }

        if (flags & tcp_flags::FIN) != 0 {
            sess.client_next_seq = sess.client_next_seq.wrapping_add(1);
            let fin_ack = build_tcp_reply(
                parsed.dst_ip,
                parsed.src_ip,
                53,
                src_port,
                sess.server_seq,
                sess.client_next_seq,
                tcp_flags::FIN | tcp_flags::ACK,
                &[],
            );
            replies.push(fin_ack);
            self.sessions.remove(&key);
        }

        TcpDnsOutcome {
            replies,
            learned_allowances: all_learned,
            ambiguous_aliases,
            pending_servfails,
        }
    }
}

/// Build an IPv4 or IPv6 UDP reply packet swapping `(dst_ip, 53)` -> `(src_ip, src_port)`.
pub fn build_udp_dns_reply(
    server_ip: IpAddr,
    client_ip: IpAddr,
    client_port: u16,
    dns_response: &[u8],
) -> Option<Vec<u8>> {
    match (server_ip, client_ip) {
        (IpAddr::V4(s), IpAddr::V4(c)) => {
            Some(build_ipv4_udp_packet(s, c, 53, client_port, dns_response))
        }
        (IpAddr::V6(s), IpAddr::V6(c)) => {
            Some(build_ipv6_udp_packet(s, c, 53, client_port, dns_response))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tcp_reply(
    src_ip: IpAddr,
    dst_ip: IpAddr,
    src_port: u16,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    payload: &[u8],
) -> Vec<u8> {
    match (src_ip, dst_ip) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            build_ipv4_tcp_packet(s, d, src_port, dst_port, seq, ack, flags, 65535, payload)
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            build_ipv6_tcp_packet(s, d, src_port, dst_port, seq, ack, flags, 65535, payload)
        }
        _ => Vec::new(),
    }
}
