#![forbid(unsafe_code)]

//! Runnable HTTP/1.1 daemon for `rvisor-infra-registry`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustls_pki_types::ServerName;
use rvisor_blob::split::WardenBuildTrustStore;
use rvisor_blob::{
    BlobStore, FamilyArenaStore, LocalDirStore, ReplicatedRegionStore, ReplicationConfig,
    ReplicationTopology, RustlsHttpTransport, S3Config, S3Store, hex_decode_32,
};
use rvisor_infra_registry::{
    CompositeLiveRootSource, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME,
    DEFAULT_LOG_TLS_SERVER_NAME, DEFAULT_MAX_CONNECTIONS, DEFAULT_REGISTRY_CLIENT_ROLES,
    DEFAULT_SVID_RELOAD_INTERVAL_MS, DEFAULT_VOLUME_TLS_SERVER_NAME, DataServiceLiveRootSource,
    FamilyCollector, GarbageCollector, GcConfig, InMemoryLiveRootSource, InMemoryVolumeRootSource,
    LiveRootSource, LogClientLiveRootSource, RegionReplicationController, RegistryHttpServer,
    SweepGate, SystemClock, VolumeRootSource, VolumeServiceRootSource, build_data_client_tls,
    build_log_client_tls, build_registry_server_tls, build_volume_client_tls,
    load_svid_from_pem_files, open_unified_registries, parse_client_roles, parse_server_name,
    parse_volume_shard_endpoints, wake_http_listener,
};
use rvisor_infra_svid::SvidRoleKind;
use rvisor_protocol::BINARY_VERSION_TAG;

struct S3CliArgs {
    endpoint: String,
    bucket: String,
    region: String,
    prefix: Option<String>,
    credentials_file: Option<PathBuf>,
}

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
    blob_dir: Option<PathBuf>,
    s3: Option<S3CliArgs>,
    family_arena_dir: Option<PathBuf>,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    log_addrs: Vec<String>,
    data_addrs: Vec<String>,
    max_data_roots: usize,
    volume_addrs: Vec<String>,
    max_volume_roots: usize,
    gc_config: GcConfig,
    build_trust_keys: Vec<PathBuf>,
    max_connections: usize,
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
    let store: Arc<dyn BlobStore> = if let Some(s3) = &args.s3 {
        let (access_key, secret_key, session_token) =
            load_s3_credentials(s3.credentials_file.as_deref())?;
        let mut cfg = S3Config::new(
            s3.endpoint.clone(),
            s3.region.clone(),
            s3.bucket.clone(),
            access_key,
            secret_key,
        );
        cfg.prefix = s3.prefix.clone();
        cfg.session_token = session_token;
        let s3_store = if s3.endpoint.starts_with("https://") {
            let transport = Arc::new(RustlsHttpTransport::new(
                cfg.connect_timeout,
                cfg.io_timeout,
            ));
            S3Store::with_transport(cfg, transport).map_err(|e| e.to_string())?
        } else {
            S3Store::new(cfg).map_err(|e| e.to_string())?
        };
        Arc::new(s3_store)
    } else {
        let blob_dir = args
            .blob_dir
            .as_ref()
            .ok_or_else(|| "missing --blob-dir or --s3-* store configuration".to_owned())?;
        Arc::new(LocalDirStore::open(blob_dir).map_err(|e| e.to_string())?)
    };
    let arena_dir = args.family_arena_dir.clone().unwrap_or_else(|| {
        args.blob_dir
            .clone()
            .unwrap_or_else(|| args.state_dir.join("family-arena"))
    });
    let arena = Arc::new(FamilyArenaStore::open(&arena_dir).map_err(|e| e.to_string())?);
    let (mut registry_raw, families_raw) =
        open_unified_registries(&args.state_dir, clock.clone()).map_err(|e| e.to_string())?;
    if !args.build_trust_keys.is_empty() {
        let trust_store = load_build_trust_store(&args.build_trust_keys)?;
        registry_raw =
            registry_raw.with_build_trust_store(Arc::new(trust_store), Arc::clone(&store));
    }
    let registry = Arc::new(registry_raw);
    let families = Arc::new(families_raw.with_root_stores(Arc::clone(&store), Arc::clone(&arena)));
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
        Arc::clone(&store),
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
    .with_shared_store(Arc::clone(&store));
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
                Arc::clone(&store),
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
        .with_families(families, family_collector)
        .with_max_connections(args.max_connections);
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

    let shutdown = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    let shutdown_guard = spawn_shutdown_signal_watcher(Arc::clone(&shutdown), bound)?;

    println!("listening={bound}");
    let _ = std::io::stdout().flush();
    eprintln!("rvisor-infra-registry listening on {bound}");
    let res = server
        .serve_until_shutdown(shutdown)
        .map_err(|e| e.to_string());
    #[cfg(unix)]
    drop(shutdown_guard);
    res
}

#[cfg(unix)]
struct ShutdownSignalGuard {
    handle: signal_hook::iterator::Handle,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(unix)]
fn spawn_shutdown_signal_watcher(
    shutdown: Arc<AtomicBool>,
    bound: std::net::SocketAddr,
) -> Result<ShutdownSignalGuard, String> {
    let mut signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
    ])
    .map_err(|e| format!("failed to register SIGTERM/SIGINT handler: {e}"))?;
    let handle = signals.handle();
    let thread = std::thread::Builder::new()
        .name("registry-shutdown-signal".into())
        .spawn(move || {
            if let Some(sig) = signals.forever().next() {
                eprintln!(
                    "rvisor-infra-registry: received signal {sig}, draining in-flight requests"
                );
                shutdown.store(true, Ordering::Release);
                wake_http_listener(bound);
            }
        })
        .map_err(|e| {
            handle.close();
            format!("failed to spawn shutdown signal watcher: {e}")
        })?;
    Ok(ShutdownSignalGuard {
        handle,
        thread: Some(thread),
    })
}

fn load_build_trust_store(paths: &[PathBuf]) -> Result<WardenBuildTrustStore, String> {
    let mut store = WardenBuildTrustStore::new();
    let mut loaded_keys = 0usize;

    for path in paths {
        let meta = fs::metadata(path).map_err(|e| {
            format!(
                "failed to stat --build-trust-keys path {}: {e}",
                path.display()
            )
        })?;
        if meta.is_dir() {
            let mut entries: Vec<PathBuf> = fs::read_dir(path)
                .map_err(|e| {
                    format!(
                        "failed to read --build-trust-keys directory {}: {e}",
                        path.display()
                    )
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("failed to iterate {}: {e}", path.display()))?
                .into_iter()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect();
            entries.sort();
            for entry_path in entries {
                loaded_keys += load_trust_keys_from_file(&entry_path, &mut store, true)?;
            }
        } else {
            loaded_keys += load_trust_keys_from_file(path, &mut store, false)?;
        }
    }

    if loaded_keys == 0 {
        return Err("--build-trust-keys loaded zero Ed25519 public keys".to_owned());
    }
    Ok(store)
}

fn load_trust_keys_from_file(
    path: &Path,
    store: &mut WardenBuildTrustStore,
    allow_stem_key_id: bool,
) -> Result<usize, String> {
    let raw = fs::read_to_string(path).map_err(|e| {
        format!(
            "failed to read build trust key file {}: {e}",
            path.display()
        )
    })?;
    let trimmed = raw.trim();
    if allow_stem_key_id
        && trimmed.len() == 64
        && !trimmed.contains('\n')
        && !trimmed.contains('=')
        && !trimmed.contains(':')
    {
        let key_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "build trust key file {} has invalid UTF-8 file stem",
                    path.display()
                )
            })?;
        let pubkey = hex_decode_32(trimmed)
            .map_err(|e| format!("invalid 32-byte hex Ed25519 key in {}: {e}", path.display()))?;
        if store.get_key(key_id).is_some() {
            return Err(format!(
                "duplicate build trust key_id {key_id:?} in {}",
                path.display()
            ));
        }
        store.add_key(key_id, pubkey).map_err(|e| {
            format!(
                "invalid build trust key {key_id:?} in {}: {e}",
                path.display()
            )
        })?;
        return Ok(1);
    }

    let mut count = 0usize;
    for (idx, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key_id, hex_str)) = line.split_once('=').or_else(|| line.split_once(':')) else {
            return Err(format!(
                "invalid build trust key entry at {}:{}: expected <key_id>=<64-hex>",
                path.display(),
                idx + 1
            ));
        };
        let key_id = key_id.trim();
        let hex_str = hex_str.trim();
        let pubkey = hex_decode_32(hex_str).map_err(|e| {
            format!(
                "invalid Ed25519 public key hex for {key_id:?} at {}:{}: {e}",
                path.display(),
                idx + 1
            )
        })?;
        if store.get_key(key_id).is_some() {
            return Err(format!(
                "duplicate build trust key_id {key_id:?} at {}:{}",
                path.display(),
                idx + 1
            ));
        }
        store.add_key(key_id, pubkey).map_err(|e| {
            format!(
                "invalid build trust key_id {key_id:?} at {}:{}: {e}",
                path.display(),
                idx + 1
            )
        })?;
        count += 1;
    }
    Ok(count)
}

fn load_s3_credentials(
    credentials_file: Option<&Path>,
) -> Result<(String, String, Option<String>), String> {
    if let Some(path) = credentials_file {
        let content = fs::read_to_string(path).map_err(|e| {
            format!(
                "failed to read --s3-credentials-file {}: {e}",
                path.display()
            )
        })?;
        let mut access_key = None;
        let mut secret_key = None;
        let mut session_token = None;
        for (idx, line) in content.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                return Err(format!(
                    "malformed line in --s3-credentials-file {}:{}: expected KEY=VALUE",
                    path.display(),
                    idx + 1
                ));
            };
            let k = k.trim();
            let v_trimmed = v.trim();
            let v = v_trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| {
                    v_trimmed
                        .strip_prefix('\'')
                        .and_then(|s| s.strip_suffix('\''))
                })
                .unwrap_or(v_trimmed)
                .to_owned();
            match k {
                "AWS_ACCESS_KEY_ID" | "aws_access_key_id" | "access_key_id" => {
                    access_key = Some(v);
                }
                "AWS_SECRET_ACCESS_KEY" | "aws_secret_access_key" | "secret_access_key" => {
                    secret_key = Some(v);
                }
                "AWS_SESSION_TOKEN" | "aws_session_token" | "session_token" => {
                    if !v.is_empty() {
                        session_token = Some(v);
                    }
                }
                other => {
                    return Err(format!(
                        "unknown key {other:?} in --s3-credentials-file {}:{}",
                        path.display(),
                        idx + 1
                    ));
                }
            }
        }
        let access_key = access_key.filter(|s| !s.is_empty()).ok_or_else(|| {
            format!(
                "missing AWS_ACCESS_KEY_ID in --s3-credentials-file {}",
                path.display()
            )
        })?;
        let secret_key = secret_key.filter(|s| !s.is_empty()).ok_or_else(|| {
            format!(
                "missing AWS_SECRET_ACCESS_KEY in --s3-credentials-file {}",
                path.display()
            )
        })?;
        return Ok((access_key, secret_key, session_token));
    }

    let access_key = env::var("AWS_ACCESS_KEY_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "S3 store requires AWS_ACCESS_KEY_ID env var or --s3-credentials-file <path>".to_owned()
        })?;
    let secret_key = env::var("AWS_SECRET_ACCESS_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "S3 store requires AWS_SECRET_ACCESS_KEY env var or --s3-credentials-file <path>"
                .to_owned()
        })?;
    let session_token = env::var("AWS_SESSION_TOKEN").ok().filter(|s| !s.is_empty());
    Ok((access_key, secret_key, session_token))
}

fn parse_args(mut iter: impl Iterator<Item = String>) -> Result<CliArgs, String> {
    let mut listen: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut s3_endpoint: Option<String> = None;
    let mut s3_bucket: Option<String> = None;
    let mut s3_region: Option<String> = None;
    let mut s3_prefix: Option<String> = None;
    let mut s3_credentials_file: Option<PathBuf> = None;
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
    let mut build_trust_keys: Vec<PathBuf> = Vec::new();
    let mut max_connections: usize = DEFAULT_MAX_CONNECTIONS;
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
        let (flag, inline) = split_flag(&arg);
        match flag {
            "--listen" => listen = Some(take_value(inline, &mut iter, "--listen")?),
            "--blob-dir" => {
                blob_dir = Some(PathBuf::from(take_value(inline, &mut iter, "--blob-dir")?))
            }
            "--s3-endpoint" => {
                let raw = take_value(inline, &mut iter, "--s3-endpoint")?;
                if raw.is_empty() {
                    return Err("--s3-endpoint must not be empty".to_owned());
                }
                s3_endpoint = Some(raw);
            }
            "--s3-bucket" => {
                let raw = take_value(inline, &mut iter, "--s3-bucket")?;
                if raw.is_empty() {
                    return Err("--s3-bucket must not be empty".to_owned());
                }
                s3_bucket = Some(raw);
            }
            "--s3-region" => {
                let raw = take_value(inline, &mut iter, "--s3-region")?;
                if raw.is_empty() {
                    return Err("--s3-region must not be empty".to_owned());
                }
                s3_region = Some(raw);
            }
            "--s3-prefix" => {
                let raw = take_value(inline, &mut iter, "--s3-prefix")?;
                if raw.is_empty() {
                    return Err("--s3-prefix must not be empty".to_owned());
                }
                s3_prefix = Some(raw);
            }
            "--s3-credentials-file" => {
                let raw = take_value(inline, &mut iter, "--s3-credentials-file")?;
                if raw.is_empty() {
                    return Err("--s3-credentials-file must not be empty".to_owned());
                }
                s3_credentials_file = Some(PathBuf::from(raw));
            }
            "--family-arena-dir" => {
                family_arena_dir = Some(PathBuf::from(take_value(
                    inline,
                    &mut iter,
                    "--family-arena-dir",
                )?))
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(take_value(inline, &mut iter, "--state-dir")?))
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(take_value(inline, &mut iter, "--addr-file")?))
            }
            "--build-trust-keys" => {
                let raw = take_value(inline, &mut iter, "--build-trust-keys")?;
                if raw.is_empty() {
                    return Err("--build-trust-keys must not be empty".to_owned());
                }
                build_trust_keys.push(PathBuf::from(raw));
            }
            "--max-connections" => {
                let raw = take_value(inline, &mut iter, "--max-connections")?;
                max_connections = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-connections: {raw}"))?;
                if max_connections == 0 {
                    return Err("--max-connections must be >= 1".to_owned());
                }
            }
            "--log-addr" => log_addrs.push(take_value(inline, &mut iter, "--log-addr")?),
            "--data-addr" => data_addrs.push(take_value(inline, &mut iter, "--data-addr")?),
            "--max-data-roots" => {
                let raw = take_value(inline, &mut iter, "--max-data-roots")?;
                max_data_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-data-roots: {raw}"))?;
                if max_data_roots == 0 {
                    return Err("--max-data-roots must be >= 1".to_owned());
                }
            }
            "--volume-addr" => {
                let addr = take_value(inline, &mut iter, "--volume-addr")?;
                parse_volume_shard_endpoints(&addr)
                    .map_err(|e| format!("invalid --volume-addr: {e}"))?;
                volume_addrs.push(addr);
            }
            "--max-volume-roots" => {
                let raw = take_value(inline, &mut iter, "--max-volume-roots")?;
                max_volume_roots = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid usize for --max-volume-roots: {raw}"))?;
                if max_volume_roots == 0 {
                    return Err("--max-volume-roots must be >= 1".to_owned());
                }
                max_volume_roots_set = true;
            }
            "--freshness-ms" => {
                gc_config.freshness_window_f_ms = take_u64(inline, &mut iter, "--freshness-ms")?;
            }
            "--max-commit-ms" => {
                gc_config.max_commit_time_ms = take_u64(inline, &mut iter, "--max-commit-ms")?;
            }
            "--clock-slack-ms" => {
                gc_config.clock_slack_ms = take_u64(inline, &mut iter, "--clock-slack-ms")?;
            }
            "--grace-ms" => {
                gc_config.grace_period_g_ms = take_u64(inline, &mut iter, "--grace-ms")?;
            }
            "--abort-on-missing-index" => {
                let raw = take_value(inline, &mut iter, "--abort-on-missing-index")?;
                gc_config.abort_on_missing_index = raw
                    .parse::<bool>()
                    .map_err(|_| format!("invalid boolean for --abort-on-missing-index: {raw}"))?;
            }
            "--verify-index-blobs" => {
                gc_config.verify_index_blobs = match inline {
                    None => true,
                    Some(raw) => raw
                        .parse::<bool>()
                        .map_err(|_| format!("invalid boolean for --verify-index-blobs: {raw}"))?,
                };
            }
            "--region" => {
                let raw = take_value(inline, &mut iter, "--region")?;
                if raw.is_empty() {
                    return Err("--region must not be empty".to_owned());
                }
                region = Some(raw);
            }
            "--replication-group" => {
                let raw = take_value(inline, &mut iter, "--replication-group")?;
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
                let raw = take_value(inline, &mut iter, "--peer-blob-dir")?;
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
                let raw = take_value(inline, &mut iter, "--tls-cert")?;
                if raw.is_empty() {
                    return Err("--tls-cert must not be empty".to_owned());
                }
                tls_cert = Some(PathBuf::from(raw));
            }
            "--tls-key" => {
                let raw = take_value(inline, &mut iter, "--tls-key")?;
                if raw.is_empty() {
                    return Err("--tls-key must not be empty".to_owned());
                }
                tls_key = Some(PathBuf::from(raw));
            }
            "--tls-trust-bundle" => {
                let raw = take_value(inline, &mut iter, "--tls-trust-bundle")?;
                if raw.is_empty() {
                    return Err("--tls-trust-bundle must not be empty".to_owned());
                }
                tls_trust_bundle = Some(PathBuf::from(raw));
            }
            "--tls-trust-domain" => {
                let raw = take_value(inline, &mut iter, "--tls-trust-domain")?;
                if raw.is_empty() {
                    return Err("--tls-trust-domain must not be empty".to_owned());
                }
                tls_trust_domain = Some(raw);
            }
            "--tls-region" => {
                let raw = take_value(inline, &mut iter, "--tls-region")?;
                if raw.is_empty() {
                    return Err("--tls-region must not be empty".to_owned());
                }
                tls_region = Some(raw);
            }
            "--tls-client-roles" => {
                let raw = take_value(inline, &mut iter, "--tls-client-roles")?;
                tls_client_roles = Some(
                    parse_client_roles(&raw)
                        .map_err(|e| format!("invalid --tls-client-roles: {e}"))?,
                );
            }
            "--tls-log-shard" => {
                let raw = take_value(inline, &mut iter, "--tls-log-shard")?;
                if raw.is_empty() {
                    return Err("--tls-log-shard must not be empty".to_owned());
                }
                tls_log_shard = Some(raw);
            }
            "--tls-log-server-name" => {
                let raw = take_value(inline, &mut iter, "--tls-log-server-name")?;
                let _ = parse_server_name(&raw)
                    .map_err(|e| format!("invalid --tls-log-server-name: {e}"))?;
                tls_log_server_name = Some(raw);
            }
            "--tls-volume-cluster" => {
                let raw = take_value(inline, &mut iter, "--tls-volume-cluster")?;
                if raw.is_empty() {
                    return Err("--tls-volume-cluster must not be empty".to_owned());
                }
                tls_volume_cluster = Some(raw);
            }
            "--tls-volume-server-name" => {
                let raw = take_value(inline, &mut iter, "--tls-volume-server-name")?;
                tls_volume_server_name = Some(
                    parse_server_name(&raw)
                        .map_err(|e| format!("invalid --tls-volume-server-name: {e}"))?,
                );
            }
            "--tls-data-shard" => {
                let raw = take_value(inline, &mut iter, "--tls-data-shard")?;
                if raw.is_empty() {
                    return Err("--tls-data-shard must not be empty".to_owned());
                }
                tls_data_shard = Some(raw);
            }
            "--tls-data-server-name" => {
                let raw = take_value(inline, &mut iter, "--tls-data-server-name")?;
                tls_data_server_name = Some(
                    parse_server_name(&raw)
                        .map_err(|e| format!("invalid --tls-data-server-name: {e}"))?,
                );
            }
            "--tls-reload-interval-ms" => {
                tls_reload_interval_ms =
                    Some(take_u64(inline, &mut iter, "--tls-reload-interval-ms")?);
            }
            "-V" | "--version" => {
                if inline.is_some() {
                    return Err(format!("{flag} does not accept a value"));
                }
                println!("rvisor-infra-registry {BINARY_VERSION_TAG}");
                std::process::exit(0);
            }
            "-h" | "--help" => {
                if inline.is_some() {
                    return Err(format!("{flag} does not accept a value"));
                }
                print_usage();
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument: {arg}")),
        }
    }

    let listen = listen.unwrap_or_else(|| "127.0.0.1:0".into());
    let state_dir = state_dir.ok_or_else(|| "missing required --state-dir <dir>".to_owned())?;

    let any_s3 = s3_endpoint.is_some()
        || s3_bucket.is_some()
        || s3_region.is_some()
        || s3_prefix.is_some()
        || s3_credentials_file.is_some();
    if any_s3 && blob_dir.is_some() {
        return Err("--blob-dir and --s3-* flags are mutually exclusive".to_owned());
    }
    let s3 = if any_s3 {
        let endpoint =
            s3_endpoint.ok_or_else(|| "S3 store flags require --s3-endpoint <url>".to_owned())?;
        let bucket =
            s3_bucket.ok_or_else(|| "S3 store flags require --s3-bucket <name>".to_owned())?;
        let s3_reg =
            s3_region.ok_or_else(|| "S3 store flags require --s3-region <region>".to_owned())?;
        Some(S3CliArgs {
            endpoint,
            bucket,
            region: s3_reg,
            prefix: s3_prefix,
            credentials_file: s3_credentials_file,
        })
    } else {
        if blob_dir.is_none() {
            return Err(
                "missing required --blob-dir <dir> (or --s3-endpoint/--s3-bucket/--s3-region)"
                    .to_owned(),
            );
        }
        None
    };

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
        s3,
        family_arena_dir,
        state_dir,
        addr_file,
        log_addrs,
        data_addrs,
        max_data_roots,
        volume_addrs,
        max_volume_roots,
        gc_config,
        build_trust_keys,
        max_connections,
        region,
        replication_topology,
        peer_blob_dirs,
        tls,
    })
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--")
        && let Some((flag, val)) = arg.split_once('=')
    {
        return (flag, Some(val));
    }
    (arg, None)
}

fn take_value(
    inline: Option<&str>,
    iter: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, String> {
    if let Some(val) = inline {
        return Ok(val.to_owned());
    }
    iter.next()
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn take_u64(
    inline: Option<&str>,
    iter: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<u64, String> {
    let raw = take_value(inline, iter, flag)?;
    raw.parse::<u64>()
        .map_err(|_| format!("invalid u64 for {flag}: {raw}"))
}

fn print_usage() {
    eprintln!(
        "Usage: rvisor-infra-registry --listen <host:port> (--blob-dir <dir> | --s3-endpoint <url> --s3-bucket <name> --s3-region <region>) --state-dir <dir> [options]\n\n\
         Options (supports both --flag value and --flag=value):\n\
         \x20 --listen <host:port>                 Address to bind (default: 127.0.0.1:0)\n\
         \x20 --blob-dir <dir>                     Local blob store directory (mutually exclusive with --s3-*)\n\
         \x20 --s3-endpoint <url>                  S3-compatible endpoint URL (http:// or https://)\n\
         \x20 --s3-bucket <name>                   Target S3 bucket name\n\
         \x20 --s3-region <region>                 S3 signing region\n\
         \x20 --s3-prefix <prefix>                 Optional S3 object key prefix\n\
         \x20 --s3-credentials-file <path>         Optional KEY=VALUE credentials file (default: AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY env)\n\
         \x20 --family-arena-dir <dir>             Optional family arena root (default: --blob-dir or <state-dir>/family-arena)\n\
         \x20 --state-dir <dir>                    Durable registry state directory\n\
         \x20 --addr-file <path>                   Atomically write bound host:port after bind\n\
         \x20 --build-trust-keys <path>            File or directory of Ed25519 warden build trust keys (repeatable)\n\
         \x20 --max-connections <usize>            Maximum concurrent HTTP connections (default: {DEFAULT_MAX_CONNECTIONS})\n\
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
         \x20 --verify-index-blobs[=<bool>]        Verify content digest of index blobs during GC mark (default: false)\n\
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
        assert_eq!(parsed.blob_dir, Some(PathBuf::from("/tmp/blobs")));
        assert_eq!(parsed.state_dir, PathBuf::from("/tmp/state"));
        assert_eq!(parsed.max_connections, DEFAULT_MAX_CONNECTIONS);
        assert!(!parsed.gc_config.verify_index_blobs);
        assert!(parsed.build_trust_keys.is_empty());
        assert!(parsed.s3.is_none());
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

    #[test]
    fn parse_equals_syntax_and_hardening_flags() {
        let parsed = parse(&[
            "--listen=127.0.0.1:9001",
            "--blob-dir=/tmp/blobs",
            "--state-dir=/tmp/state",
            "--max-connections=64",
            "--build-trust-keys=/tmp/keys1.txt",
            "--build-trust-keys",
            "/tmp/keys-dir",
            "--verify-index-blobs",
        ])
        .unwrap();
        assert_eq!(parsed.listen, "127.0.0.1:9001");
        assert_eq!(parsed.blob_dir, Some(PathBuf::from("/tmp/blobs")));
        assert_eq!(parsed.state_dir, PathBuf::from("/tmp/state"));
        assert_eq!(parsed.max_connections, 64);
        assert_eq!(
            parsed.build_trust_keys,
            vec![
                PathBuf::from("/tmp/keys1.txt"),
                PathBuf::from("/tmp/keys-dir")
            ]
        );
        assert!(parsed.gc_config.verify_index_blobs);

        let parsed_false = parse(&[
            "--blob-dir=/tmp/blobs",
            "--state-dir=/tmp/state",
            "--verify-index-blobs=false",
        ])
        .unwrap();
        assert!(!parsed_false.gc_config.verify_index_blobs);

        assert!(
            parse(&[
                "--blob-dir=/tmp/blobs",
                "--state-dir=/tmp/state",
                "--max-connections=0",
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_s3_flags_and_rejects_cli_secret_flags() {
        let parsed = parse(&[
            "--state-dir=/tmp/state",
            "--s3-endpoint=https://s3.us-east-1.amazonaws.com",
            "--s3-bucket=rvisor-blobs",
            "--s3-region=us-east-1",
            "--s3-prefix=prod",
            "--s3-credentials-file=/tmp/s3.creds",
        ])
        .unwrap();
        assert!(parsed.blob_dir.is_none());
        let s3 = parsed.s3.expect("s3 args");
        assert_eq!(s3.endpoint, "https://s3.us-east-1.amazonaws.com");
        assert_eq!(s3.bucket, "rvisor-blobs");
        assert_eq!(s3.region, "us-east-1");
        assert_eq!(s3.prefix.as_deref(), Some("prod"));
        assert_eq!(s3.credentials_file, Some(PathBuf::from("/tmp/s3.creds")));

        // Mutually exclusive with --blob-dir.
        assert!(
            parse(&[
                "--blob-dir=/tmp/blobs",
                "--state-dir=/tmp/state",
                "--s3-endpoint=http://127.0.0.1:9000",
                "--s3-bucket=b",
                "--s3-region=us-east-1",
            ])
            .is_err()
        );

        // Secret CLI argv flags must never be accepted.
        assert!(
            parse(&[
                "--state-dir=/tmp/state",
                "--s3-endpoint=http://127.0.0.1:9000",
                "--s3-bucket=b",
                "--s3-region=us-east-1",
                "--s3-access-key=AKIA",
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "--state-dir=/tmp/state",
                "--s3-endpoint=http://127.0.0.1:9000",
                "--s3-bucket=b",
                "--s3-region=us-east-1",
                "--s3-secret-key=SECRET",
            ])
            .is_err()
        );
    }

    #[test]
    fn load_build_trust_store_supports_file_and_dir_and_fails_closed() {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-reg-trust-keys-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let key_a_hex = "11".repeat(32);
        let key_b_hex = "22".repeat(32);
        let file_path = dir.join("keys.txt");
        fs::write(&file_path, format!("# comment\nkey-a={key_a_hex}\n")).unwrap();

        let subdir = dir.join("keydir");
        fs::create_dir_all(&subdir).unwrap();
        fs::write(subdir.join("key-b.pub"), format!("{key_b_hex}\n")).unwrap();

        let store = load_build_trust_store(&[file_path.clone(), subdir.clone()]).unwrap();
        assert_eq!(store.get_key("key-a"), Some(&[0x11u8; 32]));
        assert_eq!(store.get_key("key-b"), Some(&[0x22u8; 32]));

        // Duplicate key_id across files or lines must fail closed instead of overwriting.
        let dup_file = dir.join("dup.txt");
        fs::write(&dup_file, format!("key-a={key_a_hex}\nkey-a={key_b_hex}\n")).unwrap();
        assert!(load_build_trust_store(&[dup_file]).is_err());
        assert!(load_build_trust_store(&[file_path.clone(), file_path]).is_err());

        let empty_file = dir.join("empty.txt");
        fs::write(&empty_file, "# only comments\n\n").unwrap();
        assert!(load_build_trust_store(&[empty_file]).is_err());

        let creds_file = dir.join("s3.creds");
        fs::write(
            &creds_file,
            "# s3 creds\nAWS_ACCESS_KEY_ID=AKIA_TEST\nAWS_SECRET_ACCESS_KEY=SECRET_TEST\n",
        )
        .unwrap();
        let (ak, sk, tok) = load_s3_credentials(Some(&creds_file)).unwrap();
        assert_eq!(ak, "AKIA_TEST");
        assert_eq!(sk, "SECRET_TEST");
        assert_eq!(tok, None);

        let _ = fs::remove_dir_all(&dir);
    }
}
