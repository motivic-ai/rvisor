use std::fs;
use std::io::{self, Read, Write};

use rvisor_sdk::{
    FsLsOptions, FsMkdirRequest, FsMvRequest, FsReadOptions, FsRmOptions, FsStat, FsStatOptions,
    FsWatchOptions, FsWriteOptions, JobId, parse_job_id, validate_fs_path,
};

use super::args::{CliExit, EXIT_OK, GlobalOpts, next_value, parse_u64, try_consume_global};
use super::help::print_subcommand_help;

pub(crate) fn cmd_fs(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("fs");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("fs");
            Ok(EXIT_OK)
        }
        "stat" => cmd_fs_stat(global, rest),
        "ls" | "list" => cmd_fs_ls(global, rest),
        "mkdir" => cmd_fs_mkdir(global, rest),
        "rm" | "delete" => cmd_fs_rm(global, rest),
        "mv" | "rename" => cmd_fs_mv(global, rest),
        "read" | "cat" => cmd_fs_read(global, rest),
        "write" => cmd_fs_write(global, rest),
        "watch" => cmd_fs_watch(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `fs` subcommand `{other}` (expected `stat`, `ls`, `mkdir`, `rm`, `mv`, `read`, `write`, or `watch`)"
        ))),
    }
}

pub(crate) fn parse_mode(raw: &str, flag: &str) -> Result<u32, CliExit> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliExit::usage(format!("empty value for {flag}")));
    }
    let parsed = if let Some(oct) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        u32::from_str_radix(oct, 8)
    } else if trimmed.len() > 1 && trimmed.starts_with('0') {
        u32::from_str_radix(&trimmed[1..], 8)
    } else {
        trimmed.parse::<u32>()
    };
    parsed.map_err(|_| {
        CliExit::usage(format!(
            "invalid mode `{raw}` for {flag} (expected octal like 0755/0o755 or decimal)"
        ))
    })
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedStatArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsStatOptions,
}

pub(crate) fn parse_stat_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedStatArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsStatOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "--follow-symlinks" => opts.follow_symlinks = true,
            "--as-root" => opts.as_root = true,
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs stat`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs stat`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs stat <job_id> <path> [--follow-symlinks] [--as-root]")
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs stat <job_id> <path> [--follow-symlinks] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedStatArgs { job_id, path, opts }))
}

fn format_stat_human(stat: &FsStat) -> String {
    let mut out = format!(
        "kind: {}\nsize: {}\nmode: 0o{:o}\nuid: {}\ngid: {}\nnlink: {}\nino: {}\natime_ns: {}\nmtime_ns: {}\nctime_ns: {}",
        stat.kind,
        stat.size,
        stat.mode,
        stat.uid,
        stat.gid,
        stat.nlink,
        stat.ino,
        stat.atime_ns,
        stat.mtime_ns,
        stat.ctime_ns
    );
    if let Some(ref target) = stat.symlink_target {
        out.push_str("\nsymlink_target: ");
        out.push_str(target);
    }
    out
}

fn cmd_fs_stat(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_stat_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let stat = client
        .fs(parsed.job_id)
        .stat(&parsed.path, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", stat.to_json_string());
    } else {
        println!("{}", format_stat_human(&stat));
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedLsArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsLsOptions,
}

pub(crate) fn parse_ls_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedLsArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsLsOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "--as-root" => opts.as_root = true,
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs ls`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs ls`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str =
        job_arg.ok_or_else(|| CliExit::usage("usage: rvisor fs ls <job_id> [path] [--as-root]"))?;
    let path = path_arg.unwrap_or_else(|| "/".to_owned());
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedLsArgs { job_id, path, opts }))
}

fn cmd_fs_ls(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_ls_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let listing = client
        .fs(parsed.job_id)
        .ls(&parsed.path, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", listing.to_json_string());
    } else if listing.entries.is_empty() {
        println!("(empty)");
    } else {
        println!("{:<10} {:<10} {:>10} NAME", "MODE", "KIND", "SIZE");
        for e in &listing.entries {
            println!("0o{:<8o} {:<10} {:>10} {}", e.mode, e.kind, e.size, e.name);
        }
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedMkdirArgs {
    pub(crate) job_id: JobId,
    pub(crate) req: FsMkdirRequest,
}

pub(crate) fn parse_mkdir_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedMkdirArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut mode: Option<u32> = None;
    let mut parents = false;
    let mut as_root = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "-p" | "--parents" => parents = true,
            "--as-root" => as_root = true,
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                mode = Some(parse_mode(&raw, "--mode")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs mkdir`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs mkdir`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor fs mkdir <job_id> <path> [--parents] [--mode <MODE>] [--as-root]",
        )
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor fs mkdir <job_id> <path> [--parents] [--mode <MODE>] [--as-root]",
        )
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let mut req = FsMkdirRequest::new(path)
        .with_parents(parents)
        .with_as_root(as_root);
    if let Some(m) = mode {
        req = req.with_mode(m);
    }
    req.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedMkdirArgs { job_id, req }))
}

fn cmd_fs_mkdir(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_mkdir_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = client
        .fs(parsed.job_id)
        .mkdir(&parsed.req)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("ok: {} ({})", resp.ok, resp.path);
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedRmArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsRmOptions,
}

pub(crate) fn parse_rm_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedRmArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsRmOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "-r" | "--recursive" => opts.recursive = true,
            "-f" | "--force" => opts.force = true,
            "--as-root" => opts.as_root = true,
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs rm`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs rm`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs rm <job_id> <path> [--recursive] [--force] [--as-root]")
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs rm <job_id> <path> [--recursive] [--force] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedRmArgs { job_id, path, opts }))
}

fn cmd_fs_rm(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_rm_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = client
        .fs(parsed.job_id)
        .rm(&parsed.path, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("deleted: {} ({})", resp.deleted, resp.id);
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedMvArgs {
    pub(crate) job_id: JobId,
    pub(crate) req: FsMvRequest,
}

pub(crate) fn parse_mv_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedMvArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut src_arg: Option<String> = None;
    let mut dst_arg: Option<String> = None;
    let mut replace = false;
    let mut as_root = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "--replace" => replace = true,
            "--as-root" => as_root = true,
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if src_arg.is_none() {
                    src_arg = Some(arg.to_owned());
                } else if dst_arg.is_none() {
                    dst_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs mv`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs mv`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs mv <job_id> <src> <dst> [--replace] [--as-root]")
    })?;
    let src = src_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs mv <job_id> <src> <dst> [--replace] [--as-root]")
    })?;
    let dst = dst_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs mv <job_id> <src> <dst> [--replace] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let req = FsMvRequest::new(src, dst)
        .with_replace(replace)
        .with_as_root(as_root);
    req.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedMvArgs { job_id, req }))
}

fn cmd_fs_mv(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_mv_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = client
        .fs(parsed.job_id)
        .mv(&parsed.req)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("ok: {} ({})", resp.ok, resp.path);
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedReadArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsReadOptions,
    pub(crate) output: Option<String>,
}

pub(crate) fn parse_read_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedReadArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsReadOptions::default();
    let mut output: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                opts.offset = Some(parse_u64(&raw, "--offset")?);
            }
            "--max-bytes" => {
                let raw = next_value(args, &mut i, "--max-bytes")?;
                opts.max_bytes = Some(parse_u64(&raw, "--max-bytes")?);
            }
            "--as-root" => opts.as_root = true,
            "-o" | "--output" => {
                output = Some(next_value(args, &mut i, "--output")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs read`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs read`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs read <job_id> <path> [--offset <N>] [--max-bytes <N>] [--output <PATH>] [--as-root]")
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs read <job_id> <path> [--offset <N>] [--max-bytes <N>] [--output <PATH>] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedReadArgs {
        job_id,
        path,
        opts,
        output,
    }))
}

fn cmd_fs_read(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_read_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let bytes = client
        .fs(parsed.job_id)
        .read(&parsed.path, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    match parsed.output.as_deref() {
        Some(out_path) if out_path != "-" => {
            fs::write(out_path, &bytes)
                .map_err(|e| CliExit::err(format!("failed to write `{out_path}`: {e}")))?;
            if global.json {
                println!(
                    "{{\"ok\":true,\"path\":{},\"output\":{},\"bytes\":{}}}",
                    rvisor_common::json::to_string(&rvisor_common::json::Value::String(
                        parsed.path
                    )),
                    rvisor_common::json::to_string(&rvisor_common::json::Value::String(
                        out_path.to_owned()
                    )),
                    bytes.len()
                );
            }
        }
        _ => {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(&bytes)
                .and_then(|()| stdout.flush())
                .map_err(|e| CliExit::err(format!("failed to write stdout: {e}")))?;
        }
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedWriteArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsWriteOptions,
    pub(crate) input: Option<String>,
}

pub(crate) fn parse_write_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedWriteArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsWriteOptions::default();
    let mut input: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "--atomic" => opts.atomic = true,
            "--no-atomic" => opts.atomic = false,
            "--create-parents" => opts.create_parents = true,
            "--as-root" => opts.as_root = true,
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                opts.mode = Some(parse_mode(&raw, "--mode")?);
            }
            "-i" | "--input" => {
                input = Some(next_value(args, &mut i, "--input")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs write`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs write`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs write <job_id> <path> [--input <PATH>] [--atomic|--no-atomic] [--mode <MODE>] [--create-parents] [--as-root]")
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs write <job_id> <path> [--input <PATH>] [--atomic|--no-atomic] [--mode <MODE>] [--create-parents] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedWriteArgs {
        job_id,
        path,
        opts,
        input,
    }))
}

fn cmd_fs_write(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_write_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let data = match parsed.input.as_deref() {
        Some(in_path) if in_path != "-" => fs::read(in_path)
            .map_err(|e| CliExit::err(format!("failed to read `{in_path}`: {e}")))?,
        _ => {
            let mut buf = Vec::new();
            io::stdin()
                .read_to_end(&mut buf)
                .map_err(|e| CliExit::err(format!("failed to read stdin: {e}")))?;
            buf
        }
    };
    let client = global.build_client()?;
    let resp = client
        .fs(parsed.job_id)
        .write(&parsed.path, &data, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("ok: {} ({})", resp.ok, resp.path);
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedWatchArgs {
    pub(crate) job_id: JobId,
    pub(crate) path: String,
    pub(crate) opts: FsWatchOptions,
}

pub(crate) fn parse_watch_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedWatchArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut path_arg: Option<String> = None;
    let mut opts = FsWatchOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fs");
                return Ok(None);
            }
            "-r" | "--recursive" => opts.recursive = true,
            "--as-root" => opts.as_root = true,
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if path_arg.is_none() {
                    path_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs watch`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fs watch`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs watch <job_id> <path> [--recursive] [--as-root]")
    })?;
    let path = path_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor fs watch <job_id> <path> [--recursive] [--as-root]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    validate_fs_path(&path, "path").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedWatchArgs { job_id, path, opts }))
}

fn cmd_fs_watch(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_watch_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let stream = client
        .fs(parsed.job_id)
        .watch(&parsed.path, &parsed.opts)
        .map_err(CliExit::from_sdk)?;
    for item in stream {
        let ev = item.map_err(CliExit::from_sdk)?;
        if global.json {
            println!("{}", ev.to_json_string());
        } else if let Some(ref old_path) = ev.old_path {
            println!(
                "seq={} kind={} path={} old_path={} is_dir={}",
                ev.seq, ev.kind, ev.path, old_path, ev.is_dir
            );
        } else {
            println!(
                "seq={} kind={} path={} is_dir={}",
                ev.seq, ev.kind, ev.path, ev.is_dir
            );
        }
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
#[path = "fs_test.rs"]
mod tests;
