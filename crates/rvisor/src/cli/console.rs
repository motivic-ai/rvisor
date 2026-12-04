#[cfg(unix)]
use std::collections::BTreeMap;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rvisor_sdk::{AttachOptions, CreateSandboxRequest, parse_digest, parse_job_id, parse_job_tier};

#[cfg(unix)]
use crate::shell;

#[cfg(unix)]
use super::args::EXIT_OK;
use super::args::{CliExit, GlobalOpts};
#[cfg(unix)]
use super::args::{
    ENV_SHELL_SPEC_DIGEST, ENV_SPEC_DIGEST, next_value, parse_u64, try_consume_global,
};
#[cfg(unix)]
use super::duration::{parse_cpu_millis, parse_duration, parse_size_mib};
#[cfg(unix)]
use super::help::print_subcommand_help;

/// No frame for this long, after the server has shown it sends heartbeats (every 2 s), and
/// the console counts as dead.
#[cfg(unix)]
const DEFAULT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(not(unix))]
pub(crate) fn cmd_shell(_global: &mut GlobalOpts, _args: &[String]) -> Result<i32, CliExit> {
    Err(CliExit::err("`rvisor shell` requires a Unix terminal"))
}

#[cfg(not(unix))]
pub(crate) fn cmd_attach(_global: &mut GlobalOpts, _args: &[String]) -> Result<i32, CliExit> {
    Err(CliExit::err(
        "`rvisor sandbox attach` requires a Unix terminal",
    ))
}

#[cfg(unix)]
pub(crate) fn cmd_shell(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut req = CreateSandboxRequest::new().with_wait(true);
    let mut no_tty = false;
    let mut keep = false;
    let mut offset = 0u64;
    let mut heartbeat_timeout = Some(DEFAULT_HEARTBEAT_TIMEOUT);
    let mut cmd_argv: Option<Vec<String>> = None;
    let mut cmd_env = BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("shell");
                return Ok(EXIT_OK);
            }
            "--" => {
                cmd_argv = Some(args[i + 1..].to_vec());
                break;
            }
            "--spec-digest" => {
                let raw = next_value(args, &mut i, "--spec-digest")?;
                req.spec_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--image" => {
                let raw = next_value(args, &mut i, "--image")?;
                if raw.trim().is_empty() {
                    return Err(CliExit::usage("`--image` must not be empty"));
                }
                req.image = Some(raw);
            }
            "-e" | "--env" => {
                let raw = next_value(args, &mut i, "--env")?;
                let (k, v) = raw.split_once('=').ok_or_else(|| {
                    CliExit::usage(format!("invalid --env `{raw}`: expected `KEY=VALUE`"))
                })?;
                if k.is_empty() {
                    return Err(CliExit::usage(format!(
                        "invalid --env `{raw}`: key must not be empty"
                    )));
                }
                cmd_env.insert(k.to_owned(), v.to_owned());
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--cpu" => {
                let raw = next_value(args, &mut i, "--cpu")?;
                let millis = parse_cpu_millis(&raw, "--cpu")?;
                req = req.with_vcpus(millis as f32 / 1000.0);
            }
            "--memory" => {
                let raw = next_value(args, &mut i, "--memory")?;
                let mib = parse_size_mib(&raw, "--memory")?;
                req = req.with_ram_mib(u64::from(mib));
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                offset = parse_u64(&raw, "--offset")?;
            }
            "--keep" => keep = true,
            "--no-tty" => no_tty = true,
            "--heartbeat-timeout" => {
                let raw = next_value(args, &mut i, "--heartbeat-timeout")?;
                heartbeat_timeout = if raw.trim() == "0" || raw.trim() == "0s" {
                    None
                } else {
                    Some(parse_duration(&raw, "--heartbeat-timeout")?)
                };
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `shell`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let raw = !no_tty && shell::stdin_is_tty();
    let client = global.build_client()?;
    if rvisor_sdk::is_rpc_url(client.base_url()) {
        return Err(CliExit::usage(format!(
            "`rvisor shell` attaches over HTTP: set {} (RVRP alone has no console)",
            rvisor_sdk::ENV_API_URL
        )));
    }

    // If a positional job_id was passed, attach directly to that existing sandbox.
    if let Some(id_str) = id_arg {
        let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
        let options = AttachOptions {
            offset,
            kill_on_close: false,
            heartbeat_timeout,
        };
        let signals = shell::Signals::install().map_err(|e| CliExit::err(e.to_string()))?;
        return shell::interact(&client, id, &options, raw, signals, None, None)
            .map_err(CliExit::from_console);
    }

    if req.image.is_some() {
        if req.spec_digest.is_some() {
            return Err(CliExit::usage(
                "pass only one of `--image` and `--spec-digest`",
            ));
        }
        req.tty = Some(raw);
        if let Some(argv) = cmd_argv {
            req.command = Some(argv);
        }
        if !cmd_env.is_empty() {
            req.env = Some(cmd_env);
        }
    } else {
        if cmd_argv.is_some() || !cmd_env.is_empty() {
            return Err(CliExit::usage(
                "`-- <cmd>` and `--env` require `--image <ref>`",
            ));
        }
        if req.spec_digest.is_none() {
            let raw_digest = [ENV_SPEC_DIGEST, ENV_SHELL_SPEC_DIGEST]
                .into_iter()
                .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
                .ok_or_else(|| {
                    CliExit::usage(format!(
                        "`rvisor shell` needs `[job_id]`, `--image <ref>`, `--spec-digest <64-HEX>`, or `{ENV_SPEC_DIGEST}`"
                    ))
                })?;
            req.spec_digest = Some(parse_digest(raw_digest.trim()).map_err(CliExit::from_sdk)?);
        }
    }

    let exit_client = global.build_exit_client()?;
    let signals = shell::Signals::install().map_err(|e| CliExit::err(e.to_string()))?;
    let options = AttachOptions {
        offset,
        kill_on_close: !keep,
        heartbeat_timeout,
    };
    let info = client.create_sandbox(&req).map_err(CliExit::from_sdk)?;
    let id = info.job_id;
    let ephemeral = if keep {
        None
    } else {
        Some(shell::Ephemeral::new(exit_client, id))
    };
    if let Some(signal) = signals.exit_signal() {
        if let Some(ref e) = ephemeral {
            e.terminate();
        }
        return Ok(128 + signal);
    }
    shell::interact(&client, id, &options, raw, signals, ephemeral, None)
        .map_err(CliExit::from_console)
}

#[cfg(unix)]
pub(crate) fn cmd_attach(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut options = AttachOptions {
        heartbeat_timeout: Some(DEFAULT_HEARTBEAT_TIMEOUT),
        ..AttachOptions::default()
    };
    let mut no_tty = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("attach");
                return Ok(EXIT_OK);
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                options.offset = parse_u64(&raw, "--offset")?;
            }
            "--kill-on-close" => options.kill_on_close = true,
            "--no-tty" => no_tty = true,
            "--heartbeat-timeout" => {
                let raw = next_value(args, &mut i, "--heartbeat-timeout")?;
                options.heartbeat_timeout = if raw.trim() == "0" || raw.trim() == "0s" {
                    None
                } else {
                    Some(parse_duration(&raw, "--heartbeat-timeout")?)
                };
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `sandbox attach`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor sandbox attach <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let signals = shell::Signals::install().map_err(|e| CliExit::err(e.to_string()))?;
    let raw = !no_tty && shell::stdin_is_tty();
    shell::interact(&client, id, &options, raw, signals, None, None).map_err(CliExit::from_console)
}
