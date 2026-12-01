#![forbid(unsafe_code)]

//! Interim HTTP/1.1 build-context upload server example.
//!
//! Build with:
//! `cargo build --release -p rvisor-image --example serve-contexts`
//!
//! Run with:
//! `target/release/examples/serve-contexts --store <dir> --listen <addr>`
//!
//! # Test-only environment overrides
//!
//! The following environment variables are intended **for tests only** (not part of any stable
//! production CLI):
//! - `RVISOR_SERVE_CONTEXTS_MAX_CONNECTIONS`: positive integer overriding
//!   [`server::MAX_CONCURRENT_CONNECTIONS`].
//! - `RVISOR_SERVE_CONTEXTS_READ_TIMEOUT_MS`: positive integer (milliseconds) overriding
//!   [`server::SOCKET_READ_TIMEOUT`].
//! - `RVISOR_SERVE_CONTEXTS_WRITE_TIMEOUT_MS`: positive integer (milliseconds) overriding
//!   [`server::SOCKET_WRITE_TIMEOUT`].
//! - `RVISOR_SERVE_CONTEXTS_MAX_LISTING_JSON_BYTES`: positive integer overriding
//!   [`server::MAX_LISTING_JSON_BYTES`].

mod server;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use server::ServerConfig;

const USAGE: &str = "\
Usage:
  serve-contexts --store <dir> --listen <addr>

(interim) serves build-context upload endpoints over HTTP/1.1 backed by <dir> until killed.
Prints `listening=<ip:port>` on stdout once bound.
Exit status: 0, 1 for a failure, 2 for a bad command line.";

struct Args {
    store: PathBuf,
    listen: String,
}

fn main() -> ExitCode {
    let raw: Result<Vec<String>, _> = env::args_os().skip(1).map(|a| a.into_string()).collect();
    let parsed = match raw {
        Ok(raw) if raw.first().is_some_and(|a| a == "--help" || a == "-h") => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(raw) => parse_args(raw.into_iter()),
        Err(_) => Err("arguments must be UTF-8".to_owned()),
    };
    let args = match parsed {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("serve-contexts: {msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let config = match config_from_env() {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("serve-contexts: {msg}");
            return ExitCode::from(2);
        }
    };
    match server::serve_contexts(&args.store, &args.listen, config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("serve-contexts: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut store = None;
    let mut listen = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--store" => {
                store = Some(PathBuf::from(
                    it.next().ok_or("`--store` requires a value")?,
                ));
            }
            "--listen" => {
                listen = Some(it.next().ok_or("`--listen` requires a value")?);
            }
            flag if flag.starts_with("--") => {
                return Err(format!("`serve-contexts` does not take `{flag}`"));
            }
            _ => return Err(format!("unexpected argument `{arg}`")),
        }
    }
    Ok(Args {
        store: store.ok_or("missing required option `--store <dir>`")?,
        listen: listen.ok_or("missing required option `--listen <addr>`")?,
    })
}

fn config_from_env() -> Result<ServerConfig, String> {
    let mut cfg = ServerConfig::default();
    if let Some(v) = parse_env_pos_usize("RVISOR_SERVE_CONTEXTS_MAX_CONNECTIONS")? {
        cfg.max_connections = v;
    }
    if let Some(ms) = parse_env_pos_u64("RVISOR_SERVE_CONTEXTS_READ_TIMEOUT_MS")? {
        cfg.read_timeout = Duration::from_millis(ms);
    }
    if let Some(ms) = parse_env_pos_u64("RVISOR_SERVE_CONTEXTS_WRITE_TIMEOUT_MS")? {
        cfg.write_timeout = Duration::from_millis(ms);
    }
    if let Some(v) = parse_env_pos_usize("RVISOR_SERVE_CONTEXTS_MAX_LISTING_JSON_BYTES")? {
        cfg.max_listing_json_bytes = v;
    }
    Ok(cfg)
}

fn parse_env_pos_usize(key: &str) -> Result<Option<usize>, String> {
    let Ok(raw) = env::var(key) else {
        return Ok(None);
    };
    let val = raw
        .parse::<usize>()
        .map_err(|_| format!("{key}={raw:?} must be a positive integer"))?;
    if val == 0 {
        return Err(format!("{key} must be at least 1"));
    }
    Ok(Some(val))
}

fn parse_env_pos_u64(key: &str) -> Result<Option<u64>, String> {
    let Ok(raw) = env::var(key) else {
        return Ok(None);
    };
    let val = raw
        .parse::<u64>()
        .map_err(|_| format!("{key}={raw:?} must be a positive integer"))?;
    if val == 0 {
        return Err(format!("{key} must be at least 1"));
    }
    Ok(Some(val))
}
