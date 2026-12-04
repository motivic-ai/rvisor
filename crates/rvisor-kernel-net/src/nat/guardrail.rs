//! In-stack egress domain guardrail (defense-in-depth alongside `rvisor-worker-switch`).
//!
//! Performs bounded first-flight TCP send-stream reassembly (up to 8 KiB, safe against
//! 1-byte TCP splits and post-quantum multi-kilobyte TLS ClientHellos), extracts the
//! TLS ClientHello SNI extension or HTTP/1.x `Host:` header, matches against ordered
//! allowlist/denylist domain patterns, and remembers per-flow verdicts.

use std::collections::HashMap;

use crate::tcp::ConnHandle;

/// Maximum first-flight send-stream bytes buffered per flow while awaiting complete
/// TLS ClientHello SNI or HTTP `Host:` header (handles 1-byte splits & PQ key shares).
pub const MAX_GUARDRAIL_BUFFER_BYTES: usize = 8192;

/// Domain pattern supporting exact hostnames and leading wildcard (`*.example.com`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DomainPattern {
    raw: String,
    suffix: Option<String>,
}

impl DomainPattern {
    pub fn new(pattern: impl AsRef<str>) -> Self {
        let lower = pattern
            .as_ref()
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let suffix = lower.strip_prefix("*.").map(|s| format!(".{s}"));
        Self { raw: lower, suffix }
    }

    /// Return the normalized lowercase pattern string.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// Case-insensitive hostname match (`*.example.com` matches `a.example.com` and `a.b.example.com`,
    /// not bare `example.com`).
    pub fn matches(&self, host: &str) -> bool {
        let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
        if let Some(suf) = &self.suffix {
            h.len() > suf.len() && h.ends_with(suf.as_str())
        } else {
            h == self.raw
        }
    }
}

/// Ordered allow/deny domain policy configuration.
#[derive(Clone, Debug, Default)]
pub struct DomainPolicy {
    pub enabled: bool,
    /// When `true`, any domain not matching `allowlist` (or missing SNI/Host) is denied.
    pub default_deny: bool,
    pub allowlist: Vec<DomainPattern>,
    pub denylist: Vec<DomainPattern>,
}

impl DomainPolicy {
    pub fn allowlist_only(patterns: &[&str]) -> Self {
        Self {
            enabled: true,
            default_deny: true,
            allowlist: patterns.iter().map(DomainPattern::new).collect(),
            denylist: Vec::new(),
        }
    }

    pub fn denylist_only(patterns: &[&str]) -> Self {
        Self {
            enabled: true,
            default_deny: false,
            allowlist: Vec::new(),
            denylist: patterns.iter().map(DomainPattern::new).collect(),
        }
    }

    /// Evaluate a parsed hostname against denylist (precedence) then allowlist then default.
    pub fn evaluate_host(&self, host: &str) -> bool {
        if self.denylist.iter().any(|p| p.matches(host)) {
            return false;
        }
        if self.allowlist.iter().any(|p| p.matches(host)) {
            return true;
        }
        !self.default_deny
    }
}

/// Per-flow inspection verdict.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuardrailVerdict {
    /// Need more bytes before TLS ClientHello SNI / HTTP Host header is complete.
    Pending,
    /// Flow permitted (optionally naming the inspected domain).
    Allowed(Option<String>),
    /// Flow denied by domain policy (optionally naming the rejected domain).
    Denied(Option<String>),
}

/// Action returned by [`DomainGuardrail::stage_outbound`] for [`crate::stack::NetStack::tcp_send`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GuardrailStage {
    /// Guardrail is disabled or flow is already `Allowed` with no buffered prefix;
    /// caller may send `chunk` directly to TCP.
    PassThrough,
    /// Flow is already `Allowed`, but still holds buffered prefix bytes that must be
    /// flushed to TCP before sending `chunk`.
    FlushPendingBeforeSend,
    /// `chunk` was completely absorbed into the pre-verdict inspection buffer and the
    /// verdict is still `Pending`. Caller must NOT transmit anything yet and should
    /// return `Ok(n)` to the writer.
    BufferedPending(usize),
    /// Verdict just transitioned to `Allowed`; `staged_from_chunk` bytes of `chunk`
    /// were appended to the buffered prefix. Caller must flush the buffered prefix
    /// through TCP, and if fully flushed, send `&chunk[staged_from_chunk..]`.
    AllowedWithBuffered { staged_from_chunk: usize },
    /// Verdict is `Denied` (and the flow entry has been removed from `self.flows`).
    /// Caller must close the TCP socket and return `Err(Errno::EACCES)`.
    Denied(Option<String>),
}

/// Result of claiming a flow's buffered outbound bytes for TCP flush.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PendingTxTake {
    /// No buffered bytes pending and no flush currently in progress.
    Empty,
    /// Another thread is currently flushing this flow's buffered prefix;
    /// callers must not transmit ahead of it.
    InProgress,
    /// Caller now owns the buffered prefix and must complete via
    /// [`DomainGuardrail::finish_pending_tx`] (or [`DomainGuardrail::remove_flow`]).
    Taken(Vec<u8>),
}

#[derive(Clone, Debug)]
struct FlowInspectState {
    buf: Vec<u8>,
    pending_tx: Vec<u8>,
    flushing: bool,
    verdict: GuardrailVerdict,
}

/// Per-sandbox in-stack egress domain guardrail tracking first-flight streams per TCP flow.
#[derive(Clone, Debug, Default)]
pub struct DomainGuardrail {
    policy: DomainPolicy,
    flows: HashMap<ConnHandle, FlowInspectState>,
    pending_tx_flows: usize,
}

impl DomainGuardrail {
    pub fn new(policy: DomainPolicy) -> Self {
        Self {
            policy,
            flows: HashMap::new(),
            pending_tx_flows: 0,
        }
    }

    pub fn policy(&self) -> &DomainPolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: DomainPolicy) {
        self.policy = policy;
        self.flows.clear();
        self.pending_tx_flows = 0;
    }

    pub fn is_enabled(&self) -> bool {
        self.policy.enabled
    }

    pub fn remove_flow(&mut self, h: ConnHandle) {
        if let Some(removed) = self.flows.remove(&h)
            && !removed.pending_tx.is_empty()
        {
            self.pending_tx_flows = self.pending_tx_flows.saturating_sub(1);
        }
    }

    /// Number of flows currently tracked in the guardrail table.
    pub fn flow_count(&self) -> usize {
        self.flows.len()
    }

    /// Returns `true` if at least one `Allowed` flow still has buffered outbound bytes
    /// awaiting TCP flush (`O(1)` fast path).
    #[inline]
    pub fn has_pending_tx(&self) -> bool {
        self.pending_tx_flows > 0
    }

    /// Snapshot of tracked flow handles (for pruning closed TCP connections without
    /// holding the guardrail lock across TCP shard locks).
    pub fn flow_handles(&self) -> Vec<ConnHandle> {
        self.flows.keys().copied().collect()
    }

    /// Snapshot of flow handles that currently hold buffered outbound bytes awaiting
    /// TCP flush (so callers never hold the guardrail lock across TCP shard locks).
    pub fn pending_tx_handles(&self) -> Vec<ConnHandle> {
        if self.pending_tx_flows == 0 {
            return Vec::new();
        }
        self.flows
            .iter()
            .filter_map(|(&h, s)| (!s.pending_tx.is_empty() && !s.flushing).then_some(h))
            .collect()
    }

    /// Clear per-flow inspection buffers while preserving the configured [`DomainPolicy`].
    pub fn clear_flows(&mut self) {
        self.flows.clear();
        self.pending_tx_flows = 0;
    }

    pub fn verdict(&self, h: ConnHandle) -> Option<&GuardrailVerdict> {
        self.flows.get(&h).map(|s| &s.verdict)
    }

    /// Claim any buffered outbound bytes awaiting TCP flush for an `Allowed` flow.
    pub fn take_pending_tx(&mut self, h: ConnHandle) -> PendingTxTake {
        let Some(state) = self.flows.get_mut(&h) else {
            return PendingTxTake::Empty;
        };
        if state.flushing {
            return PendingTxTake::InProgress;
        }
        if state.pending_tx.is_empty() {
            return PendingTxTake::Empty;
        }
        self.pending_tx_flows = self.pending_tx_flows.saturating_sub(1);
        state.flushing = true;
        PendingTxTake::Taken(core::mem::take(&mut state.pending_tx))
    }

    /// Complete an in-flight flush claimed by [`Self::take_pending_tx`], restoring any
    /// unsent remainder bytes at the front of `h`'s pending flush buffer after a partial
    /// `TcpEngine::send` or `EAGAIN`.
    pub fn finish_pending_tx(&mut self, h: ConnHandle, mut unsent: Vec<u8>) {
        if let Some(state) = self.flows.get_mut(&h) {
            state.flushing = false;
            if !unsent.is_empty() {
                if state.pending_tx.is_empty() {
                    self.pending_tx_flows += 1;
                    state.pending_tx = unsent;
                } else {
                    unsent.extend_from_slice(&state.pending_tx);
                    state.pending_tx = unsent;
                }
            }
        }
    }

    /// Stage and inspect outbound TCP payload for `h` without leaking pre-verdict bytes.
    ///
    /// - While `Pending`, bytes are buffered inside the flow state (up to
    ///   [`MAX_GUARDRAIL_BUFFER_BYTES`]) and nothing is transmitted on the wire.
    /// - When `Allowed`, all buffered bytes move into `pending_tx` for in-order flush.
    /// - When `Denied`, the flow entry is immediately removed so it never leaks.
    pub fn stage_outbound(&mut self, h: ConnHandle, chunk: &[u8]) -> GuardrailStage {
        if !self.policy.enabled {
            return GuardrailStage::PassThrough;
        }

        if let Some(state) = self.flows.get(&h) {
            match &state.verdict {
                GuardrailVerdict::Allowed(_) => {
                    return if state.pending_tx.is_empty() && !state.flushing {
                        GuardrailStage::PassThrough
                    } else {
                        GuardrailStage::FlushPendingBeforeSend
                    };
                }
                GuardrailVerdict::Denied(_) => {
                    let removed = self.flows.remove(&h);
                    if let Some(ref s) = removed
                        && !s.pending_tx.is_empty()
                    {
                        self.pending_tx_flows = self.pending_tx_flows.saturating_sub(1);
                    }
                    let host = match removed.map(|s| s.verdict) {
                        Some(GuardrailVerdict::Denied(host)) => host,
                        _ => None,
                    };
                    return GuardrailStage::Denied(host);
                }
                GuardrailVerdict::Pending => {}
            }
        }

        if chunk.is_empty() {
            return GuardrailStage::BufferedPending(0);
        }

        let state = self.flows.entry(h).or_insert_with(|| FlowInspectState {
            buf: Vec::new(),
            pending_tx: Vec::new(),
            flushing: false,
            verdict: GuardrailVerdict::Pending,
        });

        let remaining = MAX_GUARDRAIL_BUFFER_BYTES.saturating_sub(state.buf.len());
        let take = chunk.len().min(remaining);
        state.buf.extend_from_slice(&chunk[..take]);

        let verdict = evaluate_buffer(&self.policy, &state.buf);
        match verdict {
            GuardrailVerdict::Pending => GuardrailStage::BufferedPending(take),
            GuardrailVerdict::Allowed(host) => {
                state.verdict = GuardrailVerdict::Allowed(host);
                let was_empty = state.pending_tx.is_empty();
                state.pending_tx = core::mem::take(&mut state.buf);
                if was_empty && !state.pending_tx.is_empty() {
                    self.pending_tx_flows += 1;
                }
                GuardrailStage::AllowedWithBuffered {
                    staged_from_chunk: take,
                }
            }
            GuardrailVerdict::Denied(host) => {
                self.remove_flow(h);
                GuardrailStage::Denied(host)
            }
        }
    }

    /// Inspect newly written outbound bytes on TCP connection `h` (handles arbitrary 1-byte splits!).
    pub fn inspect_outbound_bytes(&mut self, h: ConnHandle, chunk: &[u8]) -> GuardrailVerdict {
        if !self.policy.enabled {
            return GuardrailVerdict::Allowed(None);
        }
        let state = self.flows.entry(h).or_insert_with(|| FlowInspectState {
            buf: Vec::new(),
            pending_tx: Vec::new(),
            flushing: false,
            verdict: GuardrailVerdict::Pending,
        });

        match &state.verdict {
            GuardrailVerdict::Allowed(_) | GuardrailVerdict::Denied(_) => {
                return state.verdict.clone();
            }
            GuardrailVerdict::Pending => {}
        }

        let remaining = MAX_GUARDRAIL_BUFFER_BYTES.saturating_sub(state.buf.len());
        let take = chunk.len().min(remaining);
        state.buf.extend_from_slice(&chunk[..take]);

        let verdict = evaluate_buffer(&self.policy, &state.buf);
        if verdict != GuardrailVerdict::Pending {
            state.buf.clear();
            state.buf.shrink_to_fit();
            state.verdict = verdict.clone();
        }
        verdict
    }
}

fn evaluate_buffer(policy: &DomainPolicy, buf: &[u8]) -> GuardrailVerdict {
    if buf.is_empty() {
        return GuardrailVerdict::Pending;
    }
    // Attempt TLS ClientHello SNI extraction first if starts with TLS Handshake record (0x16).
    let extracted = if buf.first() == Some(&0x16) {
        extract_tls_sni(buf)
    } else {
        extract_http_host(buf)
    };

    match extracted {
        ParseStatus::Found(host) => {
            if policy.evaluate_host(&host) {
                GuardrailVerdict::Allowed(Some(host))
            } else {
                GuardrailVerdict::Denied(Some(host))
            }
        }
        ParseStatus::Rejected => GuardrailVerdict::Denied(None),
        ParseStatus::NeedMore => {
            if buf.len() >= MAX_GUARDRAIL_BUFFER_BYTES {
                // Fail closed when inspection budget is exhausted while default-deny
                // or any denylist rule is active (prevents >8 KiB padding bypasses).
                if policy.default_deny || !policy.denylist.is_empty() {
                    GuardrailVerdict::Denied(None)
                } else {
                    GuardrailVerdict::Allowed(None)
                }
            } else {
                GuardrailVerdict::Pending
            }
        }
        ParseStatus::NotPresent => {
            if policy.default_deny {
                GuardrailVerdict::Denied(None)
            } else {
                GuardrailVerdict::Allowed(None)
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseStatus {
    Found(String),
    NeedMore,
    NotPresent,
    /// Malformed or conflicting framing (e.g. duplicate conflicting `Host:` headers)
    /// that must always be rejected.
    Rejected,
}

/// Extract SNI `host_name` from a (possibly fragmented across multiple TLS records) ClientHello.
pub fn extract_tls_sni(data: &[u8]) -> ParseStatus {
    // Reassemble TLS Handshake record payloads (record type 0x16) across record boundaries.
    let mut hs = Vec::new();
    let mut pos = 0usize;
    let mut expected_hs_total: Option<usize> = None;

    while pos < data.len() {
        if pos + 5 > data.len() {
            return ParseStatus::NeedMore;
        }
        let rec_type = data[pos];
        if rec_type != 0x16 {
            return ParseStatus::NotPresent;
        }
        let rec_len = u16::from_be_bytes([data[pos + 3], data[pos + 4]]) as usize;
        if rec_len > 16_384 {
            return ParseStatus::NotPresent;
        }
        if pos + 5 + rec_len > data.len() {
            // Partial record: check if we already have enough handshake bytes to parse SNI!
            hs.extend_from_slice(&data[pos + 5..]);
            return parse_client_hello_sni(&hs, true);
        }
        hs.extend_from_slice(&data[pos + 5..pos + 5 + rec_len]);
        pos += 5 + rec_len;

        if expected_hs_total.is_none() && hs.len() >= 4 {
            if hs[0] != 0x01 {
                return ParseStatus::NotPresent; // not ClientHello
            }
            let hs_len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | (hs[3] as usize);
            expected_hs_total = Some(4 + hs_len);
        }
        if let Some(total) = expected_hs_total
            && hs.len() >= total
        {
            return parse_client_hello_sni(&hs[..total], false);
        }
    }

    if hs.len() >= 4 {
        parse_client_hello_sni(&hs, true)
    } else {
        ParseStatus::NeedMore
    }
}

fn parse_client_hello_sni(hs: &[u8], partial: bool) -> ParseStatus {
    if hs.len() < 4 {
        return ParseStatus::NeedMore;
    }
    if hs[0] != 0x01 {
        return ParseStatus::NotPresent;
    }
    let hs_len = ((hs[1] as usize) << 16) | ((hs[2] as usize) << 8) | (hs[3] as usize);
    let end = (4 + hs_len).min(hs.len());
    let mut i = 4usize;

    // client_version (2) + random (32) = 34 bytes
    if i + 34 > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    i += 34;

    // session_id
    if i + 1 > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    let sid_len = hs[i] as usize;
    i += 1;
    if i + sid_len > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    i += sid_len;

    // cipher_suites
    if i + 2 > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    let cs_len = u16::from_be_bytes([hs[i], hs[i + 1]]) as usize;
    i += 2;
    if i + cs_len > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    i += cs_len;

    // compression_methods
    if i + 1 > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    let comp_len = hs[i] as usize;
    i += 1;
    if i + comp_len > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    i += comp_len;

    // extensions length
    if i + 2 > end {
        return if partial {
            ParseStatus::NeedMore
        } else {
            ParseStatus::NotPresent
        };
    }
    let ext_total = u16::from_be_bytes([hs[i], hs[i + 1]]) as usize;
    i += 2;
    let ext_end = i + ext_total;

    while i + 4 <= end && i < ext_end {
        let ext_type = u16::from_be_bytes([hs[i], hs[i + 1]]);
        let ext_len = u16::from_be_bytes([hs[i + 2], hs[i + 3]]) as usize;
        i += 4;
        if i + ext_len > end {
            return if partial {
                ParseStatus::NeedMore
            } else {
                ParseStatus::NotPresent
            };
        }
        if ext_type == 0x0000 {
            // SNI extension: list_len(2), name_type(1)==0, name_len(2), host_name
            let ext = &hs[i..i + ext_len];
            if ext.len() >= 5 {
                let mut epos = 2usize;
                let list_len = u16::from_be_bytes([ext[0], ext[1]]) as usize;
                let list_end = (2 + list_len).min(ext.len());
                while epos + 3 <= list_end {
                    let name_type = ext[epos];
                    let name_len = u16::from_be_bytes([ext[epos + 1], ext[epos + 2]]) as usize;
                    epos += 3;
                    if epos + name_len > list_end {
                        break;
                    }
                    if name_type == 0x00
                        && let Ok(name) = core::str::from_utf8(&ext[epos..epos + name_len])
                    {
                        return ParseStatus::Found(name.to_ascii_lowercase());
                    }
                    epos += name_len;
                }
            }
            return ParseStatus::NotPresent;
        }
        i += ext_len;
    }

    if partial || end < 4 + hs_len {
        ParseStatus::NeedMore
    } else {
        ParseStatus::NotPresent
    }
}

fn extract_authority_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    // Strip optional `:port` (preserving bracketed IPv6 literals `[::1]:80`).
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
        inside
    } else {
        trimmed.split(':').next().unwrap_or(trimmed)
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// Extract HTTP/1.x `Host:` header (or `CONNECT host:port` authority target) from a
/// possibly split request buffer. Rejects duplicate conflicting `Host:` headers.
pub fn extract_http_host(data: &[u8]) -> ParseStatus {
    // Verify it could start with an ASCII HTTP method prefix (avoid waiting forever on non-HTTP binary protocols).
    let methods: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"HEAD ",
        b"DELETE ",
        b"PATCH ",
        b"OPTIONS ",
        b"CONNECT ",
    ];
    let could_be_http = methods
        .iter()
        .any(|m| data.starts_with(&m[..data.len().min(m.len())]));
    if !could_be_http {
        return ParseStatus::NotPresent;
    }

    // Search all header lines delimited by \r\n (or \n) through the terminating blank line
    // so duplicate conflicting `Host:` headers are always detected.
    let mut start = 0usize;
    let mut first_line = true;
    let mut found_host: Option<String> = None;
    while start < data.len() {
        let Some(rel_nl) = data[start..].iter().position(|&b| b == b'\n') else {
            return ParseStatus::NeedMore;
        };
        let mut line = &data[start..start + rel_nl];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        start += rel_nl + 1;

        if first_line {
            first_line = false;
            if line.starts_with(b"CONNECT ") {
                let Ok(req_line) = core::str::from_utf8(line) else {
                    return ParseStatus::Rejected;
                };
                let mut parts = req_line.split_ascii_whitespace();
                let _method = parts.next();
                let Some(authority) = parts.next() else {
                    return ParseStatus::Rejected;
                };
                let Some(host) = extract_authority_host(authority) else {
                    return ParseStatus::Rejected;
                };
                found_host = Some(host);
            }
            continue;
        }
        if line.is_empty() {
            // Reached end of HTTP headers.
            return match found_host {
                Some(host) => ParseStatus::Found(host),
                None => ParseStatus::NotPresent,
            };
        }
        if line.len() >= 5 && line[..5].eq_ignore_ascii_case(b"host:") {
            let Ok(val) = core::str::from_utf8(&line[5..]) else {
                return ParseStatus::Rejected;
            };
            let Some(host) = extract_authority_host(val) else {
                return ParseStatus::Rejected;
            };
            if let Some(prev) = &found_host {
                if prev.trim_end_matches('.') != host.trim_end_matches('.') {
                    return ParseStatus::Rejected;
                }
            } else {
                found_host = Some(host);
            }
        }
    }

    ParseStatus::NeedMore
}

/// Build a synthetic TLS 1.3 ClientHello carrying `sni` (utility for tests & verification).
pub fn build_test_tls_client_hello(sni: &str, pad_bytes: usize) -> Vec<u8> {
    let sni_bytes = sni.as_bytes();
    let sni_list_len = 1 + 2 + sni_bytes.len();
    let sni_ext_len = 2 + sni_list_len;

    let mut exts = Vec::new();
    // Optional padding extension (type 0x0015) before SNI to simulate PQ key_share offsets!
    if pad_bytes > 0 {
        exts.extend_from_slice(&0x0015u16.to_be_bytes());
        exts.extend_from_slice(&(pad_bytes as u16).to_be_bytes());
        exts.resize(exts.len() + pad_bytes, 0x42);
    }
    // SNI extension (type 0x0000)
    exts.extend_from_slice(&0x0000u16.to_be_bytes());
    exts.extend_from_slice(&(sni_ext_len as u16).to_be_bytes());
    exts.extend_from_slice(&(sni_list_len as u16).to_be_bytes());
    exts.push(0x00); // host_name
    exts.extend_from_slice(&(sni_bytes.len() as u16).to_be_bytes());
    exts.extend_from_slice(sni_bytes);

    let mut body = Vec::new();
    body.extend_from_slice(&[0x03, 0x03]); // TLS 1.2 legacy version
    body.extend_from_slice(&[0xaa; 32]); // random
    body.push(0); // session_id_len
    body.extend_from_slice(&2u16.to_be_bytes()); // cipher_suites_len
    body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
    body.push(1); // compression_methods_len
    body.push(0); // null compression
    body.extend_from_slice(&(exts.len() as u16).to_be_bytes());
    body.extend_from_slice(&exts);

    let mut hs = Vec::with_capacity(4 + body.len());
    hs.push(0x01); // ClientHello
    let blen = body.len();
    hs.push(((blen >> 16) & 0xff) as u8);
    hs.push(((blen >> 8) & 0xff) as u8);
    hs.push((blen & 0xff) as u8);
    hs.extend_from_slice(&body);

    let mut rec = Vec::with_capacity(5 + hs.len());
    rec.push(0x16); // Handshake
    rec.extend_from_slice(&[0x03, 0x01]); // record version
    rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    rec.extend_from_slice(&hs);
    rec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guardrail_handles_1_byte_split_pq_sni_and_http_host() {
        let mut g = DomainGuardrail::new(DomainPolicy::allowlist_only(&[
            "allowed.example.com",
            "*.trusted.io",
        ]));

        // 1-byte split TLS ClientHello with 2048-byte PQ padding before SNI!
        let hello_ok = build_test_tls_client_hello("api.trusted.io", 2048);
        let h1 = ConnHandle::new(0, 1, 1);
        let mut final_v = GuardrailVerdict::Pending;
        for b in &hello_ok {
            final_v = g.inspect_outbound_bytes(h1, core::slice::from_ref(b));
            if final_v != GuardrailVerdict::Pending {
                break;
            }
        }
        assert_eq!(
            final_v,
            GuardrailVerdict::Allowed(Some("api.trusted.io".into()))
        );

        let hello_bad = build_test_tls_client_hello("evil.example.com", 1024);
        let h2 = ConnHandle::new(0, 2, 1);
        let mut bad_v = GuardrailVerdict::Pending;
        for b in &hello_bad {
            bad_v = g.inspect_outbound_bytes(h2, core::slice::from_ref(b));
            if bad_v != GuardrailVerdict::Pending {
                break;
            }
        }
        assert_eq!(
            bad_v,
            GuardrailVerdict::Denied(Some("evil.example.com".into()))
        );

        // 1-byte split HTTP Host header!
        let http_ok =
            b"GET /pkg HTTP/1.1\r\nUser-Agent: curl\r\nHost: allowed.example.com:80\r\n\r\n";
        let h3 = ConnHandle::new(0, 3, 1);
        let mut hv = GuardrailVerdict::Pending;
        for b in http_ok {
            hv = g.inspect_outbound_bytes(h3, core::slice::from_ref(b));
            if hv != GuardrailVerdict::Pending {
                break;
            }
        }
        assert_eq!(
            hv,
            GuardrailVerdict::Allowed(Some("allowed.example.com".into()))
        );
    }

    #[test]
    fn denylist_fails_closed_when_8k_budget_exhausted_before_sni_or_host() {
        let mut g = DomainGuardrail::new(DomainPolicy::denylist_only(&["evil.example.com"]));

        // TLS ClientHello with >8 KiB padding extension pushing SNI past MAX_GUARDRAIL_BUFFER_BYTES.
        let padded_tls = build_test_tls_client_hello("evil.example.com", 9000);
        let h_tls = ConnHandle::new(0, 10, 1);
        assert_eq!(
            g.inspect_outbound_bytes(h_tls, &padded_tls),
            GuardrailVerdict::Denied(None),
            "denylist mode must fail closed when TLS SNI is pushed past 8 KiB budget"
        );

        // HTTP request with >8 KiB padding header before Host:.
        let mut padded_http = b"GET / HTTP/1.1\r\nX-Pad: ".to_vec();
        padded_http.resize(padded_http.len() + MAX_GUARDRAIL_BUFFER_BYTES, b'A');
        padded_http.extend_from_slice(b"\r\nHost: evil.example.com\r\n\r\n");
        let h_http = ConnHandle::new(0, 11, 1);
        assert_eq!(
            g.inspect_outbound_bytes(h_http, &padded_http),
            GuardrailVerdict::Denied(None),
            "denylist mode must fail closed when HTTP Host is pushed past 8 KiB budget"
        );

        // When enabled with default_deny=false and NO denylist rules, >8 KiB remains allowed.
        let mut permissive = DomainGuardrail::new(DomainPolicy {
            enabled: true,
            default_deny: false,
            allowlist: Vec::new(),
            denylist: Vec::new(),
        });
        let h_perm = ConnHandle::new(0, 12, 1);
        assert_eq!(
            permissive.inspect_outbound_bytes(h_perm, &padded_tls),
            GuardrailVerdict::Allowed(None)
        );
    }

    #[test]
    fn connect_authority_and_duplicate_conflicting_host_headers() {
        let mut g = DomainGuardrail::new(DomainPolicy::denylist_only(&["evil.example.com"]));

        // CONNECT target without Host: header is parsed and enforced.
        let h_conn_bad = ConnHandle::new(0, 20, 1);
        assert_eq!(
            g.inspect_outbound_bytes(h_conn_bad, b"CONNECT evil.example.com:443 HTTP/1.1\r\n\r\n"),
            GuardrailVerdict::Denied(Some("evil.example.com".into()))
        );

        let h_conn_ok = ConnHandle::new(0, 21, 1);
        assert_eq!(
            g.inspect_outbound_bytes(h_conn_ok, b"CONNECT ok.example.com:443 HTTP/1.1\r\n\r\n"),
            GuardrailVerdict::Allowed(Some("ok.example.com".into()))
        );

        // Duplicate conflicting Host: headers must be rejected even in denylist mode.
        let h_dup = ConnHandle::new(0, 22, 1);
        assert_eq!(
            g.inspect_outbound_bytes(
                h_dup,
                b"GET / HTTP/1.1\r\nHost: ok.example.com\r\nHost: evil.example.com\r\n\r\n",
            ),
            GuardrailVerdict::Denied(None)
        );

        // Conflicting CONNECT authority vs Host: header must be rejected.
        let h_conn_conflict = ConnHandle::new(0, 23, 1);
        assert_eq!(
            g.inspect_outbound_bytes(
                h_conn_conflict,
                b"CONNECT ok.example.com:443 HTTP/1.1\r\nHost: evil.example.com:443\r\n\r\n",
            ),
            GuardrailVerdict::Denied(None)
        );

        // Matching CONNECT authority and Host: header is allowed.
        let h_conn_match = ConnHandle::new(0, 24, 1);
        assert_eq!(
            g.inspect_outbound_bytes(
                h_conn_match,
                b"CONNECT ok.example.com:443 HTTP/1.1\r\nHost: ok.example.com:443\r\n\r\n",
            ),
            GuardrailVerdict::Allowed(Some("ok.example.com".into()))
        );
    }
}
