//! Zero-dependency parser for `/etc/rvisor/worker.toml` (`#2969` / `rvisor worker join`).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Default SPIFFE trust domain used when `[svid]` certificate paths are present
/// in `worker.toml` without an explicit `trust_domain` or `--tls-trust-domain`.
pub const DEFAULT_TOML_TRUST_DOMAIN: &str = "rvisor.internal";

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
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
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
#[path = "toml_config_test.rs"]
mod tests;
