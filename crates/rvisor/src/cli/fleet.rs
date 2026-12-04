//! CLI handlers for `rvisor worker join`, `rvisor admin release`, `rvisor admin worker`,
//! `rvisor admin control-plane`, and `rvisor admin fleet`.

use std::fs;
use std::path::{Path, PathBuf};

use rvisor_common::base64;
use rvisor_common::clock::{Clock, SystemClock};

use crate::fleet::{
    FleetConfig, ObservedFleet, SshRunner, SshTarget, build_worker_join_cmd, compute_fleet_diff,
    draft_fleet_config, write_local_cli_config,
};
use crate::json::{JsonObject, JsonValue};
use crate::release::{
    ReleaseSource, S3Credentials, S3Location, SigV4Timestamp, generate_ed25519_keypair,
    normalize_arch, package_release_dir, upload_release_http,
};
use crate::util::write_file_atomic;
use crate::worker_join::{
    DEFAULT_SVID_DIR, DEFAULT_WORKER_CONFIG_PATH, JoinAuth, SuperviseMode, WorkerJoinOptions,
    execute_worker_join,
};

use super::args::{CliExit, EXIT_OK, GlobalOpts, next_value, try_consume_global};
use super::help::print_subcommand_help;

/// Dispatch `rvisor worker <verb>`.
pub(crate) fn cmd_worker(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("worker");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("worker");
            Ok(EXIT_OK)
        }
        "join" => cmd_worker_join(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `worker` subcommand `{other}` (expected `join`)"
        ))),
    }
}

fn cmd_worker_join(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut config_path = PathBuf::from(DEFAULT_WORKER_CONFIG_PATH);
    let mut svid_dir = PathBuf::from(DEFAULT_SVID_DIR);
    let mut api_internal_url = String::new();
    let mut join_token: Option<String> = None;
    let mut join_token_stdin = false;
    let mut attestation: Option<String> = None;
    let mut region = "default".to_owned();
    let mut az = String::new();
    let mut spot = false;
    let mut private_addr: Option<String> = None;
    let mut advertise_addr: Option<String> = None;
    let mut supervise = SuperviseMode::Auto;
    let mut unit_out_dir: Option<PathBuf> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("worker-join");
                return Ok(EXIT_OK);
            }
            "--config" => config_path = PathBuf::from(next_value(args, &mut i, "--config")?),
            "--svid-dir" => svid_dir = PathBuf::from(next_value(args, &mut i, "--svid-dir")?),
            "--api-internal-url" => {
                api_internal_url = next_value(args, &mut i, "--api-internal-url")?;
            }
            "--join-token" => join_token = Some(next_value(args, &mut i, "--join-token")?),
            "--join-token-stdin" => join_token_stdin = true,
            "--attestation" => attestation = Some(next_value(args, &mut i, "--attestation")?),
            "--region" => region = next_value(args, &mut i, "--region")?,
            "--az" => az = next_value(args, &mut i, "--az")?,
            "--spot" => spot = true,
            "--private-addr" => private_addr = Some(next_value(args, &mut i, "--private-addr")?),
            "--advertise-addr" => {
                advertise_addr = Some(next_value(args, &mut i, "--advertise-addr")?);
            }
            "--supervise" => {
                let raw = next_value(args, &mut i, "--supervise")?;
                supervise = SuperviseMode::parse(&raw).map_err(CliExit::usage)?;
            }
            "--unit-out-dir" => {
                unit_out_dir = Some(PathBuf::from(next_value(args, &mut i, "--unit-out-dir")?));
            }
            "--dry-run" => dry_run = true,
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `worker join`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if api_internal_url.is_empty()
        && let Some(u) = global.url.as_deref()
    {
        api_internal_url = u.to_owned();
    }
    if join_token_stdin {
        if join_token.is_some() || attestation.is_some() {
            return Err(CliExit::usage(
                "specify only one of `--join-token`, `--join-token-stdin`, or `--attestation`",
            ));
        }
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| CliExit::err(format!("failed to read join token from stdin: {e}")))?;
        let trimmed = line.trim().to_owned();
        if trimmed.is_empty() {
            return Err(CliExit::usage(
                "`--join-token-stdin` received an empty token on stdin",
            ));
        }
        join_token = Some(trimmed);
    }
    let auth = match (join_token, attestation) {
        (Some(tok), None) => JoinAuth::Token(tok),
        (None, Some(att)) => JoinAuth::Attestation(att),
        (Some(_), Some(_)) => {
            return Err(CliExit::usage(
                "specify either `--join-token` or `--attestation`, not both",
            ));
        }
        (None, None) => {
            return Err(CliExit::usage(
                "missing `--join-token rvj_...`, `--join-token-stdin`, or `--attestation aws|gcp`",
            ));
        }
    };

    let opts = WorkerJoinOptions {
        api_internal_url,
        auth,
        config_path,
        svid_dir,
        region,
        az,
        spot,
        private_addr,
        advertise_addr,
        supervise,
        unit_out_dir,
        dry_run,
    };
    let result = execute_worker_join(&opts, None).map_err(CliExit::err)?;

    if global.json {
        let mut obj = JsonObject::new();
        obj.insert("worker_id".into(), JsonValue::from(result.worker_id));
        obj.insert("dry_run".into(), JsonValue::from(result.dry_run));
        obj.insert(
            "supervise".into(),
            JsonValue::from(result.effective_supervise.as_str()),
        );
        obj.insert(
            "written_paths".into(),
            JsonValue::Array(
                result
                    .written_paths
                    .iter()
                    .map(|p| JsonValue::from(p.display().to_string()))
                    .collect(),
            ),
        );
        obj.insert(
            "worker_toml".into(),
            JsonValue::from(result.config.to_toml()),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else if result.dry_run {
        println!(
            "dry-run: would enroll worker `{}` (region={}, supervise={})",
            result.worker_id,
            result.config.region,
            result.effective_supervise.as_str()
        );
        println!("{}", result.config.to_toml());
    } else {
        println!(
            "enrolled worker `{}` (region={}, supervise={})",
            result.worker_id,
            result.config.region,
            result.effective_supervise.as_str()
        );
        for p in &result.written_paths {
            println!("  wrote {}", p.display());
        }
    }
    Ok(EXIT_OK)
}

/// Dispatch `rvisor admin release <verb>`.
pub(crate) fn cmd_admin_release(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("admin-release");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("admin-release");
            Ok(EXIT_OK)
        }
        "publish" => cmd_release_publish(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `admin release` subcommand `{other}` (expected `publish`)"
        ))),
    }
}

fn cmd_release_publish(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut version = String::new();
    let mut source_dir: Option<PathBuf> = None;
    let mut arch = normalize_arch(std::env::consts::ARCH)
        .unwrap_or("x86_64")
        .to_owned();
    let mut s3_uri: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut region: Option<String> = None;
    let mut path_style = false;
    let mut signing_key_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-release");
                return Ok(EXIT_OK);
            }
            "--version" => version = next_value(args, &mut i, "--version")?,
            "--dir" => source_dir = Some(PathBuf::from(next_value(args, &mut i, "--dir")?)),
            "--arch" => {
                let raw = next_value(args, &mut i, "--arch")?;
                arch = normalize_arch(&raw).map_err(CliExit::usage)?.to_owned();
            }
            "--s3" => s3_uri = Some(next_value(args, &mut i, "--s3")?),
            "--endpoint" => endpoint = Some(next_value(args, &mut i, "--endpoint")?),
            "--region" => region = Some(next_value(args, &mut i, "--region")?),
            "--path-style" => path_style = true,
            "--signing-key" => {
                signing_key_path = Some(PathBuf::from(next_value(args, &mut i, "--signing-key")?));
            }
            "--out-dir" => {
                out_dir = Some(PathBuf::from(next_value(args, &mut i, "--out-dir")?));
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin release publish`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if version.trim().is_empty() {
        return Err(CliExit::usage("missing required `--version <v>`"));
    }
    let Some(dir) = source_dir else {
        return Err(CliExit::usage("missing required `--dir <path>`"));
    };

    let (pkcs8_key, generated_ephemeral) = match signing_key_path {
        Some(path) => (load_signing_key(&path).map_err(CliExit::err)?, false),
        None => {
            let (k, _) = generate_ed25519_keypair().map_err(CliExit::err)?;
            (k, true)
        }
    };

    let pkg = package_release_dir(
        &version,
        &arch,
        &dir,
        &pkcs8_key,
        SystemClock.now_unix_ms(),
        out_dir.as_deref(),
    )
    .map_err(CliExit::err)?;

    let mut uploaded_keys: Vec<String> = Vec::new();
    if let Some(uri) = s3_uri.as_deref() {
        let src = ReleaseSource::parse(uri, region.as_deref(), endpoint.as_deref())
            .map_err(CliExit::usage)?;
        let ReleaseSource::S3 {
            bucket,
            region: s3_region,
            endpoint: s3_ep,
            ..
        } = &src
        else {
            return Err(CliExit::usage(format!(
                "`--s3` must be an `s3://bucket[/prefix]` URI (got `{uri}`)"
            )));
        };
        let key_prefix = src.release_subpath(&version, &arch);
        let loc = S3Location {
            bucket: bucket.clone(),
            region: s3_region.clone(),
            endpoint: s3_ep.clone(),
            path_style: path_style || s3_ep.is_some(),
        };
        let creds = S3Credentials::from_env().map_err(CliExit::err)?;
        let ts = SigV4Timestamp::now();
        uploaded_keys = upload_release_http(&loc, &key_prefix, &pkg.files, &creds, &ts)
            .map_err(CliExit::err)?;
    }

    if global.json {
        let mut obj = JsonObject::new();
        obj.insert("version".into(), JsonValue::from(pkg.manifest.version));
        obj.insert("arch".into(), JsonValue::from(pkg.manifest.arch));
        obj.insert(
            "artifact_count".into(),
            JsonValue::from(pkg.manifest.artifacts.len() as u64),
        );
        obj.insert(
            "public_key_ed25519_b64".into(),
            JsonValue::from(pkg.manifest.public_key_ed25519_b64),
        );
        obj.insert("ephemeral_key".into(), JsonValue::from(generated_ephemeral));
        obj.insert(
            "uploaded_keys".into(),
            JsonValue::Array(
                uploaded_keys
                    .iter()
                    .map(|k| JsonValue::from(k.as_str()))
                    .collect(),
            ),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else {
        println!(
            "packaged release v{} ({}) with {} artifact(s)",
            pkg.manifest.version,
            pkg.manifest.arch,
            pkg.manifest.artifacts.len()
        );
        println!("  public_key: {}", pkg.manifest.public_key_ed25519_b64);
        if let Some(out) = out_dir {
            println!(
                "  local_dir:  {}",
                out.join("releases").join(&version).join(&arch).display()
            );
        }
        if !uploaded_keys.is_empty() {
            println!("  uploaded {} object(s) to S3", uploaded_keys.len());
        }
    }
    Ok(EXIT_OK)
}

/// Dispatch `rvisor admin worker <ls|drain|uncordon|rm|onboard-ssh>` while preserving
/// bare `rvisor admin workers [--json]` compatibility.
pub(crate) fn cmd_admin_worker(
    global: &mut GlobalOpts,
    args: &[String],
    list_workers_fn: fn(&mut GlobalOpts, &[String]) -> Result<i32, CliExit>,
) -> Result<i32, CliExit> {
    let Some((first, rest)) = args.split_first() else {
        return list_workers_fn(global, args);
    };
    match first.as_str() {
        "ls" | "list" => list_workers_fn(global, rest),
        "drain" => cmd_worker_lifecycle(global, "drain", rest),
        "uncordon" => cmd_worker_lifecycle(global, "uncordon", rest),
        "rm" | "remove" => cmd_worker_lifecycle(global, "rm", rest),
        "onboard-ssh" => cmd_worker_onboard_ssh(global, rest),
        "-h" | "--help" | "help" => {
            print_subcommand_help("workers");
            Ok(EXIT_OK)
        }
        _ if first.starts_with('-') => list_workers_fn(global, args),
        other => Err(CliExit::usage(format!(
            "unknown `admin worker` subcommand `{other}` (expected `ls`, `drain`, `uncordon`, `rm`, or `onboard-ssh`)"
        ))),
    }
}

fn cmd_worker_lifecycle(
    global: &mut GlobalOpts,
    action: &str,
    args: &[String],
) -> Result<i32, CliExit> {
    let mut worker_id: Option<String> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("workers");
                return Ok(EXIT_OK);
            }
            "--dry-run" => dry_run = true,
            arg if !arg.starts_with('-') && worker_id.is_none() => {
                worker_id = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin worker {action}`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let Some(id) = worker_id else {
        return Err(CliExit::usage(format!(
            "usage: rvisor admin worker {action} <worker_id> [--dry-run]"
        )));
    };
    if dry_run {
        if global.json {
            let mut obj = JsonObject::new();
            obj.insert("action".into(), JsonValue::from(action));
            obj.insert("worker_id".into(), JsonValue::from(id));
            obj.insert("dry_run".into(), JsonValue::from(true));
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            println!("dry-run: would {action} worker `{id}`");
        }
        return Ok(EXIT_OK);
    }
    Err(CliExit::not_implemented(format!(
        "`rvisor admin worker {action} {id}` requires control-plane worker lifecycle route (use `--dry-run` to validate)"
    )))
}

fn cmd_worker_onboard_ssh(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut targets: Vec<SshTarget> = Vec::new();
    let mut region = "default".to_owned();
    let mut spot = false;
    let mut supervise = SuperviseMode::Auto;
    let mut api_internal_url = String::new();
    let mut join_token: Option<String> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("workers");
                return Ok(EXIT_OK);
            }
            "--region" => region = next_value(args, &mut i, "--region")?,
            "--spot" => spot = true,
            "--supervise" => {
                let raw = next_value(args, &mut i, "--supervise")?;
                supervise = SuperviseMode::parse(&raw).map_err(CliExit::usage)?;
            }
            "--api-internal-url" => {
                api_internal_url = next_value(args, &mut i, "--api-internal-url")?;
            }
            "--join-token" => join_token = Some(next_value(args, &mut i, "--join-token")?),
            "--dry-run" => dry_run = true,
            arg if !arg.starts_with('-') => {
                targets.push(SshTarget::parse(arg).map_err(CliExit::usage)?);
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin worker onboard-ssh`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if targets.is_empty() {
        return Err(CliExit::usage(
            "usage: rvisor admin worker onboard-ssh <ssh-url>... [--region <r>] [--spot] [--supervise auto|systemd|background] [--dry-run]",
        ));
    }
    if api_internal_url.is_empty() {
        api_internal_url = global
            .url
            .clone()
            .unwrap_or_else(|| "https://cp.internal:8443".to_owned());
    }

    let join_cmd = build_worker_join_cmd(&api_internal_url, &region, spot, supervise, None, None);

    if dry_run {
        if let Some(tok) = join_token.as_deref() {
            JoinAuth::Token(tok.to_owned())
                .validate()
                .map_err(CliExit::usage)?;
        }
        if global.json {
            let mut obj = JsonObject::new();
            obj.insert("dry_run".into(), JsonValue::from(true));
            obj.insert("region".into(), JsonValue::from(region));
            obj.insert("spot".into(), JsonValue::from(spot));
            obj.insert("supervise".into(), JsonValue::from(supervise.as_str()));
            obj.insert("remote_join_cmd".into(), JsonValue::from(join_cmd));
            obj.insert(
                "targets".into(),
                JsonValue::Array(
                    targets
                        .iter()
                        .map(|t| JsonValue::from(t.to_canonical_string()))
                        .collect(),
                ),
            );
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            println!(
                "dry-run: would onboard {} worker(s) into region `{region}`:",
                targets.len()
            );
            for t in &targets {
                println!("  {} -> {join_cmd}", t.to_canonical_string());
            }
        }
        return Ok(EXIT_OK);
    }

    let Some(token) = join_token else {
        return Err(CliExit::usage(
            "live `admin worker onboard-ssh` requires `--join-token rvj_...` (piped over SSH stdin)",
        ));
    };
    JoinAuth::Token(token.clone())
        .validate()
        .map_err(CliExit::usage)?;
    let stdin_payload = format!("{token}\n");

    let runner = SshRunner::new().map_err(CliExit::err)?;
    for t in &targets {
        runner
            .exec_with_stdin(t, &join_cmd, stdin_payload.as_bytes())
            .map_err(CliExit::err)?;
        if !global.json {
            println!("onboarded worker {}", t.to_canonical_string());
        }
    }
    Ok(EXIT_OK)
}

/// Dispatch `rvisor admin control-plane onboard-ssh ...`.
pub(crate) fn cmd_admin_control_plane(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("admin-control-plane");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("admin-control-plane");
            Ok(EXIT_OK)
        }
        "onboard-ssh" => cmd_cp_onboard_ssh(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `admin control-plane` subcommand `{other}` (expected `onboard-ssh`)"
        ))),
    }
}

fn cmd_cp_onboard_ssh(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut cp_targets: Vec<SshTarget> = Vec::new();
    let mut edge_targets: Vec<SshTarget> = Vec::new();
    let mut region = "default".to_owned();
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-control-plane");
                return Ok(EXIT_OK);
            }
            "--region" => region = next_value(args, &mut i, "--region")?,
            "--edge" => {
                let raw = next_value(args, &mut i, "--edge")?;
                edge_targets.push(SshTarget::parse(&raw).map_err(CliExit::usage)?);
            }
            "--dry-run" => dry_run = true,
            arg if !arg.starts_with('-') => {
                cp_targets.push(SshTarget::parse(arg).map_err(CliExit::usage)?);
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin control-plane onboard-ssh`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if cp_targets.len() != 1 && cp_targets.len() != 3 {
        return Err(CliExit::usage(format!(
            "control-plane onboarding requires 1 or 3 Raft nodes (got {})",
            cp_targets.len()
        )));
    }

    if dry_run {
        if global.json {
            let mut obj = JsonObject::new();
            obj.insert("dry_run".into(), JsonValue::from(true));
            obj.insert("region".into(), JsonValue::from(region));
            obj.insert(
                "control_plane".into(),
                JsonValue::Array(
                    cp_targets
                        .iter()
                        .map(|t| JsonValue::from(t.to_canonical_string()))
                        .collect(),
                ),
            );
            obj.insert(
                "edge".into(),
                JsonValue::Array(
                    edge_targets
                        .iter()
                        .map(|t| JsonValue::from(t.to_canonical_string()))
                        .collect(),
                ),
            );
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            println!(
                "dry-run: would bootstrap {}-node control plane in `{region}` (edge={})",
                cp_targets.len(),
                edge_targets.len()
            );
        }
        return Ok(EXIT_OK);
    }

    Err(CliExit::not_implemented(format!(
        "live `rvisor admin control-plane onboard-ssh` for {}-node control plane in `{region}` is not yet wired to remote installation (use `--dry-run` to validate topology)",
        cp_targets.len()
    )))
}

/// Dispatch `rvisor admin fleet <probe|diff|apply|status|login>`.
pub(crate) fn cmd_admin_fleet(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("admin-fleet");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("admin-fleet");
            Ok(EXIT_OK)
        }
        "probe" => cmd_fleet_probe(global, rest),
        "diff" => cmd_fleet_diff(global, rest),
        "apply" => cmd_fleet_apply(global, rest),
        "status" => cmd_fleet_status(global, rest),
        "login" => cmd_fleet_login(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `admin fleet` subcommand `{other}` (expected `probe`, `diff`, `apply`, `status`, or `login`)"
        ))),
    }
}

fn cmd_fleet_probe(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut targets: Vec<SshTarget> = Vec::new();
    let mut from_file: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut fleet_name = "default".to_owned();
    let mut region = "us-east-1".to_owned();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-fleet");
                return Ok(EXIT_OK);
            }
            "--from-file" => {
                from_file = Some(PathBuf::from(next_value(args, &mut i, "--from-file")?));
            }
            "--out" => out_path = Some(PathBuf::from(next_value(args, &mut i, "--out")?)),
            "--name" => fleet_name = next_value(args, &mut i, "--name")?,
            "--region" => region = next_value(args, &mut i, "--region")?,
            arg if !arg.starts_with('-') => {
                targets.push(SshTarget::parse(arg).map_err(CliExit::usage)?);
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin fleet probe`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if let Some(path) = from_file {
        let content = fs::read_to_string(&path).map_err(|e| {
            CliExit::err(format!(
                "failed to read hosts file `{}`: {e}",
                path.display()
            ))
        })?;
        for line in content.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            targets.push(SshTarget::parse(trimmed).map_err(CliExit::usage)?);
        }
    }

    if targets.is_empty() {
        return Err(CliExit::usage(
            "usage: rvisor admin fleet probe <ssh-url>... [--from-file <hosts.txt>] [--out <fleet.toml>]",
        ));
    }

    let runner = SshRunner::new().map_err(CliExit::err)?;
    let mut probed = Vec::with_capacity(targets.len());
    for target in &targets {
        probed.push(runner.probe_host(target).map_err(CliExit::err)?);
    }

    let drafted = draft_fleet_config(&probed, &fleet_name, &region).map_err(CliExit::err)?;
    let toml = drafted.to_toml();
    if let Some(out) = out_path {
        write_file_atomic(&out, &toml).map_err(CliExit::err)?;
        println!("wrote drafted fleet config to {}", out.display());
    } else {
        print!("{toml}");
    }
    Ok(EXIT_OK)
}

fn cmd_fleet_diff(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let path = parse_single_fleet_path(global, args, "diff")?;
    let Some(path) = path else {
        return Ok(EXIT_OK);
    };
    let cfg = load_fleet_config(&path)?;
    let plan = compute_fleet_diff(&cfg, &ObservedFleet::default()).map_err(CliExit::err)?;
    if global.json {
        println!("{}", plan.to_json_value().to_json_string());
    } else {
        print!("{}", plan.render_human());
    }
    Ok(EXIT_OK)
}

fn cmd_fleet_apply(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut path: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-fleet");
                return Ok(EXIT_OK);
            }
            "--dry-run" => dry_run = true,
            arg if !arg.starts_with('-') && path.is_none() => path = Some(PathBuf::from(arg)),
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin fleet apply`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let Some(path) = path else {
        return Err(CliExit::usage(
            "usage: rvisor admin fleet apply <fleet.toml> [--dry-run]",
        ));
    };
    let cfg = load_fleet_config(&path)?;
    let plan = compute_fleet_diff(&cfg, &ObservedFleet::default()).map_err(CliExit::err)?;

    if dry_run {
        if global.json {
            let mut obj = JsonObject::new();
            obj.insert("dry_run".into(), JsonValue::from(true));
            obj.insert("plan".into(), plan.to_json_value());
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            println!("dry-run apply for fleet `{}`:", cfg.fleet.name);
            print!("{}", plan.render_human());
        }
        return Ok(EXIT_OK);
    }

    if plan.is_noop() {
        println!("fleet `{}` is already converged", cfg.fleet.name);
        return Ok(EXIT_OK);
    }
    Err(CliExit::not_implemented(format!(
        "live `rvisor admin fleet apply` for `{}` is not yet wired to remote execution ({} step(s) planned; use `--dry-run` to preview)",
        cfg.fleet.name,
        plan.steps.len()
    )))
}

fn cmd_fleet_status(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let path = parse_single_fleet_path(global, args, "status")?;
    let Some(path) = path else {
        return Ok(EXIT_OK);
    };
    let cfg = load_fleet_config(&path)?;
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert("name".into(), JsonValue::from(cfg.fleet.name));
        obj.insert("domain".into(), JsonValue::from(cfg.fleet.domain));
        obj.insert(
            "release_version".into(),
            JsonValue::from(cfg.fleet.release_version),
        );
        obj.insert(
            "locales".into(),
            JsonValue::Array(
                cfg.locales
                    .iter()
                    .map(|l| {
                        let mut lo = JsonObject::new();
                        lo.insert("region".into(), JsonValue::from(l.region.as_str()));
                        lo.insert(
                            "control_plane_count".into(),
                            JsonValue::from(l.control_plane.len() as u64),
                        );
                        lo.insert("edge_count".into(), JsonValue::from(l.edge.len() as u64));
                        lo.insert(
                            "worker_count".into(),
                            JsonValue::from(l.workers.len() as u64),
                        );
                        JsonValue::Object(lo)
                    })
                    .collect(),
            ),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else {
        println!(
            "fleet `{}` (v{}, {} locale(s)):",
            cfg.fleet.name,
            cfg.fleet.release_version,
            cfg.locales.len()
        );
        for loc in &cfg.locales {
            println!(
                "  {:<16} cp={} edge={} workers={}",
                loc.region,
                loc.control_plane.len(),
                loc.edge.len(),
                loc.workers.len()
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_fleet_login(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut fleet_path: Option<PathBuf> = None;
    let mut config_out: Option<PathBuf> = None;
    let mut api_url: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-fleet");
                return Ok(EXIT_OK);
            }
            "--config-out" => {
                config_out = Some(PathBuf::from(next_value(args, &mut i, "--config-out")?));
            }
            "--api-url" => api_url = Some(next_value(args, &mut i, "--api-url")?),
            arg if !arg.starts_with('-') && fleet_path.is_none() => {
                fleet_path = Some(PathBuf::from(arg));
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin fleet login`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let Some(fleet_path) = fleet_path else {
        return Err(CliExit::usage(
            "usage: rvisor admin fleet login <fleet.toml> [--config-out <path>]",
        ));
    };
    let cfg = load_fleet_config(&fleet_path)?;

    let resolved_url = if let Some(u) = api_url.or_else(|| global.url.clone()) {
        u
    } else if !cfg.fleet.domain.trim().is_empty() {
        format!("https://api.{}", cfg.fleet.domain.trim())
    } else {
        let host = cfg.locales[0].control_plane[0]
            .effective_advertise_addr()
            .map_err(CliExit::err)?;
        format!("https://{host}:8443")
    };

    let out_path = match config_out {
        Some(p) => p,
        None => default_cli_config_path().map_err(CliExit::err)?,
    };
    write_local_cli_config(&out_path, &cfg, &resolved_url, global.api_key.as_deref())
        .map_err(CliExit::err)?;

    if global.json {
        let mut obj = JsonObject::new();
        obj.insert("fleet".into(), JsonValue::from(cfg.fleet.name));
        obj.insert("api_url".into(), JsonValue::from(resolved_url));
        obj.insert(
            "config_path".into(),
            JsonValue::from(out_path.display().to_string()),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else {
        println!(
            "wrote CLI config for fleet `{}` ({resolved_url}) to {}",
            cfg.fleet.name,
            out_path.display()
        );
    }
    Ok(EXIT_OK)
}

fn parse_single_fleet_path(
    global: &mut GlobalOpts,
    args: &[String],
    sub: &str,
) -> Result<Option<PathBuf>, CliExit> {
    let mut path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("admin-fleet");
                return Ok(None);
            }
            arg if !arg.starts_with('-') && path.is_none() => {
                path = Some(PathBuf::from(arg));
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `admin fleet {sub}`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let Some(p) = path else {
        return Err(CliExit::usage(format!(
            "usage: rvisor admin fleet {sub} <fleet.toml>"
        )));
    };
    Ok(Some(p))
}

fn load_fleet_config(path: &Path) -> Result<FleetConfig, CliExit> {
    let raw = fs::read_to_string(path)
        .map_err(|e| CliExit::err(format!("failed to read `{}`: {e}", path.display())))?;
    let cfg = FleetConfig::parse_toml(&raw).map_err(CliExit::usage)?;
    cfg.validate().map_err(CliExit::usage)?;
    Ok(cfg)
}

fn load_signing_key(path: &Path) -> Result<Vec<u8>, String> {
    let raw = fs::read(path)
        .map_err(|e| format!("failed to read signing key `{}`: {e}", path.display()))?;
    // Accept either raw PKCS#8 DER bytes or standard base64-encoded PKCS#8 text.
    if let Ok(text) = std::str::from_utf8(&raw) {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && let Ok(decoded) = base64::decode_std(trimmed)
        {
            return Ok(decoded);
        }
    }
    Ok(raw)
}

fn default_cli_config_path() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("rvisor").join("config.toml"));
    }
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .ok_or_else(|| {
            "cannot determine config path: neither XDG_CONFIG_HOME nor HOME is set".to_owned()
        })?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("rvisor")
        .join("config.toml"))
}
