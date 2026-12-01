#![forbid(unsafe_code)]

//! Standalone single-node shard request log server (`rvisor-infra-log`).
//!
//! Usage:
//! ```text
//! rvisor-infra-log --listen <host:port> --state-dir <dir>
//!                  [--addr-file <path>] [--shard-id <u16>]
//!                  [--sync-mode <always|buffered>] [--leader-term <u64>]
//!                  [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem>
//!                   --tls-trust-domain <domain> --tls-region <region>
//!                   [--tls-shard <name>]]
//! ```

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_infra_log::{
    LogMtlsConfig, LogPeerRole, LogServer, ShardLog, ShardLogConfig, SharedShardLog, SyncMode,
};
use rvisor_infra_svid::{
    PemSvidReloader, SvidPemPaths, SvidRole, SvidRoleKind, load_svid_from_pem_files,
};
use rvisor_protocol::{LeaderTerm, ShardId};

#[derive(Clone, Debug, Eq, PartialEq)]
struct TlsCliArgs {
    cert_path: PathBuf,
    key_path: PathBuf,
    trust_bundle_path: PathBuf,
    trust_domain: String,
    region: String,
    shard: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliArgs {
    listen: String,
    state_dir: PathBuf,
    addr_file: Option<PathBuf>,
    shard_id: ShardId,
    sync_mode: SyncMode,
    leader_term: LeaderTerm,
    tls: Option<TlsCliArgs>,
}

#[derive(Debug, Eq, PartialEq)]
enum ParseAction {
    Run(Box<CliArgs>),
    PrintHelp,
}

fn usage() -> &'static str {
    "Usage: rvisor-infra-log --listen <host:port> --state-dir <dir> \
     [--addr-file <path>] [--shard-id <u16>] [--sync-mode <always|buffered>] \
     [--leader-term <u64>] \
     [--tls-cert <pem> --tls-key <pem> --tls-trust-bundle <pem> \
     --tls-trust-domain <domain> --tls-region <region> [--tls-shard <name>]]\n\
     Note: --sync-mode always (default) fsyncs every record; --sync-mode buffered flushes every 25ms to page cache (non-fsynced, for benchmarks)."
}

fn parse_args_from(args: &[String]) -> Result<ParseAction, String> {
    let mut listen: Option<String> = None;
    let mut state_dir: Option<PathBuf> = None;
    let mut addr_file: Option<PathBuf> = None;
    let mut shard_id: ShardId = 0;
    let mut sync_mode = SyncMode::Always;
    let mut leader_term = LeaderTerm(1);

    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_shard: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        let raw = &args[i];
        if raw == "-h" || raw == "--help" {
            return Ok(ParseAction::PrintHelp);
        }

        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw.as_str(), None),
        };

        let mut next_val = |desc: &str| -> Result<String, String> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            i += 1;
            args.get(i)
                .cloned()
                .ok_or_else(|| format!("{flag} requires {desc}"))
        };

        match flag {
            "--listen" => {
                listen = Some(next_val("a <host:port> value")?);
            }
            "--state-dir" => {
                state_dir = Some(PathBuf::from(next_val("a <dir> value")?));
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(next_val("a <path> value")?));
            }
            "--shard-id" => {
                let raw_val = next_val("a <u16> value")?;
                shard_id = raw_val
                    .parse::<ShardId>()
                    .map_err(|e| format!("invalid --shard-id '{raw_val}': {e}"))?;
            }
            "--sync-mode" => {
                let raw_val = next_val("'always' or 'buffered'")?;
                sync_mode = match raw_val.as_str() {
                    "always" => SyncMode::Always,
                    "buffered" => SyncMode::Buffered,
                    other => {
                        return Err(format!(
                            "invalid --sync-mode '{other}' (expected 'always' or 'buffered')"
                        ));
                    }
                };
            }
            "--leader-term" => {
                let raw_val = next_val("a <u64> value")?;
                let term = raw_val
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --leader-term '{raw_val}': {e}"))?;
                leader_term = LeaderTerm(term);
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-trust-bundle" => {
                tls_trust_bundle = Some(PathBuf::from(next_val("a <pem> path")?));
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(next_val("a <domain> value")?);
            }
            "--tls-region" => {
                tls_region = Some(next_val("a <region> value")?);
            }
            "--tls-shard" => {
                let val = next_val("a <name> value")?;
                if val.is_empty() {
                    return Err("--tls-shard must be non-empty".to_string());
                }
                tls_shard = Some(val);
            }
            other => {
                return Err(format!("unknown argument: '{other}'\n{}", usage()));
            }
        }
        i += 1;
    }

    let listen = listen.ok_or_else(|| format!("missing required --listen\n{}", usage()))?;
    let state_dir =
        state_dir.ok_or_else(|| format!("missing required --state-dir\n{}", usage()))?;

    let any_required_tls = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some();

    let tls = if any_required_tls {
        let cert_path = tls_cert.ok_or_else(|| {
            "partial TLS configuration: missing --tls-cert (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let key_path = tls_key.ok_or_else(|| {
            "partial TLS configuration: missing --tls-key (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-bundle (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            "partial TLS configuration: missing --tls-trust-domain (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        let region = tls_region.ok_or_else(|| {
            "partial TLS configuration: missing --tls-region (all of --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region are required)".to_string()
        })?;
        if region.is_empty() {
            return Err("--tls-region must be non-empty".to_string());
        }
        let shard = tls_shard.unwrap_or_else(|| format!("shard-{shard_id}"));
        Some(TlsCliArgs {
            cert_path,
            key_path,
            trust_bundle_path,
            trust_domain,
            region,
            shard,
        })
    } else if tls_shard.is_some() {
        return Err(
            "--tls-shard requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region"
                .to_string(),
        );
    } else {
        None
    };

    Ok(ParseAction::Run(Box::new(CliArgs {
        listen,
        state_dir,
        addr_file,
        shard_id,
        sync_mode,
        leader_term,
        tls,
    })))
}

fn write_addr_file_atomic(path: &Path, addr: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("addr"),
        process::id()
    );
    let tmp_path = path.with_file_name(tmp_name);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        f.write_all(addr.as_bytes())?;
        f.write_all(b"\n")?;
        f.sync_all()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn load_and_build_mtls(tls: &TlsCliArgs) -> Result<(LogMtlsConfig, PemSvidReloader), String> {
    let paths = SvidPemPaths::new(
        &tls.cert_path,
        &tls.key_path,
        &tls.trust_bundle_path,
        &tls.trust_domain,
    );
    let loaded = load_svid_from_pem_files(&paths)
        .map_err(|e| format!("failed to load mTLS SVID PEM files: {e}"))?;

    match loaded.svid_id.role() {
        Ok(SvidRole::Log { region, shard, .. }) => {
            if region != tls.region {
                return Err(format!(
                    "loaded leaf SVID {} has region {:?}, expected {:?}",
                    loaded.svid_id, region, tls.region
                ));
            }
            if shard != tls.shard {
                return Err(format!(
                    "loaded leaf SVID {} has shard {:?}, expected {:?}",
                    loaded.svid_id, shard, tls.shard
                ));
            }
        }
        Ok(other) => {
            return Err(format!(
                "loaded leaf SVID {} has role {:?}, expected {:?}",
                loaded.svid_id,
                other.kind(),
                SvidRoleKind::Log
            ));
        }
        Err(err) => {
            return Err(format!(
                "loaded leaf SVID {} has invalid SPIFFE role: {err}",
                loaded.svid_id
            ));
        }
    }

    let reloader =
        PemSvidReloader::from_loaded(paths, &loaded).with_expected_role(SvidRoleKind::Log);
    let mtls_config = LogMtlsConfig::from_rotating_stores(
        &tls.trust_domain,
        &tls.region,
        Arc::clone(reloader.resolver()),
        reloader.trust_bundle().clone(),
    )
    .with_expected_shard(&tls.shard)
    .with_allowed_roles(LogPeerRole::control_plane());

    Ok((mtls_config, reloader))
}

fn run() -> Result<(), String> {
    let raw_args: Vec<String> = env::args().skip(1).collect();
    let cli = match parse_args_from(&raw_args)? {
        ParseAction::PrintHelp => {
            println!("{}", usage());
            return Ok(());
        }
        ParseAction::Run(cli) => cli,
    };

    let mut cfg = ShardLogConfig::persistent(&cli.state_dir, cli.shard_id, cli.leader_term);
    cfg.sync_mode = cli.sync_mode;

    let log =
        ShardLog::open_with_config(cfg).map_err(|e| format!("failed to open shard log: {e}"))?;
    let shared = SharedShardLog::new(log);

    #[cfg(unix)]
    let mut _sighup_reload_handle: Option<rvisor_infra_svid::PemSvidReloadHandle> = None;

    let server = if let Some(ref tls) = cli.tls {
        let (mtls_config, reloader) = load_and_build_mtls(tls)?;

        #[cfg(unix)]
        {
            let handle =
                rvisor_infra_svid::spawn_sighup_reloader_with_hook(reloader, |res| match res {
                    Ok(svid_id) => {
                        eprintln!("rvisor-infra-log: SIGHUP reloaded SVID {svid_id}");
                    }
                    Err(err) => {
                        eprintln!("rvisor-infra-log: SIGHUP SVID reload failed: {err}");
                    }
                })
                .map_err(|e| format!("failed to register SIGHUP SVID reloader: {e}"))?;
            _sighup_reload_handle = Some(handle);
        }
        #[cfg(not(unix))]
        let _ = reloader;

        LogServer::bind_with_mtls(&cli.listen, shared.clone(), mtls_config)
            .map_err(|e| format!("failed to bind mTLS {}: {e}", cli.listen))?
    } else {
        LogServer::bind(&cli.listen, shared.clone())
            .map_err(|e| format!("failed to bind {}: {e}", cli.listen))?
    };

    let bound = server.local_addr();

    if let Some(addr_file) = &cli.addr_file {
        write_addr_file_atomic(addr_file, &bound.to_string())
            .map_err(|e| format!("failed to write addr file {}: {e}", addr_file.display()))?;
    }

    println!("listening={bound}");
    let _ = io::stdout().flush();

    if cli.sync_mode == SyncMode::Buffered {
        loop {
            thread::sleep(Duration::from_millis(25));
            let _ = shared.flush();
        }
    } else {
        loop {
            thread::park();
        }
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("rvisor-infra-log: {err}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_plaintext_args() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "7",
            "--sync-mode",
            "buffered",
            "--leader-term",
            "4",
        ]))
        .expect("parse plaintext");

        assert_eq!(
            parsed,
            ParseAction::Run(Box::new(CliArgs {
                listen: "127.0.0.1:0".into(),
                state_dir: PathBuf::from("/tmp/log-state"),
                addr_file: None,
                shard_id: 7,
                sync_mode: SyncMode::Buffered,
                leader_term: LeaderTerm(4),
                tls: None,
            }))
        );
    }

    #[test]
    fn parse_tls_args_defaults_shard_from_shard_id() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "3",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-east-1",
        ]))
        .expect("parse tls");

        assert_eq!(
            parsed,
            ParseAction::Run(Box::new(CliArgs {
                listen: "127.0.0.1:0".into(),
                state_dir: PathBuf::from("/tmp/log-state"),
                addr_file: None,
                shard_id: 3,
                sync_mode: SyncMode::Always,
                leader_term: LeaderTerm(1),
                tls: Some(TlsCliArgs {
                    cert_path: PathBuf::from("/etc/rvisor/log.crt"),
                    key_path: PathBuf::from("/etc/rvisor/log.key"),
                    trust_bundle_path: PathBuf::from("/etc/rvisor/bundle.pem"),
                    trust_domain: "rvisor.internal".into(),
                    region: "us-east-1".into(),
                    shard: "shard-3".into(),
                }),
            }))
        );
    }

    #[test]
    fn parse_tls_args_with_explicit_shard() {
        let parsed = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--shard-id",
            "3",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
            "--tls-trust-bundle",
            "/etc/rvisor/bundle.pem",
            "--tls-trust-domain",
            "rvisor.internal",
            "--tls-region",
            "us-east-1",
            "--tls-shard",
            "custom-shard",
        ]))
        .expect("parse tls with explicit shard");

        match parsed {
            ParseAction::Run(cli) => {
                assert_eq!(cli.tls.expect("tls").shard, "custom-shard");
            }
            ParseAction::PrintHelp => panic!("unexpected help"),
        }
    }

    #[test]
    fn parse_rejects_partial_tls_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--tls-cert",
            "/etc/rvisor/log.crt",
            "--tls-key",
            "/etc/rvisor/log.key",
        ]))
        .expect_err("partial tls flags must fail closed");
        assert!(err.contains("partial TLS configuration"), "err={err}");
    }

    #[test]
    fn parse_rejects_tls_shard_without_tls_flags() {
        let err = parse_args_from(&s(&[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            "/tmp/log-state",
            "--tls-shard",
            "shard-0",
        ]))
        .expect_err("--tls-shard without --tls-* must fail closed");
        assert!(err.contains("--tls-shard requires"), "err={err}");
    }

    #[test]
    fn parse_help_returns_print_help() {
        assert_eq!(parse_args_from(&s(&["--help"])), Ok(ParseAction::PrintHelp));
    }
}
