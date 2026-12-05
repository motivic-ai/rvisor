//! Zero-dependency parser and canonical renderer for `/etc/rvisor/worker.toml`
//! (`#2969` / `rvisor worker join`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Default SPIFFE trust domain used when `[svid]` certificate paths are present
/// in `worker.toml` without an explicit `trust_domain` or `--tls-trust-domain`.
pub const DEFAULT_TOML_TRUST_DOMAIN: &str = "rvisor.internal";

/// Default local listen address used when `rvisor-worker --config <path>` starts
/// from a `worker.toml` that omits both `[worker].listen` and `private_addr`.
pub const DEFAULT_WORKER_LISTEN: &str = "0.0.0.0:7400";

/// Default local content-addressed blob directory used when `worker.toml` omits
/// `[worker].blob_dir` and `--blob-dir` is not supplied on the command line.
pub const DEFAULT_WORKER_BLOB_DIR: &str = "/var/lib/rvisor/blobs";

/// Default restart-surviving worker journal directory used when `worker.toml` omits
/// `[worker].journal_dir` and `--journal-dir` is not supplied on the command line.
pub const DEFAULT_WORKER_JOURNAL_DIR: &str = "/var/lib/rvisor/journal";

/// `[control_plane]` section of `worker.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TomlControlPlane {
    pub api_internal_url: Option<String>,
    pub scheduler_addr: Option<String>,
    pub edge_addr: Option<String>,
    pub data_addr: Option<String>,
    pub registry_addr: Option<String>,
    pub volume_addr: Option<String>,
}

/// `[svid]` section of `worker.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TomlSvid {
    pub cert_path: Option<PathBuf>,
    pub key_path: Option<PathBuf>,
    pub trust_bundle_path: Option<PathBuf>,
    pub renew_url: Option<String>,
    pub trust_domain: Option<String>,
}

/// `[relays]` section of `worker.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TomlRelays {
    pub enable_data_relay: Option<bool>,
    pub enable_pager: Option<bool>,
}

/// `[hardware]` and `[hardware.labels]` sections of `worker.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TomlHardware {
    pub kvm: Option<bool>,
    pub gpu_count: Option<u32>,
    pub labels: BTreeMap<String, String>,
}

/// Optional `[worker]` section for local worker daemon overrides.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TomlWorkerOverrides {
    pub listen: Option<String>,
    pub blob_dir: Option<PathBuf>,
    pub journal_dir: Option<PathBuf>,
    pub warden_bin: Option<PathBuf>,
    pub drain_sock: Option<PathBuf>,
    pub pager_admin_sock: Option<PathBuf>,
    pub pager_sock: Option<PathBuf>,
    pub identity: Option<String>,
    pub trust_domain: Option<String>,
}

/// Parsed representation of `/etc/rvisor/worker.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerTomlConfig {
    pub version: Option<String>,
    pub region: Option<String>,
    pub az: Option<String>,
    pub spot: Option<bool>,
    pub private_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub supervise: Option<String>,
    pub control_plane: TomlControlPlane,
    pub svid: TomlSvid,
    pub relays: TomlRelays,
    pub hardware: TomlHardware,
    pub worker: TomlWorkerOverrides,
}

impl WorkerTomlConfig {
    /// Returns the effective worker `--listen` address, preferring `[worker].listen`,
    /// then top-level `private_addr`, and finally [`DEFAULT_WORKER_LISTEN`].
    pub fn effective_listen(&self) -> String {
        self.worker
            .listen
            .clone()
            .or_else(|| self.private_addr.clone())
            .unwrap_or_else(|| DEFAULT_WORKER_LISTEN.to_owned())
    }

    /// Returns the effective worker `--blob-dir`, preferring `[worker].blob_dir` and
    /// falling back to [`DEFAULT_WORKER_BLOB_DIR`].
    pub fn effective_blob_dir(&self) -> PathBuf {
        self.worker
            .blob_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKER_BLOB_DIR))
    }

    /// Returns the effective worker `--journal-dir`, preferring `[worker].journal_dir` and
    /// falling back to [`DEFAULT_WORKER_JOURNAL_DIR`].
    pub fn effective_journal_dir(&self) -> PathBuf {
        self.worker
            .journal_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from(DEFAULT_WORKER_JOURNAL_DIR))
    }

    /// Returns the effective SPIFFE trust domain, preferring `[worker].trust_domain`,
    /// then `[svid].trust_domain`, and finally [`DEFAULT_TOML_TRUST_DOMAIN`].
    pub fn effective_trust_domain(&self) -> String {
        self.worker
            .trust_domain
            .clone()
            .or_else(|| self.svid.trust_domain.clone())
            .unwrap_or_else(|| DEFAULT_TOML_TRUST_DOMAIN.to_owned())
    }

    /// Returns `true` when all three `[svid]` PEM file paths are configured.
    pub fn has_svid_paths(&self) -> bool {
        self.svid.cert_path.is_some()
            && self.svid.key_path.is_some()
            && self.svid.trust_bundle_path.is_some()
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Section {
    Root,
    ControlPlane,
    Svid,
    Relays,
    Hardware,
    HardwareLabels,
    Worker,
}

/// Reads and parses a `worker.toml` file from disk.
pub fn load_worker_toml(path: &Path) -> Result<WorkerTomlConfig, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read worker config `{}`: {e}", path.display()))?;
    parse_worker_toml(&raw).map_err(|e| format!("invalid worker config `{}`: {e}", path.display()))
}

/// Parses the contents of a `worker.toml` document.
pub fn parse_worker_toml(input: &str) -> Result<WorkerTomlConfig, String> {
    let mut cfg = WorkerTomlConfig::default();
    let mut section = Section::Root;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') {
            if !line.ends_with(']') {
                return Err(format!("line {line_no}: unclosed section header `{line}`"));
            }
            let name = line[1..line.len() - 1].trim();
            section = match name {
                "control_plane" => Section::ControlPlane,
                "svid" => Section::Svid,
                "relays" => Section::Relays,
                "hardware" => Section::Hardware,
                "hardware.labels" => Section::HardwareLabels,
                "worker" => Section::Worker,
                other => {
                    return Err(format!("line {line_no}: unknown TOML section `[{other}]`"));
                }
            };
            continue;
        }

        let (key, val_raw) = split_key_value(line)
            .ok_or_else(|| format!("line {line_no}: expected `key = value`, got `{line}`"))?;
        let key = parse_key(key, line_no)?;
        let val_raw = val_raw.trim();

        match section {
            Section::Root => apply_root(&mut cfg, &key, val_raw, line_no)?,
            Section::ControlPlane => {
                apply_control_plane(&mut cfg.control_plane, &key, val_raw, line_no)?;
            }
            Section::Svid => apply_svid(&mut cfg.svid, &key, val_raw, line_no)?,
            Section::Relays => apply_relays(&mut cfg.relays, &key, val_raw, line_no)?,
            Section::Hardware => apply_hardware(&mut cfg.hardware, &key, val_raw, line_no)?,
            Section::HardwareLabels => {
                let s = parse_string(val_raw, line_no)?;
                cfg.hardware.labels.insert(key, s);
            }
            Section::Worker => apply_worker(&mut cfg.worker, &key, val_raw, line_no)?,
        }
    }

    Ok(cfg)
}

/// Renders a [`WorkerTomlConfig`] into canonical TOML that round-trips cleanly
/// through [`parse_worker_toml`].
pub fn render_worker_toml(cfg: &WorkerTomlConfig) -> String {
    let mut out = String::new();
    out.push_str("# rvisor worker configuration\n");
    if let Some(ref v) = cfg.version {
        push_kv_str(&mut out, "version", v);
    }
    if let Some(ref v) = cfg.region {
        push_kv_str(&mut out, "region", v);
    }
    if let Some(ref v) = cfg.az {
        push_kv_str(&mut out, "az", v);
    }
    if let Some(v) = cfg.spot {
        out.push_str(&format!("spot = {v}\n"));
    }
    if let Some(ref v) = cfg.private_addr {
        push_kv_str(&mut out, "private_addr", v);
    }
    if let Some(ref v) = cfg.advertise_addr {
        push_kv_str(&mut out, "advertise_addr", v);
    }
    if let Some(ref v) = cfg.supervise {
        push_kv_str(&mut out, "supervise", v);
    }

    let cp = &cfg.control_plane;
    if cp.api_internal_url.is_some()
        || cp.scheduler_addr.is_some()
        || cp.edge_addr.is_some()
        || cp.data_addr.is_some()
        || cp.registry_addr.is_some()
        || cp.volume_addr.is_some()
    {
        out.push_str("\n[control_plane]\n");
        if let Some(ref v) = cp.api_internal_url {
            push_kv_str(&mut out, "api_internal_url", v);
        }
        if let Some(ref v) = cp.scheduler_addr {
            push_kv_str(&mut out, "scheduler_addr", v);
        }
        if let Some(ref v) = cp.edge_addr {
            push_kv_str(&mut out, "edge_addr", v);
        }
        if let Some(ref v) = cp.data_addr {
            push_kv_str(&mut out, "data_addr", v);
        }
        if let Some(ref v) = cp.registry_addr {
            push_kv_str(&mut out, "registry_addr", v);
        }
        if let Some(ref v) = cp.volume_addr {
            push_kv_str(&mut out, "volume_addr", v);
        }
    }

    let svid = &cfg.svid;
    if svid.cert_path.is_some()
        || svid.key_path.is_some()
        || svid.trust_bundle_path.is_some()
        || svid.renew_url.is_some()
        || svid.trust_domain.is_some()
    {
        out.push_str("\n[svid]\n");
        if let Some(ref v) = svid.cert_path {
            push_kv_str(&mut out, "cert_path", &v.to_string_lossy());
        }
        if let Some(ref v) = svid.key_path {
            push_kv_str(&mut out, "key_path", &v.to_string_lossy());
        }
        if let Some(ref v) = svid.trust_bundle_path {
            push_kv_str(&mut out, "trust_bundle_path", &v.to_string_lossy());
        }
        if let Some(ref v) = svid.renew_url {
            push_kv_str(&mut out, "renew_url", v);
        }
        if let Some(ref v) = svid.trust_domain {
            push_kv_str(&mut out, "trust_domain", v);
        }
    }

    if cfg.relays.enable_data_relay.is_some() || cfg.relays.enable_pager.is_some() {
        out.push_str("\n[relays]\n");
        if let Some(v) = cfg.relays.enable_data_relay {
            out.push_str(&format!("enable_data_relay = {v}\n"));
        }
        if let Some(v) = cfg.relays.enable_pager {
            out.push_str(&format!("enable_pager = {v}\n"));
        }
    }

    if cfg.hardware.kvm.is_some() || cfg.hardware.gpu_count.is_some() {
        out.push_str("\n[hardware]\n");
        if let Some(v) = cfg.hardware.kvm {
            out.push_str(&format!("kvm = {v}\n"));
        }
        if let Some(v) = cfg.hardware.gpu_count {
            out.push_str(&format!("gpu_count = {v}\n"));
        }
    }

    if !cfg.hardware.labels.is_empty() {
        out.push_str("\n[hardware.labels]\n");
        for (k, v) in &cfg.hardware.labels {
            let key_rendered = if is_bare_key(k) {
                k.clone()
            } else {
                quote_toml_string(k)
            };
            out.push_str(&format!("{key_rendered} = {}\n", quote_toml_string(v)));
        }
    }

    let w = &cfg.worker;
    if w.listen.is_some()
        || w.blob_dir.is_some()
        || w.journal_dir.is_some()
        || w.warden_bin.is_some()
        || w.drain_sock.is_some()
        || w.pager_admin_sock.is_some()
        || w.pager_sock.is_some()
        || w.identity.is_some()
        || w.trust_domain.is_some()
    {
        out.push_str("\n[worker]\n");
        if let Some(ref v) = w.listen {
            push_kv_str(&mut out, "listen", v);
        }
        if let Some(ref v) = w.blob_dir {
            push_kv_str(&mut out, "blob_dir", &v.to_string_lossy());
        }
        if let Some(ref v) = w.journal_dir {
            push_kv_str(&mut out, "journal_dir", &v.to_string_lossy());
        }
        if let Some(ref v) = w.warden_bin {
            push_kv_str(&mut out, "warden_bin", &v.to_string_lossy());
        }
        if let Some(ref v) = w.drain_sock {
            push_kv_str(&mut out, "drain_sock", &v.to_string_lossy());
        }
        if let Some(ref v) = w.pager_admin_sock {
            push_kv_str(&mut out, "pager_admin_sock", &v.to_string_lossy());
        }
        if let Some(ref v) = w.pager_sock {
            push_kv_str(&mut out, "pager_sock", &v.to_string_lossy());
        }
        if let Some(ref v) = w.identity {
            push_kv_str(&mut out, "identity", v);
        }
        if let Some(ref v) = w.trust_domain {
            push_kv_str(&mut out, "trust_domain", v);
        }
    }

    out
}

fn push_kv_str(out: &mut String, key: &str, val: &str) {
    out.push_str(key);
    out.push_str(" = ");
    out.push_str(&quote_toml_string(val));
    out.push('\n');
}

fn is_bare_key(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn quote_toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Derives a stable numeric `u16` locality identifier (`region_id` / `az_id`) from a
/// region or AZ name string when an explicit `--region-id` / `--az-id` CLI flag is not given.
pub fn derive_locality_id(name: &str) -> u16 {
    if let Ok(parsed) = name.parse::<u16>() {
        return parsed;
    }
    // Deterministic 32-bit FNV-1a folded into non-zero u16.
    let mut hash: u32 = 0x811c_9dc5;
    for &b in name.as_bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let folded = ((hash >> 16) ^ (hash & 0xffff)) as u16;
    if folded == 0 { 1 } else { folded }
}

fn apply_root(
    cfg: &mut WorkerTomlConfig,
    key: &str,
    val_raw: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "version" => cfg.version = Some(parse_nonempty_string(val_raw, key, line_no)?),
        "region" => cfg.region = Some(parse_nonempty_string(val_raw, key, line_no)?),
        "az" => cfg.az = parse_optional_string(val_raw, line_no)?,
        "spot" => cfg.spot = Some(parse_bool(val_raw, line_no)?),
        "private_addr" => cfg.private_addr = parse_optional_string(val_raw, line_no)?,
        "advertise_addr" => cfg.advertise_addr = parse_optional_string(val_raw, line_no)?,
        "supervise" => {
            let mode = parse_nonempty_string(val_raw, key, line_no)?;
            if !matches!(mode.as_str(), "auto" | "systemd" | "background") {
                return Err(format!(
                    "line {line_no}: invalid `supervise` mode `{mode}` (expected `auto`, `systemd`, or `background`)"
                ));
            }
            cfg.supervise = Some(mode);
        }
        other => return Err(format!("line {line_no}: unknown top-level key `{other}`")),
    }
    Ok(())
}

fn apply_control_plane(
    cp: &mut TomlControlPlane,
    key: &str,
    val_raw: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "api_internal_url" => cp.api_internal_url = parse_optional_string(val_raw, line_no)?,
        "scheduler_addr" => cp.scheduler_addr = parse_optional_string(val_raw, line_no)?,
        "edge_addr" => cp.edge_addr = parse_optional_string(val_raw, line_no)?,
        "data_addr" => cp.data_addr = parse_optional_string(val_raw, line_no)?,
        "registry_addr" => cp.registry_addr = parse_optional_string(val_raw, line_no)?,
        "volume_addr" => cp.volume_addr = parse_optional_string(val_raw, line_no)?,
        other => {
            return Err(format!(
                "line {line_no}: unknown key `{other}` in [control_plane]"
            ));
        }
    }
    Ok(())
}

fn apply_svid(svid: &mut TomlSvid, key: &str, val_raw: &str, line_no: usize) -> Result<(), String> {
    match key {
        "cert_path" => {
            svid.cert_path = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "key_path" => {
            svid.key_path = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "trust_bundle_path" => {
            svid.trust_bundle_path =
                Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "renew_url" => svid.renew_url = parse_optional_string(val_raw, line_no)?,
        "trust_domain" => svid.trust_domain = parse_optional_string(val_raw, line_no)?,
        other => return Err(format!("line {line_no}: unknown key `{other}` in [svid]")),
    }
    Ok(())
}

fn apply_relays(
    relays: &mut TomlRelays,
    key: &str,
    val_raw: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "enable_data_relay" => relays.enable_data_relay = Some(parse_bool(val_raw, line_no)?),
        "enable_pager" => relays.enable_pager = Some(parse_bool(val_raw, line_no)?),
        other => return Err(format!("line {line_no}: unknown key `{other}` in [relays]")),
    }
    Ok(())
}

fn apply_hardware(
    hw: &mut TomlHardware,
    key: &str,
    val_raw: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "kvm" => hw.kvm = Some(parse_bool(val_raw, line_no)?),
        "gpu_count" => hw.gpu_count = Some(parse_u32(val_raw, line_no)?),
        other => {
            return Err(format!(
                "line {line_no}: unknown key `{other}` in [hardware]"
            ));
        }
    }
    Ok(())
}

fn apply_worker(
    worker: &mut TomlWorkerOverrides,
    key: &str,
    val_raw: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "listen" => worker.listen = Some(parse_nonempty_string(val_raw, key, line_no)?),
        "blob_dir" => {
            worker.blob_dir = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "journal_dir" => {
            worker.journal_dir = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "warden_bin" => {
            worker.warden_bin = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "drain_sock" => {
            worker.drain_sock = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "pager_admin_sock" => {
            worker.pager_admin_sock =
                Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "pager_sock" => {
            worker.pager_sock = Some(PathBuf::from(parse_nonempty_string(val_raw, key, line_no)?));
        }
        "identity" => worker.identity = Some(parse_nonempty_string(val_raw, key, line_no)?),
        "trust_domain" => {
            worker.trust_domain = Some(parse_nonempty_string(val_raw, key, line_no)?);
        }
        other => return Err(format!("line {line_no}: unknown key `{other}` in [worker]")),
    }
    Ok(())
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '=' if !in_double && !in_single => {
                return Some((line[..idx].trim(), &line[idx + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn parse_key(raw: &str, line_no: usize) -> Result<String, String> {
    if raw.is_empty() {
        return Err(format!("line {line_no}: empty key"));
    }
    if raw.starts_with('"') || raw.starts_with('\'') {
        let parsed = parse_string(raw, line_no)?;
        if parsed.is_empty() {
            return Err(format!("line {line_no}: empty quoted key"));
        }
        return Ok(parsed);
    }
    if is_bare_key(raw) {
        Ok(raw.to_owned())
    } else {
        Err(format!("line {line_no}: invalid bare key `{raw}`"))
    }
}

fn parse_optional_string(raw: &str, line_no: usize) -> Result<Option<String>, String> {
    let s = parse_string(raw, line_no)?;
    if s.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(s))
    }
}

fn parse_nonempty_string(raw: &str, key: &str, line_no: usize) -> Result<String, String> {
    let s = parse_string(raw, line_no)?;
    if s.is_empty() {
        return Err(format!("line {line_no}: `{key}` must not be empty"));
    }
    Ok(s)
}

fn parse_string(raw: &str, line_no: usize) -> Result<String, String> {
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        if inner.contains('\'') {
            return Err(format!(
                "line {line_no}: unescaped single quote in literal string"
            ));
        }
        return Ok(inner.to_owned());
    }

    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return Err(format!(
            "line {line_no}: expected quoted string, got `{raw}`"
        ));
    };

    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            if ch == '"' {
                return Err(format!(
                    "line {line_no}: unescaped quote inside string `{raw}`"
                ));
            }
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err(format!("line {line_no}: trailing backslash in string"));
        };
        match esc {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            other => {
                return Err(format!(
                    "line {line_no}: unsupported escape sequence `\\{other}`"
                ));
            }
        }
    }
    Ok(out)
}

fn parse_bool(raw: &str, line_no: usize) -> Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!(
            "line {line_no}: expected boolean (`true` or `false`), got `{other}`"
        )),
    }
}

fn parse_u32(raw: &str, line_no: usize) -> Result<u32, String> {
    let cleaned: String = raw.chars().filter(|&c| c != '_').collect();
    cleaned
        .parse::<u32>()
        .map_err(|e| format!("line {line_no}: invalid unsigned integer `{raw}`: {e}"))
}

#[cfg(test)]
#[path = "worker_config_test.rs"]
mod tests;
