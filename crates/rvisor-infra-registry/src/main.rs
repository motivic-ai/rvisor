#![forbid(unsafe_code)]

//! Runnable HTTP/1.1 daemon for `rvisor-infra-registry`.

use std::collections::BTreeMap;
use std::env;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustls_pki_types::ServerName;
use rvisor_blob::{
    BlobStore, FamilyArenaStore, LocalDirStore, ReplicatedRegionStore, ReplicationConfig,
    ReplicationTopology,
};
use rvisor_infra_registry::{
    CompositeLiveRootSource, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME,
    DEFAULT_LOG_TLS_SERVER_NAME, DEFAULT_REGISTRY_CLIENT_ROLES, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    DEFAULT_VOLUME_TLS_SERVER_NAME, DataServiceLiveRootSource, FamilyCollector, FamilyRegistry,
    GarbageCollector, GcConfig, InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource,
    LogClientLiveRootSource, ManifestRegistry, RegionReplicationController, RegistryHttpServer,
    SweepGate, SystemClock, VolumeRootSource, VolumeServiceRootSource, build_data_client_tls,
    build_log_client_tls, build_registry_server_tls, build_volume_client_tls,
    load_svid_from_pem_files, parse_client_roles, parse_server_name, parse_volume_shard_endpoints,
};
use rvisor_infra_svid::SvidRoleKind;
use rvisor_protocol::BINARY_VERSION_TAG;

struct TlsCliArgs {
    cert: PathBuf,
    key: PathBuf,
    trust_bundle: PathBuf,
    trust_domain: String,
    region: String,
    client_roles: Vec<SvidRoleKind>,
    log_shard: Option<String>,
    log_server_name: String,
    volume_cluster: Option<String>,
    volume_server_name: ServerName<'static>,
    data_shard: String,
    data_server_name: ServerName<'static>,
    reload_interval_ms: u64,
}

struct CliArgs {
    listen: String,
    blob_dir: PathBuf,
    family_arena_dir: Option<PathBuf>,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    log_addrs: Vec<String>,
    data_addrs: Vec<String>,
    max_data_roots: usize,
    volume_addrs: Vec<String>,
    max_volume_roots: usize,
    gc_config: GcConfig,
    region: Option<String>,
    replication_topology: ReplicationTopology,
    peer_blob_dirs: BTreeMap<String, PathBuf>,
    tls: Option<TlsCliArgs>,
}

const DEFAULT_FAMILY_DEAD_SHARE_THRESHOLD: f64 = 0.20;

fn main() {
    let args = match parse_args(env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("rvisor-infra-registry: {msg}");
            print_usage();
            std::process::exit(2);
        }
    };

    if let Err(err) = run(args) {
        eprintln!("rvisor-infra-registry error: {err}");
        std::process::exit(1);
    }
}

fn run(args: CliArgs) -> Result<(), String> {
    args.gc_config.validate().map_err(|e| e.to_string())?;

    let clock = Arc::new(SystemClock);
    let store = Arc::new(LocalDirStore::open(&args.blob_dir).map_err(|e| e.to_string())?);
    let arena_dir = args
        .family_arena_dir
        .clone()
        .unwrap_or_else(|| args.blob_dir.clone());
    let arena = Arc::new(FamilyArenaStore::open(&arena_dir).map_err(|e| e.to_string())?);
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&args.state_dir, clock.clone())
            .map_err(|e| e.to_string())?,
    );
    let families = Arc::new(
        FamilyRegistry::open_or_create(&args.state_dir, clock.clone())
            .map_err(|e| e.to_string())?
            .with_root_stores(Arc::clone(&store) as Arc<dyn BlobStore>, Arc::clone(&arena)),
    );
    #[cfg(unix)]
    let mut _svid_sighup_reloader = None;
    let (server_tls, log_tls, volume_tls, data_tls, _svid_reloader) = if let Some(tls) = &args.tls {
        let mat =
            load_svid_from_pem_files(&tls.cert, &tls.key, &tls.trust_bundle, &tls.trust_domain)
                .map_err(|e| e.to_string())?;
        let reloader = if tls.reload_interval_ms > 0 {
            Some(
                mat.spawn_pem_reloader(
                    tls.cert.clone(),
                    tls.key.clone(),
                    tls.trust_bundle.clone(),
                    Duration::from_millis(tls.reload_interval_ms),
                )
                .map_err(|e| e.to_string())?,
            )
        } else {
            None
        };
        #[cfg(unix)]
        {
            _svid_sighup_reloader = Some(
                mat.spawn_sighup_reloader(
                    tls.cert.clone(),
                    tls.key.clone(),
                    tls.trust_bundle.clone(),
                )
                .map_err(|e| e.to_string())?,
            );
        }
        let srv_tls = build_registry_server_tls(
            Arc::clone(&mat.resolver),
            mat.trust_bundle.clone(),
            tls.trust_domain.clone(),
            Some(tls.region.clone()),
            &tls.client_roles,
        )
        .map_err(|e| e.to_string())?;
        let lg_tls = if !args.log_addrs.is_empty() {
            let connector = build_log_client_tls(
                &mat,
                tls.trust_domain.clone(),
                tls.region.clone(),
                tls.log_shard.clone(),
            )
            .map_err(|e| e.to_string())?;
            Some((tls.log_server_name.clone(), connector))
        } else {
            None
        };
        let vol_tls = if !args.volume_addrs.is_empty() {
            let cfg = build_volume_client_tls(
                Arc::clone(&mat.resolver),
                mat.trust_bundle.clone(),
                tls.trust_domain.clone(),
                tls.region.clone(),
                tls.volume_cluster.clone(),
            )
            .map_err(|e| e.to_string())?;
            Some((tls.volume_server_name.clone(), cfg))
        } else {
            None
        };
        let dat_tls = if !args.data_addrs.is_empty() {
            let cfg = build_data_client_tls(
                Arc::clone(&mat.resolver),
                mat.trust_bundle.clone(),
                tls.trust_domain.clone(),
                tls.region.clone(),
                tls.data_shard.clone(),
            )
            .map_err(|e| e.to_string())?;
            Some((tls.data_server_name.clone(), cfg))
        } else {
            None
        };
        (Some(srv_tls), lg_tls, vol_tls, dat_tls, reloader)
    } else {
        (None, None, None, None, None)
    };

    let mut sources: Vec<Arc<dyn LiveRootSource>> = Vec::new();
    if !args.log_addrs.is_empty() {
        let mut log_src =
            LogClientLiveRootSource::new(args.log_addrs, LogClientLiveRootSource::DEFAULT_TIMEOUT);
        if let Some((sni, connector)) = log_tls {
            log_src = log_src.with_mtls(sni, connector);
        }
        sources.push(Arc::new(log_src));
    }
    if !args.data_addrs.is_empty() {
        let mut data_src = DataServiceLiveRootSource::with_max_total(
            args.data_addrs,
            DataServiceLiveRootSource::DEFAULT_TIMEOUT,
            args.max_data_roots,
        );
        if let Some((sni, cfg)) = data_tls {
            data_src = data_src.with_tls_config(sni, cfg);
        }
        sources.push(Arc::new(data_src));
    }
    let live_roots: Arc<dyn LiveRootSource> = match sources.len() {
        0 => Arc::new(InMemoryLiveRootSource::new()),
        1 => sources.pop().expect("len == 1"),
        _ => Arc::new(CompositeLiveRootSource::new(sources)),
    };

    let volume_roots: Arc<dyn VolumeRootSource> = if args.volume_addrs.is_empty() {
        Arc::new(InMemoryVolumeRootSource::new())
    } else {
        let mut src = VolumeServiceRootSource::with_max_total(
            args.volume_addrs,
            VolumeServiceRootSource::DEFAULT_TIMEOUT,
            args.max_volume_roots,
        );
        if let Some((sni, cfg)) = volume_tls {
            src = src.with_tls_config(sni, cfg);
        }
        Arc::new(src)
    };

    let sweep_gate = args.region.as_ref().map(|_| Arc::new(SweepGate::new()));

    let mut gc_builder = GarbageCollector::new(
        args.gc_config.clone(),
        Arc::clone(&registry),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::clone(&live_roots),
        Arc::clone(&volume_roots),
        clock.clone(),
    )
    .map_err(|e| e.to_string())?
    .with_family_registry(Arc::clone(&families), Arc::clone(&arena));
    if let Some(gate) = &sweep_gate {
        gc_builder = gc_builder.with_sweep_gate(Arc::clone(gate));
    }
    let gc = Arc::new(gc_builder);

    let mut family_collector_builder = FamilyCollector::new(
        Arc::clone(&families),
        Arc::clone(&arena),
        clock,
        args.gc_config.grace_period_g_ms,
        DEFAULT_FAMILY_DEAD_SHARE_THRESHOLD,
    )
    .map_err(|e| e.to_string())?
    .with_live_roots(Arc::clone(&live_roots))
    .with_volume_roots(Arc::clone(&volume_roots))
    .with_shared_store(Arc::clone(&store) as Arc<dyn BlobStore>);
    if let Some(gate) = &sweep_gate {
        family_collector_builder = family_collector_builder.with_sweep_gate(Arc::clone(gate));
    }
    let family_collector = Arc::new(family_collector_builder);

    let replication_controller = if let Some(local_region) = args.region {
        let mut peer_stores: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
        for (peer_region, peer_dir) in args.peer_blob_dirs {
            let peer_store =
                LocalDirStore::open(&peer_dir).map_err(|e| format!("peer '{peer_region}': {e}"))?;
            peer_stores.insert(peer_region, Arc::new(peer_store) as Arc<dyn BlobStore>);
        }
        let replicated_store = Arc::new(
            ReplicatedRegionStore::new(
                local_region,
                Arc::clone(&store) as Arc<dyn BlobStore>,
                args.replication_topology,
                peer_stores,
                ReplicationConfig::default(),
            )
            .map_err(|e| e.to_string())?,
        );
        let gate = sweep_gate.expect("sweep_gate initialized when --region is set");
        Some(Arc::new(
            RegionReplicationController::new(
                replicated_store,
                Arc::clone(&registry),
                live_roots,
                volume_roots,
                gate,
            )
            .with_family_registry(Arc::clone(&families), arena),
        ))
    } else {
        None
    };

    let mut server = RegistryHttpServer::bind(&args.listen, registry, gc)
        .map_err(|e| e.to_string())?
        .with_families(families, family_collector);
    if let Some(controller) = replication_controller {
        server = server.with_replication(controller);
    }
    if let Some(tls_cfg) = server_tls {
        server = server.with_tls_config(tls_cfg);
    }
    let bound = server.local_addr().map_err(|e| e.to_string())?;

    if let Some(addr_file) = &args.addr_file {
        server
            .write_addr_file(addr_file)
            .map_err(|e| e.to_string())?;
    }

    println!("listening={bound}");
    let _ = std::io::stdout().flush();
    eprintln!("rvisor-infra-registry listening on {bound}");
    server.serve_forever().map_err(|e| e.to_string())
}

fn parse_args(mut iter: impl Iterator<Item = String>) -> Result<CliArgs, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut family_arena_dir: Option<PathBuf> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut log_addrs: Vec<String> = Vec::new();
    let mut data_addrs: Vec<String> = Vec::new();
    let mut max_data_roots: usize = DataServiceLiveRootSource::DEFAULT_MAX_TOTAL;
    let mut volume_addrs: Vec<String> = Vec::new();
    let mut max_volume_roots: usize = VolumeServiceRootSource::DEFAULT_MAX_TOTAL;
    let mut max_volume_roots_set = false;
    let mut gc_config = GcConfig::default();
    let mut region: Option<String> = None;
    let mut replication_topology = ReplicationTopology::new();
    let mut saw_replication_group = false;
    let mut peer_blob_dirs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_client_roles: Option<Vec<SvidRoleKind>> = None;
    let mut tls_log_shard: Option<String> = None;
    let mut tls_log_server_name: Option<String> = None;
    let mut tls_volume_cluster: Option<String> = None;
    let mut tls_volume_server_name: Option<ServerName<'static>> = None;
    let mut tls_data_shard: Option<String> = None;
    let mut tls_data_server_name: Option<ServerName<'static>> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--listen" => listen = Some(next_value(&mut iter, "--listen")?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_value(&mut iter, "--blob-dir")?)),
            "--family-arena-dir" => {
                family_arena_dir = Some(PathBuf::from(next_value(&mut iter, "--family-arena-dir")?))
            }
            "--state-dir" => state_dir = Some(PathBuf::from(next_value(&mut iter, "--state-dir")?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_value(&mut iter, "--addr-file")?)),
            "--log-addr" => log_addrs.push(next_value(&mut iter, "--log-addr")?),
            "--data-addr" => data_addrs.push(next_value(&mut iter, "--data-addr")?),
            "--max-data-roots" => {
                let raw = next_value(&mut iter, "--max-data-roots")?;
                max_data_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-data-roots: {raw}"))?;
                if max_data_roots == 0 {
                    return Err("--max-data-roots must be >= 1".to_owned());
                }
            }
            "--volume-addr" => {
                let addr = next_value(&mut iter, "--volume-addr")?;
                parse_volume_shard_endpoints(&addr)
                    .map_err(|e| format!("invalid --volume-addr: {e}"))?;
                volume_addrs.push(addr);
            }
            "--max-volume-roots" => {
                let raw = next_value(&mut iter, "--max-volume-roots")?;
                max_volume_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-volume-roots: {raw}"))?;
                if max_volume_roots == 0 {
                    return Err("--max-volume-roots must be >= 1".to_owned());
                }
                max_volume_roots_set = true;
            }
            "--freshness-ms" => {
                gc_config.freshness_window_f_ms = parse_u64(&mut iter, "--freshness-ms")?;
            }
            "--max-commit-ms" => {
                gc_config.max_commit_time_ms = parse_u64(&mut iter, "--max-commit-ms")?;
            }
            "--clock-slack-ms" => {
                gc_config.clock_slack_ms = parse_u64(&mut iter, "--clock-slack-ms")?;
            }
            "--grace-ms" => {
                gc_config.grace_period_g_ms = parse_u64(&mut iter, "--grace-ms")?;
            }
            "--abort-on-missing-index" => {
                let raw = next_value(&mut iter, "--abort-on-missing-index")?;
                gc_config.abort_on_missing_index = raw
                    .parse::<bool>()
                    .map_err(|_| format!("invalid boolean for --abort-on-missing-index: {raw}"))?;
            }
            "--region" => {
                let raw = next_value(&mut iter, "--region")?;
                if raw.is_empty() {
                    return Err("--region must not be empty".to_owned());
                }
                region = Some(raw);
            }
            "--replication-group" => {
                let raw = next_value(&mut iter, "--replication-group")?;
                let Some((group, members_raw)) = raw.split_once('=') else {
                    return Err(format!(
                        "invalid --replication-group value '{raw}': expected <group>=<r1,r2,...>"
                    ));
                };
                let members: Vec<&str> = members_raw.split(',').collect();
                replication_topology
                    .add_group(group, members)
                    .map_err(|e| format!("invalid --replication-group '{raw}': {e}"))?;
                saw_replication_group = true;
            }
            "--peer-blob-dir" => {
                let raw = next_value(&mut iter, "--peer-blob-dir")?;
                let Some((peer_region, dir_raw)) = raw.split_once('=') else {
                    return Err(format!(
                        "invalid --peer-blob-dir value '{raw}': expected <region>=<dir>"
                    ));
                };
                if peer_region.is_empty() {
                    return Err(format!(
                        "invalid --peer-blob-dir value '{raw}': peer region must not be empty"
                    ));
                }
                if dir_raw.is_empty() {
                    return Err(format!(
                        "invalid --peer-blob-dir value '{raw}': peer directory must not be empty"
                    ));
                }
                if peer_blob_dirs
                    .insert(peer_region.to_owned(), PathBuf::from(dir_raw))
                    .is_some()
                {
                    return Err(format!(
                        "duplicate --peer-blob-dir for region '{peer_region}'"
                    ));
                }
            }
            "--tls-cert" => {
                let raw = next_value(&mut iter, "--tls-cert")?;
                if raw.is_empty() {
                    return Err("--tls-cert must not be empty".to_owned());
                }
                tls_cert = Some(PathBuf::from(raw));
            }
            "--tls-key" => {
                let raw = next_value(&mut iter, "--tls-key")?;
                if raw.is_empty() {
                    return Err("--tls-key must not be empty".to_owned());
                }
                tls_key = Some(PathBuf::from(raw));
            }
            "--tls-trust-bundle" => {
                let raw = next_value(&mut iter, "--tls-trust-bundle")?;
                if raw.is_empty() {
                    return Err("--tls-trust-bundle must not be empty".to_owned());
                }
                tls_trust_bundle = Some(PathBuf::from(raw));
            }
            "--tls-trust-domain" => {
                let raw = next_value(&mut iter, "--tls-trust-domain")?;
                if raw.is_empty() {
                    return Err("--tls-trust-domain must not be empty".to_owned());
                }
                tls_trust_domain = Some(raw);
            }
            "--tls-region" => {
                let raw = next_value(&mut iter, "--tls-region")?;
                if raw.is_empty() {
                    return Err("--tls-region must not be empty".to_owned());
                }
                tls_region = Some(raw);
            }
            "--tls-client-roles" => {
                let raw = next_value(&mut iter, "--tls-client-roles")?;
                tls_client_roles = Some(
                    parse_client_roles(&raw)
                        .map_err(|e| format!("invalid --tls-client-roles: {e}"))?,
                );
            }
            "--tls-log-shard" => {
                let raw = next_value(&mut iter, "--tls-log-shard")?;
                if raw.is_empty() {
                    return Err("--tls-log-shard must not be empty".to_owned());
                }
                tls_log_shard = Some(raw);
            }
            "--tls-log-server-name" => {
                let raw = next_value(&mut iter, "--tls-log-server-name")?;
                let _ = parse_server_name(&raw)
                    .map_err(|e| format!("invalid --tls-log-server-name: {e}"))?;
                tls_log_server_name = Some(raw);
            }
            "--tls-volume-cluster" => {
                let raw = next_value(&mut iter, "--tls-volume-cluster")?;
                if raw.is_empty() {
                    return Err("--tls-volume-cluster must not be empty".to_owned());
                }
                tls_volume_cluster = Some(raw);
            }
            "--tls-volume-server-name" => {
                let raw = next_value(&mut iter, "--tls-volume-server-name")?;
                tls_volume_server_name = Some(
                    parse_server_name(&raw)
                        .map_err(|e| format!("invalid --tls-volume-server-name: {e}"))?,
                );
            }
            "--tls-data-shard" => {
                let raw = next_value(&mut iter, "--tls-data-shard")?;
                if raw.is_empty() {
                    return Err("--tls-data-shard must not be empty".to_owned());
                }
                tls_data_shard = Some(raw);
            }
            "--tls-data-server-name" => {
                let raw = next_value(&mut iter, "--tls-data-server-name")?;
                tls_data_server_name = Some(
                    parse_server_name(&raw)
                        .map_err(|e| format!("invalid --tls-data-server-name: {e}"))?,
                );
            }
            "--tls-reload-interval-ms" => {
                tls_reload_interval_ms = Some(parse_u64(&mut iter, "--tls-reload-interval-ms")?);
            }
            "-V" | "--version" => {
                println!("rvisor-infra-registry {BINARY_VERSION_TAG}");
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let listen = listen.unwrap_or_else(|| "127.0.0.1:0".into());
    let blob_dir = blob_dir.ok_or_else(|| "missing required --blob-dir <dir>".to_owned())?;
    let state_dir = state_dir.ok_or_else(|| "missing required --state-dir <dir>".to_owned())?;
    if max_volume_roots_set && volume_addrs.is_empty() {
        return Err("--max-volume-roots requires at least one --volume-addr".to_owned());
    }

    let any_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_client_roles.is_some()
        || tls_log_shard.is_some()
        || tls_log_server_name.is_some()
        || tls_volume_cluster.is_some()
        || tls_volume_server_name.is_some()
        || tls_data_shard.is_some()
        || tls_data_server_name.is_some()
        || tls_reload_interval_ms.is_some();

    let tls = if any_tls {
        let cert = tls_cert
            .ok_or_else(|| "mTLS flags are all-or-nothing: missing --tls-cert <path>".to_owned())?;
        let key = tls_key
            .ok_or_else(|| "mTLS flags are all-or-nothing: missing --tls-key <path>".to_owned())?;
        let trust_bundle = tls_trust_bundle.ok_or_else(|| {
            "mTLS flags are all-or-nothing: missing --tls-trust-bundle <path>".to_owned()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "mTLS flags are all-or-nothing: missing --tls-trust-domain <domain>".to_owned()
        })?;
        let tls_reg = tls_region.ok_or_else(|| {
            "mTLS flags are all-or-nothing: missing --tls-region <region>".to_owned()
        })?;
        if (tls_log_shard.is_some() || tls_log_server_name.is_some()) && log_addrs.is_empty() {
            return Err(
                "--tls-log-shard / --tls-log-server-name requires at least one --log-addr"
                    .to_owned(),
            );
        }
        if (tls_volume_cluster.is_some() || tls_volume_server_name.is_some())
            && volume_addrs.is_empty()
        {
            return Err(
                "--tls-volume-cluster / --tls-volume-server-name requires at least one --volume-addr"
                    .to_owned(),
            );
        }
        if (tls_data_shard.is_some() || tls_data_server_name.is_some()) && data_addrs.is_empty() {
            return Err(
                "--tls-data-shard / --tls-data-server-name requires at least one --data-addr"
                    .to_owned(),
            );
        }
        for ep in &log_addrs {
            if ep.starts_with("unix://") || ep.starts_with("unix:") {
                return Err(format!(
                    "--tls-* mTLS is supported for TCP --log-addr endpoints only; unix endpoint {ep:?} is not supported"
                ));
            }
        }
        for shard in &volume_addrs {
            for ep in parse_volume_shard_endpoints(shard).map_err(|e| e.to_string())? {
                if ep.starts_with("unix://") || ep.starts_with("unix:") {
                    return Err(format!(
                        "--tls-* mTLS is supported for TCP --volume-addr endpoints only; unix endpoint {ep:?} is not supported"
                    ));
                }
            }
        }
        for ep in &data_addrs {
            if ep.starts_with("unix://") || ep.starts_with("unix:") {
                return Err(format!(
                    "--tls-* mTLS is supported for TCP --data-addr endpoints only; unix endpoint {ep:?} is not supported"
                ));
            }
        }
        let client_roles =
            tls_client_roles.unwrap_or_else(|| DEFAULT_REGISTRY_CLIENT_ROLES.to_vec());
        let log_server_name =
            tls_log_server_name.unwrap_or_else(|| DEFAULT_LOG_TLS_SERVER_NAME.to_owned());
        let volume_server_name = match tls_volume_server_name {
            Some(sni) => sni,
            None => parse_server_name(DEFAULT_VOLUME_TLS_SERVER_NAME).map_err(|e| e.to_string())?,
        };
        let data_shard = tls_data_shard.unwrap_or_else(|| DEFAULT_DATA_SVID_SHARD.to_owned());
        let data_server_name = match tls_data_server_name {
            Some(sni) => sni,
            None => parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).map_err(|e| e.to_string())?,
        };
        Some(TlsCliArgs {
            cert,
            key,
            trust_bundle,
            trust_domain,
            region: tls_reg,
            client_roles,
            log_shard: tls_log_shard,
            log_server_name,
            volume_cluster: tls_volume_cluster,
            volume_server_name,
            data_shard,
            data_server_name,
            reload_interval_ms: tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        })
    } else {
        None
    };

    if region.is_none() && (saw_replication_group || !peer_blob_dirs.is_empty()) {
        return Err(
            "--region <name> is required when --replication-group or --peer-blob-dir is specified"
                .to_owned(),
        );
    }

    if let Some(ref local_region) = region {
        if peer_blob_dirs.contains_key(local_region) {
            return Err(format!(
                "--peer-blob-dir must not specify local region '{local_region}'"
            ));
        }
        for peer in replication_topology.peers_of(local_region) {
            if !peer_blob_dirs.contains_key(&peer) {
                return Err(format!(
                    "same-group peer '{peer}' for region '{local_region}' requires --peer-blob-dir {peer}=<dir>"
                ));
            }
        }
    }

    Ok(CliArgs {
        listen,
        blob_dir,
        family_arena_dir,
        state_dir,
        addr_file,
        log_addrs,
        data_addrs,
        max_data_roots,
        volume_addrs,
        max_volume_roots,
        gc_config,
        region,
        replication_topology,
        peer_blob_dirs,
        tls,
    })
}

fn next_value(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_u64(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<u64, String> {
    let raw = next_value(iter, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid u64 for {flag}: {raw}"))
}

fn print_usage() {
    eprintln!(
        "Usage: rvisor-infra-registry --listen <host:port> --blob-dir <dir> --state-dir <dir> [options]\n\n\
         Options:\n\
         \x20 --listen <host:port>                 Address to bind (default: 127.0.0.1:0)\n\
         \x20 --blob-dir <dir>                     Local blob store directory\n\
         \x20 --family-arena-dir <dir>             Optional family arena root (default: --blob-dir)\n\
         \x20 --state-dir <dir>                    Durable registry state directory\n\
         \x20 --addr-file <path>                   Atomically write bound host:port after bind\n\
         \x20 --log-addr <host:port>               Query live job roots from rvisor-infra-log (repeatable)\n\
         \x20 --data-addr <host:port>              Query spilled blob roots from rvisor-infra-data (repeatable)\n\
         \x20 --max-data-roots <usize>             Per-member spilled root cap (default: {})\n\
         \x20 --volume-addr <addr[,addr...]>       Query live volume GC roots from rvisor-infra-volume (<host:port|unix:///path>, comma-separated for a Raft shard, repeatable per shard)\n\
         \x20 --max-volume-roots <usize>           Aggregate volume GC root cap across all --volume-addr shards (default: {})\n\
         \x20 --freshness-ms <u64>                 GC freshness window F in ms (default: 900000)\n\
         \x20 --max-commit-ms <u64>                GC max commit time in ms (default: 300000)\n\
         \x20 --clock-slack-ms <u64>               GC clock slack in ms (default: 60000)\n\
         \x20 --grace-ms <u64>                     GC grace period G in ms (default: 1800000)\n\
         \x20 --abort-on-missing-index <bool>      Abort sweep on missing index blob (default: true)\n\
         \x20 --region <name>                      Local region name; enables multi-region replication & evacuation routes\n\
         \x20 --replication-group <g>=<r1,r2,...>  Named replication group with comma-separated regions (repeatable, requires --region)\n\
         \x20 --peer-blob-dir <region>=<dir>       Peer region local blob store directory (repeatable, requires --region)\n\
         \x20 --tls-cert <path>                    PEM X.509-SVID certificate chain (enables mTLS 1.3; all-or-nothing with --tls-*)\n\
         \x20 --tls-key <path>                     PEM PKCS#8 Ed25519 private key matching --tls-cert\n\
         \x20 --tls-trust-bundle <path>            PEM trust-domain root CA bundle\n\
         \x20 --tls-trust-domain <domain>          SPIFFE trust domain for peer SVID verification\n\
         \x20 --tls-region <region>                Region enforced on peer SVID identities\n\
         \x20 --tls-client-roles <r1,r2,...>       Allowed inbound HTTP client SVID roles (default: worker,api,scheduler,autoscaler)\n\
         \x20 --tls-log-shard <name>               Exact SvidRole::Log shard enforced on outbound --log-addr mTLS connections\n\
         \x20 --tls-log-server-name <name>         TLS SNI server name for outbound --log-addr mTLS connections (default: {DEFAULT_LOG_TLS_SERVER_NAME})\n\
         \x20 --tls-volume-cluster <name>          Exact SvidRole::Log shard enforced on outbound --volume-addr mTLS connections\n\
         \x20 --tls-volume-server-name <name>      TLS SNI server name for outbound --volume-addr mTLS connections (default: {DEFAULT_VOLUME_TLS_SERVER_NAME})\n\
         \x20 --tls-data-shard <name>              Exact SvidRole::Log shard enforced on outbound --data-addr mTLS connections (default: {DEFAULT_DATA_SVID_SHARD})\n\
         \x20 --tls-data-server-name <name>        TLS SNI server name for outbound --data-addr mTLS connections (default: {DEFAULT_DATA_TLS_SERVER_NAME})\n\
         \x20 --tls-reload-interval-ms <u64>       On-disk SVID PEM hot-reload poll interval in ms (default: {DEFAULT_SVID_RELOAD_INTERVAL_MS}, 0 disables; Unix SIGHUP always triggers immediate reload)\n\
         \x20 -V, --version                        Print monotonic binary version ({BINARY_VERSION_TAG}) and exit\n\
         \x20 -h, --help                           Print usage and exit",
        DataServiceLiveRootSource::DEFAULT_MAX_TOTAL,
        VolumeServiceRootSource::DEFAULT_MAX_TOTAL,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<CliArgs, String> {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn parse_minimal_args_keeps_replication_disabled() {
        let parsed = parse(&["--blob-dir", "/tmp/blobs", "--state-dir", "/tmp/state"]).unwrap();
        assert_eq!(parsed.listen, "127.0.0.1:0");
        assert_eq!(parsed.blob_dir, PathBuf::from("/tmp/blobs"));
        assert_eq!(parsed.state_dir, PathBuf::from("/tmp/state"));
        assert!(parsed.region.is_none());
        assert!(parsed.replication_topology.groups().is_empty());
        assert!(parsed.peer_blob_dirs.is_empty());
    }

    #[test]
    fn parse_region_ungrouped_succeeds() {
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "ap-south-1",
        ])
        .unwrap();
        assert_eq!(parsed.region.as_deref(), Some("ap-south-1"));
        assert!(parsed.replication_topology.groups().is_empty());
        assert!(parsed.peer_blob_dirs.is_empty());
    }

    #[test]
    fn parse_region_with_groups_and_peers() {
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/us-east-1",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--replication-group",
            "us=us-east-1,us-west-2",
            "--replication-group",
            "eu=eu-west-1,eu-central-1",
            "--peer-blob-dir",
            "us-west-2=/tmp/us-west-2",
            "--peer-blob-dir",
            "eu-west-1=/tmp/eu-west-1",
        ])
        .unwrap();
        assert_eq!(parsed.region.as_deref(), Some("us-east-1"));
        assert_eq!(
            parsed.replication_topology.peers_of("us-east-1"),
            vec!["us-west-2".to_owned()]
        );
        assert_eq!(
            parsed.replication_topology.group_of("eu-central-1"),
            Some("eu")
        );
        assert_eq!(
            parsed.peer_blob_dirs.get("us-west-2"),
            Some(&PathBuf::from("/tmp/us-west-2"))
        );
        assert_eq!(
            parsed.peer_blob_dirs.get("eu-west-1"),
            Some(&PathBuf::from("/tmp/eu-west-1"))
        );
    }

    #[test]
    fn parse_rejects_invalid_replication_flag_combinations() {
        // --peer-blob-dir without --region
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--peer-blob-dir",
            "us-west-2=/tmp/peer",
        ])
        .err()
        .expect("should reject --peer-blob-dir without --region");
        assert!(err.contains("--region"), "err={err}");

        // --replication-group without --region
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--replication-group",
            "us=us-east-1,us-west-2",
        ])
        .err()
        .expect("should reject --replication-group without --region");
        assert!(err.contains("--region"), "err={err}");

        // Empty --region
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "",
        ])
        .err()
        .expect("should reject empty --region");
        assert!(err.contains("--region"), "err={err}");

        // Duplicate --peer-blob-dir
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--peer-blob-dir",
            "us-west-2=/tmp/a",
            "--peer-blob-dir",
            "us-west-2=/tmp/b",
        ])
        .err()
        .expect("should reject duplicate peer");
        assert!(err.contains("duplicate"), "err={err}");

        // Self peer
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--peer-blob-dir",
            "us-east-1=/tmp/self",
        ])
        .err()
        .expect("should reject self peer");
        assert!(err.contains("local region"), "err={err}");

        // Malformed --peer-blob-dir (no '=', empty region, empty dir)
        for bad in ["us-west-2", "=dir", "us-west-2="] {
            let err = parse(&[
                "--blob-dir",
                "/tmp/blobs",
                "--state-dir",
                "/tmp/state",
                "--region",
                "us-east-1",
                "--peer-blob-dir",
                bad,
            ])
            .err()
            .unwrap_or_else(|| panic!("should reject malformed --peer-blob-dir '{bad}'"));
            assert!(err.contains("--peer-blob-dir"), "bad={bad} err={err}");
        }

        // Malformed --replication-group (no '=', empty group, empty region, duplicate region)
        for bad in [
            "us",
            "=us-east-1,us-west-2",
            "us=",
            "us=us-east-1,",
            "us=us-east-1,us-east-1",
        ] {
            let err = parse(&[
                "--blob-dir",
                "/tmp/blobs",
                "--state-dir",
                "/tmp/state",
                "--region",
                "us-east-1",
                "--replication-group",
                bad,
            ])
            .err()
            .unwrap_or_else(|| panic!("should reject malformed --replication-group '{bad}'"));
            assert!(err.contains("--replication-group"), "bad={bad} err={err}");
        }

        // Duplicate region across two groups
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--replication-group",
            "g1=us-east-1,us-west-2",
            "--replication-group",
            "g2=us-west-2,eu-west-1",
            "--peer-blob-dir",
            "us-west-2=/tmp/peer",
        ])
        .err()
        .expect("should reject duplicate region across groups");
        assert!(err.contains("already assigned"), "err={err}");

        // Missing --peer-blob-dir for same-group peer
        let err = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--region",
            "us-east-1",
            "--replication-group",
            "us=us-east-1,us-west-2",
        ])
        .err()
        .expect("should reject missing same-group peer dir");
        assert!(err.contains("us-west-2"), "err={err}");
    }

    #[test]
    fn parse_volume_addr_repeatable_and_max_volume_roots() {
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/blobs",
            "--state-dir",
            "/tmp/state",
            "--volume-addr",
            "127.0.0.1:7001",
            "--volume-addr",
            "unix:///tmp/vol.sock",
            "--max-volume-roots",
            "1234",
        ])
        .unwrap();
        assert_eq!(
            parsed.volume_addrs,
            vec!["127.0.0.1:7001", "unix:///tmp/vol.sock"]
        );
        assert_eq!(parsed.max_volume_roots, 1234);
    }

    #[test]
    fn parse_volume_defaults_and_rejects_invalid() {
        let defaults = parse(&["--blob-dir", "/tmp/b", "--state-dir", "/tmp/s"]).unwrap();
        assert!(defaults.volume_addrs.is_empty());
        assert_eq!(
            defaults.max_volume_roots,
            VolumeServiceRootSource::DEFAULT_MAX_TOTAL
        );

        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "0",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "not-a-number",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                "   ",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                " 127.0.0.1:7001",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--volume-addr",
                "127.0.0.1:7001 ",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--blob-dir",
                "/tmp/b",
                "--state-dir",
                "/tmp/s",
                "--max-volume-roots",
                "128",
            ])
            .is_err()
        );
        for bad in [
            "127.0.0.1:7001,",
            ",127.0.0.1:7001",
            "127.0.0.1:7001, 127.0.0.1:7002",
        ] {
            assert!(
                parse(&[
                    "--blob-dir",
                    "/tmp/b",
                    "--state-dir",
                    "/tmp/s",
                    "--volume-addr",
                    bad,
                ])
                .is_err(),
                "should reject malformed --volume-addr {bad:?}"
            );
        }
    }

    #[test]
    fn parse_tls_flags_valid_and_fail_closed() {
        // Valid full mTLS flags + comma-separated Raft volume shard + explicit roles/cluster/SNI.
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--volume-addr",
            "127.0.0.1:7001,127.0.0.1:7002,127.0.0.1:7003",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-client-roles",
            "worker,api",
            "--tls-volume-cluster",
            "vol-shard-0",
            "--tls-volume-server-name",
            "volume.rvisor.internal",
        ])
        .unwrap();
        let tls = parsed.tls.expect("tls configured");
        assert_eq!(tls.trust_domain, "rvisor.test");
        assert_eq!(tls.region, "us-east-1");
        assert_eq!(
            tls.client_roles,
            vec![SvidRoleKind::Worker, SvidRoleKind::Api]
        );
        assert_eq!(tls.volume_cluster.as_deref(), Some("vol-shard-0"));
        assert_eq!(
            tls.volume_server_name,
            ServerName::try_from("volume.rvisor.internal").unwrap()
        );

        // Valid minimal mTLS flags apply default client roles and volume SNI.
        let minimal = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
        ])
        .unwrap();
        let minimal_tls = minimal.tls.expect("minimal tls");
        assert_eq!(minimal_tls.client_roles, DEFAULT_REGISTRY_CLIENT_ROLES);
        assert!(minimal_tls.volume_cluster.is_none());

        // Partial --tls-* flags fail closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
        ])
        .err()
        .expect("partial tls must fail");
        assert!(err.contains("all-or-nothing"), "err={err}");

        // --tls-volume-cluster without --volume-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-volume-cluster",
            "vol-0",
        ])
        .err()
        .expect("--tls-volume-cluster without --volume-addr must fail");
        assert!(err.contains("--volume-addr"), "err={err}");

        // --tls-* combined with unix:// --volume-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--volume-addr",
            "unix:///tmp/vol.sock",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
        ])
        .err()
        .expect("tls with unix volume-addr must fail");
        assert!(err.contains("unix"), "err={err}");

        // Unknown --tls-client-roles rejected.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-client-roles",
            "worker,unknown_role",
        ])
        .err()
        .expect("unknown client role must fail");
        assert!(err.contains("--tls-client-roles"), "err={err}");

        // Valid --tls-data-shard and --tls-data-server-name with --data-addr.
        let data_tls = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--data-addr",
            "127.0.0.1:7100",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-data-shard",
            "data-custom",
            "--tls-data-server-name",
            "data.rvisor.internal",
        ])
        .unwrap()
        .tls
        .expect("data tls configured");
        assert_eq!(data_tls.data_shard, "data-custom");
        assert_eq!(
            data_tls.data_server_name,
            ServerName::try_from("data.rvisor.internal").unwrap()
        );

        // Minimal mTLS defaults data shard, server name, and PEM reload interval.
        assert_eq!(minimal_tls.data_shard, DEFAULT_DATA_SVID_SHARD);
        assert_eq!(
            minimal_tls.data_server_name,
            ServerName::try_from(DEFAULT_DATA_TLS_SERVER_NAME).unwrap()
        );
        assert_eq!(
            minimal_tls.reload_interval_ms,
            DEFAULT_SVID_RELOAD_INTERVAL_MS
        );

        // Explicit --tls-reload-interval-ms (including 0 to disable) parses cleanly.
        let reload_tls = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-reload-interval-ms",
            "0",
        ])
        .unwrap()
        .tls
        .expect("tls configured");
        assert_eq!(reload_tls.reload_interval_ms, 0);

        // --tls-reload-interval-ms alone triggers all-or-nothing TLS validation.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-reload-interval-ms",
            "250",
        ])
        .err()
        .expect("partial tls with --tls-reload-interval-ms must fail");
        assert!(err.contains("all-or-nothing"), "err={err}");

        // --tls-data-shard without --data-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-data-shard",
            "data",
        ])
        .err()
        .expect("--tls-data-shard without --data-addr must fail");
        assert!(err.contains("--data-addr"), "err={err}");

        // --tls-* combined with unix:// --data-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--data-addr",
            "unix:///tmp/data.sock",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
        ])
        .err()
        .expect("tls with unix data-addr must fail");
        assert!(err.contains("unix"), "err={err}");

        // --tls-data-shard alone triggers all-or-nothing TLS validation.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--data-addr",
            "127.0.0.1:7100",
            "--tls-data-shard",
            "data",
        ])
        .err()
        .expect("partial tls with --tls-data-shard must fail");
        assert!(err.contains("all-or-nothing"), "err={err}");
    }

    #[test]
    fn parse_tls_log_flags_valid_and_fail_closed() {
        // Valid --tls-log-shard and --tls-log-server-name with --log-addr and full TLS flags.
        let parsed = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-log-shard",
            "shard-0",
            "--tls-log-server-name",
            "log-custom.rvisor.internal",
        ])
        .unwrap();
        let tls = parsed.tls.expect("log tls configured");
        assert_eq!(tls.log_shard.as_deref(), Some("shard-0"));
        assert_eq!(tls.log_server_name, "log-custom.rvisor.internal");

        // Minimal mTLS defaults log_shard to None and log_server_name to DEFAULT_LOG_TLS_SERVER_NAME.
        let minimal = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
        ])
        .unwrap();
        let minimal_tls = minimal.tls.expect("minimal log tls");
        assert!(minimal_tls.log_shard.is_none());
        assert_eq!(minimal_tls.log_server_name, DEFAULT_LOG_TLS_SERVER_NAME);

        // --tls-log-shard alone triggers all-or-nothing TLS validation.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-log-shard",
            "shard-0",
        ])
        .err()
        .expect("partial tls with --tls-log-shard must fail");
        assert!(err.contains("all-or-nothing"), "err={err}");

        // --tls-log-server-name alone triggers all-or-nothing TLS validation.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-log-server-name",
            "log.rvisor.internal",
        ])
        .err()
        .expect("partial tls with --tls-log-server-name must fail");
        assert!(err.contains("all-or-nothing"), "err={err}");

        // --tls-log-shard without --log-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-log-shard",
            "shard-0",
        ])
        .err()
        .expect("--tls-log-shard without --log-addr must fail");
        assert!(err.contains("--log-addr"), "err={err}");

        // --tls-log-server-name without --log-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-log-server-name",
            "log.rvisor.internal",
        ])
        .err()
        .expect("--tls-log-server-name without --log-addr must fail");
        assert!(err.contains("--log-addr"), "err={err}");

        // Empty --tls-log-shard rejected.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-log-shard",
            "",
        ])
        .err()
        .expect("empty --tls-log-shard must fail");
        assert!(err.contains("--tls-log-shard"), "err={err}");

        // Empty --tls-log-server-name rejected.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "127.0.0.1:7200",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
            "--tls-log-server-name",
            "",
        ])
        .err()
        .expect("empty --tls-log-server-name must fail");
        assert!(err.contains("--tls-log-server-name"), "err={err}");

        // --tls-* combined with unix:// --log-addr fails closed.
        let err = parse(&[
            "--blob-dir",
            "/tmp/b",
            "--state-dir",
            "/tmp/s",
            "--log-addr",
            "unix:///tmp/log.sock",
            "--tls-cert",
            "/tmp/cert.pem",
            "--tls-key",
            "/tmp/key.pem",
            "--tls-trust-bundle",
            "/tmp/bundle.pem",
            "--tls-trust-domain",
            "rvisor.test",
            "--tls-region",
            "us-east-1",
        ])
        .err()
        .expect("tls with unix log-addr must fail");
        assert!(err.contains("unix"), "err={err}");
    }
}
