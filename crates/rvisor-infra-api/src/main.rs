#![forbid(unsafe_code)]

//! Standalone CLI entrypoint for `rvisor-infra-api`.
//!
//! Usage:
//! ```sh
//! rvisor-infra-api --listen <host:port> [--shard <id>=<host:port>...] [--log <host:port>] [--scheduler <host:port>] [--state-dir <dir>] [--addr-file <path>] [--api-key <key>] [--ingress-signer-token <token>] [--ready-timeout-ms <ms>] [--batch-window-ms <ms>] [--apps-domain <domain>] [--enable-batch-tier] [--blob-dir <dir>] [--image-alias <name>=<blob id hex>...]
//! ```

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_blob::LocalDirStore;
use rvisor_infra_api::mtls::{ApiMtlsConfig, ApiMtlsConnector};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiEnrollmentConfig, ApiServer, ControlStoreConfig, DEFAULT_APPS_DOMAIN,
    DEFAULT_BATCH_WINDOW, IngressDirectory, MIN_TUNNEL_TOKEN_KEY_LEN, MembershipApiBridge,
    MembershipApiBridgeConfig, MultiShardConfig, RingIngressRemoteSigner, ShardEndpoint, SpecStore,
    parse_image_alias, probe_remote_log, probe_remote_log_with_mtls,
};
use rvisor_infra_log::{LogMtlsConnector, ShardLog, SharedShardLog};
use rvisor_infra_membership::MembershipMtlsConnector;
use rvisor_infra_svid::service::ServicePemBootstrap;
use rvisor_infra_svid::{
    ControlPlaneEndpoints, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, EnrollmentConfig,
    JoinTokenStore, PemSvidReloader, RevocationStore, SvidId, SvidPemPaths, SvidRoleKind,
    TwoLoopAuthority, WorkerEnrollmentService, now_unix_secs,
};
use rvisor_protocol::{BINARY_VERSION_TAG, LeaderTerm, ShardId};

const SCHEDULER_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const DEFAULT_TLS_LOG_SHARD: &str = "shard-0";
#[cfg(unix)]
const PEM_RELOAD_POLL_INTERVAL: Duration = Duration::from_secs(30);
const ENV_API_KEY: &str = "RVISOR_API_KEY";
const ENV_INGRESS_SIGNER_TOKEN: &str = "RVISOR_INGRESS_SIGNER_TOKEN";
const MAX_TUNNEL_TOKEN_KEY_FILE_BYTES: u64 = 4096;

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    log_shard: String,
}

struct ApiMtlsRuntime {
    log_connector: Arc<LogMtlsConnector>,
    worker_connector: Arc<ApiMtlsConnector>,
    membership_connector: Arc<MembershipMtlsConnector>,
    internal_listener_config: ApiMtlsConfig,
    reloader: PemSvidReloader,
}

enum ParseOutcome {
    Help,
    Version,
    Run(Box<CliArgs>),
}

struct CliArgs {
    listen: String,
    internal_listen: Option<String>,
    internal_addr_file: Option<PathBuf>,
    enroll_listen: Option<String>,
    enroll_mtls_listen: Option<String>,
    enroll_trust_domain: Option<String>,
    enroll_region: Option<String>,
    enroll_scheduler_addr: Option<String>,
    enroll_api_url: Option<String>,
    enroll_addr_file: Option<PathBuf>,
    enroll_mtls_addr_file: Option<PathBuf>,
    rpc_listen: Option<String>,
    rpc_tls_cert: Option<PathBuf>,
    rpc_tls_key: Option<PathBuf>,
    tls: Option<TlsCliArgs>,
    shards: Vec<String>,
    membership_addrs: Vec<String>,
    data_addrs: Vec<String>,
    log: Option<String>,
    scheduler: Option<String>,
    state_dir: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    api_key: Option<String>,
    api_key_file: Option<PathBuf>,
    peer_key_file: Option<PathBuf>,
    tunnel_token_key_file: Option<PathBuf>,
    allow_unauthenticated: bool,
    enable_batch_tier: bool,
    ingress_signer_token: Option<String>,
    ready_timeout_ms: Option<u64>,
    batch_window_ms: Option<u64>,
    apps_domain: Option<String>,
    blob_dir: Option<PathBuf>,
    image_aliases: Vec<String>,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-api --listen <host:port> [OPTIONS]\n\n\
     Public HTTP/1.1 API v1 + RVRP binary SDK edge front: multi-shard create/resume ingest,\n\
     tenancy/quotas, alias/ingress directories, and direct terminate routing.\n\n\
     Required options:\n\
       --listen <host:port>               Local TCP address to bind (supports 127.0.0.1:0)\n\n\
     Backend options (provide at least one):\n\
       --membership-addr <host:port>      Replicated membership endpoint (repeatable; discovers shards and serves live workers)\n\
       --shard <id>=<host:port[,...]>     Multi-shard request-log endpoint (repeatable; comma-separated replicas)\n\
       --log <host:port>                  Remote single-shard rvisor-infra-log server address (always remote)\n\
       --scheduler <host:port>            Control-plane scheduler/log address (probes RVSC; falls back to --state-dir if non-RVSC)\n\
       --state-dir <dir>                  Durable shard-log directory for local/embedded mode\n\n\
     Optional options:\n\
       --internal-listen <host:port>      Dedicated internal HTTP/1.1 listener serving /internal/v1/* (default: 127.0.0.1:0; uses mTLS when --tls-* is set)\n\
       --internal-addr-file <path>        Atomically write bound internal <host:port> address to file\n\
       --enroll-listen <host:port>        Worker enrollment HTTP/1.1 listener (/v1/join-tokens, /v1/enroll, /v1/trust-bundle; supports 127.0.0.1:0)\n\
       --enroll-mtls-listen <host:port>   Companion mTLS 1.3 listener for worker SVID renewal (/v1/renew; requires --enroll-listen)\n\
       --enroll-trust-domain <domain>     SPIFFE trust domain for enrollment CA (default: --tls-trust-domain or rvisor.internal)\n\
       --enroll-region <region>           Default region for enrolled workers (default: --tls-region or default)\n\
       --enroll-scheduler-addr <addr>     Scheduler address advertised in enrollment responses (default: --scheduler)\n\
       --enroll-api-url <url>             Internal API URL advertised in enrollment responses\n\
       --enroll-addr-file <path>          Atomically write bound enrollment <host:port> address to file\n\
       --enroll-mtls-addr-file <path>     Atomically write bound enrollment mTLS <host:port> address to file\n\
       --rpc-listen <host:port>           Enable rvisor-rpc (RVRP) binary SDK edge TCP listener (supports 127.0.0.1:0)\n\
       --rpc-tls-cert <path>              PEM certificate chain for RVRP TLS 1.3 (requires --rpc-listen and --rpc-tls-key)\n\
       --rpc-tls-key <path>               PEM private key for RVRP TLS 1.3 (requires --rpc-listen and --rpc-tls-cert)\n\
       --tls-cert <pem>                   SPIFFE X.509-SVID leaf certificate PEM for internal mTLS 1.3 mesh (SIGHUP reloadable)\n\
       --tls-key <pem>                    SPIFFE X.509-SVID leaf private key PEM for internal mTLS 1.3 mesh\n\
       --tls-trust-bundle <pem>           SPIFFE root CA trust bundle PEM for internal mTLS 1.3 mesh\n\
       --tls-trust-domain <domain>        SPIFFE trust domain for internal mTLS 1.3 mesh\n\
       --tls-region <region>              SPIFFE region for internal mTLS 1.3 mesh (must match API leaf SVID)\n\
       --tls-log-shard <name>             Expected SPIFFE log shard name for single-shard --log/--scheduler (default: shard-0)\n\
       --addr-file <path>                 Atomically write bound <host:port> address to file\n\
       --api-key <key>                    Require Authorization: Bearer <key> on /v1/* and RVRP (overrides RVISOR_API_KEY)\n\
       --api-key-file <path>              Read the API key from a file (trimmed; overrides RVISOR_API_KEY; not with --api-key)\n\
       --peer-key-file <path>             Key shared with workers that signs console requests (one token)\n\
       --tunnel-key-file <path>           Key deriving sandbox tunnel tokens (regular file, not symlink, >= 32 bytes; random if omitted)\n\
       --allow-unauthenticated            Serve without a key on a non-loopback address (refused otherwise)\n\
       --ingress-signer-token <token>     Dedicated Bearer token for /v1/internal/ingress/{certs/fetch,sign} (overrides RVISOR_INGRESS_SIGNER_TOKEN)\n\
       --ready-timeout-ms <ms>            Default readiness/terminate wait timeout in milliseconds\n\
       --batch-window-ms <ms>             Multi-shard leader batching window in milliseconds\n\
       --apps-domain <domain>             Platform apps wildcard domain (default: apps.rvisor.local)\n\
       --enable-batch-tier                Accept \"tier\":\"batch\" creates\n\
       --data-addr <host:port[,...]>      Durable rvisor-infra-data endpoint for ControlStore (rvisor.control), function pools, revocations, and singleton leases (repeatable; comma-separated replicas)\n\
       --blob-dir <dir>                   Blob directory for specs composed from a create's image/argv/env/tty (the worker's --blob-dir on one machine)\n\
       --image-alias <name>=<blob id hex> Name a create may give as `image` (repeatable; 66 hex digits; requires --blob-dir)\n\
       -V, --version                      Print version and exit\n\
       -h, --help                         Print this help message and exit\n"
}

fn parse_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut listen: Option<String> = None;
    let mut internal_listen: Option<String> = None;
    let mut internal_addr_file: Option<PathBuf> = None;
    let mut enroll_listen: Option<String> = None;
    let mut enroll_mtls_listen: Option<String> = None;
    let mut enroll_trust_domain: Option<String> = None;
    let mut enroll_region: Option<String> = None;
    let mut enroll_scheduler_addr: Option<String> = None;
    let mut enroll_api_url: Option<String> = None;
    let mut enroll_addr_file: Option<PathBuf> = None;
    let mut enroll_mtls_addr_file: Option<PathBuf> = None;
    let mut rpc_listen: Option<String> = None;
    let mut rpc_tls_cert: Option<PathBuf> = None;
    let mut rpc_tls_key: Option<PathBuf> = None;
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_log_shard: Option<String> = None;
    let mut shards: Vec<String> = Vec::new();
    let mut membership_addrs: Vec<String> = Vec::new();
    let mut data_addrs: Vec<String> = Vec::new();
    let mut log: Option<String> = None;
    let mut scheduler: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut api_key: Option<String> = None;
    let mut api_key_file: Option<PathBuf> = None;
    let mut peer_key_file: Option<PathBuf> = None;
    let mut tunnel_token_key_file: Option<PathBuf> = None;
    let mut allow_unauthenticated = false;
    let mut enable_batch_tier = false;
    let mut ingress_signer_token: Option<String> = None;
    let mut ready_timeout_ms: Option<u64> = None;
    let mut batch_window_ms: Option<u64> = None;
    let mut apps_domain: Option<String> = None;
    let mut blob_dir: Option<PathBuf> = None;
    let mut image_aliases: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let raw = &args[i];
        if raw == "-h" || raw == "--help" {
            return Ok(ParseOutcome::Help);
        }
        if raw == "-V" || raw == "--version" {
            return Ok(ParseOutcome::Version);
        }

        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw.as_str(), None),
        };

        let mut next_val = || -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("missing value for `{flag}`"))
        };

        match flag {
            "--listen" => listen = Some(next_val()?),
            "--internal-listen" => internal_listen = Some(next_val()?),
            "--internal-addr-file" => internal_addr_file = Some(PathBuf::from(next_val()?)),
            "--enroll-listen" => enroll_listen = Some(next_val()?),
            "--enroll-mtls-listen" => enroll_mtls_listen = Some(next_val()?),
            "--enroll-trust-domain" => enroll_trust_domain = Some(next_val()?),
            "--enroll-region" => enroll_region = Some(next_val()?),
            "--enroll-scheduler-addr" => enroll_scheduler_addr = Some(next_val()?),
            "--enroll-api-url" => enroll_api_url = Some(next_val()?),
            "--enroll-addr-file" => enroll_addr_file = Some(PathBuf::from(next_val()?)),
            "--enroll-mtls-addr-file" => enroll_mtls_addr_file = Some(PathBuf::from(next_val()?)),
            "--rpc-listen" => rpc_listen = Some(next_val()?),
            "--rpc-tls-cert" => rpc_tls_cert = Some(PathBuf::from(next_val()?)),
            "--rpc-tls-key" => rpc_tls_key = Some(PathBuf::from(next_val()?)),
            "--tls-cert" => tls_cert = Some(PathBuf::from(next_val()?)),
            "--tls-key" => tls_key = Some(PathBuf::from(next_val()?)),
            "--tls-trust-bundle" => tls_trust_bundle = Some(PathBuf::from(next_val()?)),
            "--tls-trust-domain" => tls_trust_domain = Some(next_val()?),
            "--tls-region" => tls_region = Some(next_val()?),
            "--tls-log-shard" => tls_log_shard = Some(next_val()?),
            "--shard" => shards.push(next_val()?),
            "--membership-addr" => {
                let raw_list = next_val()?;
                let mut added = 0usize;
                for part in raw_list.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        return Err(format!(
                            "invalid --membership-addr `{raw_list}`: empty address segment"
                        ));
                    }
                    membership_addrs.push(trimmed.to_owned());
                    added += 1;
                }
                if added == 0 {
                    return Err("invalid --membership-addr: value must not be empty".into());
                }
            }
            "--data-addr" => {
                let raw_list = next_val()?;
                for part in raw_list.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        return Err(format!(
                            "invalid --data-addr `{raw_list}`: empty address segment"
                        ));
                    }
                    data_addrs.push(trimmed.to_owned());
                }
            }
            "--log" => log = Some(next_val()?),
            "--scheduler" => scheduler = Some(next_val()?),
            "--state-dir" => state_dir = Some(PathBuf::from(next_val()?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_val()?)),
            "--api-key" => api_key = Some(next_val()?),
            "--api-key-file" => api_key_file = Some(PathBuf::from(next_val()?)),
            "--peer-key-file" => peer_key_file = Some(PathBuf::from(next_val()?)),
            "--tunnel-key-file" | "--tunnel-token-key-file" => {
                tunnel_token_key_file = Some(PathBuf::from(next_val()?))
            }
            "--allow-unauthenticated" => allow_unauthenticated = true,
            "--enable-batch-tier" => enable_batch_tier = true,
            "--ingress-signer-token" => ingress_signer_token = Some(next_val()?),
            "--ready-timeout-ms" => {
                let raw_ms = next_val()?;
                ready_timeout_ms = Some(
                    raw_ms
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --ready-timeout-ms `{raw_ms}`"))?,
                );
            }
            "--batch-window-ms" => {
                let raw_ms = next_val()?;
                batch_window_ms = Some(
                    raw_ms
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --batch-window-ms `{raw_ms}`"))?,
                );
            }
            "--apps-domain" => apps_domain = Some(next_val()?),
            "--blob-dir" => blob_dir = Some(PathBuf::from(next_val()?)),
            "--image-alias" => image_aliases.push(next_val()?),
            other => {
                return Err(format!(
                    "unknown argument `{other}`\n\n{}",
                    usage().trim_end()
                ));
            }
        }
        i += 1;
    }

    let listen = listen.ok_or_else(|| {
        format!(
            "missing required `--listen <host:port>`\n\n{}",
            usage().trim_end()
        )
    })?;
    if rpc_tls_cert.is_some() != rpc_tls_key.is_some() {
        return Err("must specify both `--rpc-tls-cert` and `--rpc-tls-key` together".to_owned());
    }
    if rpc_tls_cert.is_some() && rpc_listen.is_none() {
        return Err("`--rpc-tls-cert` and `--rpc-tls-key` require `--rpc-listen`".to_owned());
    }
    if enroll_mtls_listen.is_some() && enroll_listen.is_none() {
        return Err("`--enroll-mtls-listen` requires `--enroll-listen`".to_owned());
    }
    if enroll_addr_file.is_some() && enroll_listen.is_none() {
        return Err("`--enroll-addr-file` requires `--enroll-listen`".to_owned());
    }
    if enroll_mtls_addr_file.is_some() && enroll_mtls_listen.is_none() {
        return Err("`--enroll-mtls-addr-file` requires `--enroll-mtls-listen`".to_owned());
    }
    if blob_dir.is_none() && !image_aliases.is_empty() {
        return Err("`--image-alias` requires `--blob-dir`".to_owned());
    }
    if shards.is_empty()
        && membership_addrs.is_empty()
        && log.is_none()
        && scheduler.is_none()
        && state_dir.is_none()
    {
        return Err(format!(
            "must specify at least one of `--membership-addr`, `--shard`, `--log`, `--scheduler`, or `--state-dir`\n\n{}",
            usage().trim_end()
        ));
    }

    if api_key.is_some() && api_key_file.is_some() {
        return Err("pass only one of `--api-key` and `--api-key-file`".to_owned());
    }

    let any_required_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

    let tls = if any_required_tls {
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
        let region = tls_region.ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_owned()
        })?;
        if cert_path.as_os_str().is_empty()
            || key_path.as_os_str().is_empty()
            || trust_bundle_path.as_os_str().is_empty()
            || trust_domain.trim().is_empty()
            || region.trim().is_empty()
        {
            return Err("all --tls-* flag values must be non-empty".to_owned());
        }
        let log_shard = match tls_log_shard {
            Some(s) if s.trim().is_empty() => {
                return Err("--tls-log-shard must be non-empty".to_owned());
            }
            Some(s) => s,
            None => DEFAULT_TLS_LOG_SHARD.to_owned(),
        };
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            log_shard,
        })
    } else if tls_log_shard.is_some() {
        return Err(
            "--tls-log-shard requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region"
                .to_owned(),
        );
    } else {
        None
    };

    Ok(ParseOutcome::Run(Box::new(CliArgs {
        listen,
        internal_listen,
        internal_addr_file,
        enroll_listen,
        enroll_mtls_listen,
        enroll_trust_domain,
        enroll_region,
        enroll_scheduler_addr,
        enroll_api_url,
        enroll_addr_file,
        enroll_mtls_addr_file,
        rpc_listen,
        rpc_tls_cert,
        rpc_tls_key,
        tls,
        shards,
        membership_addrs,
        data_addrs,
        log,
        scheduler,
        state_dir,
        addr_file,
        api_key,
        api_key_file,
        peer_key_file,
        tunnel_token_key_file,
        allow_unauthenticated,
        enable_batch_tier,
        ingress_signer_token,
        ready_timeout_ms,
        batch_window_ms,
        apps_domain,
        blob_dir,
        image_aliases,
    })))
}

fn build_spec_store(
    blob_dir: &Path,
    image_aliases: &[String],
) -> Result<(SpecStore, Arc<LocalDirStore>), String> {
    let store = Arc::new(
        LocalDirStore::open(blob_dir)
            .map_err(|e| format!("failed to open --blob-dir `{}`: {e}", blob_dir.display()))?,
    );
    let blob_store: Arc<dyn rvisor_blob::BlobStore> = store.clone();
    let mut specs = SpecStore::new(blob_store);
    for raw in image_aliases {
        let (name, image) = parse_image_alias(raw)?;
        specs = specs.with_image_alias(name, image)?;
    }
    Ok((specs, store))
}

fn parse_shard_spec(spec: &str) -> Result<ShardEndpoint, String> {
    let (id_str, addrs_raw) = spec.split_once('=').ok_or_else(|| {
        format!("invalid --shard `{spec}`: expected `<shard_id>=<host:port>[,<replica>...]`")
    })?;
    let shard_id = id_str
        .trim()
        .parse::<ShardId>()
        .map_err(|_| format!("invalid shard id in `--shard {spec}`"))?;

    let mut addrs = Vec::new();
    for part in addrs_raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resolved = resolve_socket_addrs(trimmed, "--shard")?;
        addrs.push(resolved[0]);
    }
    if addrs.is_empty() {
        return Err(format!("missing shard address in `--shard {spec}`"));
    }
    Ok(ShardEndpoint::replicated(shard_id, addrs))
}

fn resolve_socket_addrs(raw: &str, label: &str) -> Result<Vec<SocketAddr>, String> {
    let mut addrs: Vec<SocketAddr> = raw
        .to_socket_addrs()
        .map_err(|e| format!("invalid {label} address `{raw}`: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("could not resolve {label} address `{raw}`"));
    }
    // Prefer IPv4 candidates before IPv6 (e.g. `localhost` -> 127.0.0.1 first) while
    // retaining all resolved addresses for multi-family probing.
    addrs.sort_by_key(|a| a.is_ipv6());
    Ok(addrs)
}

/// Read and validate `--tunnel-token-key-file`: regular file, not a symlink, bounded size,
/// single non-whitespace token of at least [`MIN_TUNNEL_TOKEN_KEY_LEN`] bytes. Errors name
/// the flag and path, never the file contents.
fn read_tunnel_token_key_file(path: &Path) -> Result<Vec<u8>, String> {
    let meta = fs::symlink_metadata(path).map_err(|err| {
        format!(
            "cannot stat --tunnel-token-key-file `{}`: {err}",
            path.display()
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(format!(
            "--tunnel-token-key-file `{}` must not be a symlink",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(format!(
            "--tunnel-token-key-file `{}` must be a regular file",
            path.display()
        ));
    }
    if meta.len() > MAX_TUNNEL_TOKEN_KEY_FILE_BYTES {
        return Err(format!(
            "--tunnel-token-key-file `{}` exceeds {MAX_TUNNEL_TOKEN_KEY_FILE_BYTES} bytes",
            path.display()
        ));
    }
    let file = fs::File::open(path).map_err(|err| {
        format!(
            "cannot read --tunnel-token-key-file `{}`: {err}",
            path.display()
        )
    })?;
    let opened_meta = file.metadata().map_err(|err| {
        format!(
            "cannot stat --tunnel-token-key-file `{}`: {err}",
            path.display()
        )
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(format!(
            "--tunnel-token-key-file `{}` must be a regular file",
            path.display()
        ));
    }
    let mut raw = Vec::new();
    file.take(MAX_TUNNEL_TOKEN_KEY_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| {
            format!(
                "cannot read --tunnel-token-key-file `{}`: {err}",
                path.display()
            )
        })?;
    if raw.len() as u64 > MAX_TUNNEL_TOKEN_KEY_FILE_BYTES {
        return Err(format!(
            "--tunnel-token-key-file `{}` exceeds {MAX_TUNNEL_TOKEN_KEY_FILE_BYTES} bytes",
            path.display()
        ));
    }
    let text = String::from_utf8(raw).map_err(|_| {
        format!(
            "--tunnel-token-key-file `{}` must be valid UTF-8",
            path.display()
        )
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return Err(format!(
            "--tunnel-token-key-file `{}` must hold one key without whitespace",
            path.display()
        ));
    }
    if trimmed.len() < MIN_TUNNEL_TOKEN_KEY_LEN {
        return Err(format!(
            "--tunnel-token-key-file `{}` must be at least {MIN_TUNNEL_TOKEN_KEY_LEN} bytes",
            path.display()
        ));
    }
    Ok(trimmed.as_bytes().to_vec())
}

fn resolve_api_key(cli_key: Option<&str>, env_key: Option<&str>) -> Option<String> {
    cli_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env_key.map(str::trim).filter(|s| !s.is_empty()))
        .map(ToOwned::to_owned)
}

fn validate_api_svid_identity(svid_id: &SvidId, expected_region: &str) -> Result<(), String> {
    let role = svid_id
        .role()
        .map_err(|e| format!("leaf SVID {svid_id} has invalid SPIFFE role: {e}"))?;
    if role.kind() != SvidRoleKind::Api {
        return Err(format!(
            "leaf SVID {svid_id} has role {:?}, expected {:?}",
            role.kind(),
            SvidRoleKind::Api
        ));
    }
    if role.region() != expected_region {
        return Err(format!(
            "leaf SVID {svid_id} has region {:?}, expected {:?}",
            role.region(),
            expected_region
        ));
    }
    Ok(())
}

fn load_and_build_mtls(tls: &TlsCliArgs) -> Result<ApiMtlsRuntime, String> {
    let paths = SvidPemPaths::new(
        &tls.cert_path,
        &tls.key_path,
        &tls.trust_bundle_path,
        &tls.trust_domain,
    );
    let pem = ServicePemBootstrap::load_from_paths(paths, &tls.trust_domain, &tls.region)
        .map_err(|e| format!("failed to load mTLS SVID PEM files: {e}"))?;
    validate_api_svid_identity(&pem.local_svid, &tls.region)?;

    let expected_region = tls.region.clone();
    let reloader = pem
        .reloader()
        .with_expected_role(SvidRoleKind::Api)
        .with_validator(move |leaf, _bundle| {
            validate_api_svid_identity(&leaf.svid_id, &expected_region)
        });

    let resolver = pem.resolver;
    let trust_bundle = pem.trust_bundle;

    let log_connector = Arc::new(
        LogMtlsConnector::from_rotating_stores(
            &tls.trust_domain,
            &tls.region,
            Some(tls.log_shard.clone()),
            Arc::clone(&resolver),
            trust_bundle.clone(),
        )
        .map_err(|e| format!("failed to build log mTLS connector: {e}"))?,
    );

    let worker_connector = Arc::new(
        ApiMtlsConnector::new(
            ApiMtlsConfig::new(
                &tls.trust_domain,
                Arc::clone(&resolver),
                trust_bundle.clone(),
            )
            .with_region(&tls.region),
        )
        .map_err(|e| format!("failed to build worker mTLS connector: {e}"))?,
    );

    let internal_listener_config = ApiMtlsConfig::new(
        &tls.trust_domain,
        Arc::clone(&resolver),
        trust_bundle.clone(),
    )
    .with_region(&tls.region);

    let membership_connector = Arc::new(
        MembershipMtlsConnector::from_rotating_stores(
            &tls.trust_domain,
            &tls.region,
            resolver,
            trust_bundle,
        )
        .map_err(|e| format!("failed to build membership mTLS connector: {e}"))?,
    );

    Ok(ApiMtlsRuntime {
        log_connector,
        worker_connector,
        membership_connector,
        internal_listener_config,
        reloader,
    })
}

fn build_membership_bridge(
    cli: &CliArgs,
    membership_mtls: Option<Arc<MembershipMtlsConnector>>,
) -> Result<Option<MembershipApiBridge>, String> {
    if cli.membership_addrs.is_empty() {
        return Ok(None);
    }
    let mut addrs = Vec::with_capacity(cli.membership_addrs.len());
    for raw in &cli.membership_addrs {
        let resolved = resolve_socket_addrs(raw, "--membership-addr")?;
        addrs.push(resolved[0]);
    }
    let mut cfg = MembershipApiBridgeConfig::new(addrs);
    if let Some(connector) = membership_mtls {
        cfg = cfg.with_mtls(connector);
    }
    MembershipApiBridge::with_config(cfg)
        .map(Some)
        .map_err(|e| format!("failed to configure membership bridge: {e}"))
}

fn select_backend(
    cli: &CliArgs,
    membership: Option<&MembershipApiBridge>,
    log_mtls: Option<Arc<LogMtlsConnector>>,
) -> Result<ApiBackend, String> {
    if !cli.shards.is_empty() {
        let mut endpoints = Vec::with_capacity(cli.shards.len());
        for spec in &cli.shards {
            endpoints.push(parse_shard_spec(spec)?);
        }
        let batch_window = cli
            .batch_window_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_BATCH_WINDOW);
        let mut ms_cfg = MultiShardConfig::new(endpoints).with_batch_window(batch_window);
        if let Some(connector) = log_mtls {
            ms_cfg = ms_cfg.with_log_mtls(connector);
        }
        return Ok(ApiBackend::MultiShard(ms_cfg));
    }

    if let Some(ref log_raw) = cli.log {
        // Explicit --log ALWAYS talks to the remote LogServer (never falls back to embedded).
        let addrs = resolve_socket_addrs(log_raw, "--log")?;
        let mut chosen = addrs[0];
        if addrs.len() > 1 {
            for &candidate in &addrs {
                let reachable = match &log_mtls {
                    Some(connector) => {
                        probe_remote_log_with_mtls(candidate, SCHEDULER_PROBE_TIMEOUT, connector)
                    }
                    None => probe_remote_log(candidate, SCHEDULER_PROBE_TIMEOUT),
                };
                if reachable {
                    chosen = candidate;
                    break;
                }
            }
        }
        return Ok(match log_mtls {
            Some(connector) => ApiBackend::RemoteLogMtls {
                addr: chosen,
                connector,
            },
            None => ApiBackend::RemoteLog(chosen),
        });
    }

    if let Some(ref sched_raw) = cli.scheduler {
        let addrs = resolve_socket_addrs(sched_raw, "--scheduler")?;
        for &candidate in &addrs {
            let reachable = match &log_mtls {
                Some(connector) => {
                    probe_remote_log_with_mtls(candidate, SCHEDULER_PROBE_TIMEOUT, connector)
                }
                None => probe_remote_log(candidate, SCHEDULER_PROBE_TIMEOUT),
            };
            if reachable {
                return Ok(match log_mtls {
                    Some(connector) => ApiBackend::RemoteLogMtls {
                        addr: candidate,
                        connector,
                    },
                    None => ApiBackend::RemoteLog(candidate),
                });
            }
        }
        if let Some(ref dir) = cli.state_dir {
            let log = ShardLog::open(dir, 0, LeaderTerm(1)).map_err(|e| {
                format!("failed to open local shard log in `{}`: {e}", dir.display())
            })?;
            return Ok(ApiBackend::EmbeddedLog(SharedShardLog::new(log)));
        }
        return Ok(match log_mtls {
            Some(connector) => ApiBackend::RemoteLogMtls {
                addr: addrs[0],
                connector,
            },
            None => ApiBackend::RemoteLog(addrs[0]),
        });
    }

    if let Some(ref dir) = cli.state_dir {
        let log = ShardLog::open(dir, 0, LeaderTerm(1))
            .map_err(|e| format!("failed to open local shard log in `{}`: {e}", dir.display()))?;
        return Ok(ApiBackend::EmbeddedLog(SharedShardLog::new(log)));
    }

    let bridge = membership.expect("validated at least one backend option");
    let batch_window = cli
        .batch_window_ms
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_BATCH_WINDOW);
    let mut ms_cfg = bridge
        .build_multi_shard_config()
        .map_err(|e| format!("failed to discover shard configs from membership: {e}"))?
        .with_batch_window(batch_window);
    if let Some(connector) = log_mtls {
        ms_cfg = ms_cfg.with_log_mtls(connector);
    }
    Ok(ApiBackend::MultiShard(ms_cfg))
}

#[cfg(unix)]
fn register_shutdown_signals(stop: &Arc<AtomicBool>) -> io::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};

    for sig in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, Arc::clone(stop))
            .and_then(|_| signal_hook::flag::register(sig, Arc::clone(stop)))?;
    }
    Ok(())
}

fn write_addr_file_atomic(path: &Path, addr: SocketAddr) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    rvisor_common::fs::write_addr_file(path, addr)
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = match parse_args(&raw_args) {
        Ok(ParseOutcome::Run(c)) => *c,
        Ok(ParseOutcome::Help) => {
            print!("{}", usage());
            return;
        }
        Ok(ParseOutcome::Version) => {
            println!("rvisor-infra-api {BINARY_VERSION_TAG}");
            return;
        }
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
    };

    let listen_addr = match resolve_socket_addrs(&cli.listen, "--listen") {
        Ok(addrs) => addrs[0],
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
    };

    let mtls_runtime = match cli.tls.as_ref() {
        Some(tls) => match load_and_build_mtls(tls) {
            Ok(rt) => Some(rt),
            Err(msg) => {
                eprintln!("rvisor-infra-api: {msg}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let (log_mtls, worker_mtls, membership_mtls, internal_mtls_config, pem_reloader) =
        match mtls_runtime {
            Some(rt) => (
                Some(rt.log_connector),
                Some(rt.worker_connector),
                Some(rt.membership_connector),
                Some(rt.internal_listener_config),
                Some(rt.reloader),
            ),
            None => (None, None, None, None, None),
        };

    let membership = match build_membership_bridge(&cli, membership_mtls) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(1);
        }
    };

    let backend = match select_backend(&cli, membership.as_ref(), log_mtls) {
        Ok(b) => b,
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(1);
        }
    };

    let apps_domain = cli.apps_domain.as_deref().unwrap_or(DEFAULT_APPS_DOMAIN);
    let ingress = match IngressDirectory::new(apps_domain) {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("rvisor-infra-api: invalid --apps-domain `{apps_domain}`: {err}");
            std::process::exit(2);
        }
    };

    let file_api_key = match cli
        .api_key_file
        .as_deref()
        .map(fs::read_to_string)
        .transpose()
    {
        Ok(k) => k,
        Err(err) => {
            eprintln!(
                "rvisor-infra-api: cannot read --api-key-file `{}`: {err}",
                cli.api_key_file
                    .as_deref()
                    .unwrap_or(Path::new(""))
                    .display()
            );
            std::process::exit(2);
        }
    };
    let env_api_key = env::var(ENV_API_KEY).ok();
    let api_key = match file_api_key {
        Some(k) => match resolve_api_key(Some(&k), None) {
            Some(k) if !k.contains(char::is_whitespace) => Some(k),
            _ => {
                eprintln!("rvisor-infra-api: --api-key-file must hold one key without whitespace");
                std::process::exit(2);
            }
        },
        None => resolve_api_key(cli.api_key.as_deref(), env_api_key.as_deref()),
    };
    let peer_key = match cli.peer_key_file.as_deref() {
        None => None,
        Some(path) => match fs::read_to_string(path) {
            Ok(text) => match rvisor_protocol::peer_auth::parse_peer_key(&text) {
                Some(key) => Some(key),
                None => {
                    eprintln!(
                        "rvisor-infra-api: --peer-key-file `{}` must hold one key without whitespace",
                        path.display()
                    );
                    std::process::exit(2);
                }
            },
            Err(err) => {
                eprintln!(
                    "rvisor-infra-api: cannot read --peer-key-file `{}`: {err}",
                    path.display()
                );
                std::process::exit(2);
            }
        },
    };
    let tunnel_token_key = match cli.tunnel_token_key_file.as_deref() {
        None => None,
        Some(path) => match read_tunnel_token_key_file(path) {
            Ok(key) => Some(key),
            Err(msg) => {
                eprintln!("rvisor-infra-api: {msg}");
                std::process::exit(2);
            }
        },
    };
    let internal_addr = match cli
        .internal_listen
        .as_deref()
        .map(|raw| resolve_socket_addrs(raw, "--internal-listen"))
    {
        Some(Ok(addrs)) => addrs[0],
        Some(Err(msg)) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
        None => std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
    };
    let rpc_addr = match cli
        .rpc_listen
        .as_deref()
        .map(|raw| resolve_socket_addrs(raw, "--rpc-listen"))
    {
        Some(Ok(addrs)) => Some(addrs[0]),
        Some(Err(msg)) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
        None => None,
    };
    let enroll_addr = match cli
        .enroll_listen
        .as_deref()
        .map(|raw| resolve_socket_addrs(raw, "--enroll-listen"))
    {
        Some(Ok(addrs)) => Some(addrs[0]),
        Some(Err(msg)) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
        None => None,
    };
    let enroll_mtls_addr = match cli
        .enroll_mtls_listen
        .as_deref()
        .map(|raw| resolve_socket_addrs(raw, "--enroll-mtls-listen"))
    {
        Some(Ok(addrs)) => Some(addrs[0]),
        Some(Err(msg)) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
        None => None,
    };
    let plaintext_internal_addr = internal_mtls_config.is_none().then_some(internal_addr);
    if api_key.is_none()
        && !cli.allow_unauthenticated
        && let Some(exposed) = std::iter::once(listen_addr)
            .chain(rpc_addr)
            .chain(plaintext_internal_addr)
            .chain(enroll_addr)
            .find(|a| !a.ip().is_loopback())
    {
        eprintln!(
            "rvisor-infra-api: refusing to serve {exposed} beyond loopback without an API key; pass --api-key-file, --api-key or RVISOR_API_KEY, or --allow-unauthenticated"
        );
        std::process::exit(2);
    }
    let env_signer_token = env::var(ENV_INGRESS_SIGNER_TOKEN).ok();
    let ingress_signer_token = resolve_api_key(
        cli.ingress_signer_token.as_deref(),
        env_signer_token.as_deref(),
    );
    let mut config = ApiConfig::new(listen_addr, backend)
        .with_api_key(api_key)
        .with_peer_key(peer_key)
        .with_tunnel_token_key(tunnel_token_key)
        .with_ingress_signer_token(ingress_signer_token)
        .with_ingress(ingress)
        .with_ingress_remote_signer(Arc::new(RingIngressRemoteSigner::new()));
    if let Some(ref blob_dir) = cli.blob_dir {
        match build_spec_store(blob_dir, &cli.image_aliases) {
            Ok((specs, store)) => {
                config = config.with_spec_store(specs).with_history_blob_store(store);
            }
            Err(msg) => {
                eprintln!("rvisor-infra-api: {msg}");
                std::process::exit(2);
            }
        }
    }
    config = config.with_internal_listen(internal_addr);
    let control_store_mtls = if !cli.data_addrs.is_empty() {
        if let Some(ref mtls_cfg) = internal_mtls_config {
            match ControlStoreConfig::new(cli.data_addrs.clone()).with_api_mtls(mtls_cfg) {
                Ok(cs_cfg) => cs_cfg.tls_config,
                Err(err) => {
                    eprintln!("rvisor-infra-api: {err}");
                    std::process::exit(1);
                }
            }
        } else {
            None
        }
    } else {
        None
    };
    if let Some(mtls_cfg) = internal_mtls_config {
        config = config.with_internal_mtls(mtls_cfg);
    }
    if let Some(tls_cfg) = control_store_mtls {
        config = config.with_control_store_mtls(tls_cfg);
    }
    if let Some(rpc_addr) = rpc_addr {
        config = config.with_rpc_listen(rpc_addr);
    }
    if let Some(enroll_plain_addr) = enroll_addr {
        let trust_domain = cli
            .enroll_trust_domain
            .as_deref()
            .or_else(|| cli.tls.as_ref().map(|t| t.trust_domain.as_str()))
            .unwrap_or(rvisor_common::worker_config::DEFAULT_TOML_TRUST_DOMAIN);
        let default_region = cli
            .enroll_region
            .as_deref()
            .or_else(|| cli.tls.as_ref().map(|t| t.region.as_str()))
            .unwrap_or("default");
        let authority = match TwoLoopAuthority::new(
            trust_domain,
            now_unix_secs(),
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        ) {
            Ok(a) => Arc::new(RwLock::new(a)),
            Err(err) => {
                eprintln!(
                    "rvisor-infra-api: failed to initialize enrollment CA for trust domain `{trust_domain}`: {err}"
                );
                std::process::exit(1);
            }
        };
        let endpoints = ControlPlaneEndpoints {
            api_internal_url: cli
                .enroll_api_url
                .clone()
                .unwrap_or_else(|| format!("http://{enroll_plain_addr}")),
            scheduler_addr: cli
                .enroll_scheduler_addr
                .clone()
                .or_else(|| cli.scheduler.clone())
                .unwrap_or_default(),
            ..ControlPlaneEndpoints::default()
        };
        let enroll_svc = Arc::new(WorkerEnrollmentService::new(
            authority,
            Arc::new(JoinTokenStore::new()),
            Arc::new(RevocationStore::new(trust_domain)),
            None,
            EnrollmentConfig::new(default_region, endpoints),
        ));
        let mut enroll_cfg = ApiEnrollmentConfig::new(enroll_plain_addr, enroll_svc);
        if let Some(mtls_addr) = enroll_mtls_addr {
            enroll_cfg = enroll_cfg.with_mtls_listen(mtls_addr);
        }
        config = config.with_enrollment(enroll_cfg);
    }
    if let (Some(cert_path), Some(key_path)) = (&cli.rpc_tls_cert, &cli.rpc_tls_key) {
        let cert_pem = match fs::read(cert_path) {
            Ok(b) => b,
            Err(err) => {
                eprintln!(
                    "rvisor-infra-api: failed to read --rpc-tls-cert `{}`: {err}",
                    cert_path.display()
                );
                std::process::exit(1);
            }
        };
        let key_pem = match fs::read(key_path) {
            Ok(b) => b,
            Err(err) => {
                eprintln!(
                    "rvisor-infra-api: failed to read --rpc-tls-key `{}`: {err}",
                    key_path.display()
                );
                std::process::exit(1);
            }
        };
        config = config.with_rpc_tls_pem(cert_pem, key_pem);
    }
    if let Some(worker_mtls) = worker_mtls {
        config = config.with_worker_mtls(worker_mtls);
    }
    if let Some(bridge) = membership {
        config = config.with_membership(bridge);
    }
    if !cli.data_addrs.is_empty() {
        config = config.with_data_addrs(cli.data_addrs);
    }
    config = config.with_batch_tier(cli.enable_batch_tier);
    if let Some(ms) = cli.ready_timeout_ms {
        let timeout = Duration::from_millis(ms);
        config = config
            .with_default_wait_timeout(timeout)
            .with_terminate_wait_timeout(timeout);
    }

    #[cfg(unix)]
    let _pem_reload_handle: Option<rvisor_infra_svid::PemSvidReloadHandle> = match pem_reloader {
        Some(reloader) => match rvisor_infra_svid::spawn_pem_reloader(
            reloader,
            Some(PEM_RELOAD_POLL_INTERVAL),
            |trigger, res| match res {
                Ok(rvisor_infra_svid::PemReloadOutcome::Swapped(svid_id)) => {
                    eprintln!("rvisor-infra-api: {trigger:?} reloaded SVID {svid_id}");
                }
                Ok(rvisor_infra_svid::PemReloadOutcome::Unchanged) => {}
                Err(err) => {
                    eprintln!("rvisor-infra-api: {trigger:?} SVID reload failed: {err}");
                }
            },
        ) {
            Ok(handle) => Some(handle),
            Err(err) => {
                eprintln!("rvisor-infra-api: failed to register SIGHUP SVID reloader: {err}");
                std::process::exit(1);
            }
        },
        None => None,
    };
    #[cfg(not(unix))]
    let _ = pem_reloader;

    #[cfg(unix)]
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    if let Err(err) = register_shutdown_signals(&shutdown_flag) {
        eprintln!("rvisor-infra-api: failed to register shutdown signal handlers: {err}");
        std::process::exit(1);
    }

    let mut server = match ApiServer::start(config) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("rvisor-infra-api: failed to start server on {listen_addr}: {err}");
            std::process::exit(1);
        }
    };

    let bound_addr = server.local_addr();
    if let Some(ref addr_file) = cli.addr_file
        && let Err(err) = write_addr_file_atomic(addr_file, bound_addr)
    {
        eprintln!(
            "rvisor-infra-api: failed to write --addr-file `{}`: {err}",
            addr_file.display()
        );
        std::process::exit(1);
    }
    let internal_bound = server.internal_addr();
    if let Some(ref internal_addr_file) = cli.internal_addr_file
        && let Err(err) = write_addr_file_atomic(internal_addr_file, internal_bound)
    {
        eprintln!(
            "rvisor-infra-api: failed to write --internal-addr-file `{}`: {err}",
            internal_addr_file.display()
        );
        std::process::exit(1);
    }

    println!("listening={bound_addr}");
    println!("internal_listen={internal_bound}");
    if let Some(rpc_bound) = server.rpc_addr() {
        println!("rpc_listen={rpc_bound}");
    }
    if let Some(enroll_bound) = server.enroll_addr() {
        if let Some(ref addr_file) = cli.enroll_addr_file
            && let Err(err) = write_addr_file_atomic(addr_file, enroll_bound)
        {
            eprintln!(
                "rvisor-infra-api: failed to write --enroll-addr-file `{}`: {err}",
                addr_file.display()
            );
            std::process::exit(1);
        }
        println!("enroll_listen={enroll_bound}");
    }
    if let Some(enroll_mtls_bound) = server.enroll_mtls_addr() {
        if let Some(ref addr_file) = cli.enroll_mtls_addr_file
            && let Err(err) = write_addr_file_atomic(addr_file, enroll_mtls_bound)
        {
            eprintln!(
                "rvisor-infra-api: failed to write --enroll-mtls-addr-file `{}`: {err}",
                addr_file.display()
            );
            std::process::exit(1);
        }
        println!("enroll_mtls_listen={enroll_mtls_bound}");
    }
    let _ = io::stdout().flush();

    #[cfg(unix)]
    {
        while !shutdown_flag.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(50));
        }
        server.shutdown();
    }
    #[cfg(not(unix))]
    server.wait();
}

#[cfg(test)]
#[path = "main_test.rs"]
mod tests;
