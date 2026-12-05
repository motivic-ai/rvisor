//! Command-line argument parser for `rvisor-worker`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use crate::net::{EgressUplinkMode, NetConfig};

use super::toml_config::{derive_locality_id, load_worker_toml};
use super::{CliAction, Personality, VividConfig, WorkerConfig, WorkerTlsConfig};

/// Parse `argv[0]` and argument vector into a [`CliAction`].
pub fn parse_args<I, S>(argv0: &str, args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let mut personality = Personality::from_argv0(argv0);
    let mut rest = Vec::with_capacity(raw.len());

    let mut i = 0;
    let mut after_double_dash = false;
    while i < raw.len() {
        let arg = &raw[i];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            rest.push(arg.clone());
        } else if !after_double_dash && arg == "--personality" {
            i += 1;
            let Some(val) = raw.get(i) else {
                return Err(
                    "--personality requires a value (worker|pager|switch|gpuio|data|bare|image-build)"
                        .into(),
                );
            };
            personality = Personality::parse(val).ok_or_else(|| {
                format!(
                    "unknown --personality `{val}` (expected worker, pager, switch, gpuio, data, bare, or image-build)"
                )
            })?;
        } else if !after_double_dash && let Some(val) = arg.strip_prefix("--personality=") {
            personality = Personality::parse(val).ok_or_else(|| {
                format!(
                    "unknown --personality `{val}` (expected worker, pager, switch, gpuio, data, bare, or image-build)"
                )
            })?;
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }

    if personality != Personality::Worker {
        return Ok(CliAction::RunPersonality {
            personality,
            args: rest,
        });
    }

    if rest.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(CliAction::Help(personality));
    }
    if rest.iter().any(|a| a == "-V" || a == "--version") {
        return Ok(CliAction::Version);
    }

    parse_worker_args(&rest).map(CliAction::RunWorker)
}

pub(super) fn parse_worker_args(args: &[String]) -> Result<WorkerConfig, String> {
    let toml_cfg = extract_config_path(args)?
        .map(|path| load_worker_toml(&path))
        .transpose()?;

    let mut control_plane: Option<String> = toml_cfg
        .as_ref()
        .and_then(|t| t.control_plane.scheduler_addr.clone());
    let mut listen: Option<String> = toml_cfg.as_ref().map(|t| t.effective_listen());
    let mut blob_dir: Option<PathBuf> = toml_cfg.as_ref().map(|t| t.effective_blob_dir());
    let mut journal_dir: Option<PathBuf> = toml_cfg.as_ref().map(|t| t.effective_journal_dir());
    let mut warden_bin: Option<PathBuf> =
        toml_cfg.as_ref().and_then(|t| t.worker.warden_bin.clone());
    let mut identity: Option<String> = toml_cfg.as_ref().and_then(|t| t.worker.identity.clone());
    let mut reclaimable = toml_cfg.as_ref().and_then(|t| t.spot).unwrap_or(false);
    let mut reclaim_notice_ms: u32 = 0;
    let mut addr_file: Option<PathBuf> = None;
    let mut region_id: u16 = toml_cfg
        .as_ref()
        .and_then(|t| t.region.as_deref())
        .map(derive_locality_id)
        .unwrap_or(0);
    let mut az_id: u16 = toml_cfg
        .as_ref()
        .and_then(|t| t.az.as_deref())
        .map(derive_locality_id)
        .unwrap_or(0);
    let mut vpc_id: u32 = 0;
    let mut imds_endpoint: Option<String> = None;
    let mut imds_poll_interval_ms: u64 = crate::imds::DEFAULT_IMDS_POLL_INTERVAL_MS;
    let mut warden_pool_size: usize = 0;
    let mut exposure_reserve_ms: Option<u64> = None;
    let mut initial_drain_rate_bps: Option<u64> = None;
    let mut pass_interval_ms: u64 = 0;
    let mut inherit_warden_stdout = false;
    let mut peer_key_file: Option<PathBuf> = None;
    let mut cgroup_root: Option<PathBuf> = None;
    let mut pager_admin_sock: Option<PathBuf> = toml_cfg
        .as_ref()
        .and_then(|t| t.worker.pager_admin_sock.clone());
    let mut pager_sock: Option<PathBuf> =
        toml_cfg.as_ref().and_then(|t| t.worker.pager_sock.clone());
    let mut data_socket: Option<PathBuf> = None;
    let mut data_worker_socket: Option<PathBuf> = None;
    let mut data_namespace_prefix: Option<String> = None;
    let mut gpu_broker_cgroup_parent: Option<PathBuf> = None;
    let mut gpu_scrub_command = None;
    let mut gpu_scrub_timeout_ms = None;
    let mut gpu_broker_uid: Option<u32> = None;
    let mut gpu_broker_gid: Option<u32> = None;
    let mut nvidia_driver_layer: Option<PathBuf> = None;
    let mut vivid_cache_dir = None;
    let mut vivid_initrd = None;
    let mut vivid_upper_mib = None;
    let mut vivid_monitor_bin: Option<PathBuf> = None;
    let mut vivid_monitor_args: Vec<String> = Vec::new();
    let mut net = false;
    let mut net_tunnel_bind_set = false;
    let mut net_config = NetConfig::default();
    let mut tls_cert: Option<PathBuf> = toml_cfg.as_ref().and_then(|t| t.svid.cert_path.clone());
    let mut tls_key: Option<PathBuf> = toml_cfg.as_ref().and_then(|t| t.svid.key_path.clone());
    let mut tls_trust_bundle: Option<PathBuf> = toml_cfg
        .as_ref()
        .and_then(|t| t.svid.trust_bundle_path.clone());
    let mut tls_trust_domain: Option<String> = toml_cfg.as_ref().and_then(|t| {
        t.worker
            .trust_domain
            .clone()
            .or_else(|| t.svid.trust_domain.clone())
    });
    let toml_has_svid_paths = toml_cfg.as_ref().is_some_and(|t| t.has_svid_paths());
    let mut svid_renew_url: Option<String> =
        toml_cfg.as_ref().and_then(|t| t.svid.renew_url.clone());
    let mut tls_region: Option<String> = None;
    let mut region_override: Option<String> = toml_cfg.as_ref().and_then(|t| t.region.clone());
    let mut upgrade_handover_sock: Option<PathBuf> = None;
    let mut drain_sock: Option<PathBuf> =
        toml_cfg.as_ref().and_then(|t| t.worker.drain_sock.clone());
    let mut egress_proxy_admin_socket: Option<PathBuf> = None;
    let mut egress_proxy_gateway_addr: Option<SocketAddr> = None;
    let mut secrets_seal_key_file: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline_val) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (arg.as_str(), None),
        };

        let mut next_val = |name: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };

        match flag {
            "--config" => {
                // Already loaded in pass 1 to seed defaults; consume value here.
                let _ = next_val("--config")?;
            }
            "--control-plane" => control_plane = Some(next_val("--control-plane")?),
            "--listen" => listen = Some(next_val("--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val("--blob-dir")?)),
            "--journal-dir" => journal_dir = Some(PathBuf::from(next_val("--journal-dir")?)),
            "--warden-bin" => warden_bin = Some(PathBuf::from(next_val("--warden-bin")?)),
            "--identity" => identity = Some(next_val("--identity")?),
            "--reclaimable" => {
                if inline_val.is_some() {
                    return Err("--reclaimable does not take a value".into());
                }
                reclaimable = true;
            }
            "--inherit-warden-stdout" => {
                if inline_val.is_some() {
                    return Err("--inherit-warden-stdout does not take a value".into());
                }
                inherit_warden_stdout = true;
            }
            "--vivid-monitor-bin" => {
                vivid_monitor_bin = Some(PathBuf::from(next_val("--vivid-monitor-bin")?));
            }
            "--vivid-cache-dir" => vivid_cache_dir = Some(PathBuf::from(next_val(flag)?)),
            "--vivid-initrd" => vivid_initrd = Some(PathBuf::from(next_val(flag)?)),
            "--vivid-upper-mib" => {
                let raw = next_val(flag)?;
                // ext4_writer uses 4 KiB blocks with 32-bit block numbers.
                let size = raw
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (2..(16 << 20)).contains(n))
                    .ok_or_else(|| format!("invalid {flag}: {raw} (expected 2..=16777215 MiB)"))?;
                vivid_upper_mib = Some(size);
            }
            "--vivid-monitor-arg" => {
                let arg = next_val("--vivid-monitor-arg")?;
                let flag = arg.split('=').next().unwrap();
                match flag {
                    "--root-disk" => {
                        return Err("every Vivid job would write the same --root-disk".into());
                    }
                    "--job-dir" | "--control-socket" | "--exit-journal" => {
                        return Err(format!(
                            "the worker already supplies {flag} for each Vivid job"
                        ));
                    }
                    _ => vivid_monitor_args.push(arg),
                }
            }
            "--net" => {
                if inline_val.is_some() {
                    return Err("--net does not take a value".into());
                }
                net = true;
            }
            "--net-tenant" => {
                let raw = next_val("--net-tenant")?;
                net_config.tenant_id = raw
                    .parse()
                    .map_err(|e| format!("invalid --net-tenant value `{raw}`: {e}"))?;
            }
            "--net-egress-block" => {
                let raw = next_val("--net-egress-block")?;
                net_config
                    .egress_blocks
                    .push(parse_egress_block(&raw).ok_or_else(|| {
                        format!(
                            "invalid --net-egress-block value `{raw}` (want <ipv4>:<port>:<count>)"
                        )
                    })?);
            }
            "--net-tunnel-bind" => {
                let raw = next_val("--net-tunnel-bind")?;
                net_config.tunnel_bind = raw.parse().map_err(|e| {
                    format!("invalid --net-tunnel-bind value `{raw}` (want <ip:port>): {e}")
                })?;
                net_tunnel_bind_set = true;
            }
            "--net-edge" => {
                let raw = next_val("--net-edge")?;
                let addr = parse_validated_net_addr(
                    "--net-edge",
                    &raw,
                    "need the unicast address of one edge",
                )?;
                if net_config.edge_addrs.contains(&addr) {
                    return Err(format!("duplicate --net-edge value `{raw}`"));
                }
                net_config.edge_addrs.push(addr);
            }
            "--api-addr" | "--net-api" => {
                let raw = next_val(flag)?;
                let addr = parse_validated_net_addr(
                    flag,
                    &raw,
                    "need the unicast address of the API server",
                )?;
                net_config.api_addr = Some(addr);
            }
            "--api-key-file" | "--net-api-key-file" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("`{flag}` path must not be empty"));
                }
                net_config.api_key_file = Some(PathBuf::from(raw));
            }
            "--egress-uplink" => {
                let raw = next_val("--egress-uplink")?;
                net_config.egress_uplink = EgressUplinkMode::parse(&raw).ok_or_else(|| {
                    format!("invalid --egress-uplink value `{raw}` (expected none or host)")
                })?;
            }
            "--egress-uplink-allow" => {
                let raw = next_val("--egress-uplink-allow")?;
                let cidr = raw
                    .parse()
                    .map_err(|e| format!("invalid --egress-uplink-allow CIDR {e}"))?;
                net_config.egress_uplink_allow.push(cidr);
            }
            "--egress-uplink-deny" => {
                let raw = next_val("--egress-uplink-deny")?;
                let cidr = raw
                    .parse()
                    .map_err(|e| format!("invalid --egress-uplink-deny CIDR {e}"))?;
                net_config.egress_uplink_deny.push(cidr);
            }
            "--reclaim-notice-ms" => {
                let raw = next_val("--reclaim-notice-ms")?;
                reclaim_notice_ms = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --reclaim-notice-ms value `{raw}`: {e}"))?;
            }
            "--addr-file" => addr_file = Some(PathBuf::from(next_val("--addr-file")?)),
            "--peer-key-file" => {
                peer_key_file = Some(PathBuf::from(next_val("--peer-key-file")?));
            }
            "--cgroup-root" => {
                cgroup_root = Some(PathBuf::from(next_val("--cgroup-root")?));
            }
            "--pager-admin-socket" | "--pager-admin-sock" => {
                pager_admin_sock = Some(PathBuf::from(next_val(flag)?));
            }
            "--pager-socket" | "--pager-sock" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("{flag} path must not be empty"));
                }
                pager_sock = Some(PathBuf::from(raw));
            }
            "--data-socket" => {
                let raw = next_val("--data-socket")?;
                if raw.is_empty() {
                    return Err("`--data-socket` path must not be empty".into());
                }
                data_socket = Some(PathBuf::from(raw));
            }
            "--data-worker-socket" => {
                let raw = next_val("--data-worker-socket")?;
                if raw.is_empty() {
                    return Err("`--data-worker-socket` path must not be empty".into());
                }
                data_worker_socket = Some(PathBuf::from(raw));
            }
            "--data-namespace-prefix" => {
                let raw = next_val("--data-namespace-prefix")?;
                crate::worker::validate_data_namespace_prefix(&raw)?;
                data_namespace_prefix = Some(raw);
            }
            "--gpu-broker-cgroup-parent" => {
                gpu_broker_cgroup_parent =
                    Some(PathBuf::from(next_val("--gpu-broker-cgroup-parent")?));
            }
            "--gpu-scrub-command" => gpu_scrub_command = Some(next_val(flag)?.into()),
            "--gpu-scrub-timeout-ms" => {
                let n = next_val(flag)?
                    .parse::<std::num::NonZeroU64>()
                    .map_err(|e| format!("invalid {flag}: {e}"))?;
                gpu_scrub_timeout_ms = Some(n.get());
            }
            "--gpu-broker-uid" => {
                let raw = next_val("--gpu-broker-uid")?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --gpu-broker-uid value `{raw}`: {e}"))?;
                gpu_broker_uid = Some(parsed);
            }
            "--gpu-broker-gid" => {
                let raw = next_val("--gpu-broker-gid")?;
                let parsed = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --gpu-broker-gid value `{raw}`: {e}"))?;
                gpu_broker_gid = Some(parsed);
            }
            "--nvidia-driver-layer" => {
                nvidia_driver_layer = Some(PathBuf::from(next_val("--nvidia-driver-layer")?));
            }
            "--region-id" => {
                let raw = next_val("--region-id")?;
                region_id = raw
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --region-id value `{raw}`: {e}"))?;
            }
            "--az-id" => {
                let raw = next_val("--az-id")?;
                az_id = raw
                    .parse::<u16>()
                    .map_err(|e| format!("invalid --az-id value `{raw}`: {e}"))?;
            }
            "--vpc-id" => {
                let raw = next_val("--vpc-id")?;
                vpc_id = raw
                    .parse::<u32>()
                    .map_err(|e| format!("invalid --vpc-id value `{raw}`: {e}"))?;
            }
            "--imds-endpoint" => {
                let raw = next_val("--imds-endpoint")?;
                // Validate eagerly at CLI parse time so invalid URLs fail fast.
                crate::imds::ImdsEndpoint::parse(&raw)?;
                imds_endpoint = Some(raw);
            }
            "--imds-poll-interval-ms" => {
                let raw = next_val("--imds-poll-interval-ms")?;
                imds_poll_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --imds-poll-interval-ms value `{raw}`: {e}"))?;
            }
            "--warden-pool-size" => {
                let raw = next_val("--warden-pool-size")?;
                warden_pool_size = raw
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --warden-pool-size value `{raw}`: {e}"))?;
            }
            "--exposure-reserve-ms" => {
                let raw = next_val("--exposure-reserve-ms")?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --exposure-reserve-ms value `{raw}`: {e}"))?;
                exposure_reserve_ms = Some(parsed);
            }
            "--initial-drain-rate-bps" => {
                let raw = next_val("--initial-drain-rate-bps")?;
                let parsed = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --initial-drain-rate-bps value `{raw}`: {e}"))?;
                initial_drain_rate_bps = Some(parsed);
            }
            "--pass-interval-ms" => {
                let raw = next_val("--pass-interval-ms")?;
                pass_interval_ms = raw
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --pass-interval-ms value `{raw}`: {e}"))?;
            }
            "--tls-cert" => {
                let raw = next_val("--tls-cert")?;
                if raw.is_empty() {
                    return Err("--tls-cert must not be empty".into());
                }
                tls_cert = Some(PathBuf::from(raw));
            }
            "--tls-key" => {
                let raw = next_val("--tls-key")?;
                if raw.is_empty() {
                    return Err("--tls-key must not be empty".into());
                }
                tls_key = Some(PathBuf::from(raw));
            }
            "--tls-trust-bundle" => {
                let raw = next_val("--tls-trust-bundle")?;
                if raw.is_empty() {
                    return Err("--tls-trust-bundle must not be empty".into());
                }
                tls_trust_bundle = Some(PathBuf::from(raw));
            }
            "--tls-trust-domain" => {
                let raw = next_val("--tls-trust-domain")?;
                if raw.is_empty() {
                    return Err("--tls-trust-domain must not be empty".into());
                }
                tls_trust_domain = Some(raw);
            }
            "--region" => {
                let raw = next_val("--region")?;
                if raw.is_empty() {
                    return Err("--region must not be empty".into());
                }
                region_override = Some(raw);
            }
            "--tls-region" => {
                let raw = next_val("--tls-region")?;
                if raw.is_empty() {
                    return Err("--tls-region must not be empty".into());
                }
                tls_region = Some(raw);
            }
            "--svid-renew-url" => {
                let raw = next_val("--svid-renew-url")?;
                if raw.trim().is_empty() {
                    return Err("--svid-renew-url must not be empty".into());
                }
                svid_renew_url = Some(raw);
            }
            "--upgrade-handover-socket" | "--upgrade-handover-sock" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("{flag} path must not be empty"));
                }
                upgrade_handover_sock = Some(PathBuf::from(raw));
            }
            "--drain-sock" | "--drain-socket" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("{flag} path must not be empty"));
                }
                drain_sock = Some(PathBuf::from(raw));
            }
            "--egress-proxy-admin-socket" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("{flag} path must not be empty"));
                }
                egress_proxy_admin_socket = Some(PathBuf::from(raw));
            }
            "--egress-proxy-gateway-addr" => {
                let raw = next_val(flag)?;
                let addr = parse_validated_net_addr(
                    flag,
                    &raw,
                    "need a unicast gateway IP and nonzero port",
                )?;
                egress_proxy_gateway_addr = Some(addr);
            }
            "--secrets-seal-key-file" => {
                let raw = next_val(flag)?;
                if raw.is_empty() {
                    return Err(format!("{flag} path must not be empty"));
                }
                secrets_seal_key_file = Some(PathBuf::from(raw));
            }
            other => return Err(format!("unknown option `{other}` (run with --help)")),
        }
        i += 1;
    }

    let control_plane = control_plane
        .ok_or_else(|| "missing required option --control-plane <host:port>".to_owned())?;
    let listen = listen.ok_or_else(|| "missing required option --listen <host:port>".to_owned())?;
    let blob_dir = blob_dir.ok_or_else(|| "missing required option --blob-dir <dir>".to_owned())?;
    let journal_dir =
        journal_dir.ok_or_else(|| "missing required option --journal-dir <dir>".to_owned())?;
    if !net && (net_tunnel_bind_set || net_config != NetConfig::default()) {
        return Err(
            "--net-tenant, --net-egress-block, --net-tunnel-bind, --net-edge, --net-api, --net-api-key-file, and --egress-uplink* need --net"
                .into(),
        );
    }
    if net_config.api_key_file.is_some() && net_config.api_addr.is_none() {
        return Err("--net-api-key-file needs --net-api".into());
    }
    if net_config.egress_uplink != EgressUplinkMode::Host
        && (!net_config.egress_uplink_allow.is_empty() || !net_config.egress_uplink_deny.is_empty())
    {
        return Err(
            "--egress-uplink-allow and --egress-uplink-deny need --egress-uplink host".into(),
        );
    }

    if data_socket.is_some() && data_worker_socket.is_some() {
        return Err("`--data-socket` and `--data-worker-socket` are mutually exclusive".into());
    }
    if vivid_monitor_bin.is_none() {
        for (present, flag) in [
            (vivid_cache_dir.is_some(), "--vivid-cache-dir"),
            (vivid_initrd.is_some(), "--vivid-initrd"),
            (vivid_upper_mib.is_some(), "--vivid-upper-mib"),
            (!vivid_monitor_args.is_empty(), "--vivid-monitor-arg"),
        ] {
            if present {
                return Err(format!("{flag} needs --vivid-monitor-bin"));
            }
        }
    }
    let vivid = vivid_monitor_bin.map(|monitor_bin| VividConfig {
        monitor_bin,
        monitor_args: vivid_monitor_args,
        cache_dir: vivid_cache_dir,
        initrd: vivid_initrd,
        upper_mib: vivid_upper_mib.unwrap_or(1024),
    });
    if data_namespace_prefix.is_some() && data_socket.is_none() && data_worker_socket.is_none() {
        return Err(
            "`--data-namespace-prefix` requires `--data-socket <path>` or `--data-worker-socket <path>`"
                .into(),
        );
    }

    if gpu_scrub_timeout_ms.is_some() && gpu_scrub_command.is_none() {
        return Err("--gpu-scrub-timeout-ms requires --gpu-scrub-command".into());
    }
    if egress_proxy_gateway_addr.is_some() && egress_proxy_admin_socket.is_none() {
        return Err("--egress-proxy-gateway-addr requires --egress-proxy-admin-socket".into());
    }

    if toml_has_svid_paths && tls_trust_domain.is_none() {
        tls_trust_domain = toml_cfg.as_ref().map(|t| t.effective_trust_domain());
    }
    let any_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || svid_renew_url.is_some();
    let tls = if any_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            "partial TLS configuration: missing --tls-cert (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let key_path = tls_key.ok_or_else(|| {
            "partial TLS configuration: missing --tls-key (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-bundle (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-domain (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        let region = tls_region.or(region_override).ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region/--region are required)".to_owned()
        })?;
        Some(WorkerTlsConfig {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            renew_url: svid_renew_url,
        })
    } else {
        None
    };

    let config = WorkerConfig {
        gpu_scrub_command,
        gpu_scrub_timeout_ms: gpu_scrub_timeout_ms.unwrap_or(60_000),
        control_plane,
        listen,
        blob_dir,
        journal_dir,
        warden_bin,
        identity,
        reclaimable,
        reclaim_notice_ms,
        addr_file,
        region_id,
        az_id,
        vpc_id,
        imds_endpoint,
        imds_poll_interval_ms,
        warden_pool_size,
        exposure_reserve_ms,
        initial_drain_rate_bps,
        pass_interval_ms,
        inherit_warden_stdout,
        peer_key_file,
        cgroup_root,
        pager_admin_sock,
        pager_sock,
        data_socket,
        data_worker_socket,
        data_namespace_prefix,
        gpu_broker_cgroup_parent,
        gpu_broker_uid,
        gpu_broker_gid,
        nvidia_driver_layer,
        net: net.then_some(net_config),
        vivid,
        tls,
        upgrade_handover_sock,
        drain_sock,
        egress_proxy_admin_socket,
        egress_proxy_gateway_addr,
        secrets_seal_key_file,
        drain_control: None,
        spec_validator: None,
        snapshot_committed_hook: None,
        job_lifecycle_hooks: Vec::new(),
        gpu_broker_manager: None,
        gpu_scrub_adapter: None,
        bucket_credential_resolver: None,
    };
    config.validate_gpu_broker()?;
    Ok(config)
}

fn extract_config_path(args: &[String]) -> Result<Option<PathBuf>, String> {
    let mut found: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--config" {
            i += 1;
            let raw = args
                .get(i)
                .ok_or_else(|| "--config requires a value".to_owned())?;
            if raw.is_empty() {
                return Err("--config path must not be empty".into());
            }
            found = Some(PathBuf::from(raw));
        } else if let Some(raw) = arg.strip_prefix("--config=") {
            if raw.is_empty() {
                return Err("--config path must not be empty".into());
            }
            found = Some(PathBuf::from(raw));
        }
        i += 1;
    }
    Ok(found)
}

fn parse_validated_net_addr(
    flag: &str,
    raw: &str,
    unicast_hint: &str,
) -> Result<SocketAddr, String> {
    let addr: SocketAddr = raw
        .parse()
        .map_err(|e| format!("invalid {flag} value `{raw}` (want <ip:port>): {e}"))?;
    let ip = addr.ip().to_canonical();
    if ip.is_unspecified() || addr.port() == 0 {
        return Err(format!(
            "invalid {flag} value `{raw}` (need a specified IP and nonzero port)"
        ));
    }
    if ip.is_multicast() || ip == IpAddr::V4(Ipv4Addr::BROADCAST) {
        return Err(format!("invalid {flag} value `{raw}` ({unicast_hint})"));
    }
    if let SocketAddr::V6(v6) = addr {
        match (v6.ip().is_unicast_link_local(), v6.scope_id()) {
            (true, 0) => {
                return Err(format!(
                    "invalid {flag} value `{raw}` (a link-local address needs its numeric zone, [fe80::x%N]:port)"
                ));
            }
            (false, 1..) => {
                return Err(format!(
                    "invalid {flag} value `{raw}` (a zone is only valid on a link-local address)"
                ));
            }
            _ => {}
        }
    }
    Ok(addr)
}

fn parse_egress_block(raw: &str) -> Option<(std::net::Ipv4Addr, u16, u16)> {
    let mut parts = raw.split(':');
    let block = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    (parts.next().is_none() && block.2 > 0).then_some(block)
}
