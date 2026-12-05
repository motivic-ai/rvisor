//! Per-sandbox policy engine: bounded learned DNS allowances, bounded
//! split-segment TCP first-flight reassembly, and per-flow remembered verdicts.

use std::collections::HashMap;
use std::net::IpAddr;

use rvisor_protocol::{JobId, ProjectId};

use crate::address::{
    IPPROTO_ICMP, IPPROTO_ICMPV6, IPPROTO_TCP, IPPROTO_UDP, ParsedIpPacket, TransportMeta,
    tcp_flags,
};

use super::inspect::{ParseOutcome, inspect_first_flight};
use super::rules::{
    CidrRule, EgressPolicy, PolicyDropReason, RuleAction, is_special_protected_ip, normalize_domain,
};
use super::token::ExportedSandboxState;

/// Maximum contiguous first-flight TCP stream bytes reassembled per flow for
/// TLS ClientHello SNI or HTTP `Host:` inspection (handles 1.7–4 KiB
/// post-quantum X25519MLKEM768 ClientHellos with margin).
pub const MAX_FIRST_FLIGHT_BYTES: usize = 8192;

/// Maximum buffered packets per inspecting flow (sufficient for fragmented
/// post-quantum ClientHellos and HTTP/1.x headers without enabling memory
/// amplification).
pub const MAX_FIRST_FLIGHT_PACKETS: usize = 128;

/// Maximum total raw packet bytes buffered per inspecting flow across all held
/// segments.
pub const MAX_FIRST_FLIGHT_RAW_BYTES: usize = 2 * MAX_FIRST_FLIGHT_BYTES;

/// Maximum total `(dst_ip, domain)` learned DNS allowances retained per sandbox.
pub const MAX_LEARNED_ALLOWANCES: usize = 4_096;

/// Idle timeout for half-open / inspecting flows when the flow table is at capacity.
const INSPECTING_FLOW_IDLE_TIMEOUT_MS: u64 = 30_000;

/// Idle timeout for decided (`Allowed` / `Denied`) flows when the flow table is at capacity.
const DECIDED_FLOW_IDLE_TIMEOUT_MS: u64 = 300_000;

/// A DNS answer learned by the switch's DNS proxy for a sandbox.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LearnedAllowance {
    pub dst_ip: IpAddr,
    pub domain: String,
    pub expires_at_ms: u64,
}

/// TCP 4-tuple identifying an outbound flow for remembered policy verdicts.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FlowKey {
    pub src_ip: IpAddr,
    pub dst_ip: IpAddr,
    pub src_port: u16,
    pub dst_port: u16,
}

/// Serializable remembered verdict for a TCP flow.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportedVerdict {
    Allowed { domain: String },
    Denied,
}

/// Pair of `(FlowKey, ExportedVerdict)` stored in [`ExportedSandboxState`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedFlowVerdict {
    pub flow: FlowKey,
    pub verdict: ExportedVerdict,
}

/// Bounded first-flight TCP stream reassembler handling fragmented and
/// out-of-order TCP segments up to [`MAX_FIRST_FLIGHT_BYTES`],
/// [`MAX_FIRST_FLIGHT_PACKETS`], and [`MAX_FIRST_FLIGHT_RAW_BYTES`].
#[derive(Clone, Debug)]
struct FirstFlightBuffer {
    base_seq: Option<u32>,
    base_seq_locked: bool,
    buf: Vec<u8>,
    /// Bitset over `0..MAX_FIRST_FLIGHT_BYTES` (`128 * 64 = 8192` bits).
    present: [u64; 128],
    max_written: usize,
    buffered_packets: Vec<Vec<u8>>,
    buffered_raw_bytes: usize,
    duplicate_segments: usize,
}

impl FirstFlightBuffer {
    fn new(isn_plus_one: Option<u32>) -> Self {
        Self {
            base_seq: isn_plus_one,
            base_seq_locked: isn_plus_one.is_some(),
            buf: Vec::new(),
            present: [0u64; 128],
            max_written: 0,
            buffered_packets: Vec::new(),
            buffered_raw_bytes: 0,
            duplicate_segments: 0,
        }
    }

    fn insert_segment(&mut self, seq: u32, payload: &[u8], raw_pkt: Vec<u8>) -> Result<(), ()> {
        let base = match self.base_seq {
            Some(b) => {
                let rel_signed = seq.wrapping_sub(b) as i32;
                if rel_signed < 0 {
                    if self.base_seq_locked {
                        // Retransmission before ISN+1 or wrapped invalid sequence.
                        return Err(());
                    }
                    // Shift buffer right so earlier out-of-order segment becomes new base.
                    let shift = (-rel_signed) as usize;
                    if self.max_written + shift > MAX_FIRST_FLIGHT_BYTES {
                        return Err(());
                    }
                    self.shift_right(shift);
                    self.base_seq = Some(seq);
                    seq
                } else {
                    b
                }
            }
            None => {
                self.base_seq = Some(seq);
                seq
            }
        };

        let offset = seq.wrapping_sub(base) as usize;
        let end = offset.checked_add(payload.len()).ok_or(())?;
        if end > MAX_FIRST_FLIGHT_BYTES {
            return Err(());
        }

        // Check overlap against already-buffered bytes: reject conflicting
        // retransmissions (TCP overlap ambiguity / evasion) and detect
        // identical fully-covered duplicates.
        let mut all_present = true;
        for (i, &byte) in payload.iter().enumerate() {
            let pos = offset + i;
            if (self.present[pos / 64] & (1u64 << (pos % 64))) != 0 {
                if self.buf[pos] != byte {
                    return Err(());
                }
            } else {
                all_present = false;
            }
        }

        if all_present {
            self.duplicate_segments = self.duplicate_segments.saturating_add(1);
            if self.duplicate_segments > MAX_FIRST_FLIGHT_PACKETS {
                return Err(());
            }
            return Ok(());
        }

        if self.buffered_packets.len() >= MAX_FIRST_FLIGHT_PACKETS {
            return Err(());
        }
        if self.buffered_raw_bytes.saturating_add(raw_pkt.len()) > MAX_FIRST_FLIGHT_RAW_BYTES {
            return Err(());
        }

        if self.buf.len() < end {
            self.buf.resize(end, 0);
        }
        self.buf[offset..end].copy_from_slice(payload);
        for pos in offset..end {
            self.present[pos / 64] |= 1u64 << (pos % 64);
        }
        if end > self.max_written {
            self.max_written = end;
        }

        self.buffered_raw_bytes += raw_pkt.len();
        self.buffered_packets.push(raw_pkt);
        Ok(())
    }

    fn shift_right(&mut self, shift: usize) {
        if shift == 0 || self.max_written == 0 {
            return;
        }
        let new_len = self.max_written + shift;
        let mut new_buf = vec![0u8; new_len];
        new_buf[shift..shift + self.max_written].copy_from_slice(&self.buf[..self.max_written]);
        self.buf = new_buf;

        let mut new_present = [0u64; 128];
        for pos in 0..self.max_written {
            if (self.present[pos / 64] & (1u64 << (pos % 64))) != 0 {
                let npos = pos + shift;
                new_present[npos / 64] |= 1u64 << (npos % 64);
            }
        }
        self.present = new_present;
        self.max_written = new_len;
    }

    /// Length of the contiguous prefix starting at offset `0`.
    fn contiguous_len(&self) -> usize {
        let mut len = 0usize;
        for &word in &self.present {
            if word == u64::MAX {
                len += 64;
            } else {
                len += word.trailing_ones() as usize;
                break;
            }
        }
        len.min(self.buf.len())
    }

    fn contiguous_prefix(&self) -> &[u8] {
        let len = self.contiguous_len();
        &self.buf[..len]
    }
}

#[derive(Clone, Debug)]
enum FlowState {
    Inspecting(Box<FirstFlightBuffer>),
    Allowed { domain: String },
    Denied,
}

#[derive(Clone, Debug)]
struct FlowEntry {
    state: FlowState,
    last_seen_ms: u64,
}

/// Outcome of evaluating a packet against a sandbox's [`SandboxPolicyEngine`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EgressDecision {
    /// Forward these packets immediately (usually 1 packet, or the released burst
    /// of buffered first-flight segments once TLS SNI / HTTP Host was verified).
    Allow(Vec<Vec<u8>>),
    /// Hold packet inside the bounded first-flight buffer awaiting more bytes.
    Hold,
    /// Drop packet with the given reason.
    Deny(PolicyDropReason),
}

/// Per-sandbox switch-owned policy state (learned DNS allowances + remembered
/// TCP flow verdicts). Owned strictly by the switch, never writable by wardens.
pub struct SandboxPolicyEngine {
    pub policy: EgressPolicy,
    learned: HashMap<IpAddr, Vec<(String, u64)>>,
    learned_count: usize,
    last_known_now_ms: u64,
    flows: HashMap<FlowKey, FlowEntry>,
    max_flows: usize,
}

impl SandboxPolicyEngine {
    pub fn new(policy: EgressPolicy) -> Self {
        Self {
            policy,
            learned: HashMap::new(),
            learned_count: 0,
            last_known_now_ms: 0,
            flows: HashMap::new(),
            max_flows: 16_384,
        }
    }

    /// Record a learned DNS `(dst_ip, domain, expires_at_ms)` allowance from the DNS proxy.
    ///
    /// Special/metadata IPs are never recorded (prevents DNS rebinding attacks).
    /// Total stored allowances are bounded by [`MAX_LEARNED_ALLOWANCES`].
    pub fn record_learned_allowance(&mut self, dst_ip: IpAddr, domain: &str, expires_at_ms: u64) {
        if self.policy.block_metadata_and_local && is_special_protected_ip(dst_ip) {
            return;
        }
        let norm = normalize_domain(domain);
        if let Some(entries) = self.learned.get_mut(&dst_ip)
            && let Some((_, existing_exp)) = entries.iter_mut().find(|(d, _)| *d == norm)
        {
            *existing_exp = (*existing_exp).max(expires_at_ms);
            return;
        }

        if self.learned_count >= MAX_LEARNED_ALLOWANCES {
            self.prune_expired_allowances(self.last_known_now_ms);
        }
        if self.learned_count >= MAX_LEARNED_ALLOWANCES {
            self.evict_earliest_allowance();
        }

        self.learned
            .entry(dst_ip)
            .or_default()
            .push((norm, expires_at_ms));
        self.learned_count += 1;
    }

    /// Return all currently non-expired learned allowances.
    pub fn active_allowances(&self, now_ms: u64) -> Vec<LearnedAllowance> {
        let mut out = Vec::new();
        for (&dst_ip, entries) in &self.learned {
            for (domain, expires_at_ms) in entries {
                if *expires_at_ms > now_ms {
                    out.push(LearnedAllowance {
                        dst_ip,
                        domain: domain.clone(),
                        expires_at_ms: *expires_at_ms,
                    });
                }
            }
        }
        out
    }

    fn prune_expired_allowances(&mut self, now_ms: u64) {
        let mut total = 0usize;
        self.learned.retain(|_, entries| {
            entries.retain(|(_, exp)| *exp > now_ms);
            total += entries.len();
            !entries.is_empty()
        });
        self.learned_count = total;
    }

    fn evict_earliest_allowance(&mut self) {
        let mut oldest: Option<(IpAddr, usize, u64)> = None;
        for (&ip, entries) in &self.learned {
            for (idx, (_, exp)) in entries.iter().enumerate() {
                if oldest.is_none_or(|(_, _, best_exp)| *exp < best_exp) {
                    oldest = Some((ip, idx, *exp));
                }
            }
        }
        if let Some((ip, idx, _)) = oldest
            && let Some(entries) = self.learned.get_mut(&ip)
        {
            entries.swap_remove(idx);
            self.learned_count = self.learned_count.saturating_sub(1);
            if entries.is_empty() {
                self.learned.remove(&ip);
            }
        }
    }

    /// Check whether `dst_ip` has any active learned allowance permitted by `domain_rules`.
    /// Lazily prunes expired entries for `dst_ip`.
    fn has_any_learned_allowance(&mut self, dst_ip: IpAddr, now_ms: u64) -> bool {
        let Some(entries) = self.learned.get_mut(&dst_ip) else {
            return false;
        };
        let before = entries.len();
        entries.retain(|(_, exp)| *exp > now_ms);
        let removed = before - entries.len();
        self.learned_count = self.learned_count.saturating_sub(removed);
        if entries.is_empty() {
            self.learned.remove(&dst_ip);
            return false;
        }
        entries
            .iter()
            .any(|(domain, _)| self.policy.is_domain_allowed(domain))
    }

    /// Check whether `(dst_ip, hostname)` is both learned (non-expired) and allowed by `domain_rules`.
    fn is_learned_and_allowed(&self, dst_ip: IpAddr, hostname: &str, now_ms: u64) -> bool {
        let norm = normalize_domain(hostname);
        if !self.policy.is_domain_allowed(&norm) {
            return false;
        }
        self.learned.get(&dst_ip).is_some_and(|entries| {
            entries
                .iter()
                .any(|(domain, exp)| *exp > now_ms && *domain == norm)
        })
    }

    fn evict_idle_flows(&mut self, now_ms: u64) {
        self.flows.retain(|_, entry| {
            let timeout = match entry.state {
                FlowState::Inspecting(_) => INSPECTING_FLOW_IDLE_TIMEOUT_MS,
                FlowState::Allowed { .. } | FlowState::Denied => DECIDED_FLOW_IDLE_TIMEOUT_MS,
            };
            now_ms.saturating_sub(entry.last_seen_ms) < timeout
        });
    }

    /// Evaluate an outbound external IP packet against CIDR rules, metadata guard,
    /// learned DNS allowances, and switch-side first-flight SNI / HTTP Host inspection.
    pub fn evaluate_egress(
        &mut self,
        parsed: &ParsedIpPacket,
        raw_pkt: Vec<u8>,
        now_ms: u64,
    ) -> EgressDecision {
        self.last_known_now_ms = self.last_known_now_ms.max(now_ms);
        let dst_ip = parsed.dst_ip;
        let is_special = self.policy.block_metadata_and_local && is_special_protected_ip(dst_ip);

        // 1. Ordered CIDR rules (first match wins).
        for rule in &self.policy.cidr_rules {
            if cidr_rule_matches(rule, parsed) {
                return match rule.action {
                    RuleAction::Deny => EgressDecision::Deny(PolicyDropReason::CidrDenied),
                    RuleAction::Allow => {
                        if is_special && !rule.cidr.is_explicit_special_override() {
                            EgressDecision::Deny(PolicyDropReason::MetadataOrSpecialRangeBlocked)
                        } else {
                            EgressDecision::Allow(vec![raw_pkt])
                        }
                    }
                };
            }
        }

        // 2. Built-in metadata / link-local / loopback block.
        if is_special {
            return EgressDecision::Deny(PolicyDropReason::MetadataOrSpecialRangeBlocked);
        }

        // 3. Domain rules (guardrail + switch-side defense-in-depth SNI/Host check).
        if !self.policy.domain_rules.is_empty() {
            // Under domain-only rules, deny UDP (including QUIC) unless a CIDR rule allowed it.
            if parsed.proto == IPPROTO_UDP {
                return EgressDecision::Deny(PolicyDropReason::UdpDeniedUnderDomainPolicy);
            }
            let TransportMeta::Tcp {
                src_port,
                dst_port,
                seq,
                flags,
                payload_offset,
                payload_len,
                ..
            } = parsed.transport
            else {
                return EgressDecision::Deny(PolicyDropReason::CidrDenied);
            };

            let flow_key = FlowKey {
                src_ip: parsed.src_ip,
                dst_ip,
                src_port,
                dst_port,
            };

            let is_syn = (flags & tcp_flags::SYN) != 0 && (flags & tcp_flags::ACK) == 0;
            let is_rst = (flags & tcp_flags::RST) != 0;
            let is_fin = (flags & tcp_flags::FIN) != 0;
            let is_close = is_rst || is_fin;

            // Check connection teardown (FIN/RST) and new-connection port reuse (SYN)
            // BEFORE taking the fast path for remembered verdicts.
            if let Some(entry) = self.flows.get_mut(&flow_key) {
                match &entry.state {
                    FlowState::Allowed { .. } => {
                        if is_syn {
                            // New TCP connection reusing this 4-tuple: drop the stale
                            // verdict and force fresh SNI/Host inspection.
                            self.flows.remove(&flow_key);
                        } else if is_close {
                            // Allow the closing FIN/RST packet itself, then evict the flow.
                            self.flows.remove(&flow_key);
                            return EgressDecision::Allow(vec![raw_pkt]);
                        } else {
                            entry.last_seen_ms = now_ms;
                            return EgressDecision::Allow(vec![raw_pkt]);
                        }
                    }
                    FlowState::Denied => {
                        if is_syn {
                            // New TCP connection reusing this 4-tuple: clear stale verdict.
                            self.flows.remove(&flow_key);
                        } else if is_close {
                            // Clean up the flow entry while continuing to drop the denied flow.
                            self.flows.remove(&flow_key);
                            return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
                        } else {
                            entry.last_seen_ms = now_ms;
                            return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
                        }
                    }
                    FlowState::Inspecting(buf) => {
                        if is_syn && buf.base_seq != Some(seq.wrapping_add(1)) {
                            // New SYN with a different ISN replaces the stale inspecting buffer.
                            self.flows.remove(&flow_key);
                        } else {
                            entry.last_seen_ms = now_ms;
                        }
                    }
                }
            }

            // Destination IP must have a valid non-expired DNS allowance.
            if !self.has_any_learned_allowance(dst_ip, now_ms) {
                return EgressDecision::Deny(PolicyDropReason::UnlearnedDomainIp);
            }

            // TCP SYN opens the inspecting flow and locks ISN + 1.
            if is_syn && !is_close && payload_len == 0 {
                if !self.flows.contains_key(&flow_key) {
                    if self.flows.len() >= self.max_flows {
                        self.evict_idle_flows(now_ms);
                    }
                    if self.flows.len() < self.max_flows {
                        self.flows.insert(
                            flow_key,
                            FlowEntry {
                                state: FlowState::Inspecting(Box::new(FirstFlightBuffer::new(
                                    Some(seq.wrapping_add(1)),
                                ))),
                                last_seen_ms: now_ms,
                            },
                        );
                    }
                }
                return EgressDecision::Allow(vec![raw_pkt]);
            }

            // Pure ACKs / zero-payload handshake packets pass while inspecting.
            if payload_len == 0 {
                if is_close {
                    self.flows.remove(&flow_key);
                }
                return EgressDecision::Allow(vec![raw_pkt]);
            }

            // Do not forward uninspected payload on RST.
            if is_rst {
                self.flows.remove(&flow_key);
                return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
            }

            // Data segment on an inspecting flow: reassemble first flight and inspect SNI / Host.
            if !self.flows.contains_key(&flow_key) {
                if self.flows.len() >= self.max_flows {
                    self.evict_idle_flows(now_ms);
                }
                if self.flows.len() < self.max_flows {
                    self.flows.insert(
                        flow_key,
                        FlowEntry {
                            state: FlowState::Inspecting(Box::new(FirstFlightBuffer::new(None))),
                            last_seen_ms: now_ms,
                        },
                    );
                }
            }

            let Some(FlowEntry {
                state: FlowState::Inspecting(buf),
                last_seen_ms,
            }) = self.flows.get_mut(&flow_key)
            else {
                return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
            };
            *last_seen_ms = now_ms;

            let payload_slice = &raw_pkt[payload_offset..payload_offset + payload_len];
            if buf
                .insert_segment(seq, payload_slice, raw_pkt.clone())
                .is_err()
            {
                self.flows.insert(
                    flow_key,
                    FlowEntry {
                        state: FlowState::Denied,
                        last_seen_ms: now_ms,
                    },
                );
                return EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch);
            }

            let prefix = buf.contiguous_prefix();
            if prefix.is_empty() {
                // Waiting for segment containing byte 0 (out-of-order arrival).
                return EgressDecision::Hold;
            }

            let outcome = inspect_first_flight(
                prefix,
                dst_port,
                self.policy.allow_http_host_on_port_80,
                buf.base_seq_locked,
            );

            return match outcome {
                ParseOutcome::NeedMoreBytes => {
                    if prefix.len() >= MAX_FIRST_FLIGHT_BYTES || is_fin {
                        if is_fin {
                            self.flows.remove(&flow_key);
                        } else {
                            self.flows.insert(
                                flow_key,
                                FlowEntry {
                                    state: FlowState::Denied,
                                    last_seen_ms: now_ms,
                                },
                            );
                        }
                        EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                    } else {
                        EgressDecision::Hold
                    }
                }
                ParseOutcome::Found(hostname) => {
                    if self.is_learned_and_allowed(dst_ip, &hostname, now_ms) {
                        let released = if let Some(FlowEntry {
                            state: FlowState::Inspecting(mut fbuf),
                            ..
                        }) = self.flows.remove(&flow_key)
                        {
                            // Release buffered packets in exact TCP sequence order!
                            sort_tcp_packets_by_seq(&mut fbuf.buffered_packets, fbuf.base_seq);
                            fbuf.buffered_packets
                        } else {
                            vec![raw_pkt]
                        };
                        if !is_fin {
                            self.flows.insert(
                                flow_key,
                                FlowEntry {
                                    state: FlowState::Allowed {
                                        domain: normalize_domain(&hostname),
                                    },
                                    last_seen_ms: now_ms,
                                },
                            );
                        }
                        EgressDecision::Allow(released)
                    } else {
                        if is_fin {
                            self.flows.remove(&flow_key);
                        } else {
                            self.flows.insert(
                                flow_key,
                                FlowEntry {
                                    state: FlowState::Denied,
                                    last_seen_ms: now_ms,
                                },
                            );
                        }
                        EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                    }
                }
                ParseOutcome::Invalid => {
                    if is_fin {
                        self.flows.remove(&flow_key);
                    } else {
                        self.flows.insert(
                            flow_key,
                            FlowEntry {
                                state: FlowState::Denied,
                                last_seen_ms: now_ms,
                            },
                        );
                    }
                    EgressDecision::Deny(PolicyDropReason::SniOrHostMismatch)
                }
            };
        }

        // 4. Fallback default action.
        match self.policy.default_action {
            RuleAction::Allow => EgressDecision::Allow(vec![raw_pkt]),
            RuleAction::Deny => EgressDecision::Deny(PolicyDropReason::CidrDenied),
        }
    }

    /// Export all switch-learned state (allowances + remembered flow verdicts)
    /// for migration or switch restart survival.
    pub fn export_state(
        &self,
        job_id: JobId,
        tenant_id: ProjectId,
        network_id: u64,
        now_ms: u64,
    ) -> ExportedSandboxState {
        let learned_allowances = self.active_allowances(now_ms);
        let mut flow_verdicts = Vec::new();
        for (&flow, entry) in &self.flows {
            match &entry.state {
                FlowState::Allowed { domain } => flow_verdicts.push(ExportedFlowVerdict {
                    flow,
                    verdict: ExportedVerdict::Allowed {
                        domain: domain.clone(),
                    },
                }),
                FlowState::Denied => flow_verdicts.push(ExportedFlowVerdict {
                    flow,
                    verdict: ExportedVerdict::Denied,
                }),
                FlowState::Inspecting(_) => {}
            }
        }
        ExportedSandboxState {
            job_id,
            tenant_id,
            network_id,
            policy_digest: self.policy.digest(),
            learned_allowances,
            flow_verdicts,
        }
    }

    /// Import previously exported learned allowances and remembered flow verdicts.
    pub fn import_state(&mut self, state: ExportedSandboxState, now_ms: u64) {
        self.last_known_now_ms = self.last_known_now_ms.max(now_ms);
        for allowance in state.learned_allowances {
            if allowance.expires_at_ms > now_ms {
                self.record_learned_allowance(
                    allowance.dst_ip,
                    &allowance.domain,
                    allowance.expires_at_ms,
                );
            }
        }
        for fv in state.flow_verdicts {
            if self.flows.len() >= self.max_flows {
                break;
            }
            let st = match fv.verdict {
                ExportedVerdict::Allowed { domain } => FlowState::Allowed { domain },
                ExportedVerdict::Denied => FlowState::Denied,
            };
            self.flows.insert(
                fv.flow,
                FlowEntry {
                    state: st,
                    last_seen_ms: now_ms,
                },
            );
        }
    }

    /// Inspect remembered verdict for a flow (primarily for diagnostics/tests).
    pub fn flow_verdict(&self, flow: &FlowKey) -> Option<ExportedVerdict> {
        match &self.flows.get(flow)?.state {
            FlowState::Allowed { domain } => Some(ExportedVerdict::Allowed {
                domain: domain.clone(),
            }),
            FlowState::Denied => Some(ExportedVerdict::Denied),
            FlowState::Inspecting(_) => None,
        }
    }

    /// Clear all remembered per-flow verdicts and partial first-flight reassembly
    /// buffers (for example, on in-place sandbox rollback) while preserving the
    /// compiled policy and learned DNS allowances. Returns the count cleared.
    pub fn reset_flows(&mut self) -> usize {
        let cleared = self.flows.len();
        self.flows.clear();
        cleared
    }

    #[cfg(test)]
    pub(super) fn with_max_flows(mut self, max_flows: usize) -> Self {
        self.max_flows = max_flows;
        self
    }

    #[cfg(test)]
    pub(super) fn flow_count(&self) -> usize {
        self.flows.len()
    }

    #[cfg(test)]
    pub(super) fn learned_count(&self) -> usize {
        self.learned_count
    }

    #[cfg(test)]
    pub(super) fn inspecting_buffer_stats(&self, flow: &FlowKey) -> Option<(usize, usize)> {
        match &self.flows.get(flow)?.state {
            FlowState::Inspecting(buf) => {
                Some((buf.buffered_packets.len(), buf.buffered_raw_bytes))
            }
            _ => None,
        }
    }
}

fn cidr_rule_matches(rule: &CidrRule, parsed: &ParsedIpPacket) -> bool {
    if !rule.cidr.contains(parsed.dst_ip) {
        return false;
    }
    // IPv6 extension headers are not walked: any next header other than TCP, UDP or ICMP
    // counts as an unknown protocol, which a protocol- or port-scoped deny rule takes and
    // a protocol- or port-scoped allow rule does not.
    let deny = rule.action == RuleAction::Deny;
    let proto_unknown = parsed.is_v6
        && !matches!(
            parsed.proto,
            IPPROTO_TCP | IPPROTO_UDP | IPPROTO_ICMP | IPPROTO_ICMPV6
        );
    let proto_match = rule.proto.matches(parsed.proto) || (deny && proto_unknown);
    if rule.ports.is_all() {
        return proto_match;
    }
    match parsed.transport {
        TransportMeta::Tcp { dst_port, .. } | TransportMeta::Udp { dst_port, .. } => {
            proto_match && rule.ports.contains(dst_port)
        }
        TransportMeta::Icmp { .. } => false,
        TransportMeta::Other => deny && proto_match,
    }
}

fn sort_tcp_packets_by_seq(packets: &mut [Vec<u8>], base_seq: Option<u32>) {
    let Some(base) = base_seq else {
        return;
    };
    packets.sort_by_key(|pkt| {
        crate::address::parse_ip_packet(pkt)
            .and_then(|p| match p.transport {
                TransportMeta::Tcp { seq, .. } => Some(seq.wrapping_sub(base)),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    });
}
