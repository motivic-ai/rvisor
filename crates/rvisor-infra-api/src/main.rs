#![forbid(unsafe_code)]

//! Standalone CLI entrypoint for `rvisor-infra-api`.
//!
//! Usage:
//! ```sh
//! rvisor-infra-api --listen <host:port> [--log <host:port>] [--scheduler <host:port>] [--state-dir <dir>] [--addr-file <path>] [--api-key <key>]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer, probe_remote_log};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

const SCHEDULER_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const ENV_API_KEY: &str = "RVISOR_API_KEY";

struct CliArgs {
    listen: String,
    log: Option<String>,
    scheduler: Option<String>,
    state_dir: Option<PathBuf>,
    addr_file: Option<PathBuf>,
    api_key: Option<String>,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-api --listen <host:port> [OPTIONS]\n\n\
     Public HTTP/1.1 API v1 front: create/resume ingest and direct terminate routing.\n\n\
     Required options:\n\
       --listen <host:port>      Local TCP address to bind (supports 127.0.0.1:0)\n\n\
     Backend options (provide at least one):\n\
       --log <host:port>         Remote rvisor-infra-log server address (always remote)\n\
       --scheduler <host:port>   Control-plane scheduler/log address (probes RVSC; falls back to --state-dir if non-RVSC)\n\
       --state-dir <dir>         Durable shard-log directory for local/embedded mode\n\n\
     Optional options:\n\
       --addr-file <path>        Atomically write bound <host:port> address to file\n\
       --api-key <key>           Require Authorization: Bearer <key> on /v1/* (overrides RVISOR_API_KEY)\n\
       -h, --help                Print this help message and exit\n"
}

fn parse_args(args: &[String]) -> Result<Option<CliArgs>, String> {
    let mut listen: Option<String> = None;
    let mut log: Option<String> = None;
    let mut scheduler: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut api_key: Option<String> = None;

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
            "--log" => log = Some(next_val()?),
            "--scheduler" => scheduler = Some(next_val()?),
            "--state-dir" => state_dir = Some(PathBuf::from(next_val()?)),
            "--addr-file" => addr_file = Some(PathBuf::from(next_val()?)),
            "--api-key" => api_key = Some(next_val()?),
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
    if log.is_none() && scheduler.is_none() && state_dir.is_none() {
        return Err(format!(
            "must specify at least one of `--log`, `--scheduler`, or `--state-dir`\n\n{}",
            usage().trim_end()
        ));
    }

    Ok(Some(CliArgs {
        listen,
        log,
        scheduler,
        state_dir,
        addr_file,
        api_key,
    }))
}

fn resolve_socket_addr(raw: &str, label: &str) -> Result<SocketAddr, String> {
    raw.to_socket_addrs()
        .map_err(|e| format!("invalid {label} address `{raw}`: {e}"))?
        .next()
        .ok_or_else(|| format!("could not resolve {label} address `{raw}`"))
}

fn select_backend(cli: &CliArgs) -> Result<ApiBackend, String> {
    if let Some(ref log_raw) = cli.log {
        // Explicit --log ALWAYS talks to the remote LogServer (never falls back to embedded).
        let addr = resolve_socket_addr(log_raw, "--log")?;
        return Ok(ApiBackend::RemoteLog(addr));
    }

    if let Some(ref sched_raw) = cli.scheduler {
        let addr = resolve_socket_addr(sched_raw, "--scheduler")?;
        if probe_remote_log(addr, SCHEDULER_PROBE_TIMEOUT) {
            return Ok(ApiBackend::RemoteLog(addr));
        }
        if let Some(ref dir) = cli.state_dir {
            let log = ShardLog::open(dir, 0, LeaderTerm(1)).map_err(|e| {
                format!("failed to open local shard log in `{}`: {e}", dir.display())
            })?;
            return Ok(ApiBackend::EmbeddedLog(SharedShardLog::new(log)));
        }
        return Ok(ApiBackend::RemoteLog(addr));
    }

    let dir = cli
        .state_dir
        .as_ref()
        .expect("validated at least one backend option");
    let log = ShardLog::open(dir, 0, LeaderTerm(1))
        .map_err(|e| format!("failed to open local shard log in `{}`: {e}", dir.display()))?;
    Ok(ApiBackend::EmbeddedLog(SharedShardLog::new(log)))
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

    let listen_addr = match resolve_socket_addr(&cli.listen, "--listen") {
        Ok(a) => a,
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(2);
        }
    };

    let backend = match select_backend(&cli) {
        Ok(b) => b,
        Err(msg) => {
            eprintln!("rvisor-infra-api: {msg}");
            std::process::exit(1);
        }
    };

    let api_key = cli.api_key.or_else(|| env::var(ENV_API_KEY).ok());
    let config = ApiConfig::new(listen_addr, backend).with_api_key(api_key);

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
    let _ = io::stdout().flush();

    server.wait();
}
