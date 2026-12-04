//! Native loopback dashboard static server and read-only `/v1/*` API proxy (`rvisor dashboard`).
//!
//! Zero-dependency, `#![forbid(unsafe_code)]` Rust equivalent of `dashboard/dev_server.py`'s
//! static asset server and read-only `/v1/*` reverse proxy.

mod assets;
mod config;
mod proxy;
mod server;
#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_MAX_UPSTREAM_BYTES, DEFAULT_UPSTREAM_DEADLINE_SECS, DashboardConfig, ParsedApiUrl,
    parse_api_url,
};
pub use server::{DashboardServer, run_foreground};

const MAX_HEADER_COUNT: usize = 128;

fn trim_crlf(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn has_control_chars(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}
