//! CLI argument and GPU UUID mapping parser for `rvisor-gpu-checkpoint`.

use std::ffi::OsStr;
use std::path::PathBuf;

use rvisor_common::cli::lexopt::{Arg, Parser};

#[cfg(feature = "test-hooks")]
use crate::checkpoint_caller::CheckpointOp;

#[cfg(feature = "test-hooks")]
use super::test_hooks::parse_op;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Command {
    Help,
    Version,
    Quiesce {
        timeout_ms: u32,
        pids: Vec<i32>,
    },
    Resume {
        uuid_pairs: Vec<([u8; 16], [u8; 16])>,
        pids: Vec<i32>,
    },
    Serve(ServeArgs),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServeArgs {
    SelfTest,
    Socket {
        socket: PathBuf,
        #[cfg(feature = "test-hooks")]
        scripted: bool,
        #[cfg(feature = "test-hooks")]
        once: bool,
        #[cfg(feature = "test-hooks")]
        timeout_pid: Option<i32>,
        #[cfg(feature = "test-hooks")]
        exit_on_op: Option<CheckpointOp>,
        #[cfg(feature = "test-hooks")]
        record_file: Option<PathBuf>,
    },
}

pub fn parse_gpu_uuid_bytes(text: &str) -> Result<[u8; 16], String> {
    crate::nv_query::parse_gpu_uuid(text, false).ok_or_else(|| format!("invalid GPU UUID `{text}`"))
}

pub fn parse_uuid_map_arg(text: &str) -> Result<([u8; 16], [u8; 16]), String> {
    let (old_str, new_str) = text
        .split_once('=')
        .ok_or_else(|| format!("invalid --map `{text}`: expected <old-uuid>=<new-uuid>"))?;
    if new_str.contains('=') {
        return Err(format!("invalid --map `{text}`: unexpected `=`"));
    }
    Ok((
        parse_gpu_uuid_bytes(old_str)?,
        parse_gpu_uuid_bytes(new_str)?,
    ))
}

fn reject_optional_value(parser: &mut Parser, flag: &str) -> Result<(), String> {
    if parser.optional_value().is_some() {
        return Err(format!("{flag} does not take a value"));
    }
    Ok(())
}

fn next_val(parser: &mut Parser, flag: &str) -> Result<String, String> {
    let val = parser
        .value()
        .map_err(|_| format!("{flag} requires a value"))?;
    val.into_string()
        .map_err(|v| format!("non-UTF-8 argument `{}`", v.to_string_lossy()))
}

fn parse_pid_val(parser: &mut Parser, flag: &str) -> Result<i32, String> {
    let val = next_val(parser, flag)?;
    let pid: i32 = val.parse().map_err(|_| format!("invalid {flag} `{val}`"))?;
    if pid <= 0 {
        return Err(format!("invalid {flag} `{val}`: must be > 0"));
    }
    Ok(pid)
}

fn format_unexpected_arg(arg: &Arg<'_>) -> String {
    match arg {
        Arg::Short(c) => format!("-{c}"),
        Arg::Long(name) => format!("--{name}"),
        Arg::Value(v) => v.to_string_lossy().into_owned(),
    }
}

pub fn parse_args<I, S>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let strings: Vec<String> =
        args.into_iter()
            .map(|raw| {
                raw.as_ref().to_str().map(str::to_owned).ok_or_else(|| {
                    format!("non-UTF-8 argument `{}`", raw.as_ref().to_string_lossy())
                })
            })
            .collect::<Result<_, _>>()?;
    let mut parser = Parser::from_args(strings);
    let Some(first) = parser.next().map_err(|e| e.to_string())? else {
        return Err("missing subcommand (expected quiesce, resume, or serve)".into());
    };
    let sub = match first {
        Arg::Short('h') => {
            reject_optional_value(&mut parser, "-h")?;
            return Ok(Command::Help);
        }
        Arg::Long("help") => {
            reject_optional_value(&mut parser, "--help")?;
            return Ok(Command::Help);
        }
        Arg::Short('V') => {
            reject_optional_value(&mut parser, "-V")?;
            return Ok(Command::Version);
        }
        Arg::Long("version") => {
            reject_optional_value(&mut parser, "--version")?;
            return Ok(Command::Version);
        }
        Arg::Value(v) => v.to_string_lossy().into_owned(),
        other => {
            return Err(format!(
                "unknown subcommand `{}`",
                format_unexpected_arg(&other)
            ));
        }
    };
    match sub.as_str() {
        "quiesce" => {
            let (mut timeout_ms, mut pids) = (None, Vec::new());
            while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
                match arg {
                    Arg::Short('h') => {
                        reject_optional_value(&mut parser, "-h")?;
                        return Ok(Command::Help);
                    }
                    Arg::Long("help") => {
                        reject_optional_value(&mut parser, "--help")?;
                        return Ok(Command::Help);
                    }
                    Arg::Short('V') => {
                        reject_optional_value(&mut parser, "-V")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("version") => {
                        reject_optional_value(&mut parser, "--version")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("timeout-ms") => {
                        let val = next_val(&mut parser, "--timeout-ms")?;
                        timeout_ms = Some(
                            val.parse()
                                .map_err(|_| format!("invalid --timeout-ms `{val}`"))?,
                        );
                    }
                    Arg::Long("pid") => pids.push(parse_pid_val(&mut parser, "--pid")?),
                    other => {
                        return Err(format!(
                            "unknown quiesce argument `{}`",
                            format_unexpected_arg(&other)
                        ));
                    }
                }
            }
            let timeout_ms = timeout_ms.ok_or("quiesce requires --timeout-ms <ms>")?;
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Quiesce { timeout_ms, pids })
        }
        "resume" => {
            let (mut uuid_pairs, mut pids) = (Vec::new(), Vec::new());
            while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
                match arg {
                    Arg::Short('h') => {
                        reject_optional_value(&mut parser, "-h")?;
                        return Ok(Command::Help);
                    }
                    Arg::Long("help") => {
                        reject_optional_value(&mut parser, "--help")?;
                        return Ok(Command::Help);
                    }
                    Arg::Short('V') => {
                        reject_optional_value(&mut parser, "-V")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("version") => {
                        reject_optional_value(&mut parser, "--version")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("map") => {
                        let val = next_val(&mut parser, "--map")?;
                        let pair = parse_uuid_map_arg(&val)?;
                        if uuid_pairs.iter().any(|(old, _)| *old == pair.0) {
                            return Err(format!("duplicate --map source UUID in `{val}`"));
                        }
                        if uuid_pairs.len() >= crate::checkpoint_caller::MAX_UUID_PAIRS {
                            return Err(format!(
                                "too many --map entries (max {})",
                                crate::checkpoint_caller::MAX_UUID_PAIRS
                            ));
                        }
                        uuid_pairs.push(pair);
                    }
                    Arg::Long("pid") => pids.push(parse_pid_val(&mut parser, "--pid")?),
                    other => {
                        return Err(format!(
                            "unknown resume argument `{}`",
                            format_unexpected_arg(&other)
                        ));
                    }
                }
            }
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Resume { uuid_pairs, pids })
        }
        "serve" => {
            let mut self_test = false;
            let mut socket = None;
            #[cfg(feature = "test-hooks")]
            let (mut scripted, mut once) = (false, false);
            #[cfg(feature = "test-hooks")]
            let (mut timeout_pid, mut exit_on_op, mut record_file) = (None, None, None);

            while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
                match arg {
                    Arg::Short('h') => {
                        reject_optional_value(&mut parser, "-h")?;
                        return Ok(Command::Help);
                    }
                    Arg::Long("help") => {
                        reject_optional_value(&mut parser, "--help")?;
                        return Ok(Command::Help);
                    }
                    Arg::Short('V') => {
                        reject_optional_value(&mut parser, "-V")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("version") => {
                        reject_optional_value(&mut parser, "--version")?;
                        return Ok(Command::Version);
                    }
                    Arg::Long("self-test") => {
                        reject_optional_value(&mut parser, "--self-test")?;
                        self_test = true;
                    }
                    Arg::Long("socket") => {
                        socket = Some(PathBuf::from(next_val(&mut parser, "--socket")?));
                    }
                    #[cfg(feature = "test-hooks")]
                    Arg::Long("scripted") => {
                        reject_optional_value(&mut parser, "--scripted")?;
                        scripted = true;
                    }
                    #[cfg(feature = "test-hooks")]
                    Arg::Long("once") => {
                        reject_optional_value(&mut parser, "--once")?;
                        once = true;
                    }
                    #[cfg(feature = "test-hooks")]
                    Arg::Long("timeout-pid") => {
                        timeout_pid = Some(parse_pid_val(&mut parser, "--timeout-pid")?);
                    }
                    #[cfg(feature = "test-hooks")]
                    Arg::Long("exit-on-op") => {
                        let val = next_val(&mut parser, "--exit-on-op")?;
                        exit_on_op = Some(parse_op(&val)?);
                    }
                    #[cfg(feature = "test-hooks")]
                    Arg::Long("record-file") => {
                        let val = next_val(&mut parser, "--record-file")?;
                        record_file = Some(PathBuf::from(val));
                    }
                    other => {
                        return Err(format!(
                            "unknown serve argument `{}`",
                            format_unexpected_arg(&other)
                        ));
                    }
                }
            }
            if self_test {
                Ok(Command::Serve(ServeArgs::SelfTest))
            } else if let Some(socket) = socket {
                Ok(Command::Serve(ServeArgs::Socket {
                    socket,
                    #[cfg(feature = "test-hooks")]
                    scripted,
                    #[cfg(feature = "test-hooks")]
                    once,
                    #[cfg(feature = "test-hooks")]
                    timeout_pid,
                    #[cfg(feature = "test-hooks")]
                    exit_on_op,
                    #[cfg(feature = "test-hooks")]
                    record_file,
                }))
            } else {
                Err("serve requires --socket <path> or --self-test".into())
            }
        }
        _ => Err(format!("unknown subcommand `{sub}`")),
    }
}
