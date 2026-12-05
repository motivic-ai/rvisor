//! OS-neutral guest network/resolver configuration (`#1591`).
//!
//! Configures guest DNS resolvers (`100.64.0.53`, `fd00:7276:2::53`) and search domain
//! (`search rvisor.internal`, leaving `ndots` at its system default) so bare mesh
//! aliases resolve via `<alias>.rvisor.internal` while qualified
//! `<alias>.<mesh>.mesh.rvisor.internal` names resolve directly.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_common::json::{Value, as_object, opt_str, opt_u64, parse_str, req_u64};

/// Current supported guest network document schema version (`#1591`).
pub const GUEST_NETWORK_DOC_VERSION: u32 = 1;

/// Default switch DNS proxy resolvers (IPv4 and IPv6).
pub const DEFAULT_GUEST_DNS: &[&str] = &["100.64.0.53", "fd00:7276:2::53"];

/// Default DNS search domains (`ndots` left at default).
pub const DEFAULT_GUEST_SEARCH: &[&str] = &["rvisor.internal"];

/// Default `/etc/resolv.conf` emitted for Vivid guests (`#1591`).
pub const DEFAULT_GUEST_RESOLV_CONF: &str =
    "nameserver 100.64.0.53\nnameserver fd00:7276:2::53\nsearch rvisor.internal\n";

/// Default path inside the guest root for the optional OS-neutral v1 network document.
pub const DEFAULT_GUEST_NETWORK_DOC_PATH: &str = "/run/rvisor/network.json";

const MAX_NETWORK_DOC_BYTES: usize = 64 * 1024;
const MAX_DNS_SERVERS: usize = 8;
const MAX_SEARCH_DOMAINS: usize = 6;
const MIN_MTU: u32 = 576;
const MAX_MTU: u32 = 65_535;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// OS-neutral guest network & resolver configuration document (version 1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuestNetworkConfig {
    pub version: u32,
    pub ipv6: Option<String>,
    pub prefix_len: Option<u8>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
    pub search: Vec<String>,
    pub mtu: Option<u32>,
}

impl GuestNetworkConfig {
    /// Default resolver configuration (`100.64.0.53`, `fd00:7276:2::53`, `search rvisor.internal`).
    pub fn default_resolver() -> Self {
        Self {
            version: GUEST_NETWORK_DOC_VERSION,
            ipv6: None,
            prefix_len: None,
            gateway: None,
            dns: DEFAULT_GUEST_DNS.iter().map(|s| (*s).to_owned()).collect(),
            search: DEFAULT_GUEST_SEARCH
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            mtu: None,
        }
    }

    /// Strictly parse a version-1 JSON network document, refusing unknown versions.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let val = parse_str(raw, MAX_NETWORK_DOC_BYTES)
            .map_err(|e| format!("invalid guest network JSON: {e}"))?;
        let obj = as_object(&val)
            .map_err(|e| format!("guest network document must be a JSON object: {e}"))?;

        let raw_version = req_u64(obj, "version")
            .map_err(|e| format!("guest network document missing/invalid `version`: {e}"))?;
        let version = u32::try_from(raw_version)
            .map_err(|_| format!("unsupported guest network version {raw_version}"))?;
        if version != GUEST_NETWORK_DOC_VERSION {
            return Err(format!(
                "unsupported guest network document version {version} (expected {GUEST_NETWORK_DOC_VERSION})"
            ));
        }

        let ipv6 = opt_str(obj, "ipv6")
            .map_err(|e| format!("invalid `ipv6`: {e}"))?
            .map(str::to_owned);
        let prefix_len = match opt_u64(obj, "prefix_len")
            .map_err(|e| format!("invalid `prefix_len`: {e}"))?
        {
            Some(v) => Some(
                u8::try_from(v).map_err(|_| format!("`prefix_len` {v} out of range 0..=128"))?,
            ),
            None => None,
        };
        let gateway = opt_str(obj, "gateway")
            .map_err(|e| format!("invalid `gateway`: {e}"))?
            .map(str::to_owned);
        let mtu = match opt_u64(obj, "mtu").map_err(|e| format!("invalid `mtu`: {e}"))? {
            Some(v) => Some(u32::try_from(v).map_err(|_| format!("`mtu` {v} out of range"))?),
            None => None,
        };

        let dns = match obj.get("dns") {
            None | Some(Value::Null) => DEFAULT_GUEST_DNS.iter().map(|s| (*s).to_owned()).collect(),
            Some(Value::Array(items)) => parse_string_list(items, "dns")?,
            Some(_) => return Err("`dns` must be an array of strings".to_owned()),
        };

        let search = match obj.get("search") {
            None | Some(Value::Null) => DEFAULT_GUEST_SEARCH
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            Some(Value::Array(items)) => parse_string_list(items, "search")?,
            Some(_) => return Err("`search` must be an array of strings".to_owned()),
        };

        let cfg = Self {
            version,
            ipv6,
            prefix_len,
            gateway,
            dns,
            search,
            mtu,
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate every field of this guest network configuration.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != GUEST_NETWORK_DOC_VERSION {
            return Err(format!(
                "unsupported guest network document version {} (expected {GUEST_NETWORK_DOC_VERSION})",
                self.version
            ));
        }
        if let Some(ref ip) = self.ipv6 {
            ip.parse::<Ipv6Addr>()
                .map_err(|_| format!("invalid IPv6 address `{ip}`"))?;
        }
        if let Some(prefix) = self.prefix_len
            && prefix > 128
        {
            return Err(format!(
                "invalid IPv6 prefix_len {prefix} (expected 0..=128)"
            ));
        }
        if let Some(ref gw) = self.gateway {
            gw.parse::<Ipv6Addr>()
                .map_err(|_| format!("invalid IPv6 gateway `{gw}`"))?;
        }
        if let Some(mtu) = self.mtu
            && !(MIN_MTU..=MAX_MTU).contains(&mtu)
        {
            return Err(format!(
                "invalid mtu {mtu} (expected {MIN_MTU}..={MAX_MTU})"
            ));
        }
        if self.dns.len() > MAX_DNS_SERVERS {
            return Err(format!(
                "too many DNS servers ({} > {MAX_DNS_SERVERS})",
                self.dns.len()
            ));
        }
        for ns in &self.dns {
            ns.parse::<IpAddr>()
                .map_err(|_| format!("invalid DNS nameserver IP `{ns}`"))?;
        }
        if self.search.len() > MAX_SEARCH_DOMAINS {
            return Err(format!(
                "too many search domains ({} > {MAX_SEARCH_DOMAINS})",
                self.search.len()
            ));
        }
        for domain in &self.search {
            validate_search_domain(domain)?;
        }
        Ok(())
    }

    /// Render a `/etc/resolv.conf` body (leaving `ndots` at system default).
    pub fn render_resolv_conf(&self) -> Result<String, String> {
        self.validate()?;
        let mut out = String::new();
        for ns in &self.dns {
            out.push_str("nameserver ");
            out.push_str(ns);
            out.push('\n');
        }
        if !self.search.is_empty() {
            out.push_str("search ");
            out.push_str(&self.search.join(" "));
            out.push('\n');
        }
        Ok(out)
    }
}

fn parse_string_list(items: &[Value], field: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(s) = item.as_str() else {
            return Err(format!("each element of `{field}` must be a string"));
        };
        out.push(s.to_owned());
    }
    Ok(out)
}

fn validate_search_domain(domain: &str) -> Result<(), String> {
    if domain.is_empty() || domain.len() > 253 {
        return Err(format!("invalid search domain `{domain}`"));
    }
    if domain
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!(
            "search domain `{domain}` contains illegal whitespace or control characters"
        ));
    }
    let trimmed = domain.strip_suffix('.').unwrap_or(domain);
    if trimmed.is_empty() {
        return Err(format!("invalid search domain `{domain}`"));
    }
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(format!(
                "invalid DNS label `{label}` in search domain `{domain}`"
            ));
        }
    }
    Ok(())
}

/// Atomically install `<etc_dir>/resolv.conf` with mode `0644`.
///
/// On Unix, `rename(2)` atomically replaces any existing regular file or symlink
/// (including a dangling symlink such as Ubuntu's `/run/systemd/resolve/stub-resolv.conf`)
/// without following the symlink target and without leaving a window where
/// `<etc_dir>/resolv.conf` is absent.
pub fn install_resolv_conf(etc_dir: &Path, cfg: &GuestNetworkConfig) -> Result<PathBuf, String> {
    let body = cfg.render_resolv_conf()?;
    fs::create_dir_all(etc_dir)
        .map_err(|e| format!("failed to create `{}`: {e}", etc_dir.display()))?;

    let target = etc_dir.join("resolv.conf");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = etc_dir.join(format!(".resolv.conf.tmp.{}.{seq}", std::process::id()));

    let mut open_opts = OpenOptions::new();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.mode(0o644);
    }

    let write_res = (|| -> Result<(), String> {
        let mut file = open_opts
            .open(&tmp)
            .map_err(|e| format!("failed to create `{}`: {e}", tmp.display()))?;
        file.write_all(body.as_bytes())
            .map_err(|e| format!("failed to write `{}`: {e}", tmp.display()))?;
        file.sync_all()
            .map_err(|e| format!("failed to sync `{}`: {e}", tmp.display()))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    #[cfg(not(unix))]
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&target);
    }

    if let Err(e) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to install `{}`: {e}", target.display()));
    }

    Ok(target)
}

/// Load `<root>/run/rvisor/network.json` if present, failing closed on invalid JSON
/// or unsupported schema versions, or fall back to [`GuestNetworkConfig::default_resolver`].
pub fn load_guest_network_config(root: &Path) -> Result<GuestNetworkConfig, String> {
    let doc_path = root.join(DEFAULT_GUEST_NETWORK_DOC_PATH.trim_start_matches('/'));
    match fs::read_to_string(&doc_path) {
        Ok(raw) => GuestNetworkConfig::from_json_str(&raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(GuestNetworkConfig::default_resolver())
        }
        Err(e) => Err(format!("failed to read `{}`: {e}", doc_path.display())),
    }
}

/// Load `<root>/run/rvisor/network.json` if present (falling back to
/// [`GuestNetworkConfig::default_resolver`]) and install `<root>/etc/resolv.conf`.
pub fn load_and_install_resolv_conf(root: &Path) -> Result<GuestNetworkConfig, String> {
    let cfg = load_guest_network_config(root)?;
    install_resolv_conf(&root.join("etc"), &cfg)?;
    Ok(cfg)
}

#[cfg(test)]
#[path = "network_test.rs"]
mod tests;
