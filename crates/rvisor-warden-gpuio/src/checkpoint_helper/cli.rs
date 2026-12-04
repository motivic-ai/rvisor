//! CLI argument and GPU UUID mapping parser for `rvisor-gpu-checkpoint`.

use std::ffi::OsStr;
use std::path::PathBuf;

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

fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--")
        && let Some((flag, val)) = arg.split_once('=')
    {
        (flag, Some(val))
    } else {
        (arg, None)
    }
}

fn reject_bool_val(flag: &str, inline_val: Option<&str>) -> Result<(), String> {
    if inline_val.is_some() {
        Err(format!("{flag} does not take a value"))
    } else {
        Ok(())
    }
}

fn take_val(
    flag: &str,
    inline_val: Option<&str>,
    iter: &mut impl Iterator<Item = String>,
) -> Result<String, String> {
    match inline_val {
        Some(val) => Ok(val.to_owned()),
        None => iter
            .next()
            .ok_or_else(|| format!("{flag} requires a value")),
    }
}

fn parse_pid_val(
    flag: &str,
    inline_val: Option<&str>,
    iter: &mut impl Iterator<Item = String>,
) -> Result<i32, String> {
    let val = take_val(flag, inline_val, iter)?;
    let pid: i32 = val.parse().map_err(|_| format!("invalid {flag} `{val}`"))?;
    if pid <= 0 {
        return Err(format!("invalid {flag} `{val}`: must be > 0"));
    }
    Ok(pid)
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
    let mut iter = strings.into_iter();
    let Some(sub) = iter.next() else {
        return Err("missing subcommand (expected quiesce, resume, or serve)".into());
    };
    let (sub_flag, sub_inline) = split_long_flag(&sub);
    match sub_flag {
        "-h" | "--help" => {
            reject_bool_val(sub_flag, sub_inline)?;
            Ok(Command::Help)
        }
        "-V" | "--version" => {
            reject_bool_val(sub_flag, sub_inline)?;
            Ok(Command::Version)
        }
        "quiesce" => {
            let (mut timeout_ms, mut pids) = (None, Vec::new());
            while let Some(arg) = iter.next() {
                let (flag, inline_val) = split_long_flag(&arg);
                match flag {
                    "-h" | "--help" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Help);
                    }
                    "-V" | "--version" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Version);
                    }
                    "--timeout-ms" => {
                        let val = take_val("--timeout-ms", inline_val, &mut iter)?;
                        timeout_ms = Some(
                            val.parse()
                                .map_err(|_| format!("invalid --timeout-ms `{val}`"))?,
                        );
                    }
                    "--pid" => pids.push(parse_pid_val("--pid", inline_val, &mut iter)?),
                    _ => return Err(format!("unknown quiesce argument `{arg}`")),
                }
            }
            let timeout_ms = timeout_ms.ok_or("quiesce requires --timeout-ms <ms>")?;
            pids.sort_unstable();
            pids.dedup();
            Ok(Command::Quiesce { timeout_ms, pids })
        }
        "resume" => {
            let (mut uuid_pairs, mut pids) = (Vec::new(), Vec::new());
            while let Some(arg) = iter.next() {
                let (flag, inline_val) = split_long_flag(&arg);
                match flag {
                    "-h" | "--help" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Help);
                    }
                    "-V" | "--version" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Version);
                    }
                    "--map" => {
                        let val = take_val("--map", inline_val, &mut iter)?;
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
                    "--pid" => pids.push(parse_pid_val("--pid", inline_val, &mut iter)?),
                    _ => return Err(format!("unknown resume argument `{arg}`")),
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

            while let Some(arg) = iter.next() {
                let (flag, inline_val) = split_long_flag(&arg);
                match flag {
                    "-h" | "--help" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Help);
                    }
                    "-V" | "--version" => {
                        reject_bool_val(flag, inline_val)?;
                        return Ok(Command::Version);
                    }
                    "--self-test" => {
                        reject_bool_val(flag, inline_val)?;
                        self_test = true;
                    }
                    "--socket" => {
                        socket = Some(PathBuf::from(take_val("--socket", inline_val, &mut iter)?));
                    }
                    #[cfg(feature = "test-hooks")]
                    "--scripted" => {
                        reject_bool_val(flag, inline_val)?;
                        scripted = true;
                    }
                    #[cfg(feature = "test-hooks")]
                    "--once" => {
                        reject_bool_val(flag, inline_val)?;
                        once = true;
                    }
                    #[cfg(feature = "test-hooks")]
                    "--timeout-pid" => {
                        timeout_pid = Some(parse_pid_val("--timeout-pid", inline_val, &mut iter)?);
                    }
                    #[cfg(feature = "test-hooks")]
                    "--exit-on-op" => {
                        let val = take_val("--exit-on-op", inline_val, &mut iter)?;
                        exit_on_op = Some(parse_op(&val)?);
                    }
                    #[cfg(feature = "test-hooks")]
                    "--record-file" => {
                        let val = take_val("--record-file", inline_val, &mut iter)?;
                        record_file = Some(PathBuf::from(val));
                    }
                    _ => return Err(format!("unknown serve argument `{arg}`")),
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
