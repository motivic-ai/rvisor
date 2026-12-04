use std::io::{self, Write};
use std::time::Duration;

use rvisor_sdk::{
    ExecOutputRequest, ExecStartRequest, ExecStartedResponse, ExecStateKind, ExecStatusResponse,
    ExecStreamEvent, ExecStreamKind, JobId, parse_job_id, validate_exec_signal,
    validate_path_segment,
};

use super::args::{
    CliExit, EXIT_ERROR, EXIT_OK, GlobalOpts, next_value, parse_u32, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;

const DEFAULT_WAIT_POLL_MS: u64 = 100;

/// Returns `true` when `args` after `rvisor exec` begins with a managed `ExecHandle` verb
/// (`start`, `poll`, `wait`, `output`, `kill`, or `stream`), leaving one-shot
/// `rvisor exec <job_id> -- <cmd...>` untouched.
pub(crate) fn is_exec_handle_subcommand(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => i += 1,
            "--url" | "--internal-url" | "--api-key" | "--request-timeout" => i += 2,
            arg if arg.starts_with('-') => return false,
            verb => {
                return matches!(
                    verb,
                    "start" | "poll" | "wait" | "output" | "kill" | "stream"
                );
            }
        }
    }
    false
}

pub(crate) fn cmd_exec_handle(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        break;
    }
    let Some((sub, rest)) = args[i..].split_first() else {
        print_subcommand_help("exec");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("exec");
            Ok(EXIT_OK)
        }
        "start" => cmd_exec_start(global, rest),
        "poll" | "status" => cmd_exec_poll(global, rest),
        "wait" => cmd_exec_wait(global, rest),
        "output" => cmd_exec_output(global, rest),
        "kill" => cmd_exec_kill(global, rest),
        "stream" => cmd_exec_stream(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `exec` subcommand `{other}` (expected `start`, `poll`, `wait`, `output`, `kill`, or `stream`)"
        ))),
    }
}

fn parse_i32(raw: &str, flag: &str) -> Result<i32, CliExit> {
    raw.trim()
        .parse::<i32>()
        .map_err(|_| CliExit::usage(format!("invalid integer `{raw}` for {flag}")))
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedExecStartArgs {
    pub(crate) job_id: JobId,
    pub(crate) req: ExecStartRequest,
}

pub(crate) fn parse_exec_start_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedExecStartArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut req = ExecStartRequest::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(None);
            }
            "--" => {
                req.command.extend(args[i + 1..].iter().cloned());
                break;
            }
            "--detach" | "--detached" => req.detached = true,
            "--stream" => req.stream = true,
            "--workdir" | "--cwd" => {
                req.workdir = Some(next_value(args, &mut i, "--workdir")?);
            }
            "--env" | "-e" => {
                let raw = next_value(args, &mut i, "--env")?;
                let (k, v) = raw.split_once('=').ok_or_else(|| {
                    CliExit::usage(format!("invalid --env `{raw}`: expected KEY=VALUE"))
                })?;
                req.env.insert(k.to_owned(), v.to_owned());
            }
            "--timeout-ms" => {
                let raw = next_value(args, &mut i, "--timeout-ms")?;
                req.timeout_ms = Some(parse_u64(&raw, "--timeout-ms")?);
            }
            "--max-output-buffer-bytes" => {
                let raw = next_value(args, &mut i, "--max-output-buffer-bytes")?;
                req.max_output_buffer_bytes = Some(parse_u32(&raw, "--max-output-buffer-bytes")?);
            }
            "--stdin" => {
                req.stdin = Some(next_value(args, &mut i, "--stdin")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else {
                    req.command.push(arg.to_owned());
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec start`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor exec start <job_id> [OPTIONS] -- <CMD> [ARGS...]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    req.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedExecStartArgs { job_id, req }))
}

fn cmd_exec_start(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_exec_start_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_start(parsed.job_id, &parsed.req)
        .map_err(CliExit::from_sdk)?;
    let started = ExecStartedResponse {
        exec_id: handle.exec_id().to_owned(),
        pid: handle.pid(),
        state: handle.initial_state().unwrap_or(ExecStateKind::Running),
    };
    if global.json {
        println!("{}", started.to_json_string());
    } else {
        println!("exec_id: {}", started.exec_id);
        if let Some(pid) = started.pid {
            println!("pid: {pid}");
        }
        println!("state: {}", started.state);
    }
    Ok(EXIT_OK)
}

fn format_status_human(status: &ExecStatusResponse) -> String {
    let mut out = format!("exec_id: {}\nstate: {}", status.exec_id, status.state);
    if let Some(pid) = status.pid {
        out.push_str(&format!("\npid: {pid}"));
    }
    if let Some(code) = status.exit_code {
        out.push_str(&format!("\nexit_code: {code}"));
    }
    if let Some(sig) = status.signal {
        out.push_str(&format!("\nsignal: {sig}"));
    }
    if let Some(code) = status.error_code {
        out.push_str(&format!("\nerror_code: {code}"));
    }
    if let Some(ref msg) = status.error_message {
        out.push_str(&format!("\nerror_message: {msg}"));
    }
    out.push_str(&format!(
        "\nstdout_bytes: {} (dropped: {})\nstderr_bytes: {} (dropped: {})",
        status.stdout_bytes,
        status.stdout_dropped_bytes,
        status.stderr_bytes,
        status.stderr_dropped_bytes
    ));
    out
}

fn parse_job_and_exec_id(
    global: &mut GlobalOpts,
    args: &[String],
    cmd: &str,
    usage: &str,
) -> Result<Option<(JobId, String)>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut exec_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(None);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if exec_arg.is_none() {
                    exec_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `{cmd}`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `{cmd}`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| CliExit::usage(format!("usage: {usage}")))?;
    let exec_str = exec_arg.ok_or_else(|| CliExit::usage(format!("usage: {usage}")))?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let exec_id = validate_path_segment(&exec_str, "exec_id").map_err(CliExit::from_sdk)?;
    Ok(Some((job_id, exec_id)))
}

fn cmd_exec_poll(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((job_id, exec_id)) = parse_job_and_exec_id(
        global,
        args,
        "exec poll",
        "rvisor exec poll <job_id> <exec_id> [--json]",
    )?
    else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_handle(job_id, exec_id)
        .map_err(CliExit::from_sdk)?;
    let status = handle.poll().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", status.to_json_string());
    } else {
        println!("{}", format_status_human(&status));
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedExecWaitArgs {
    pub(crate) job_id: JobId,
    pub(crate) exec_id: String,
    pub(crate) poll_interval_ms: u64,
    pub(crate) timeout_ms: Option<u64>,
}

pub(crate) fn parse_exec_wait_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedExecWaitArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut exec_arg: Option<String> = None;
    let mut poll_interval_ms = DEFAULT_WAIT_POLL_MS;
    let mut timeout_ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(None);
            }
            "--poll-interval-ms" => {
                let raw = next_value(args, &mut i, "--poll-interval-ms")?;
                poll_interval_ms = parse_u64(&raw, "--poll-interval-ms")?;
            }
            "--timeout-ms" => {
                let raw = next_value(args, &mut i, "--timeout-ms")?;
                timeout_ms = Some(parse_u64(&raw, "--timeout-ms")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if exec_arg.is_none() {
                    exec_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec wait`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec wait`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor exec wait <job_id> <exec_id> [--poll-interval-ms <MS>] [--timeout-ms <MS>] [--json]",
        )
    })?;
    let exec_str = exec_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor exec wait <job_id> <exec_id> [--poll-interval-ms <MS>] [--timeout-ms <MS>] [--json]",
        )
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let exec_id = validate_path_segment(&exec_str, "exec_id").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedExecWaitArgs {
        job_id,
        exec_id,
        poll_interval_ms,
        timeout_ms,
    }))
}

fn cmd_exec_wait(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_exec_wait_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_handle(parsed.job_id, parsed.exec_id)
        .map_err(CliExit::from_sdk)?;
    let status = handle
        .wait(
            Duration::from_millis(parsed.poll_interval_ms),
            parsed.timeout_ms.map(Duration::from_millis),
        )
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", status.to_json_string());
    } else {
        println!("{}", format_status_human(&status));
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedExecOutputArgs {
    pub(crate) job_id: JobId,
    pub(crate) exec_id: String,
    pub(crate) req: ExecOutputRequest,
}

pub(crate) fn parse_exec_output_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedExecOutputArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut exec_arg: Option<String> = None;
    let mut req = ExecOutputRequest::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(None);
            }
            "--stdout-offset" => {
                let raw = next_value(args, &mut i, "--stdout-offset")?;
                req.stdout_offset = Some(parse_u64(&raw, "--stdout-offset")?);
            }
            "--stderr-offset" => {
                let raw = next_value(args, &mut i, "--stderr-offset")?;
                req.stderr_offset = Some(parse_u64(&raw, "--stderr-offset")?);
            }
            "--max-bytes" => {
                let raw = next_value(args, &mut i, "--max-bytes")?;
                req.max_bytes = Some(parse_u64(&raw, "--max-bytes")?);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if exec_arg.is_none() {
                    exec_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec output`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec output`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor exec output <job_id> <exec_id> [--stdout-offset <N>] [--stderr-offset <N>] [--max-bytes <N>] [--json]",
        )
    })?;
    let exec_str = exec_arg.ok_or_else(|| {
        CliExit::usage(
            "usage: rvisor exec output <job_id> <exec_id> [--stdout-offset <N>] [--stderr-offset <N>] [--max-bytes <N>] [--json]",
        )
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let exec_id = validate_path_segment(&exec_str, "exec_id").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedExecOutputArgs {
        job_id,
        exec_id,
        req,
    }))
}

fn cmd_exec_output(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_exec_output_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_handle(parsed.job_id, parsed.exec_id)
        .map_err(CliExit::from_sdk)?;
    let out = handle.output(&parsed.req).map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", out.to_json_string());
    } else {
        if !out.stdout.is_empty() {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(out.stdout.as_bytes())
                .and_then(|()| stdout.flush())
                .map_err(|e| CliExit::err(format!("failed to write stdout: {e}")))?;
        }
        if !out.stderr.is_empty() {
            let mut stderr = io::stderr().lock();
            stderr
                .write_all(out.stderr.as_bytes())
                .and_then(|()| stderr.flush())
                .map_err(|e| CliExit::err(format!("failed to write stderr: {e}")))?;
        }
    }
    Ok(EXIT_OK)
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct ParsedExecKillArgs {
    pub(crate) job_id: JobId,
    pub(crate) exec_id: String,
    pub(crate) signal: Option<i32>,
}

pub(crate) fn parse_exec_kill_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<ParsedExecKillArgs>, CliExit> {
    let mut job_arg: Option<String> = None;
    let mut exec_arg: Option<String> = None;
    let mut signal: Option<i32> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(None);
            }
            "--signal" | "-s" => {
                let raw = next_value(args, &mut i, "--signal")?;
                let sig = parse_i32(&raw, "--signal")?;
                validate_exec_signal(sig).map_err(CliExit::from_sdk)?;
                signal = Some(sig);
            }
            arg if !arg.starts_with('-') => {
                if job_arg.is_none() {
                    job_arg = Some(arg.to_owned());
                } else if exec_arg.is_none() {
                    exec_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec kill`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `exec kill`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }
    let job_str = job_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor exec kill <job_id> <exec_id> [--signal <1..64>] [--json]")
    })?;
    let exec_str = exec_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor exec kill <job_id> <exec_id> [--signal <1..64>] [--json]")
    })?;
    let job_id = parse_job_id(&job_str).map_err(CliExit::from_sdk)?;
    let exec_id = validate_path_segment(&exec_str, "exec_id").map_err(CliExit::from_sdk)?;
    Ok(Some(ParsedExecKillArgs {
        job_id,
        exec_id,
        signal,
    }))
}

fn cmd_exec_kill(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(parsed) = parse_exec_kill_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_handle(parsed.job_id, parsed.exec_id)
        .map_err(CliExit::from_sdk)?;
    let resp = handle.kill(parsed.signal).map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!(
            "exec_id: {}\nsignaled: {}\nsignal: {}",
            resp.exec_id, resp.signaled, resp.signal
        );
    }
    Ok(EXIT_OK)
}

fn cmd_exec_stream(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((job_id, exec_id)) = parse_job_and_exec_id(
        global,
        args,
        "exec stream",
        "rvisor exec stream <job_id> <exec_id> [--json]",
    )?
    else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let handle = client
        .exec_handle(job_id, exec_id)
        .map_err(CliExit::from_sdk)?;
    let stream = handle.stream().map_err(CliExit::from_sdk)?;
    let mut exit_code = EXIT_OK;
    for item in stream {
        let ev = item.map_err(CliExit::from_sdk)?;
        if global.json {
            println!("{}", ev.to_json_string());
            continue;
        }
        match ev {
            ExecStreamEvent::Chunk { stream, data, .. } => match stream {
                ExecStreamKind::Stdout => {
                    let mut out = io::stdout().lock();
                    out.write_all(data.as_bytes())
                        .and_then(|()| out.flush())
                        .map_err(|e| CliExit::err(format!("failed to write stdout: {e}")))?;
                }
                ExecStreamKind::Stderr => {
                    let mut err = io::stderr().lock();
                    err.write_all(data.as_bytes())
                        .and_then(|()| err.flush())
                        .map_err(|e| CliExit::err(format!("failed to write stderr: {e}")))?;
                }
            },
            ExecStreamEvent::Truncated {
                stream,
                dropped_until,
                ..
            } => {
                eprintln!("[{stream} truncated until offset {dropped_until}]");
            }
            ExecStreamEvent::Done {
                state,
                exit_code: code,
                signal,
                error_message,
                ..
            } => {
                if let Some(c) = code {
                    exit_code = c;
                } else if let Some(sig) = signal {
                    exit_code = 128 + sig;
                } else if state == ExecStateKind::Failed {
                    if let Some(msg) = error_message {
                        eprintln!("exec failed: {msg}");
                    }
                    exit_code = EXIT_ERROR;
                }
            }
        }
    }
    Ok(exit_code)
}

#[cfg(test)]
#[path = "exec_handle_test.rs"]
mod tests;
