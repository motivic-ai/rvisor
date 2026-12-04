use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::sni_proxy::ProxyV2Header;

use super::pool::{RequestContext, ServicePool};
use super::scale_from_zero::format_http_503_retry_after;
use super::server::splice_streams;

// ===========================================================================
// 6. Client Address Preservation (L7 Headers & Per-Service Tenant Router)
// ===========================================================================

/// Configuration for L7 client-IP forwarding headers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClientIpForwardingConfig {
    /// When `false` (default at internet edge), strips untrusted client-supplied
    /// `X-Forwarded-For` and `Forwarded` headers to prevent IP spoofing.
    pub trust_existing_xff: bool,
    /// Emit RFC 7239 `Forwarded: for=...;proto=...` in addition to `X-Forwarded-For`.
    pub emit_forwarded: bool,
    /// Also prepend a PROXY protocol v2 binary preamble on the upstream TCP connection.
    pub emit_proxy_v2: bool,
}

impl Default for ClientIpForwardingConfig {
    fn default() -> Self {
        Self {
            trust_existing_xff: false,
            emit_forwarded: true,
            emit_proxy_v2: false,
        }
    }
}

/// Format an IP address as an RFC 7239 §6 `for=` node identifier
/// (`for=203.0.113.7` for IPv4, `for="[2001:db8::1]"` for IPv6).
pub fn format_rfc7239_for(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => format!("for={v4}"),
        IpAddr::V6(v6) => format!("for=\"[{v6}]\""),
    }
}

/// Rewrite HTTP headers to preserve the real external `client_ip` via `X-Forwarded-For`
/// and optional RFC 7239 `Forwarded`, stripping spoofed incoming headers when
/// `config.trust_existing_xff == false`.
pub fn inject_client_ip_headers(
    incoming_headers: &[(String, String)],
    client_ip: IpAddr,
    proto: &str,
    host: Option<&str>,
    config: &ClientIpForwardingConfig,
) -> Vec<(String, String)> {
    let mut existing_xff: Vec<String> = Vec::new();
    let mut existing_fwd: Vec<String> = Vec::new();
    let mut out: Vec<(String, String)> = Vec::with_capacity(incoming_headers.len() + 2);

    for (name, val) in incoming_headers {
        if name.eq_ignore_ascii_case("x-forwarded-for") {
            if config.trust_existing_xff && !val.trim().is_empty() {
                existing_xff.push(val.trim().to_owned());
            }
            continue;
        }
        if name.eq_ignore_ascii_case("forwarded") {
            if config.trust_existing_xff && !val.trim().is_empty() {
                existing_fwd.push(val.trim().to_owned());
            }
            continue;
        }
        out.push((name.clone(), val.clone()));
    }

    let ip_str = client_ip.to_string();
    let xff_val = if existing_xff.is_empty() {
        ip_str
    } else {
        format!("{}, {ip_str}", existing_xff.join(", "))
    };
    out.push(("X-Forwarded-For".to_owned(), xff_val));

    if config.emit_forwarded {
        let mut elem = format!("{};proto={proto}", format_rfc7239_for(client_ip));
        if let Some(h) = host
            && !h.is_empty()
        {
            elem.push_str(&format!(";host={h}"));
        }
        let fwd_val = if existing_fwd.is_empty() {
            elem
        } else {
            format!("{}, {elem}", existing_fwd.join(", "))
        };
        out.push(("Forwarded".to_owned(), fwd_val));
    }

    out
}

/// Forwarding mode for [`PerServiceTenantRouter`] (Candidate (c) tenant-boundary router).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TenantRouterMode {
    /// Decodes PROXY v2 from the shared pass-through proxy and re-emits PROXY v2 carrying
    /// the original external client IP:port to the chosen replica (zero IP loss across 2 hops).
    ChainedProxyV2,
    /// Decodes PROXY v2 from the shared pass-through proxy, reads HTTP/1.1 request headers,
    /// balances using the pool's L7 policy (`Header`/`Cookie`/`LeastInFlight`/etc.), injects
    /// `X-Forwarded-For` + `Forwarded` (and optional upstream PROXY v2), and forwards to replica.
    HttpL7(ClientIpForwardingConfig),
}

/// First-party per-service router sitting inside the tenant's boundary behind [`ProxyTierServer`]
/// (Candidate (c) architecture).
///
/// Decodes the incoming PROXY protocol v2 preamble written by the shared pass-through proxy
/// so the **original external client address** (never the shared proxy's loopback/internal IP)
/// reaches the service's replicas across both hops.
pub struct PerServiceTenantRouter {
    listen_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PerServiceTenantRouter {
    pub fn start(
        listen_addr: SocketAddr,
        pool: Arc<ServicePool>,
        mode: TenantRouterMode,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(listen_addr)?;
        let actual_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let accept_thread = thread::Builder::new()
            .name("rvisor-tenant-router".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let p = Arc::clone(&pool);
                            let m = mode.clone();
                            let _ = thread::Builder::new()
                                .name("rvisor-tenant-router-conn".into())
                                .spawn(move || {
                                    handle_tenant_router_conn(stream, actual_addr, p, m);
                                });
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            })?;

        Ok(Self {
            listen_addr: actual_addr,
            stop,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PerServiceTenantRouter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_tenant_router_conn(
    mut incoming: TcpStream,
    router_addr: SocketAddr,
    pool: Arc<ServicePool>,
    mode: TenantRouterMode,
) {
    let _ = incoming.set_nodelay(true);
    let _ = incoming.set_read_timeout(Some(Duration::from_secs(3)));

    // 1. Decode PROXY v2 preamble from the shared pass-through proxy to recover original client IP.
    let Ok(in_hdr) = ProxyV2Header::read_from(&mut incoming) else {
        let _ = incoming.shutdown(Shutdown::Both);
        return;
    };
    let original_client = in_hdr.src_addr.unwrap_or(router_addr);
    let original_dst = in_hdr.dst_addr.unwrap_or(router_addr);
    let authority = in_hdr.authority().map(str::to_owned);

    match mode {
        TenantRouterMode::ChainedProxyV2 => {
            let ctx = RequestContext::from_client_addr(original_client);
            let Some(lease) = pool.acquire_replica(&ctx) else {
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let Ok(mut backend) = TcpStream::connect_timeout(&lease.addr(), Duration::from_secs(3))
            else {
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let _ = backend.set_nodelay(true);
            let _ = incoming.set_read_timeout(None);

            // Re-emit PROXY v2 carrying the ORIGINAL external client address (never the proxy IP!).
            let Ok(mut out_hdr) = ProxyV2Header::proxy(original_client, original_dst) else {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            };
            if let Some(ref auth) = authority {
                out_hdr = out_hdr.with_authority(auth);
            }
            if backend.write_all(&out_hdr.encode()).is_err() {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            }
            splice_streams(incoming, backend);
            drop(lease);
        }
        TenantRouterMode::HttpL7(fwd_cfg) => {
            let mut raw = Vec::with_capacity(2048);
            let mut buf = [0u8; 4096];
            let header_end = loop {
                match incoming.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        raw.extend_from_slice(&buf[..n]);
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        if raw.len() > 64 * 1024 {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            };

            let header_text = String::from_utf8_lossy(&raw[..header_end]);
            let mut lines = header_text.split("\r\n");
            let Some(request_line) = lines.next() else {
                return;
            };
            let mut parsed_headers = Vec::new();
            let mut host_hdr: Option<String> = None;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_owned();
                    let val = v.trim().to_owned();
                    if key.eq_ignore_ascii_case("host") {
                        host_hdr = Some(val.clone());
                    }
                    parsed_headers.push((key, val));
                }
            }

            let mut ctx = RequestContext::from_client_addr(original_client);
            ctx.headers = parsed_headers.clone();
            let Some(lease) = pool.acquire_replica(&ctx) else {
                let resp = format_http_503_retry_after(1, "no healthy replicas");
                let _ = incoming.write_all(&resp);
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };

            let Ok(mut backend) = TcpStream::connect_timeout(&lease.addr(), Duration::from_secs(3))
            else {
                let resp = format_http_503_retry_after(1, "upstream connect failed");
                let _ = incoming.write_all(&resp);
                let _ = incoming.shutdown(Shutdown::Both);
                return;
            };
            let _ = backend.set_nodelay(true);
            let _ = incoming.set_read_timeout(None);

            if fwd_cfg.emit_proxy_v2
                && let Ok(mut out_hdr) = ProxyV2Header::proxy(original_client, original_dst)
            {
                if let Some(ref auth) = authority {
                    out_hdr = out_hdr.with_authority(auth);
                }
                if backend.write_all(&out_hdr.encode()).is_err() {
                    return;
                }
            }

            let rewritten = inject_client_ip_headers(
                &parsed_headers,
                original_client.ip(),
                "https",
                host_hdr.as_deref().or(authority.as_deref()),
                &fwd_cfg,
            );
            let mut out_req = Vec::with_capacity(raw.len() + 128);
            out_req.extend_from_slice(request_line.as_bytes());
            out_req.extend_from_slice(b"\r\n");
            for (k, v) in rewritten {
                out_req.extend_from_slice(k.as_bytes());
                out_req.extend_from_slice(b": ");
                out_req.extend_from_slice(v.as_bytes());
                out_req.extend_from_slice(b"\r\n");
            }
            out_req.extend_from_slice(b"\r\n");
            out_req.extend_from_slice(&raw[header_end + 4..]);

            if backend.write_all(&out_req).is_err() {
                let _ = incoming.shutdown(Shutdown::Both);
                let _ = backend.shutdown(Shutdown::Both);
                return;
            }
            splice_streams(incoming, backend);
            drop(lease);
        }
    }
}
