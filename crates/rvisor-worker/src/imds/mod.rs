#![forbid(unsafe_code)]

//! Multi-cloud spot reclaim and rebalance recommendation notice pollers
//! (AWS IMDSv2, GCP Metadata, Azure Scheduled Events).
//!
//! Pure-`std`, bounded HTTP/1.1 client with strict timeouts, response size
//! limits, CRLF/header safety validation, IMDSv2 session-token caching, and
//! automatic single-retry refresh on `401 Unauthorized`.

mod aws;
mod azure;
mod gcp;
mod http;
mod poller;

#[cfg(test)]
mod tests;

use std::fmt;
use std::io::{self, ErrorKind};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use aws::{
    AwsImdsV2Adapter, ImdsClient, parse_rebalance_notice, parse_reclaim_notice,
    parse_reclaim_notice_at,
};
pub use azure::{
    AzureMetadataConfig, AzureScheduledEventsAdapter, parse_azure_scheduled_events_at,
};
pub use gcp::{GcpMetadataAdapter, GcpMetadataConfig};
pub use poller::MultiCloudMetadataPoller;

/// Default IMDS polling cadence (AWS recommends every 5 seconds).
pub const DEFAULT_IMDS_POLL_INTERVAL_MS: u64 = 5_000;

/// Default IMDSv2 session token TTL requested via `PUT /latest/api/token`.
pub const DEFAULT_IMDS_TOKEN_TTL_SECS: u64 = 21_600;

/// Default fallback reclaim warning budget (120 s on AWS EC2 Spot) when neither
/// the worker CLI nor the notice payload specifies a tighter duration.
pub const DEFAULT_RECLAIM_FALLBACK_MS: u64 = 120_000;

/// Default GCP Spot/Preemptible termination notice window (30 s).
pub const DEFAULT_GCP_NOTICE_WINDOW_MS: u64 = 30_000;

/// Default Azure Spot Scheduled Events fallback notice window (30 s).
pub const DEFAULT_AZURE_NOTICE_WINDOW_MS: u64 = 30_000;

/// Default per-request timeout for GCP and Azure metadata adapters.
pub const DEFAULT_CLOUD_METADATA_REQUEST_TIMEOUT: Duration = DEFAULT_TOTAL_TIMEOUT;

pub(crate) const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
pub(crate) const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(1);
pub(crate) const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(2);

/// Validated `http://host:port[/prefix]` endpoint for the IMDSv2 client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImdsEndpoint {
    host: String,
    port: u16,
    path_prefix: String,
}

impl ImdsEndpoint {
    /// Parse and validate an `http://host:port` (or `http://host:port/prefix`)
    /// IMDS endpoint string, rejecting CRLF/control characters and non-HTTP
    /// schemes.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .ok_or_else(|| format!("IMDS endpoint must start with `http://`: `{raw}`"))?;
        if rest.is_empty() {
            return Err("IMDS endpoint is missing host:port".into());
        }
        if rest.bytes().any(|b| b <= 0x20 || b >= 0x7F) {
            return Err("IMDS endpoint contains forbidden whitespace or control characters".into());
        }

        let (authority, path_prefix) = match rest.find('/') {
            Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_owned()),
            None => (rest, String::new()),
        };

        let (host, port) = parse_authority(authority)?;
        Ok(Self {
            host,
            port,
            path_prefix,
        })
    }

    /// `Host` HTTP header value (`host:port` or `[ipv6]:port`).
    pub fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn full_path(&self, suffix: &str) -> String {
        if self.path_prefix.is_empty() {
            suffix.to_owned()
        } else {
            format!("{}{suffix}", self.path_prefix)
        }
    }

    fn connect(&self, timeout: Duration) -> io::Result<TcpStream> {
        let addr_str = self.host_header();
        if let Ok(sock) = addr_str.parse::<SocketAddr>() {
            return TcpStream::connect_timeout(&sock, timeout);
        }
        let mut addrs = addr_str.to_socket_addrs()?;
        let Some(first) = addrs.next() else {
            return Err(io::Error::new(
                ErrorKind::AddrNotAvailable,
                format!("unable to resolve IMDS endpoint `{addr_str}`"),
            ));
        };
        TcpStream::connect_timeout(&first, timeout)
    }
}

fn parse_authority(authority: &str) -> Result<(String, u16), String> {
    if authority.starts_with('[') {
        let close = authority
            .find(']')
            .ok_or_else(|| "invalid IPv6 bracket in IMDS endpoint".to_owned())?;
        let host = &authority[1..close];
        if host.is_empty() {
            return Err("empty IPv6 host in IMDS endpoint".into());
        }
        let tail = &authority[close + 1..];
        let port = if let Some(port_str) = tail.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|e| format!("invalid IMDS port `{port_str}`: {e}"))?
        } else if tail.is_empty() {
            80
        } else {
            return Err(format!("invalid IMDS authority `{authority}`"));
        };
        return Ok((host.to_owned(), port));
    }

    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            if host.is_empty() {
                return Err("empty host in IMDS endpoint".into());
            }
            let port = port_str
                .parse::<u16>()
                .map_err(|e| format!("invalid IMDS port `{port_str}`: {e}"))?;
            Ok((host.to_owned(), port))
        }
        None => {
            if authority.is_empty() {
                return Err("empty host in IMDS endpoint".into());
            }
            Ok((authority.to_owned(), 80))
        }
    }
}

/// Configuration for [`ImdsClient`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImdsConfig {
    pub endpoint: ImdsEndpoint,
    pub poll_interval: Duration,
    pub token_ttl_secs: u64,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    /// Monotonic overall deadline covering connect, request write, and full response read.
    pub total_timeout: Duration,
    /// Fallback reclaim budget (ms) from worker CLI (`--reclaim-notice-ms`), if non-zero.
    pub configured_reclaim_notice_ms: u32,
}

impl ImdsConfig {
    pub fn new(endpoint: ImdsEndpoint, poll_interval_ms: u64, reclaim_notice_ms: u32) -> Self {
        Self {
            endpoint,
            poll_interval: Duration::from_millis(poll_interval_ms.max(10)),
            token_ttl_secs: DEFAULT_IMDS_TOKEN_TTL_SECS,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            total_timeout: DEFAULT_TOTAL_TIMEOUT,
            configured_reclaim_notice_ms: reclaim_notice_ms,
        }
    }
}

/// Reclaim notice decoded from `latest/meta-data/spot/instance-action`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReclaimNotice {
    pub action: String,
    pub raw_time: Option<String>,
    /// Remaining monotonic deadline budget in milliseconds.
    pub deadline_ms: u64,
}

/// Rebalance recommendation decoded from `latest/meta-data/events/recommendations/rebalance`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RebalanceNotice {
    pub notice_time: Option<String>,
}

/// Outcome of a single IMDS poll cycle.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImdsPollOutcome {
    pub rebalance: Option<RebalanceNotice>,
    pub reclaim: Option<ReclaimNotice>,
}

/// Errors produced by bounded HTTP/1.1 IMDS operations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImdsError {
    Io(String),
    Protocol(String),
    HttpStatus(u16),
}

impl fmt::Display for ImdsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "IMDS I/O error: {msg}"),
            Self::Protocol(msg) => write!(f, "IMDS protocol error: {msg}"),
            Self::HttpStatus(code) => write!(f, "unexpected IMDS HTTP status {code}"),
        }
    }
}

impl std::error::Error for ImdsError {}

/// Parse an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ` or fractional
/// seconds) into Unix milliseconds.
///
/// Strictly bounds years to `1970..=9999`, requires pure ASCII digits on all
/// components including fractional seconds, and uses checked arithmetic so
/// untrusted input can never panic or overflow.
pub fn parse_rfc3339_utc_unix_ms(ts: &str) -> Option<u64> {
    let s = ts.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let year_s = d.next()?;
    let month_s = d.next()?;
    let day_s = d.next()?;
    if d.next().is_some()
        || year_s.len() != 4
        || month_s.len() != 2
        || day_s.len() != 2
        || !year_s.bytes().all(|b| b.is_ascii_digit())
        || !month_s.bytes().all(|b| b.is_ascii_digit())
        || !day_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let year: i64 = year_s.parse().ok()?;
    let month: u32 = month_s.parse().ok()?;
    let day: u32 = day_s.parse().ok()?;
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }

    let (hms, frac_ms) = match time.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let bytes = frac.as_bytes();
            let d0 = u64::from(bytes[0] - b'0');
            let d1 = bytes.get(1).map_or(0, |&b| u64::from(b - b'0'));
            let d2 = bytes.get(2).map_or(0, |&b| u64::from(b - b'0'));
            (hms, d0 * 100 + d1 * 10 + d2)
        }
        None => (time, 0u64),
    };
    let mut t = hms.split(':');
    let hour_s = t.next()?;
    let min_s = t.next()?;
    let sec_s = t.next()?;
    if t.next().is_some()
        || hour_s.len() != 2
        || min_s.len() != 2
        || sec_s.len() != 2
        || !hour_s.bytes().all(|b| b.is_ascii_digit())
        || !min_s.bytes().all(|b| b.is_ascii_digit())
        || !sec_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u64 = hour_s.parse().ok()?;
    let min: u64 = min_s.parse().ok()?;
    let sec: u64 = sec_s.parse().ok()?;
    if hour >= 24 || min >= 60 || sec >= 60 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    total_secs.checked_mul(1_000)?.checked_add(frac_ms)
}

const fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-days inverse (`1970-01-01` -> `0`), using checked
/// arithmetic for years in `1970..=9999`.
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let y = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = y.div_euclid(400);
    let yoe = u64::try_from(y.rem_euclid(400)).ok()?;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?
        .checked_add(i64::try_from(doe).ok()?)?
        .checked_sub(719_468)
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Hyperscaler metadata endpoint flavor polled by a [`CloudMetadataAdapter`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum MetadataProviderKind {
    AwsImdsV2,
    GcpMetadata,
    AzureScheduledEvents,
}

impl fmt::Display for MetadataProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AwsImdsV2 => f.write_str("aws-imdsv2"),
            Self::GcpMetadata => f.write_str("gcp-metadata"),
            Self::AzureScheduledEvents => f.write_str("azure-scheduled-events"),
        }
    }
}

/// Uniform per-hyperscaler worker-local metadata preemption poller interface.
pub trait CloudMetadataAdapter: Send + Sync {
    fn provider(&self) -> MetadataProviderKind;
    fn poll_once(&mut self, now_unix_ms: u64) -> Result<ImdsPollOutcome, ImdsError>;
}

pub fn parse_rfc1123_utc_unix_ms(ts: &str) -> Option<u64> {
    let trimmed = ts.trim();
    let (weekday, rest) = trimmed.split_once(',')?;
    let weekday = weekday.trim();
    if !matches!(
        weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) && !matches!(
        weekday.to_ascii_lowercase().as_str(),
        "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun"
    ) {
        return None;
    }

    let mut parts = rest.split_ascii_whitespace();
    let day_s = parts.next()?;
    let month_s = parts.next()?;
    let year_s = parts.next()?;
    let hms_s = parts.next()?;
    let tz_s = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    if !tz_s.eq_ignore_ascii_case("GMT") && !tz_s.eq_ignore_ascii_case("UTC") {
        return None;
    }

    if !(1..=2).contains(&day_s.len())
        || year_s.len() != 4
        || !day_s.bytes().all(|b| b.is_ascii_digit())
        || !year_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let month = match month_s.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };

    let year: i64 = year_s.parse().ok()?;
    let day: u32 = day_s.parse().ok()?;
    if !(1970..=9999).contains(&year) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }

    let mut t = hms_s.split(':');
    let hour_s = t.next()?;
    let min_s = t.next()?;
    let sec_s = t.next()?;
    if t.next().is_some()
        || hour_s.len() != 2
        || min_s.len() != 2
        || sec_s.len() != 2
        || !hour_s.bytes().all(|b| b.is_ascii_digit())
        || !min_s.bytes().all(|b| b.is_ascii_digit())
        || !sec_s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let hour: u64 = hour_s.parse().ok()?;
    let min: u64 = min_s.parse().ok()?;
    let sec: u64 = sec_s.parse().ok()?;
    if hour >= 24 || min >= 60 || sec >= 60 {
        return None;
    }

    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let total_secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    total_secs.checked_mul(1_000)
}

fn parse_cloud_timestamp_utc_unix_ms(ts: &str) -> Option<u64> {
    parse_rfc3339_utc_unix_ms(ts).or_else(|| parse_rfc1123_utc_unix_ms(ts))
}
