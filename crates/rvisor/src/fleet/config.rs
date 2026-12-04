//! Declarative multi-locale `fleet.toml` model, zero-dep TOML parser, canonical renderer, and validator.

use std::collections::{BTreeMap, BTreeSet};

use crate::release::normalize_arch;
use crate::worker_join::SuperviseMode;
use crate::worker_join::config::{
    parse_toml_bool, parse_toml_string, strip_toml_comment, toml_quote,
};

use super::ssh::SshTarget;

/// Default rolling upgrade disruption budget (`10%`).
pub const DEFAULT_MAX_UNAVAILABLE: &str = "10%";

/// Top-level `[fleet]` metadata section in `fleet.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetMetadata {
    pub name: String,
    pub domain: String,
    pub release_version: String,
    pub release_source: String,
    pub release_region: Option<String>,
    pub release_endpoint: Option<String>,
    pub seed_from_cp: bool,
    pub max_unavailable: String,
}

impl Default for FleetMetadata {
    fn default() -> Self {
        Self {
            name: String::new(),
            domain: String::new(),
            release_version: String::new(),
            release_source: String::new(),
            release_region: None,
            release_endpoint: None,
            seed_from_cp: false,
            max_unavailable: DEFAULT_MAX_UNAVAILABLE.to_owned(),
        }
    }
}

/// Control-plane or edge host entry in a locale.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HostEntry {
    pub ssh: String,
    pub private_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub arch: Option<String>,
}

impl HostEntry {
    /// Cross-locale advertise address, defaulting to the SSH target host.
    pub fn effective_advertise_addr(&self) -> Result<String, String> {
        if let Some(addr) = self.advertise_addr.as_deref()
            && !addr.trim().is_empty()
        {
            return Ok(addr.to_owned());
        }
        Ok(SshTarget::parse(&self.ssh)?.host)
    }
}

/// Worker host entry in a locale.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerHostEntry {
    pub ssh: String,
    pub private_addr: Option<String>,
    pub advertise_addr: Option<String>,
    pub arch: Option<String>,
    pub spot: bool,
    pub supervise: SuperviseMode,
    pub labels: BTreeMap<String, String>,
}

impl WorkerHostEntry {
    /// Cross-locale advertise address, defaulting to the SSH target host.
    pub fn effective_advertise_addr(&self) -> Result<String, String> {
        if let Some(addr) = self.advertise_addr.as_deref()
            && !addr.trim().is_empty()
        {
            return Ok(addr.to_owned());
        }
        Ok(SshTarget::parse(&self.ssh)?.host)
    }
}

/// One geographic/network locale (`[[locale]]`) in `fleet.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocaleConfig {
    pub region: String,
    pub control_plane: Vec<HostEntry>,
    pub edge: Vec<HostEntry>,
    pub workers: Vec<WorkerHostEntry>,
}

/// Root declarative fleet configuration (`fleet.toml`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetConfig {
    pub fleet: FleetMetadata,
    pub locales: Vec<LocaleConfig>,
}

/// Parse `max_unavailable` (`"10%"` or `"2"`) into a concrete worker batch size.
///
/// Always returns `>= 1` when `total_workers > 0`, and `0` when `total_workers == 0`.
pub fn parse_max_unavailable(spec: &str, total_workers: usize) -> Result<usize, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("`max_unavailable` must not be empty".to_owned());
    }
    let raw_count = if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct: usize = pct_str
            .trim()
            .parse()
            .map_err(|_| format!("invalid `max_unavailable` percentage `{trimmed}`"))?;
        if pct == 0 || pct > 100 {
            return Err(format!(
                "`max_unavailable` percentage must be 1%..=100% (got `{trimmed}`)"
            ));
        }
        if total_workers == 0 {
            return Ok(0);
        }
        (total_workers * pct).div_ceil(100)
    } else {
        let count: usize = trimmed
            .parse()
            .map_err(|_| format!("invalid `max_unavailable` count `{trimmed}`"))?;
        if count == 0 {
            return Err("`max_unavailable` count must be >= 1".to_owned());
        }
        if total_workers == 0 {
            return Ok(0);
        }
        count
    };
    Ok(raw_count.clamp(1, total_workers))
}

impl FleetConfig {
    /// Strictly validate `fleet.toml` topology, HA Raft counts (1 or 3), SSH URLs, and uniqueness.
    pub fn validate(&self) -> Result<(), String> {
        if self.fleet.name.trim().is_empty() {
            return Err("fleet.toml: `[fleet].name` must not be empty".to_owned());
        }
        if self.fleet.release_version.trim().is_empty() {
            return Err("fleet.toml: `[fleet].release_version` must not be empty".to_owned());
        }
        if self.fleet.release_source.trim().is_empty() {
            return Err("fleet.toml: `[fleet].release_source` must not be empty".to_owned());
        }
        parse_max_unavailable(&self.fleet.max_unavailable, 10)?;

        if self.locales.is_empty() {
            return Err("fleet.toml: at least one `[[locale]]` entry is required".to_owned());
        }

        let mut seen_regions = BTreeSet::new();
        let mut seen_hosts = BTreeSet::new();

        for locale in &self.locales {
            if locale.region.trim().is_empty() {
                return Err("fleet.toml: `[[locale]].region` must not be empty".to_owned());
            }
            if !seen_regions.insert(locale.region.clone()) {
                return Err(format!(
                    "fleet.toml: duplicate locale region `{}`",
                    locale.region
                ));
            }
            let cp_count = locale.control_plane.len();
            if cp_count != 1 && cp_count != 3 {
                return Err(format!(
                    "fleet.toml: locale `{}` has {cp_count} control_plane nodes (Raft HA requires 1 or 3)",
                    locale.region
                ));
            }

            for host in &locale.control_plane {
                validate_host_entry(host, &mut seen_hosts)?;
            }
            for host in &locale.edge {
                validate_host_entry(host, &mut seen_hosts)?;
            }
            for worker in &locale.workers {
                let target = SshTarget::parse(&worker.ssh)?;
                if !seen_hosts.insert(target.to_canonical_string()) {
                    return Err(format!(
                        "fleet.toml: duplicate SSH host `{}`",
                        target.to_canonical_string()
                    ));
                }
                if let Some(arch) = worker.arch.as_deref() {
                    normalize_arch(arch)?;
                }
            }
        }
        Ok(())
    }

    /// Render a canonical `fleet.toml` file.
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        out.push_str("# Declarative multi-locale rvisor fleet topology\n");
        out.push_str("[fleet]\n");
        out.push_str(&format!("name = {}\n", toml_quote(&self.fleet.name)));
        out.push_str(&format!("domain = {}\n", toml_quote(&self.fleet.domain)));
        out.push_str(&format!(
            "release_version = {}\n",
            toml_quote(&self.fleet.release_version)
        ));
        out.push_str(&format!(
            "release_source = {}\n",
            toml_quote(&self.fleet.release_source)
        ));
        if let Some(r) = self.fleet.release_region.as_deref() {
            out.push_str(&format!("release_region = {}\n", toml_quote(r)));
        }
        if let Some(ep) = self.fleet.release_endpoint.as_deref() {
            out.push_str(&format!("release_endpoint = {}\n", toml_quote(ep)));
        }
        out.push_str(&format!("seed_from_cp = {}\n", self.fleet.seed_from_cp));
        out.push_str(&format!(
            "max_unavailable = {}\n",
            toml_quote(&self.fleet.max_unavailable)
        ));

        for locale in &self.locales {
            out.push_str("\n[[locale]]\n");
            out.push_str(&format!("region = {}\n", toml_quote(&locale.region)));

            for cp in &locale.control_plane {
                out.push_str("\n[[locale.control_plane]]\n");
                write_host_entry_toml(&mut out, cp);
            }
            for edge in &locale.edge {
                out.push_str("\n[[locale.edge]]\n");
                write_host_entry_toml(&mut out, edge);
            }
            for w in &locale.workers {
                out.push_str("\n[[locale.workers]]\n");
                out.push_str(&format!("ssh = {}\n", toml_quote(&w.ssh)));
                if let Some(p) = w.private_addr.as_deref() {
                    out.push_str(&format!("private_addr = {}\n", toml_quote(p)));
                }
                if let Some(a) = w.advertise_addr.as_deref() {
                    out.push_str(&format!("advertise_addr = {}\n", toml_quote(a)));
                }
                if let Some(arch) = w.arch.as_deref() {
                    out.push_str(&format!("arch = {}\n", toml_quote(arch)));
                }
                out.push_str(&format!("spot = {}\n", w.spot));
                out.push_str(&format!(
                    "supervise = {}\n",
                    toml_quote(w.supervise.as_str())
                ));
                if !w.labels.is_empty() {
                    out.push_str("[locale.workers.labels]\n");
                    for (k, v) in &w.labels {
                        out.push_str(&format!("{k} = {}\n", toml_quote(v)));
                    }
                }
            }
        }
        out
    }

    /// Parse a `fleet.toml` document without external TOML dependencies.
    pub fn parse_toml(input: &str) -> Result<Self, String> {
        #[derive(Copy, Clone, Eq, PartialEq)]
        enum Section {
            Root,
            Fleet,
            Locale,
            LocaleControlPlane,
            LocaleEdge,
            LocaleWorker,
            LocaleWorkerLabels,
        }

        let mut cfg = Self::default();
        let mut section = Section::Root;

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_toml_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("[[") && line.ends_with("]]") {
                let name = line[2..line.len() - 2].trim();
                match name {
                    "locale" => {
                        cfg.locales.push(LocaleConfig::default());
                        section = Section::Locale;
                    }
                    "locale.control_plane" => {
                        let loc = cfg.locales.last_mut().ok_or_else(|| {
                            format!("fleet.toml line {line_no}: `[[locale.control_plane]]` before `[[locale]]`")
                        })?;
                        loc.control_plane.push(HostEntry::default());
                        section = Section::LocaleControlPlane;
                    }
                    "locale.edge" => {
                        let loc = cfg.locales.last_mut().ok_or_else(|| {
                            format!(
                                "fleet.toml line {line_no}: `[[locale.edge]]` before `[[locale]]`"
                            )
                        })?;
                        loc.edge.push(HostEntry::default());
                        section = Section::LocaleEdge;
                    }
                    "locale.workers" => {
                        let loc = cfg.locales.last_mut().ok_or_else(|| {
                            format!("fleet.toml line {line_no}: `[[locale.workers]]` before `[[locale]]`")
                        })?;
                        loc.workers.push(WorkerHostEntry::default());
                        section = Section::LocaleWorker;
                    }
                    other => {
                        return Err(format!(
                            "fleet.toml line {line_no}: unknown array table `[[{other}]]`"
                        ));
                    }
                }
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                let name = line[1..line.len() - 1].trim();
                match name {
                    "fleet" => section = Section::Fleet,
                    "locale.workers.labels" => {
                        let has_worker = cfg.locales.last().is_some_and(|l| !l.workers.is_empty());
                        if !has_worker {
                            return Err(format!(
                                "fleet.toml line {line_no}: `[locale.workers.labels]` before `[[locale.workers]]`"
                            ));
                        }
                        section = Section::LocaleWorkerLabels;
                    }
                    other => {
                        return Err(format!(
                            "fleet.toml line {line_no}: unknown table `[{other}]`"
                        ));
                    }
                }
                continue;
            }

            let Some((raw_key, raw_val)) = line.split_once('=') else {
                return Err(format!(
                    "fleet.toml line {line_no}: expected `key = value`, got `{line}`"
                ));
            };
            let key = raw_key.trim();
            let val = raw_val.trim();

            match section {
                Section::Root => {
                    return Err(format!(
                        "fleet.toml line {line_no}: unexpected top-level key `{key}` outside `[fleet]`"
                    ));
                }
                Section::Fleet => match key {
                    "name" => cfg.fleet.name = parse_toml_string(val, line_no)?,
                    "domain" => cfg.fleet.domain = parse_toml_string(val, line_no)?,
                    "release_version" => {
                        cfg.fleet.release_version = parse_toml_string(val, line_no)?
                    }
                    "release_source" => cfg.fleet.release_source = parse_toml_string(val, line_no)?,
                    "release_region" => {
                        cfg.fleet.release_region = Some(parse_toml_string(val, line_no)?)
                    }
                    "release_endpoint" => {
                        cfg.fleet.release_endpoint = Some(parse_toml_string(val, line_no)?)
                    }
                    "seed_from_cp" => cfg.fleet.seed_from_cp = parse_toml_bool(val, line_no)?,
                    "max_unavailable" => {
                        cfg.fleet.max_unavailable = parse_toml_string(val, line_no)?
                    }
                    other => {
                        return Err(format!(
                            "fleet.toml line {line_no}: unknown `[fleet]` key `{other}`"
                        ));
                    }
                },
                Section::Locale => match key {
                    "region" => {
                        cfg.locales.last_mut().unwrap().region = parse_toml_string(val, line_no)?;
                    }
                    other => {
                        return Err(format!(
                            "fleet.toml line {line_no}: unknown `[[locale]]` key `{other}`"
                        ));
                    }
                },
                Section::LocaleControlPlane => {
                    let host = cfg
                        .locales
                        .last_mut()
                        .unwrap()
                        .control_plane
                        .last_mut()
                        .unwrap();
                    parse_host_entry_kv(host, key, val, line_no)?;
                }
                Section::LocaleEdge => {
                    let host = cfg.locales.last_mut().unwrap().edge.last_mut().unwrap();
                    parse_host_entry_kv(host, key, val, line_no)?;
                }
                Section::LocaleWorker => {
                    let w = cfg.locales.last_mut().unwrap().workers.last_mut().unwrap();
                    match key {
                        "ssh" => w.ssh = parse_toml_string(val, line_no)?,
                        "private_addr" => w.private_addr = Some(parse_toml_string(val, line_no)?),
                        "advertise_addr" => {
                            w.advertise_addr = Some(parse_toml_string(val, line_no)?)
                        }
                        "arch" => w.arch = Some(parse_toml_string(val, line_no)?),
                        "spot" => w.spot = parse_toml_bool(val, line_no)?,
                        "supervise" => {
                            let s = parse_toml_string(val, line_no)?;
                            w.supervise = SuperviseMode::parse(&s)?;
                        }
                        other => {
                            return Err(format!(
                                "fleet.toml line {line_no}: unknown `[[locale.workers]]` key `{other}`"
                            ));
                        }
                    }
                }
                Section::LocaleWorkerLabels => {
                    let w = cfg.locales.last_mut().unwrap().workers.last_mut().unwrap();
                    let v = parse_toml_string(val, line_no)?;
                    w.labels.insert(key.to_owned(), v);
                }
            }
        }
        Ok(cfg)
    }
}

fn validate_host_entry(host: &HostEntry, seen_hosts: &mut BTreeSet<String>) -> Result<(), String> {
    let target = SshTarget::parse(&host.ssh)?;
    if !seen_hosts.insert(target.to_canonical_string()) {
        return Err(format!(
            "fleet.toml: duplicate SSH host `{}`",
            target.to_canonical_string()
        ));
    }
    if let Some(arch) = host.arch.as_deref() {
        normalize_arch(arch)?;
    }
    Ok(())
}

fn write_host_entry_toml(out: &mut String, entry: &HostEntry) {
    out.push_str(&format!("ssh = {}\n", toml_quote(&entry.ssh)));
    if let Some(p) = entry.private_addr.as_deref() {
        out.push_str(&format!("private_addr = {}\n", toml_quote(p)));
    }
    if let Some(a) = entry.advertise_addr.as_deref() {
        out.push_str(&format!("advertise_addr = {}\n", toml_quote(a)));
    }
    if let Some(arch) = entry.arch.as_deref() {
        out.push_str(&format!("arch = {}\n", toml_quote(arch)));
    }
}

fn parse_host_entry_kv(
    host: &mut HostEntry,
    key: &str,
    val: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "ssh" => host.ssh = parse_toml_string(val, line_no)?,
        "private_addr" => host.private_addr = Some(parse_toml_string(val, line_no)?),
        "advertise_addr" => host.advertise_addr = Some(parse_toml_string(val, line_no)?),
        "arch" => host.arch = Some(parse_toml_string(val, line_no)?),
        other => {
            return Err(format!(
                "fleet.toml line {line_no}: unknown host key `{other}`"
            ));
        }
    }
    Ok(())
}
