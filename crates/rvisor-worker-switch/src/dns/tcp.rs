use std::collections::HashMap;
use std::net::IpAddr;

use rvisor_protocol::{JobId, ProjectId};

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

/// Maximum concurrent TCP/53 DNS sessions tracked per sandbox.
pub const MAX_TCP_DNS_SESSIONS: usize = 64;

/// Maximum per-session TCP/53 receive buffer size in bytes.
const MAX_TCP_DNS_RX_BUF: usize = 8192;

/// Maximum single DNS-over-TCP message length (excluding the 2-byte length prefix)
/// that fits in [`MAX_TCP_DNS_RX_BUF`].
pub const MAX_TCP_DNS_MSG_LEN: usize = MAX_TCP_DNS_RX_BUF - 2;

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
    last_active: u64,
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
    activity_clock: u64,
}

impl TcpDnsTable {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            next_isn: 0x1000_0000,
            activity_clock: 0,
        }
    }

    /// Number of currently tracked active TCP/53 sessions.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    fn bump_clock(&mut self) -> u64 {
        self.activity_clock = self.activity_clock.wrapping_add(1);
        self.activity_clock
    }

    fn evict_lru_if_full(&mut self, incoming: &TcpDnsKey) {
        if self.sessions.contains_key(incoming) || self.sessions.len() < MAX_TCP_DNS_SESSIONS {
            return;
        }
        if let Some(&victim) = self
            .sessions
            .iter()
            .min_by_key(|(_, sess)| sess.last_active)
            .map(|(k, _)| k)
        {
            self.sessions.remove(&victim);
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
        tenant_id: ProjectId,
        environment_id: u32,
        network_id: u64,
        mesh_ids: MeshSet,
        mesh_names: &MeshNames,
        policy: &EgressPolicy,
        now_ms: u64,
        resolve_sandbox_network: F,
    ) -> TcpDnsOutcome
    where
        F: Fn(JobId) -> Option<(ProjectId, u32, u64, MeshSet)>,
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
        tenant_id: ProjectId,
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
        F: Fn(JobId) -> Option<(ProjectId, u32, u64, MeshSet)>,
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
            self.evict_lru_if_full(&key);
            let tick = self.bump_clock();
            let isn = self.next_isn;
            self.next_isn = self.next_isn.wrapping_add(64_000);
            let client_next = seq.wrapping_add(1);
            self.sessions.insert(
                key,
                TcpDnsSession {
                    server_seq: isn.wrapping_add(1),
                    client_next_seq: client_next,
                    rx_buf: Vec::new(),
                    last_active: tick,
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

        let tick = self.bump_clock();
        let Some(sess) = self.sessions.get_mut(&key) else {
            return TcpDnsOutcome::default();
        };
        sess.last_active = tick;

        let mut replies = Vec::new();
        let mut all_learned = Vec::new();
        let mut ambiguous_aliases = 0u64;
        let mut pending_servfails = 0u64;
        let mut reset_session = false;

        if payload_len > 0 {
            let data = &raw_pkt[payload_offset..payload_offset + payload_len];
            // Accept in-order bytes (simple stream append for switch-local TCP/53)
            if seq == sess.client_next_seq && sess.rx_buf.len() + data.len() <= MAX_TCP_DNS_RX_BUF {
                sess.rx_buf.extend_from_slice(data);
                sess.client_next_seq = sess.client_next_seq.wrapping_add(data.len() as u32);
            }

            // Process all complete 2-byte length-prefixed DNS messages.
            while sess.rx_buf.len() >= 2 {
                let msg_len = u16::from_be_bytes([sess.rx_buf[0], sess.rx_buf[1]]) as usize;
                if msg_len > MAX_TCP_DNS_MSG_LEN {
                    let rst = build_tcp_reply(
                        parsed.dst_ip,
                        parsed.src_ip,
                        53,
                        src_port,
                        sess.server_seq,
                        sess.client_next_seq,
                        tcp_flags::RST | tcp_flags::ACK,
                        &[],
                    );
                    replies.push(rst);
                    reset_session = true;
                    break;
                }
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

        if reset_session {
            self.sessions.remove(&key);
        } else if (flags & tcp_flags::FIN) != 0 {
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

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::address::{AddressConfig, parse_ip_packet};
    use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};

    #[test]
    fn tcp_dns_table_caps_sessions_with_lru_eviction() {
        let mut table = TcpDnsTable::new();
        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();
        let mesh_names = MeshNames::default();

        let client = Ipv4Addr::new(10, 0, 0, 2);
        let server = Ipv4Addr::new(10, 0, 0, 1);

        // Open MAX_TCP_DNS_SESSIONS + 16 sessions.
        for port in 10_000u16..(10_000 + (MAX_TCP_DNS_SESSIONS as u16) + 16) {
            let syn =
                build_ipv4_tcp_packet(client, server, port, 53, 1, 0, tcp_flags::SYN, 65535, &[]);
            let parsed = parse_ip_packet(&syn).unwrap();
            let out = table.handle_tcp_packet(
                &parsed,
                &syn,
                &proxy,
                1,
                0,
                1,
                MeshSet::EMPTY,
                &mesh_names,
                &policy,
                1000,
                |_| None,
            );
            assert_eq!(out.replies.len(), 1);
            assert!(table.session_count() <= MAX_TCP_DNS_SESSIONS);
        }
        assert_eq!(table.session_count(), MAX_TCP_DNS_SESSIONS);

        // The earliest ports (10_000..10_016) must have been evicted, while the newest remain.
        let evicted_key = TcpDnsKey {
            client_ip: IpAddr::V4(client),
            server_ip: IpAddr::V4(server),
            client_port: 10_000,
        };
        let retained_key = TcpDnsKey {
            client_ip: IpAddr::V4(client),
            server_ip: IpAddr::V4(server),
            client_port: 10_000 + (MAX_TCP_DNS_SESSIONS as u16) + 15,
        };
        assert!(!table.sessions.contains_key(&evicted_key));
        assert!(table.sessions.contains_key(&retained_key));
    }

    #[test]
    fn tcp_dns_oversized_msg_len_emits_rst_and_closes_session() {
        let mut table = TcpDnsTable::new();
        let addr_cfg = AddressConfig::default();
        let aliases = InMemoryAliasDirectory::new();
        let upstream = MockUpstreamResolver::new();
        let proxy = DnsProxy {
            address_config: &addr_cfg,
            aliases: &aliases,
            upstream: &upstream,
        };
        let policy = EgressPolicy::deny_all();
        let mesh_names = MeshNames::default();

        let client = Ipv4Addr::new(10, 0, 0, 2);
        let server = Ipv4Addr::new(10, 0, 0, 1);
        let port = 42_000u16;

        // 1. Establish session with SYN.
        let syn =
            build_ipv4_tcp_packet(client, server, port, 53, 100, 0, tcp_flags::SYN, 65535, &[]);
        let parsed_syn = parse_ip_packet(&syn).unwrap();
        let syn_out = table.handle_tcp_packet(
            &parsed_syn,
            &syn,
            &proxy,
            1,
            0,
            1,
            MeshSet::EMPTY,
            &mesh_names,
            &policy,
            1000,
            |_| None,
        );
        assert_eq!(syn_out.replies.len(), 1);
        assert_eq!(table.session_count(), 1);

        // 2. Send a 2-byte length prefix claiming 8191 bytes (> MAX_TCP_DNS_MSG_LEN = 8190).
        let oversized_prefix = ((MAX_TCP_DNS_MSG_LEN as u16) + 1).to_be_bytes();
        let data_pkt = build_ipv4_tcp_packet(
            client,
            server,
            port,
            53,
            101,
            0,
            tcp_flags::ACK | tcp_flags::PSH,
            65535,
            &oversized_prefix,
        );
        let parsed_data = parse_ip_packet(&data_pkt).unwrap();
        let data_out = table.handle_tcp_packet(
            &parsed_data,
            &data_pkt,
            &proxy,
            1,
            0,
            1,
            MeshSet::EMPTY,
            &mesh_names,
            &policy,
            1001,
            |_| None,
        );
        assert_eq!(data_out.replies.len(), 1, "expected immediate RST reply");
        let rst_parsed = parse_ip_packet(&data_out.replies[0]).unwrap();
        match rst_parsed.transport {
            TransportMeta::Tcp { flags, .. } => {
                assert_ne!(flags & tcp_flags::RST, 0, "reply must carry RST flag");
            }
            other => panic!("expected TCP reply, got {other:?}"),
        }
        assert_eq!(
            table.session_count(),
            0,
            "session must be removed after RST"
        );
    }
}
