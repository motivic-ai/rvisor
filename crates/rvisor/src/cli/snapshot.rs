use rvisor_sdk::{SnapshotMode, SnapshotRequest, parse_digest, parse_job_id};

use super::args::{CliExit, EXIT_OK, GlobalOpts, next_value, parse_u64, try_consume_global};
use super::help::print_subcommand_help;

pub(crate) fn cmd_snapshot_noun(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("snapshot");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("snapshot");
            Ok(EXIT_OK)
        }
        "create" => cmd_snapshot_create(global, rest),
        "rm" | "delete" => cmd_snapshot_delete(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `snapshot` subcommand `{other}` (expected `create` or `rm`)"
        ))),
    }
}

pub(crate) fn parse_cli_snapshot_mode(raw: &str) -> Result<SnapshotMode, CliExit> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stop" => Ok(SnapshotMode::Stop),
        "live" => Ok(SnapshotMode::Fork),
        "template" => Ok(SnapshotMode::Template),
        other => Err(CliExit::usage(format!(
            "invalid snapshot mode `{other}`: expected `stop`, `live`, or `template`"
        ))),
    }
}

pub(crate) fn format_cli_snapshot_mode(mode: SnapshotMode) -> &'static str {
    match mode {
        SnapshotMode::Stop => "stop",
        SnapshotMode::Fork => "live",
        SnapshotMode::Template => "template",
        SnapshotMode::Pass => "stop",
    }
}

pub(crate) fn cmd_snapshot_create(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut mode = SnapshotMode::Stop;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("snapshot");
                return Ok(EXIT_OK);
            }
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                mode = parse_cli_snapshot_mode(&raw)?;
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `snapshot create`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor snapshot create <job_id> [--mode stop|live|template]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client
        .snapshot_sandbox(id, &SnapshotRequest::new(mode))
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        if let Some(job_id) = resp.job_id {
            println!("job_id: {job_id}");
        }
        if let Some(mode) = resp.mode {
            println!("mode: {}", format_cli_snapshot_mode(mode));
        }
        println!("snapshot_id: {}", resp.snapshot_id);
        println!("manifest_digest: {}", resp.manifest_digest);
        if let Some(parts) = resp.captured_parts {
            println!("captured_parts: {parts}");
        }
    }
    Ok(EXIT_OK)
}

pub(crate) fn parse_snapshot_delete_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<(String, Option<u64>)>, CliExit> {
    let mut digest_arg: Option<String> = None;
    let mut tenant_id: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("snapshot-delete");
                return Ok(None);
            }
            "--tenant-id" => {
                let raw = next_value(args, &mut i, "--tenant-id")?;
                tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
            }
            arg if !arg.starts_with('-') && digest_arg.is_none() => {
                digest_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `snapshot rm`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let digest_raw = digest_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor snapshot rm <64-HEX> [--tenant-id N] [--json]")
    })?;
    let digest_bytes = parse_digest(&digest_raw).map_err(CliExit::from_sdk)?;
    let mut digest_hex = String::with_capacity(64);
    for b in digest_bytes {
        use std::fmt::Write as _;
        let _ = write!(digest_hex, "{b:02x}");
    }
    Ok(Some((digest_hex, tenant_id)))
}

pub(crate) fn cmd_snapshot_delete(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<i32, CliExit> {
    let Some((digest_hex, tenant_id)) = parse_snapshot_delete_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = match tenant_id {
        Some(tid) => client.delete_snapshot_for_tenant(&digest_hex, tid),
        None => client.delete_snapshot(&digest_hex),
    }
    .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("deleted: {}", resp.deleted);
        println!("manifest_digest: {}", resp.manifest_digest);
    }
    Ok(EXIT_OK)
}
