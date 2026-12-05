//! Background mTLS 1.3 X.509-SVID renewal loop (`POST /v1/renew`) for `rvisor-worker`.
//!
//! Periodically checks the on-disk leaf SVID validity window and, once at most 50% of its TTL
//! remains, calls the control-plane enrollment server's `POST /v1/renew` endpoint over mTLS 1.3
//! using [`rvisor_infra_svid::ServiceMtlsConnector`] and [`rvisor_common::http1`]. Renewed PEM
//! credentials are written atomically (mode `0o600` for the private key) via
//! [`rvisor_common::fs`] and hot-reloaded into [`rvisor_infra_svid::PemSvidReloader`] without
//! dropping active connections.

use std::io::{self, BufReader};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rvisor_common::fs::{atomic_write_file, atomic_write_secret_file};
use rvisor_common::http1::{HttpLimits, HttpRequest, read_response, write_request};
use rvisor_common::json::{as_object, opt_str, opt_u64, parse_slice, req_str};
use rvisor_infra_svid::{
    PemSvidReloader, RotatingSvidStore, ServiceMtlsClientConfig, ServiceMtlsConnector,
    SvidPemPaths, SvidRoleKind, TrustBundleStore, load_svid_from_pem_files, now_unix_secs,
};

use crate::worker::WorkerShared;

/// Default remaining-TTL fraction at which background renewal triggers (50% remaining).
pub const DEFAULT_RENEW_REMAINING_FRACTION: f64 = 0.5;
/// Default maximum sleep between on-disk certificate validity checks.
pub const DEFAULT_RENEW_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Default initial backoff after a transient renewal failure.
pub const DEFAULT_INITIAL_RETRY_BACKOFF: Duration = Duration::from_secs(2);
/// Default maximum backoff after repeated renewal failures.
pub const DEFAULT_MAX_RETRY_BACKOFF: Duration = Duration::from_secs(60);
/// Default TCP connect, TLS handshake, and HTTP read/write timeout for `/v1/renew`.
pub const DEFAULT_RENEW_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RENEW_RESPONSE_BYTES: usize = 256 * 1024;

/// Parsed HTTPS endpoint for mTLS SVID renewal (`POST /v1/renew`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedRenewUrl {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedRenewUrl {
    /// Formats the HTTP/1.1 `Host` header value.
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Resolves `(host, port)` to a [`SocketAddr`], preferring IPv4 candidates first.
    pub fn resolve_addr(&self) -> io::Result<SocketAddr> {
        let mut addrs: Vec<SocketAddr> =
            (self.host.as_str(), self.port).to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!(
                    "renew URL host `{}:{}` resolved to no addresses",
                    self.host, self.port
                ),
            ));
        }
        addrs.sort_by_key(|a| a.is_ipv6());
        Ok(addrs[0])
    }
}

/// Parses an `https://` SVID renewal URL. Fails closed on non-HTTPS schemes or malformed hosts.
pub fn parse_renew_url(raw: &str) -> Result<ParsedRenewUrl, String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| format!("invalid svid renew_url `{raw}`: must use `https://` scheme"))?;
    if rest.is_empty() || rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(format!(
            "invalid svid renew_url `{raw}`: contains whitespace or control characters"
        ));
    }

    let (authority, path) = match rest.split_once('/') {
        Some((auth, p)) if !p.is_empty() => (auth, format!("/{p}")),
        Some((auth, _)) => (auth, "/v1/renew".to_owned()),
        None => (rest, "/v1/renew".to_owned()),
    };
    if authority.is_empty() {
        return Err(format!("invalid svid renew_url `{raw}`: missing host"));
    }

    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_bracket.split_once(']') else {
            return Err(format!(
                "invalid svid renew_url `{raw}`: unclosed IPv6 bracket"
            ));
        };
        if ipv6.is_empty() {
            return Err(format!("invalid svid renew_url `{raw}`: empty IPv6 host"));
        }
        let port = if tail.is_empty() {
            443
        } else if let Some(port_str) = tail.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| format!("invalid svid renew_url `{raw}`: invalid port"))?
        } else {
            return Err(format!(
                "invalid svid renew_url `{raw}`: unexpected trailing authority `{tail}`"
            ));
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.is_empty() {
            return Err(format!("invalid svid renew_url `{raw}`: empty host"));
        }
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("invalid svid renew_url `{raw}`: invalid port"))?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 443)
    };

    Ok(ParsedRenewUrl { host, port, path })
}

/// Configuration for the background worker SVID renewal loop.
#[derive(Clone)]
pub struct SvidRenewConfig {
    /// HTTPS mTLS renewal URL (`POST /v1/renew`).
    pub renew_url: String,
    /// On-disk PEM file paths and SPIFFE trust domain to atomically update.
    pub paths: SvidPemPaths,
    /// Shared hot-swappable leaf SVID resolver used for mTLS client authentication.
    pub resolver: Arc<RotatingSvidStore>,
    /// Shared hot-swappable SPIFFE trust-anchor bundle store.
    pub trust_bundle: TrustBundleStore,
    /// Optional [`PemSvidReloader`] notified immediately after writing renewed PEM files.
    pub reloader: Option<PemSvidReloader>,
    /// TCP connect, TLS handshake, and HTTP read/write timeout.
    pub io_timeout: Duration,
    /// Maximum sleep interval between on-disk certificate validity checks.
    pub check_interval: Duration,
    /// Initial retry backoff after a transient renewal failure.
    pub initial_retry_backoff: Duration,
    /// Maximum exponential retry backoff after repeated failures.
    pub max_retry_backoff: Duration,
    /// Remaining-TTL fraction at which renewal triggers (default `0.5` = 50% remaining).
    pub renew_at_remaining_fraction: f64,
}

impl SvidRenewConfig {
    /// Constructs a renewal configuration with production defaults.
    pub fn new(
        renew_url: impl Into<String>,
        paths: SvidPemPaths,
        resolver: Arc<RotatingSvidStore>,
        trust_bundle: TrustBundleStore,
    ) -> Self {
        Self {
            renew_url: renew_url.into(),
            paths,
            resolver,
            trust_bundle,
            reloader: None,
            io_timeout: DEFAULT_RENEW_IO_TIMEOUT,
            check_interval: DEFAULT_RENEW_CHECK_INTERVAL,
            initial_retry_backoff: DEFAULT_INITIAL_RETRY_BACKOFF,
            max_retry_backoff: DEFAULT_MAX_RETRY_BACKOFF,
            renew_at_remaining_fraction: DEFAULT_RENEW_REMAINING_FRACTION,
        }
    }

    /// Attaches a [`PemSvidReloader`] to trigger immediate in-memory hot-swap after atomic writes.
    pub fn with_reloader(mut self, reloader: PemSvidReloader) -> Self {
        self.reloader = Some(reloader);
        self
    }

    /// Overrides the maximum interval between certificate validity checks.
    pub fn with_check_interval(mut self, interval: Duration) -> Self {
        self.check_interval = interval;
        self
    }

    /// Overrides the initial and maximum retry backoff durations.
    pub fn with_retry_backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_retry_backoff = initial;
        self.max_retry_backoff = max.max(initial);
        self
    }

    /// Overrides the remaining-TTL fraction threshold (clamped to `[0.05, 0.95]`).
    pub fn with_renew_at_remaining_fraction(mut self, fraction: f64) -> Self {
        self.renew_at_remaining_fraction = fraction.clamp(0.05, 0.95);
        self
    }
}

/// Summary of one completed `POST /v1/renew` round-trip and atomic on-disk update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenewOutcome {
    pub worker_id: Option<String>,
    pub spiffe_uri: Option<String>,
    pub expires_at_unix_secs: Option<u64>,
    pub reloaded: bool,
}

/// Returns `true` when the certificate validity window `[not_before, not_after]` has at most
/// `remaining_fraction` of its total TTL remaining at `now_unix_secs`.
pub fn needs_renewal(
    not_before_unix_secs: i64,
    not_after_unix_secs: i64,
    now_unix_secs: i64,
    remaining_fraction: f64,
) -> bool {
    let total = not_after_unix_secs.saturating_sub(not_before_unix_secs);
    if total <= 0 {
        return true;
    }
    let remaining = not_after_unix_secs.saturating_sub(now_unix_secs);
    if remaining <= 0 {
        return true;
    }
    let threshold = ((total as f64) * remaining_fraction.clamp(0.05, 0.95)).ceil() as i64;
    remaining <= threshold
}

/// Returns the duration until [`needs_renewal`] becomes `true` (or [`Duration::ZERO`] if due now).
pub fn time_until_renewal(
    not_before_unix_secs: i64,
    not_after_unix_secs: i64,
    now_unix_secs: i64,
    remaining_fraction: f64,
) -> Duration {
    if needs_renewal(
        not_before_unix_secs,
        not_after_unix_secs,
        now_unix_secs,
        remaining_fraction,
    ) {
        return Duration::ZERO;
    }
    let total = not_after_unix_secs.saturating_sub(not_before_unix_secs);
    let remaining = not_after_unix_secs.saturating_sub(now_unix_secs);
    let threshold = ((total as f64) * remaining_fraction.clamp(0.05, 0.95)).ceil() as i64;
    let wait_secs = remaining.saturating_sub(threshold);
    Duration::from_secs(u64::try_from(wait_secs).unwrap_or(0))
}

/// Performs a single authenticated mTLS 1.3 `POST /v1/renew` call, atomically writes the renewed
/// trust bundle, `0o600` private key, and leaf certificate chain to disk, and triggers
/// `config.reloader` if configured.
pub fn renew_once(config: &SvidRenewConfig) -> Result<RenewOutcome, String> {
    let parsed = parse_renew_url(&config.renew_url)?;
    let addr = parsed.resolve_addr().map_err(|e| {
        format!(
            "failed to resolve renew endpoint `{}`: {e}",
            config.renew_url
        )
    })?;

    let client_cfg = ServiceMtlsClientConfig::new(
        &config.paths.trust_domain,
        None,
        vec![
            SvidRoleKind::Api,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Membership,
            SvidRoleKind::Autoscaler,
        ],
        Arc::clone(&config.resolver),
        config.trust_bundle.clone(),
    )
    .with_timeout(config.io_timeout);

    let connector = ServiceMtlsConnector::new(client_cfg)
        .map_err(|e| format!("failed to build SVID renewal mTLS connector: {e}"))?;
    let (mut stream, _peer) = connector.connect(addr).map_err(|e| {
        format!(
            "mTLS connect to `{}` ({addr}) failed: {e}",
            config.renew_url
        )
    })?;
    let _ = stream.get_ref().set_read_timeout(Some(config.io_timeout));
    let _ = stream.get_ref().set_write_timeout(Some(config.io_timeout));

    let mut req = HttpRequest::new("POST", &parsed.path);
    req.headers.push(("Host".to_owned(), parsed.host_header()));
    req.headers
        .push(("Content-Length".to_owned(), "0".to_owned()));
    req.headers
        .push(("Connection".to_owned(), "close".to_owned()));

    write_request(&mut stream, &req).map_err(|e| format!("failed to write renew request: {e}"))?;
    let limits = HttpLimits {
        max_body_bytes: MAX_RENEW_RESPONSE_BYTES,
        ..HttpLimits::default()
    };
    let resp = {
        let mut reader = BufReader::new(&mut stream);
        read_response(&mut reader, &limits)
            .map_err(|e| format!("failed to read renew response: {e}"))?
    };

    if resp.status != 200 {
        let body_preview = String::from_utf8_lossy(&resp.body);
        let snippet: String = body_preview.chars().take(256).collect();
        return Err(format!(
            "SVID renewal rejected with HTTP {} {}: {snippet}",
            resp.status, resp.reason
        ));
    }

    let val = parse_slice(&resp.body, MAX_RENEW_RESPONSE_BYTES)
        .map_err(|e| format!("invalid JSON in renew response: {e}"))?;
    let obj = as_object(&val).map_err(|e| format!("renew response is not a JSON object: {e}"))?;

    let cert_pem = req_str(obj, "svid_cert_pem")
        .map_err(|e| format!("missing svid_cert_pem in renew response: {e}"))?;
    let key_pem = req_str(obj, "svid_key_pem")
        .map_err(|e| format!("missing svid_key_pem in renew response: {e}"))?;
    let bundle_pem = opt_str(obj, "trust_bundle_pem")
        .map_err(|e| format!("invalid trust_bundle_pem in renew response: {e}"))?;
    let worker_id = opt_str(obj, "worker_id")
        .map_err(|e| format!("invalid worker_id in renew response: {e}"))?
        .map(str::to_owned);
    let spiffe_uri = opt_str(obj, "spiffe_uri")
        .map_err(|e| format!("invalid spiffe_uri in renew response: {e}"))?
        .map(str::to_owned);
    let expires_at_unix_secs = opt_u64(obj, "expires_at_unix_secs")
        .map_err(|e| format!("invalid expires_at_unix_secs in renew response: {e}"))?;

    if !cert_pem.contains("BEGIN CERTIFICATE") || !key_pem.contains("BEGIN PRIVATE KEY") {
        return Err("renew response contained malformed PEM blocks".to_owned());
    }

    // Write trust bundle first, then mode-0600 private key, then certificate chain.
    if let Some(bundle) = bundle_pem
        && !bundle.trim().is_empty()
    {
        if !bundle.contains("BEGIN CERTIFICATE") {
            return Err("renew response contained malformed trust_bundle_pem".to_owned());
        }
        atomic_write_file(&config.paths.trust_bundle, bundle.as_bytes()).map_err(|e| {
            format!(
                "failed to atomically write trust bundle `{}`: {e}",
                config.paths.trust_bundle.display()
            )
        })?;
    }
    atomic_write_secret_file(&config.paths.private_key, key_pem.as_bytes()).map_err(|e| {
        format!(
            "failed to atomically write private key `{}`: {e}",
            config.paths.private_key.display()
        )
    })?;
    atomic_write_file(&config.paths.cert_chain, cert_pem.as_bytes()).map_err(|e| {
        format!(
            "failed to atomically write cert chain `{}`: {e}",
            config.paths.cert_chain.display()
        )
    })?;

    let reloaded = match config.reloader.as_ref() {
        Some(reloader) => match reloader.reload_if_changed() {
            Ok(_) => true,
            Err(err) => {
                return Err(format!(
                    "wrote renewed SVID PEMs but in-memory reload failed: {err}"
                ));
            }
        },
        None => false,
    };

    Ok(RenewOutcome {
        worker_id,
        spiffe_uri,
        expires_at_unix_secs,
        reloaded,
    })
}

/// Runs the background SVID renewal loop until `is_shutdown()` or `wait_or_shutdown(dur)` signals
/// termination.
pub fn run_svid_renew_loop_with_wait<S, W>(
    config: SvidRenewConfig,
    is_shutdown: S,
    mut wait_or_shutdown: W,
) where
    S: Fn() -> bool,
    W: FnMut(Duration) -> bool,
{
    let mut backoff = config.initial_retry_backoff;
    let mut jitter_state: u64 = u64::from(std::process::id()).wrapping_mul(0x9e37_79b9_7f4a_7c15);

    loop {
        if is_shutdown() {
            return;
        }

        let now = now_unix_secs();
        let wait_before_renew = match load_svid_from_pem_files(&config.paths) {
            Ok(loaded) => time_until_renewal(
                loaded.leaf.not_before_unix_secs,
                loaded.leaf.not_after_unix_secs,
                now,
                config.renew_at_remaining_fraction,
            ),
            Err(_) => Duration::ZERO,
        };

        if wait_before_renew.is_zero() {
            match renew_once(&config) {
                Ok(_outcome) => {
                    backoff = config.initial_retry_backoff;
                    // Re-check validity; if the renewed leaf is still within the renewal window
                    // (e.g. very short test TTL), wait `initial_retry_backoff` before next attempt.
                    let post_wait = load_svid_from_pem_files(&config.paths)
                        .map(|loaded| {
                            time_until_renewal(
                                loaded.leaf.not_before_unix_secs,
                                loaded.leaf.not_after_unix_secs,
                                now_unix_secs(),
                                config.renew_at_remaining_fraction,
                            )
                        })
                        .unwrap_or(Duration::ZERO);
                    let sleep_for = if post_wait.is_zero() {
                        config.initial_retry_backoff
                    } else {
                        post_wait.min(config.check_interval)
                    };
                    if wait_or_shutdown(apply_bounded_jitter(sleep_for, &mut jitter_state)) {
                        return;
                    }
                }
                Err(err) => {
                    eprintln!(
                        "rvisor-worker: SVID renewal failed ({err}); retrying in {backoff:?}"
                    );
                    if wait_or_shutdown(apply_bounded_jitter(backoff, &mut jitter_state)) {
                        return;
                    }
                    backoff = backoff
                        .checked_mul(2)
                        .unwrap_or(config.max_retry_backoff)
                        .min(config.max_retry_backoff);
                }
            }
        } else {
            let sleep_for = wait_before_renew
                .min(config.check_interval)
                .max(Duration::from_millis(50));
            if wait_or_shutdown(apply_bounded_jitter(sleep_for, &mut jitter_state)) {
                return;
            }
        }
    }
}

/// Worker-session background thread entrypoint wired into `rvisor-worker` shutdown signaling.
pub(crate) fn run_worker_svid_renew_loop(shared: Arc<WorkerShared>, config: SvidRenewConfig) {
    let is_shutdown = || shared.shutdown.load(Ordering::Acquire);
    let wait_or_shutdown = |dur: Duration| -> bool {
        let guard = shared.shutdown_mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard {
            return true;
        }
        let (guard, _) = shared
            .shutdown_cv
            .wait_timeout(guard, dur)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    };
    run_svid_renew_loop_with_wait(config, is_shutdown, wait_or_shutdown);
}

fn apply_bounded_jitter(base: Duration, state: &mut u64) -> Duration {
    if base < Duration::from_secs(1) {
        return base;
    }
    // Simple xorshift64* for deterministic, zero-dep positive jitter up to 10% (max 5s).
    let mut x = *state ^ 0xa076_1d64_78bd_642f;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    *state = x;
    let max_jitter_ms = (base.as_millis() as u64 / 10).min(5_000);
    if max_jitter_ms == 0 {
        return base;
    }
    let jitter_ms = x % (max_jitter_ms + 1);
    base + Duration::from_millis(jitter_ms)
}

#[cfg(test)]
#[path = "svid_renew_test.rs"]
mod tests;
