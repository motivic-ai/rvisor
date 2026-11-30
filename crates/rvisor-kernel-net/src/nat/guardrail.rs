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

#[derive(Clone, Debug)]
struct FlowInspectState {
    buf: Vec<u8>,
    verdict: GuardrailVerdict,
}

/// Per-sandbox in-stack egress domain guardrail tracking first-flight streams per TCP flow.
#[derive(Clone, Debug, Default)]
pub struct DomainGuardrail {
    policy: DomainPolicy,
    flows: HashMap<ConnHandle, FlowInspectState>,
}

impl DomainGuardrail {
    pub fn new(policy: DomainPolicy) -> Self {
        Self {
            policy,
            flows: HashMap::new(),
        }
    }

    pub fn policy(&self) -> &DomainPolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: DomainPolicy) {
        self.policy = policy;
        self.flows.clear();
    }

    pub fn is_enabled(&self) -> bool {
        self.policy.enabled
    }

    pub fn remove_flow(&mut self, h: ConnHandle) {
        self.flows.remove(&h);
    }

    /// Clear per-flow inspection buffers while preserving the configured [`DomainPolicy`].
    pub fn clear_flows(&mut self) {
        self.flows.clear();
    }

    pub fn verdict(&self, h: ConnHandle) -> Option<&GuardrailVerdict> {
        self.flows.get(&h).map(|s| &s.verdict)
    }

    /// Inspect newly written outbound bytes on TCP connection `h` (handles arbitrary 1-byte splits!).
    pub fn inspect_outbound_bytes(&mut self, h: ConnHandle, chunk: &[u8]) -> GuardrailVerdict {
        if !self.policy.enabled {
            return GuardrailVerdict::Allowed(None);
        }
        let state = self.flows.entry(h).or_insert_with(|| FlowInspectState {
            buf: Vec::new(),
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

        // Attempt TLS ClientHello SNI extraction first if starts with TLS Handshake record (0x16).
        let extracted = if state.buf.first() == Some(&0x16) {
            extract_tls_sni(&state.buf)
        } else {
            extract_http_host(&state.buf)
        };

        match extracted {
            ParseStatus::Found(host) => {
                let allowed = self.policy.evaluate_host(&host);
                state.buf.clear();
                state.buf.shrink_to_fit();
                state.verdict = if allowed {
                    GuardrailVerdict::Allowed(Some(host))
                } else {
                    GuardrailVerdict::Denied(Some(host))
                };
            }
            ParseStatus::NeedMore => {
                if state.buf.len() >= MAX_GUARDRAIL_BUFFER_BYTES {
                    state.buf.clear();
                    state.verdict = if self.policy.default_deny {
                        GuardrailVerdict::Denied(None)
                    } else {
                        GuardrailVerdict::Allowed(None)
                    };
                }
            }
            ParseStatus::NotPresent => {
                state.buf.clear();
                state.verdict = if self.policy.default_deny {
                    GuardrailVerdict::Denied(None)
                } else {
                    GuardrailVerdict::Allowed(None)
                };
            }
        }

        state.verdict.clone()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseStatus {
    Found(String),
    NeedMore,
    NotPresent,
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

/// Extract HTTP/1.x `Host:` header from a possibly split request buffer.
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

    // Search header lines delimited by \r\n (or \n).
    let mut start = 0usize;
    let mut first_line = true;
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
            continue;
        }
        if line.is_empty() {
            // Reached end of HTTP headers without seeing Host:.
            return ParseStatus::NotPresent;
        }
        if line.len() >= 5 && line[..5].eq_ignore_ascii_case(b"host:") {
            let Ok(val) = core::str::from_utf8(&line[5..]) else {
                return ParseStatus::NotPresent;
            };
            let trimmed = val.trim();
            // Strip optional `:port` (preserving bracketed IPv6 literals `[::1]:80`).
            let host = if let Some(rest) = trimmed.strip_prefix('[') {
                rest.split(']').next().unwrap_or(trimmed)
            } else {
                trimmed.split(':').next().unwrap_or(trimmed)
            };
            if !host.is_empty() {
                return ParseStatus::Found(host.to_ascii_lowercase());
            }
            return ParseStatus::NotPresent;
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
}
