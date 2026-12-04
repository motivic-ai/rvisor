//! Convergent fleet diffing, `fleet.toml` drafting from probes, and CLI config login writer.

use std::collections::BTreeMap;
use std::path::Path;

use crate::json::{JsonObject, JsonValue};
use crate::util::write_file_atomic;
use crate::worker_join::SuperviseMode;
use crate::worker_join::config::toml_quote;

use super::config::{
    DEFAULT_MAX_UNAVAILABLE, FleetConfig, FleetMetadata, HostEntry, LocaleConfig, WorkerHostEntry,
    parse_max_unavailable,
};
use super::ssh::ProbedHost;

/// Observed live state of a single node in a locale.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ObservedHost {
    pub ssh: String,
    pub version: Option<String>,
    pub healthy: bool,
}

/// Observed live state of one locale.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ObservedLocale {
    pub region: String,
    pub ca_initialized: bool,
    pub federated_trust_wired: bool,
    pub control_plane: BTreeMap<String, ObservedHost>,
    pub edge: BTreeMap<String, ObservedHost>,
    pub workers: BTreeMap<String, ObservedHost>,
}

/// Observed live state of the entire fleet (empty for a fresh bootstrap).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ObservedFleet {
    pub root_ca_initialized: bool,
    pub locales: BTreeMap<String, ObservedLocale>,
}

/// Ordered convergent step produced by [`compute_fleet_diff`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FleetStep {
    /// Ensure local mode-`0600` Root CA exists.
    EnsureRootCa,
    /// Issue per-locale `IntermediateCa` signed by Root CA.
    EnsureLocaleIntermediateCa { region: String },
    /// Converge 1- or 3-node Raft HA control plane in a locale (plus optional CP artifact seed).
    ConvergeControlPlane {
        region: String,
        nodes: Vec<String>,
        version: String,
        seed_from_cp: bool,
    },
    /// Wire cross-locale `FederatedTrustBundle` across all locales.
    WireFederatedTrust { regions: Vec<String> },
    /// Converge edge proxy nodes in a locale.
    ConvergeEdge {
        region: String,
        nodes: Vec<String>,
        version: String,
    },
    /// Bounded-parallel onboarding of new workers via minted `rvj_*` join token.
    OnboardWorkers {
        region: String,
        workers: Vec<String>,
        version: String,
    },
    /// Rolling worker upgrade batch respecting `max_unavailable` (`drain -> upgrade -> uncordon`).
    RollingUpgradeBatch {
        region: String,
        batch_index: usize,
        total_batches: usize,
        workers: Vec<String>,
        from_version: String,
        to_version: String,
    },
}

impl FleetStep {
    pub fn describe(&self) -> String {
        match self {
            Self::EnsureRootCa => "ensure local 0600 Root CA".to_owned(),
            Self::EnsureLocaleIntermediateCa { region } => {
                format!("ensure IntermediateCa for locale `{region}`")
            }
            Self::ConvergeControlPlane {
                region,
                nodes,
                version,
                seed_from_cp,
            } => {
                let seed = if *seed_from_cp { " (seed_from_cp)" } else { "" };
                format!(
                    "converge {} control-plane node(s) in `{region}` to v{version}{seed}: {}",
                    nodes.len(),
                    nodes.join(", ")
                )
            }
            Self::WireFederatedTrust { regions } => {
                format!(
                    "wire cross-locale FederatedTrustBundle across [{}]",
                    regions.join(", ")
                )
            }
            Self::ConvergeEdge {
                region,
                nodes,
                version,
            } => format!(
                "converge {} edge node(s) in `{region}` to v{version}: {}",
                nodes.len(),
                nodes.join(", ")
            ),
            Self::OnboardWorkers {
                region,
                workers,
                version,
            } => format!(
                "onboard {} new worker(s) in `{region}` (v{version}, minted rvj_* join token): {}",
                workers.len(),
                workers.join(", ")
            ),
            Self::RollingUpgradeBatch {
                region,
                batch_index,
                total_batches,
                workers,
                from_version,
                to_version,
            } => format!(
                "rolling upgrade batch {}/{total_batches} in `{region}` (drain -> v{from_version} -> v{to_version} -> uncordon): {}",
                batch_index + 1,
                workers.join(", ")
            ),
        }
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("description".into(), JsonValue::from(self.describe()));
        match self {
            Self::EnsureRootCa => {
                obj.insert("kind".into(), JsonValue::from("ensure_root_ca"));
            }
            Self::EnsureLocaleIntermediateCa { region } => {
                obj.insert(
                    "kind".into(),
                    JsonValue::from("ensure_locale_intermediate_ca"),
                );
                obj.insert("region".into(), JsonValue::from(region.as_str()));
            }
            Self::ConvergeControlPlane {
                region,
                nodes,
                version,
                seed_from_cp,
            } => {
                obj.insert("kind".into(), JsonValue::from("converge_control_plane"));
                obj.insert("region".into(), JsonValue::from(region.as_str()));
                obj.insert("version".into(), JsonValue::from(version.as_str()));
                obj.insert("seed_from_cp".into(), JsonValue::from(*seed_from_cp));
                obj.insert(
                    "nodes".into(),
                    JsonValue::Array(nodes.iter().map(|s| JsonValue::from(s.as_str())).collect()),
                );
            }
            Self::WireFederatedTrust { regions } => {
                obj.insert("kind".into(), JsonValue::from("wire_federated_trust"));
                obj.insert(
                    "regions".into(),
                    JsonValue::Array(
                        regions
                            .iter()
                            .map(|s| JsonValue::from(s.as_str()))
                            .collect(),
                    ),
                );
            }
            Self::ConvergeEdge {
                region,
                nodes,
                version,
            } => {
                obj.insert("kind".into(), JsonValue::from("converge_edge"));
                obj.insert("region".into(), JsonValue::from(region.as_str()));
                obj.insert("version".into(), JsonValue::from(version.as_str()));
                obj.insert(
                    "nodes".into(),
                    JsonValue::Array(nodes.iter().map(|s| JsonValue::from(s.as_str())).collect()),
                );
            }
            Self::OnboardWorkers {
                region,
                workers,
                version,
            } => {
                obj.insert("kind".into(), JsonValue::from("onboard_workers"));
                obj.insert("region".into(), JsonValue::from(region.as_str()));
                obj.insert("version".into(), JsonValue::from(version.as_str()));
                obj.insert(
                    "workers".into(),
                    JsonValue::Array(
                        workers
                            .iter()
                            .map(|s| JsonValue::from(s.as_str()))
                            .collect(),
                    ),
                );
            }
            Self::RollingUpgradeBatch {
                region,
                batch_index,
                total_batches,
                workers,
                from_version,
                to_version,
            } => {
                obj.insert("kind".into(), JsonValue::from("rolling_upgrade_batch"));
                obj.insert("region".into(), JsonValue::from(region.as_str()));
                obj.insert("batch_index".into(), JsonValue::from(*batch_index as u64));
                obj.insert(
                    "total_batches".into(),
                    JsonValue::from(*total_batches as u64),
                );
                obj.insert(
                    "from_version".into(),
                    JsonValue::from(from_version.as_str()),
                );
                obj.insert("to_version".into(), JsonValue::from(to_version.as_str()));
                obj.insert(
                    "workers".into(),
                    JsonValue::Array(
                        workers
                            .iter()
                            .map(|s| JsonValue::from(s.as_str()))
                            .collect(),
                    ),
                );
            }
        }
        JsonValue::Object(obj)
    }
}

/// Ordered convergent reconciliation plan for `fleet diff` / `fleet apply`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FleetPlan {
    pub steps: Vec<FleetStep>,
}

impl FleetPlan {
    /// True when observed state already matches desired `fleet.toml`.
    pub fn is_noop(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn render_human(&self) -> String {
        if self.steps.is_empty() {
            return "fleet is already converged (0 changes)\n".to_owned();
        }
        let mut out = format!("{} planned step(s):\n", self.steps.len());
        for (idx, step) in self.steps.iter().enumerate() {
            out.push_str(&format!("  {}. {}\n", idx + 1, step.describe()));
        }
        out
    }

    pub fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("noop".into(), JsonValue::from(self.is_noop()));
        obj.insert(
            "steps".into(),
            JsonValue::Array(self.steps.iter().map(FleetStep::to_json_value).collect()),
        );
        JsonValue::Object(obj)
    }
}

/// Draft a valid initial `FleetConfig` from probed SSH hosts (`rvisor admin fleet probe --out`).
pub fn draft_fleet_config(
    probed: &[ProbedHost],
    name: &str,
    region: &str,
) -> Result<FleetConfig, String> {
    if probed.is_empty() {
        return Err("cannot draft fleet.toml from an empty host list".to_owned());
    }
    let cp_entry = HostEntry {
        ssh: probed[0].ssh.clone(),
        private_addr: probed[0].private_ip.clone(),
        advertise_addr: None,
        arch: Some(probed[0].arch.clone()),
    };
    let mut workers = Vec::new();
    for host in probed.iter().skip(1) {
        let mut labels = BTreeMap::new();
        labels.insert("cpu_cores".to_owned(), host.cpu_cores.to_string());
        if host.ram_mib > 0 {
            labels.insert("ram_mib".to_owned(), host.ram_mib.to_string());
        }
        if host.gpu_count > 0 {
            labels.insert("gpu_count".to_owned(), host.gpu_count.to_string());
        }
        if host.has_kvm {
            labels.insert("kvm".to_owned(), "true".to_owned());
        }
        workers.push(WorkerHostEntry {
            ssh: host.ssh.clone(),
            private_addr: host.private_ip.clone(),
            advertise_addr: None,
            arch: Some(host.arch.clone()),
            spot: false,
            supervise: if host.has_systemd {
                SuperviseMode::Systemd
            } else {
                SuperviseMode::Background
            },
            labels,
        });
    }

    let cfg = FleetConfig {
        fleet: FleetMetadata {
            name: name.to_owned(),
            domain: format!("{name}.internal"),
            release_version: env!("CARGO_PKG_VERSION").to_owned(),
            release_source: format!("s3://{name}-releases"),
            release_region: Some(region.to_owned()),
            release_endpoint: None,
            seed_from_cp: false,
            max_unavailable: DEFAULT_MAX_UNAVAILABLE.to_owned(),
        },
        locales: vec![LocaleConfig {
            region: region.to_owned(),
            control_plane: vec![cp_entry],
            edge: Vec::new(),
            workers,
        }],
    };
    cfg.validate()?;
    Ok(cfg)
}

/// Compute a deterministic, idempotent, convergent fleet reconciliation plan.
///
/// Step order:
/// 1. Local `0600` Root CA -> per-locale `IntermediateCa`
/// 2. 1- or 3-node Raft HA control planes per locale (with optional `seed_from_cp`)
/// 3. Cross-locale `FederatedTrustBundle` + edge nodes
/// 4. Bounded-parallel onboarding of new workers
/// 5. Rolling worker upgrades respecting `max_unavailable` (`drain -> upgrade -> uncordon`)
pub fn compute_fleet_diff(
    desired: &FleetConfig,
    observed: &ObservedFleet,
) -> Result<FleetPlan, String> {
    desired.validate()?;
    let mut steps = Vec::new();
    let target_ver = &desired.fleet.release_version;

    // 1. PKI: Root CA and per-locale Intermediate CAs.
    if !observed.root_ca_initialized {
        steps.push(FleetStep::EnsureRootCa);
    }
    for locale in &desired.locales {
        let ca_ok = observed
            .locales
            .get(&locale.region)
            .is_some_and(|obs| obs.ca_initialized);
        if !ca_ok {
            steps.push(FleetStep::EnsureLocaleIntermediateCa {
                region: locale.region.clone(),
            });
        }
    }

    // 2. Control planes per locale.
    for locale in &desired.locales {
        let obs_loc = observed.locales.get(&locale.region);
        let mut stale_cp = Vec::new();
        for cp in &locale.control_plane {
            let converged = obs_loc
                .and_then(|l| l.control_plane.get(&cp.ssh))
                .is_some_and(|h| h.healthy && h.version.as_deref() == Some(target_ver.as_str()));
            if !converged {
                stale_cp.push(cp.ssh.clone());
            }
        }
        if !stale_cp.is_empty() {
            steps.push(FleetStep::ConvergeControlPlane {
                region: locale.region.clone(),
                nodes: stale_cp,
                version: target_ver.clone(),
                seed_from_cp: desired.fleet.seed_from_cp,
            });
        }
    }

    // 3. Cross-locale FederatedTrustBundle + edge nodes.
    if desired.locales.len() > 1 {
        let needs_federation = desired.locales.iter().any(|loc| {
            !observed
                .locales
                .get(&loc.region)
                .is_some_and(|obs| obs.federated_trust_wired)
        });
        if needs_federation {
            steps.push(FleetStep::WireFederatedTrust {
                regions: desired.locales.iter().map(|l| l.region.clone()).collect(),
            });
        }
    }
    for locale in &desired.locales {
        let obs_loc = observed.locales.get(&locale.region);
        let mut stale_edge = Vec::new();
        for edge in &locale.edge {
            let converged = obs_loc
                .and_then(|l| l.edge.get(&edge.ssh))
                .is_some_and(|h| h.healthy && h.version.as_deref() == Some(target_ver.as_str()));
            if !converged {
                stale_edge.push(edge.ssh.clone());
            }
        }
        if !stale_edge.is_empty() {
            steps.push(FleetStep::ConvergeEdge {
                region: locale.region.clone(),
                nodes: stale_edge,
                version: target_ver.clone(),
            });
        }
    }

    // 4. Onboard new workers + 5. Rolling upgrades respecting max_unavailable.
    for locale in &desired.locales {
        let obs_loc = observed.locales.get(&locale.region);
        let mut to_onboard = Vec::new();
        let mut to_upgrade: Vec<(String, String)> = Vec::new();

        for w in &locale.workers {
            match obs_loc.and_then(|l| l.workers.get(&w.ssh)) {
                None => to_onboard.push(w.ssh.clone()),
                Some(obs_w) => {
                    if !obs_w.healthy || obs_w.version.as_deref() != Some(target_ver.as_str()) {
                        let from_ver = obs_w
                            .version
                            .clone()
                            .unwrap_or_else(|| "unknown".to_owned());
                        to_upgrade.push((w.ssh.clone(), from_ver));
                    }
                }
            }
        }

        if !to_onboard.is_empty() {
            steps.push(FleetStep::OnboardWorkers {
                region: locale.region.clone(),
                workers: to_onboard,
                version: target_ver.clone(),
            });
        }

        if !to_upgrade.is_empty() {
            let batch_size =
                parse_max_unavailable(&desired.fleet.max_unavailable, locale.workers.len())?;
            let total_batches = to_upgrade.len().div_ceil(batch_size);
            for (batch_idx, chunk) in to_upgrade.chunks(batch_size).enumerate() {
                let from_version = chunk
                    .first()
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| "unknown".to_owned());
                steps.push(FleetStep::RollingUpgradeBatch {
                    region: locale.region.clone(),
                    batch_index: batch_idx,
                    total_batches,
                    workers: chunk.iter().map(|(s, _)| s.clone()).collect(),
                    from_version,
                    to_version: target_ver.clone(),
                });
            }
        }
    }

    Ok(FleetPlan { steps })
}

/// Write a local mode-`0600` CLI configuration file (`~/.config/rvisor/config.toml`) for `fleet login`.
pub fn write_local_cli_config(
    config_path: &Path,
    fleet: &FleetConfig,
    api_url: &str,
    api_key: Option<&str>,
) -> Result<(), String> {
    if api_url.trim().is_empty() {
        return Err("CLI config `api_url` must not be empty".to_owned());
    }
    let mut out = String::new();
    out.push_str("# Managed by `rvisor admin fleet login`\n");
    out.push_str("[profile.default]\n");
    out.push_str(&format!("fleet = {}\n", toml_quote(&fleet.fleet.name)));
    out.push_str(&format!("api_url = {}\n", toml_quote(api_url.trim())));
    if let Some(key) = api_key.filter(|k| !k.trim().is_empty()) {
        out.push_str(&format!("api_key = {}\n", toml_quote(key.trim())));
    }
    if let Some(first_locale) = fleet.locales.first() {
        out.push_str(&format!(
            "default_region = {}\n",
            toml_quote(&first_locale.region)
        ));
    }
    write_file_atomic(config_path, &out)
}
