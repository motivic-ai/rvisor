mod commands;
mod gpu;
mod usage;

#[cfg(test)]
mod tests;

use std::process;

pub(crate) use commands::{
    cmd_chatter, cmd_create, cmd_cutover, cmd_drain, cmd_join, cmd_loadgen, cmd_null_worker,
    cmd_runtime, cmd_snapshot, cmd_workloads,
};
pub(crate) use gpu::{cmd_gpu, cmd_gpu_parity, cmd_gpu_snapshot};
pub(crate) use usage::print_usage;

pub(super) fn next_arg<'a>(args: &'a [String], i: &mut usize, flag: &str) -> &'a str {
    *i += 1;
    let Some(val) = args.get(*i) else {
        eprintln!("error: {flag} requires an argument");
        process::exit(2);
    };
    val.as_str()
}

pub(super) fn parse_u32(val: &str, flag: &str) -> u32 {
    val.parse::<u32>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

pub(super) fn parse_u64(val: &str, flag: &str) -> u64 {
    val.parse::<u64>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

pub(super) fn parse_usize(val: &str, flag: &str) -> usize {
    val.parse::<usize>().unwrap_or_else(|e| {
        eprintln!("error: invalid {flag} `{val}`: {e}");
        process::exit(2);
    })
}

pub(super) fn split_long_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((k, v)) if k.starts_with("--") => (k, Some(v)),
        _ => (arg, None),
    }
}

pub(super) fn take_flag_val(
    args: &[String],
    i: &mut usize,
    flag: &str,
    inline: Option<&str>,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_owned());
    }
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| format!("{flag} requires an argument"))
}

pub(super) fn reject_inline_val(flag: &str, inline: Option<&str>) -> Result<(), String> {
    if inline.is_some() {
        Err(format!("{flag} does not take a value"))
    } else {
        Ok(())
    }
}
