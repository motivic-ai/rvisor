#![forbid(unsafe_code)]

//! Standalone CLI entrypoint for `rvisor-infra-api`.
//!
//! Usage:
//! ```sh
//! rvisor-infra-api --listen <host:port> [--shard <id>=<host:port>...] [--log <host:port>] [--scheduler <host:port>] [--state-dir <dir>] [--addr-file <path>] [--api-key <key>] [--ingress-signer-token <token>] [--ready-timeout-ms <ms>] [--batch-window-ms <ms>] [--apps-domain <domain>] [--enable-batch-tier] [--blob-dir <dir>] [--image-alias <name>=<blob id hex>...]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::LocalDirStore;
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, DEFAULT_APPS_DOMAIN, DEFAULT_BATCH_WINDOW, IngressDirectory,
    MIN_TUNNEL_TOKEN_KEY_LEN, MembershipApiBridge, MultiShardConfig, RingIngressRemoteSigner,
    ShardEndpoint, SpecStore, parse_image_alias, probe_remote_log,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{LeaderTerm, ShardId};

const SCHEDULER_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const ENV_API_KEY: &str = "RVISOR_API_KEY";
const ENV_INGRESS_SIGNER_TOKEN: &str = "RVISOR_INGRESS_SIGNER_TOKEN";
const MAX_TUNNEL_TOKEN_KEY_FILE_BYTES: u64 = 4096;

struct CliArgs {
    listen: String,
    rpc_listen: Option<String>,
    rpc_tls_cert: Option<PathBuf>,
    rpc_tls_key: Option<PathBuf>,
    shards: Vec<String>,
    membership_addrs: Vec<String>,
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
     tenancy/quotas, alias/ingress directories, read-only /v1/frontend/* surface, and direct terminate routing.\n\n\
     Required options:\n\
       --listen <host:port>               Local TCP address to bind (supports 127.0.0.1:0)\n\n\
     Backend options (provide at least one):\n\
       --membership-addr <host:port>      Replicated C0 membership endpoint (repeatable; discovers shards and serves live workers)\n\
       --shard <id>=<host:port[,...]>     Multi-shard request-log endpoint (repeatable; comma-separated replicas)\n\
       --log <host:port>                  Remote single-shard rvisor-infra-log server address (always remote)\n\
       --scheduler <host:port>            Control-plane scheduler/log address (probes RVSC; falls back to --state-dir if non-RVSC)\n\
       --state-dir <dir>                  Durable shard-log directory for local/embedded mode\n\n\
     Optional options:\n\
       --rpc-listen <host:port>           Enable rvisor-rpc (RVRP) binary SDK edge TCP listener (supports 127.0.0.1:0)\n\
       --rpc-tls-cert <path>              PEM certificate chain for RVRP TLS 1.3 (requires --rpc-listen and --rpc-tls-key)\n\
       --rpc-tls-key <path>               PEM private key for RVRP TLS 1.3 (requires --rpc-listen and --rpc-tls-cert)\n\
       --addr-file <path>                 Atomically write bound <host:port> address to file\n\
       --api-key <key>                    Require Authorization: Bearer <key> on /v1/* and RVRP (overrides RVISOR_API_KEY)\n\
       --api-key-file <path>              Read the API key from a file (trimmed; overrides RVISOR_API_KEY; not with --api-key)\n\
       --peer-key-file <path>             Key shared with workers that signs console requests (one token)\n\
       --tunnel-token-key-file <path>     Key deriving sandbox tunnel tokens (regular file, not symlink, >= 32 bytes; random if omitted)\n\
       --allow-unauthenticated            Serve without a key on a non-loopback address (refused otherwise)\n\
       --ingress-signer-token <token>     Dedicated Bearer token for /v1/internal/ingress/{certs/fetch,sign} (overrides RVISOR_INGRESS_SIGNER_TOKEN)\n\
       --ready-timeout-ms <ms>            Default readiness/terminate wait timeout in milliseconds\n\
       --batch-window-ms <ms>             Multi-shard leader batching window in milliseconds\n\
       --apps-domain <domain>             Platform apps wildcard domain (default: apps.rvisor.local)\n\
       --enable-batch-tier                Accept \"tier\":\"batch\" creates (only once every log replica, scheduler and API front is at or after c468eec)\n\
       --blob-dir <dir>                   Blob directory for specs composed from a create's image/argv/env/tty (the worker's --blob-dir on one machine)\n\
       --image-alias <name>=<blob id hex> Name a create may give as `image` (repeatable; 66 hex digits; requires --blob-dir)\n\
       -h, --help                         Print this help message and exit\n"
}

fn parse_args(args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut listen: Option<String> = None;
    let mut rpc_listen: Option<String> = None;
    let mut rpc_tls_cert: Option<PathBuf> = None;
    let mut rpc_tls_key: Option<PathBuf> = None;
    let mut shards: Vec<String> = Vec::new();
    let mut membership_addrs: Vec<String> = Vec::new();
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
            return Ok(None);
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
            "--rpc-listen" => rpc_listen = Some(next_val()?),
            "--rpc-tls-cert" => rpc_tls_cert = Some(PathBuf::from(next_val()?)),
            "--rpc-tls-key" => rpc_tls_key = Some(PathBuf::from(next_val()?)),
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
            "--log" => log = Some(next_val()?),
            "--scheduler" => scheduler = Some(next_val()?),
            "--state-dir" => state_dir = Some(PathBuf::from(next_val()?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_val()?)),
            "--api-key" => api_key = Some(next_val()?),
            "--api-key-file" => api_key_file = Some(PathBuf::from(next_val()?)),
            "--peer-key-file" => peer_key_file = Some(PathBuf::from(next_val()?)),
            "--tunnel-token-key-file" => tunnel_token_key_file = Some(PathBuf::from(next_val()?)),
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

    Ok(Some(CliArgs {
        listen,
        rpc_listen,
        rpc_tls_cert,
        rpc_tls_key,
        shards,
        membership_addrs,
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
    }))
}

fn build_spec_store(blob_dir: &Path, image_aliases: &[String]) -> Result<SpecStore, String> {
    let store = LocalDirStore::open(blob_dir)
        .map_err(|e| format!("failed to open --blob-dir `{}`: {e}", blob_dir.display()))?;
    let mut specs = SpecStore::new(Arc::new(store));
    for raw in image_aliases {
        let (name, image) = parse_image_alias(raw)?;
        specs = specs.with_image_alias(name, image)?;
    }
    Ok(specs)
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

fn build_membership_bridge(cli: &CliArgs) -> Result<Option<MembershipApiBridge>, String> {
    if cli.membership_addrs.is_empty() {
        return Ok(None);
    }
    let mut addrs = Vec::with_capacity(cli.membership_addrs.len());
    for raw in &cli.membership_addrs {
        let resolved = resolve_socket_addrs(raw, "--membership-addr")?;
        addrs.push(resolved[0]);
    }
    MembershipApiBridge::new(addrs)
        .map(Some)
        .map_err(|e| format!("failed to configure membership bridge: {e}"))
}

fn select_backend(
    cli: &CliArgs,
    membership: Option<&MembershipApiBridge>,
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
        return Ok(ApiBackend::MultiShard(
            MultiShardConfig::new(endpoints).with_batch_window(batch_window),
        ));
    }

    if let Some(ref log_raw) = cli.log {
        // Explicit --log ALWAYS talks to the remote LogServer (never falls back to embedded).
        let addrs = resolve_socket_addrs(log_raw, "--log")?;
        if addrs.len() > 1 {
            for &candidate in &addrs {
                if probe_remote_log(candidate, SCHEDULER_PROBE_TIMEOUT) {
                    return Ok(ApiBackend::RemoteLog(candidate));
                }
            }
        }
        return Ok(ApiBackend::RemoteLog(addrs[0]));
    }

    if let Some(ref sched_raw) = cli.scheduler {
        let addrs = resolve_socket_addrs(sched_raw, "--scheduler")?;
        for &candidate in &addrs {
            if probe_remote_log(candidate, SCHEDULER_PROBE_TIMEOUT) {
                return Ok(ApiBackend::RemoteLog(candidate));
            }
        }
        if let Some(ref dir) = cli.state_dir {
            let log = ShardLog::open(dir, 0, LeaderTerm(1)).map_err(|e| {
                format!("failed to open local shard log in `{}`: {e}", dir.display())
            })?;
            return Ok(ApiBackend::EmbeddedLog(SharedShardLog::new(log)));
        }
        return Ok(ApiBackend::RemoteLog(addrs[0]));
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
    let ms_cfg = bridge
        .build_multi_shard_config()
        .map_err(|e| format!("failed to discover shard configs from membership: {e}"))?
        .with_batch_window(batch_window);
    Ok(ApiBackend::MultiShard(ms_cfg))
}

fn write_addr_file_atomic(path: &Path, addr: SocketAddr) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("api.addr");
    let tmp_name = format!(".{file_name}.tmp.{}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        writeln!(f, "{addr}")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn main() {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = match parse_args(&raw_args) {
        Ok(Some(c)) => c,
        Ok(None) => {
            print!("{}", usage());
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

    let membership = match build_membership_bridge(&cli) {
        Ok(m) => m,
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(1);
        }
    };

    let backend = match select_backend(&cli, membership.as_ref()) {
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
    if api_key.is_none()
        && !cli.allow_unauthenticated
        && let Some(exposed) = std::iter::once(listen_addr)
            .chain(rpc_addr)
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
            Ok(specs) => config = config.with_spec_store(specs),
            Err(msg) => {
                eprintln!("rvisor-infra-api: {msg}");
                std::process::exit(2);
            }
        }
    }
    if let Some(rpc_addr) = rpc_addr {
        config = config.with_rpc_listen(rpc_addr);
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
    if let Some(bridge) = membership {
        config = config.with_membership(bridge);
    }
    config = config.with_batch_tier(cli.enable_batch_tier);
    if let Some(ms) = cli.ready_timeout_ms {
        let timeout = Duration::from_millis(ms);
        config = config
            .with_default_wait_timeout(timeout)
            .with_terminate_wait_timeout(timeout);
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

    println!("listening={bound_addr}");
    if let Some(rpc_bound) = server.rpc_addr() {
        println!("rpc_listen={rpc_bound}");
    }
    let _ = io::stdout().flush();

    server.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_cli_api_key_falls_back_to_env_key() {
        assert_eq!(
            resolve_api_key(Some(""), Some("env-token")),
            Some("env-token".to_owned())
        );
        assert_eq!(
            resolve_api_key(Some("   "), Some("env-token")),
            Some("env-token".to_owned())
        );
        assert_eq!(
            resolve_api_key(Some("cli-token"), Some("env-token")),
            Some("cli-token".to_owned())
        );
        assert_eq!(resolve_api_key(Some(""), Some("  ")), None);
    }

    #[test]
    fn parses_repeatable_shard_flag_and_optional_flags() {
        let args: Vec<String> = vec![
            "--listen",
            "127.0.0.1:0",
            "--shard",
            "0=127.0.0.1:5000",
            "--shard=1=127.0.0.1:5001,127.0.0.1:5002",
            "--ready-timeout-ms",
            "3000",
            "--batch-window-ms",
            "2",
            "--apps-domain",
            "apps.example.test",
            "--ingress-signer-token",
            "signer-cli-tok",
            "--enable-batch-tier",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

        let parsed = parse_args(&args).unwrap().unwrap();
        assert_eq!(parsed.shards.len(), 2);
        assert_eq!(parsed.ready_timeout_ms, Some(3000));
        assert_eq!(parsed.batch_window_ms, Some(2));
        assert!(parsed.enable_batch_tier);
        assert_eq!(parsed.apps_domain.as_deref(), Some("apps.example.test"));
        assert_eq!(
            parsed.ingress_signer_token.as_deref(),
            Some("signer-cli-tok")
        );

        let ep0 = parse_shard_spec(&parsed.shards[0]).unwrap();
        assert_eq!(ep0.shard_id, 0);
        assert_eq!(ep0.addrs.len(), 1);

        let ep1 = parse_shard_spec(&parsed.shards[1]).unwrap();
        assert_eq!(ep1.shard_id, 1);
        assert_eq!(ep1.addrs.len(), 2);
    }

    #[test]
    fn parses_blob_dir_and_repeatable_image_alias() {
        let hex = format!("01{}", "ab".repeat(32));
        let to_args = |v: &[&str]| -> Vec<String> { v.iter().map(|s| (*s).to_owned()).collect() };
        let base = ["--listen", "127.0.0.1:0", "--state-dir", "s"];

        let ubuntu = format!("ubuntu={hex}");
        let bash = format!("--image-alias=library/bash:5={hex}");
        let mut args = to_args(&base);
        args.extend(to_args(&[
            "--blob-dir",
            "b",
            "--image-alias",
            &ubuntu,
            &bash,
        ]));
        let parsed = parse_args(&args).unwrap().unwrap();
        assert_eq!(parsed.blob_dir, Some(PathBuf::from("b")));
        assert_eq!(parsed.image_aliases.len(), 2);
        let (name, image) = parse_image_alias(&parsed.image_aliases[1]).unwrap();
        assert_eq!(name, "library/bash:5");
        assert_eq!(image.digest, [0xab; 32]);

        let mut no_dir = to_args(&base);
        no_dir.extend(to_args(&["--image-alias", &ubuntu]));
        assert!(parse_args(&no_dir).err().unwrap().contains("--blob-dir"));

        for bad in ["ubuntu", "ubuntu=abcd", "ubuntu=zz"] {
            assert!(parse_image_alias(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_repeatable_membership_addr_flag_standalone() {
        let args: Vec<String> = vec![
            "--listen",
            "127.0.0.1:0",
            "--membership-addr",
            "127.0.0.1:7001",
            "--membership-addr=127.0.0.1:7002,127.0.0.1:7003",
        ]
        .into_iter()
        .map(ToOwned::to_owned)
        .collect();

        let parsed = parse_args(&args).unwrap().unwrap();
        assert!(parsed.shards.is_empty());
        assert_eq!(
            parsed.membership_addrs,
            vec!["127.0.0.1:7001", "127.0.0.1:7002", "127.0.0.1:7003"]
        );

        // Empty or comma-only --membership-addr segments must be rejected explicitly.
        for bad in ["", "   ", ",,,", "127.0.0.1:7001,", ",127.0.0.1:7001"] {
            let bad_args: Vec<String> = vec![
                "--listen".to_owned(),
                "127.0.0.1:0".to_owned(),
                "--membership-addr".to_owned(),
                bad.to_owned(),
            ];
            assert!(
                parse_args(&bad_args).is_err(),
                "expected parse error for --membership-addr `{bad}`"
            );
        }
    }

    #[test]
    fn validates_rpc_listen_and_tls_flag_combinations() {
        let to_vec =
            |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };

        let ok_plain = parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state-dir",
            "--rpc-listen",
            "127.0.0.1:0",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(ok_plain.rpc_listen.as_deref(), Some("127.0.0.1:0"));
        assert!(ok_plain.rpc_tls_cert.is_none());
        assert!(ok_plain.rpc_tls_key.is_none());

        let ok_tls = parse_args(&to_vec(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "state-dir",
            "--rpc-listen=127.0.0.1:0",
            "--rpc-tls-cert",
            "cert.pem",
            "--rpc-tls-key",
            "key.pem",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(ok_tls.rpc_tls_cert, Some(PathBuf::from("cert.pem")));
        assert_eq!(ok_tls.rpc_tls_key, Some(PathBuf::from("key.pem")));

        // Cert without key -> rejected.
        assert!(
            parse_args(&to_vec(&[
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "state-dir",
                "--rpc-listen",
                "127.0.0.1:0",
                "--rpc-tls-cert",
                "cert.pem",
            ]))
            .is_err()
        );

        // Key without cert -> rejected.
        assert!(
            parse_args(&to_vec(&[
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "state-dir",
                "--rpc-listen",
                "127.0.0.1:0",
                "--rpc-tls-key",
                "key.pem",
            ]))
            .is_err()
        );

        // Cert + key without --rpc-listen -> rejected.
        assert!(
            parse_args(&to_vec(&[
                "--listen",
                "127.0.0.1:0",
                "--state-dir",
                "state-dir",
                "--rpc-tls-cert",
                "cert.pem",
                "--rpc-tls-key",
                "key.pem",
            ]))
            .is_err()
        );
    }

    #[test]
    fn tunnel_token_key_file_validates_regular_non_symlink_and_min_len() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = env::temp_dir().join(format!(
            "rvisor-api-tunnel-key-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(dir.clone());

        // Valid regular file with trailing newline.
        let good = dir.join("good.key");
        let secret = "0123456789abcdef0123456789abcdef";
        fs::write(&good, format!("{secret}\n")).unwrap();
        assert_eq!(
            read_tunnel_token_key_file(&good).unwrap(),
            secret.as_bytes()
        );

        // Short key rejected without leaking contents.
        let short_secret = "too-short-key-val";
        let short = dir.join("short.key");
        fs::write(&short, format!("{short_secret}\n")).unwrap();
        let err = read_tunnel_token_key_file(&short).unwrap_err();
        assert!(err.contains("--tunnel-token-key-file"), "{err}");
        assert!(!err.contains(short_secret), "error leaked key: {err}");

        // Internal whitespace rejected without leaking contents.
        let ws_secret = "0123456789abcdef 0123456789abcdef";
        let ws = dir.join("ws.key");
        fs::write(&ws, ws_secret).unwrap();
        let err = read_tunnel_token_key_file(&ws).unwrap_err();
        assert!(!err.contains("0123456789abcdef"), "error leaked key: {err}");

        // Directory rejected as non-regular file.
        let err = read_tunnel_token_key_file(&dir).unwrap_err();
        assert!(err.contains("regular file"), "{err}");

        // Symlink rejected on Unix.
        #[cfg(unix)]
        {
            let link = dir.join("link.key");
            std::os::unix::fs::symlink(&good, &link).unwrap();
            let err = read_tunnel_token_key_file(&link).unwrap_err();
            assert!(err.contains("symlink"), "{err}");
        }

        // CLI flag parsing.
        let parsed = parse_args(&[
            "--listen".into(),
            "127.0.0.1:0".into(),
            "--state-dir".into(),
            "s".into(),
            "--tunnel-token-key-file".into(),
            good.to_string_lossy().into_owned(),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(parsed.tunnel_token_key_file, Some(good));
    }
}
