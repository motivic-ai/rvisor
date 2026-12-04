use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::{AdminClient, Client, ClientConfig, Error};

use crate::local;

use super::duration::parse_duration;

/// Exit code for success.
pub const EXIT_OK: i32 = 0;
/// Exit code for general runtime / transport / API errors.
pub const EXIT_ERROR: i32 = 1;
/// Exit code for CLI argument/usage errors.
pub const EXIT_USAGE: i32 = 2;
/// Exit code for HTTP 404 Not Found.
pub const EXIT_NOT_FOUND: i32 = 3;
/// Exit code for HTTP 501 Not Implemented (or unimplemented CLI noun).
pub const EXIT_NOT_IMPLEMENTED: i32 = 4;
/// Exit code for client-side wait/request timeout.
pub const EXIT_TIMEOUT: i32 = 5;
/// Exit code when the target sandbox is in `region_blackout` or `missing` state.
pub const EXIT_UNAVAILABLE: i32 = 7;
/// Exit code when an interactive console drops its connection before the sandbox exits.
pub const EXIT_CONNECTION_LOST: i32 = 255;

/// Digest of the spec `rvisor shell` starts when `--spec-digest` is not given.
pub const ENV_SPEC_DIGEST: &str = "RVISOR_SPEC_DIGEST";
/// Optional environment variable specifying the shell sandbox spec digest.
pub const ENV_SHELL_SPEC_DIGEST: &str = "RVISOR_SHELL_SPEC_DIGEST";

const UNAVAILABLE_RETRIES: [u64; 5] = [100, 200, 400, 800, 1600];

fn worker_unavailable(err: &Error) -> bool {
    matches!(err, Error::HttpStatus { status: 503, error: Some(code), .. } if code == "worker_unavailable")
}

/// Run `call` again while it answers `503 worker_unavailable` (the worker is busy or
/// restarting), with backoff, until `stop` says to give up.
pub(crate) fn retry_unavailable<T>(
    mut call: impl FnMut() -> Result<T, Error>,
    stop: impl Fn() -> bool,
) -> Result<T, Error> {
    for delay in UNAVAILABLE_RETRIES {
        match call() {
            Err(e) if worker_unavailable(&e) && !stop() => {
                let until = Instant::now() + Duration::from_millis(delay);
                while Instant::now() < until && !stop() {
                    thread::sleep(Duration::from_millis(20));
                }
            }
            other => return other,
        }
    }
    call()
}

#[derive(Default)]
pub(crate) struct GlobalOpts {
    pub(crate) json: bool,
    pub(crate) url: Option<String>,
    pub(crate) internal_url: Option<String>,
    pub(crate) api_key: Option<String>,
    pub(crate) request_timeout: Option<Duration>,
}

impl GlobalOpts {
    pub(crate) fn build_client(&self) -> Result<Client, CliExit> {
        let mut cfg =
            ClientConfig::from_env_with_overrides(self.url.as_deref(), self.api_key.as_deref())
                .map_err(CliExit::from_sdk)?;
        if let Some(dur) = self.request_timeout {
            cfg = cfg.with_request_timeout(dur);
        }
        Client::new(cfg).map_err(CliExit::from_sdk)
    }

    pub(crate) fn build_admin_client(&self) -> Result<AdminClient, CliExit> {
        let url_override = self.internal_url.as_deref().or(self.url.as_deref());
        let mut cfg =
            ClientConfig::from_env_internal_with_overrides(url_override, self.api_key.as_deref())
                .map_err(CliExit::from_sdk)?;
        if let Some(dur) = self.request_timeout {
            cfg = cfg.with_request_timeout(dur);
        }
        AdminClient::new(cfg).map_err(CliExit::from_sdk)
    }

    /// A client for the way out of `rvisor shell`: it must not hold the terminal for long
    /// when the server has gone.
    #[cfg(unix)]
    pub(crate) fn build_exit_client(&self) -> Result<Client, CliExit> {
        let cfg =
            ClientConfig::from_env_with_overrides(self.url.as_deref(), self.api_key.as_deref())
                .map_err(CliExit::from_sdk)?
                .with_connect_timeout(Duration::from_secs(2))
                .with_request_timeout(Duration::from_secs(5));
        Client::new(cfg).map_err(CliExit::from_sdk)
    }
}

#[derive(Debug)]
pub(crate) struct CliExit {
    pub(crate) code: i32,
    pub(crate) message: Option<String>,
}

impl CliExit {
    pub(crate) fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: Some(msg.into()),
        }
    }

    pub(crate) fn err(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: Some(msg.into()),
        }
    }

    pub(crate) fn not_implemented(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_NOT_IMPLEMENTED,
            message: Some(msg.into()),
        }
    }

    pub(crate) fn from_sdk(err: Error) -> Self {
        let code = match &err {
            Error::InvalidConfig(_) | Error::InvalidInput(_) => EXIT_USAGE,
            Error::NotFound { .. } | Error::TunnelGone { .. } => EXIT_NOT_FOUND,
            Error::NotImplemented { .. } => EXIT_NOT_IMPLEMENTED,
            Error::Timeout(_) | Error::ExecTimeout { .. } => EXIT_TIMEOUT,
            Error::RevisionConflict { .. }
            | Error::TunnelConflict { .. }
            | Error::TunnelGenerationConflict { .. }
            | Error::TunnelNotTokenAuth { .. }
            | Error::TunnelLimit { .. }
            | Error::Transport(_)
            | Error::Protocol(_)
            | Error::HttpStatus { .. }
            | Error::SandboxNotRunning { .. }
            | Error::ExecLimit { .. }
            | Error::ExecFailed { .. }
            | Error::ExecBusy { .. } => EXIT_ERROR,
        };
        Self {
            code,
            message: Some(err.to_string()),
        }
    }

    /// Maps an SDK error from a console command so missing/disabled console routes
    /// produce an actionable message instead of a raw HTTP status.
    pub(crate) fn from_console(err: Error) -> Self {
        let hint = match &err {
            Error::NotImplemented { .. } => {
                "the worker hosting this sandbox, or its control plane, predates the console"
            }
            e if worker_unavailable(e) => {
                "the worker is busy or restarting; gave up after retrying for 3 s"
            }
            e if e.status_code() == Some(409) && e.error_code() == Some("worker_job_not_found") => {
                "a worker on another machine also answers this when it does not have the API's --peer-key-file"
            }
            _ => return Self::from_sdk(err),
        };
        let mut exit = Self::from_sdk(err);
        exit.message = exit.message.map(|m| format!("{m} ({hint})"));
        exit
    }
}

pub(crate) fn try_consume_global(
    args: &[String],
    i: &mut usize,
    global: &mut GlobalOpts,
) -> Result<bool, CliExit> {
    match args[*i].as_str() {
        "--json" => {
            global.json = true;
            Ok(true)
        }
        "--url" => {
            global.url = Some(next_value(args, i, "--url")?);
            Ok(true)
        }
        "--internal-url" => {
            global.internal_url = Some(next_value(args, i, "--internal-url")?);
            Ok(true)
        }
        "--api-key" => {
            global.api_key = Some(next_value(args, i, "--api-key")?);
            Ok(true)
        }
        "--request-timeout" => {
            let raw = next_value(args, i, "--request-timeout")?;
            global.request_timeout = Some(parse_duration(&raw, "--request-timeout")?);
            Ok(true)
        }
        _ => Ok(false),
    }
}

pub(crate) fn next_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, CliExit> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| CliExit::usage(format!("missing value for {flag}")))
}

pub(crate) fn parse_u32(raw: &str, flag: &str) -> Result<u32, CliExit> {
    raw.trim()
        .parse::<u32>()
        .map_err(|_| CliExit::usage(format!("invalid integer `{raw}` for {flag}")))
}

pub(crate) fn parse_u64(raw: &str, flag: &str) -> Result<u64, CliExit> {
    raw.trim()
        .parse::<u64>()
        .map_err(|_| CliExit::usage(format!("invalid integer `{raw}` for {flag}")))
}

pub(crate) fn parse_f64(raw: &str, flag: &str) -> Result<f64, CliExit> {
    let val = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| CliExit::usage(format!("invalid number `{raw}` for {flag}")))?;
    if !val.is_finite() || val < 0.0 {
        return Err(CliExit::usage(format!(
            "invalid number `{raw}` for {flag}: must be finite and >= 0"
        )));
    }
    Ok(val)
}

pub(crate) fn parse_local_workers(raw: &str, flag: &str) -> Result<usize, CliExit> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| CliExit::usage(format!("invalid integer `{raw}` for {flag}")))?;
    if n == 0 || n > local::MAX_LOCAL_WORKERS {
        return Err(CliExit::usage(format!(
            "{flag} must be between 1 and {} (got {n})",
            local::MAX_LOCAL_WORKERS
        )));
    }
    Ok(n)
}

pub(crate) fn parse_single_u64_arg(
    global: &mut GlobalOpts,
    args: &[String],
    cmd: &str,
    usage: &str,
) -> Result<Option<u64>, CliExit> {
    let mut val: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                super::help::print_subcommand_help(cmd);
                return Ok(None);
            }
            arg if !arg.starts_with('-') && val.is_none() => {
                val = Some(parse_u64(arg, cmd)?);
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
    let Some(v) = val else {
        return Err(CliExit::usage(format!("usage: {usage}")));
    };
    Ok(Some(v))
}

pub(crate) fn parse_single_str_arg(
    global: &mut GlobalOpts,
    args: &[String],
    cmd: &str,
    usage: &str,
) -> Result<Option<String>, CliExit> {
    let mut val: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                super::help::print_subcommand_help(cmd);
                return Ok(None);
            }
            arg if !arg.starts_with('-') && val.is_none() => {
                val = Some(arg.to_owned());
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
    let Some(v) = val else {
        return Err(CliExit::usage(format!("usage: {usage}")));
    };
    Ok(Some(v))
}
