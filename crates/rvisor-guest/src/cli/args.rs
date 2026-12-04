use std::path::PathBuf;

use super::CliError;

pub(super) struct GlobalOpts {
    pub(super) root: Option<PathBuf>,
    pub(super) cgroup_root: Option<PathBuf>,
    pub(super) json: bool,
    pub(super) help: bool,
    pub(super) version: bool,
}

pub(super) fn parse_global_args(
    args: &[String],
) -> Result<(GlobalOpts, Option<String>, Vec<String>), CliError> {
    let mut global = GlobalOpts {
        root: None,
        cgroup_root: None,
        json: false,
        help: false,
        version: false,
    };
    let mut subcommand: Option<String> = None;
    let mut sub_args: Vec<String> = Vec::new();
    let mut after_double_dash = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if after_double_dash {
            if subcommand.is_none() {
                subcommand = Some(arg.clone());
            } else {
                sub_args.push(arg.clone());
            }
            i += 1;
            continue;
        }

        match arg.as_str() {
            "--" => {
                after_double_dash = true;
                if subcommand.is_some() {
                    sub_args.push(arg.clone());
                }
            }
            "-h" | "--help" => {
                global.help = true;
            }
            "-V" | "--version" => {
                global.version = true;
            }
            "--json" => {
                global.json = true;
            }
            "--root" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(CliError::Usage("--root requires a directory path".into()));
                };
                if val.is_empty() {
                    return Err(CliError::Usage("--root requires a non-empty path".into()));
                }
                global.root = Some(PathBuf::from(val));
            }
            "--cgroup-root" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    return Err(CliError::Usage(
                        "--cgroup-root requires a directory path".into(),
                    ));
                };
                if val.is_empty() {
                    return Err(CliError::Usage(
                        "--cgroup-root requires a non-empty path".into(),
                    ));
                }
                global.cgroup_root = Some(PathBuf::from(val));
            }
            s if s.starts_with("--root=") => {
                let val = &s["--root=".len()..];
                if val.is_empty() {
                    return Err(CliError::Usage("--root requires a non-empty path".into()));
                }
                global.root = Some(PathBuf::from(val));
            }
            s if s.starts_with("--cgroup-root=") => {
                let val = &s["--cgroup-root=".len()..];
                if val.is_empty() {
                    return Err(CliError::Usage(
                        "--cgroup-root requires a non-empty path".into(),
                    ));
                }
                global.cgroup_root = Some(PathBuf::from(val));
            }
            _ => {
                if subcommand.is_none() {
                    if arg.starts_with('-') {
                        return Err(CliError::Usage(format!("unknown option `{arg}`")));
                    }
                    subcommand = Some(arg.clone());
                } else {
                    sub_args.push(arg.clone());
                }
            }
        }
        i += 1;
    }

    Ok((global, subcommand, sub_args))
}

pub(super) fn reject_extra_args(cmd: &str, args: &[String]) -> Result<(), CliError> {
    if let Some(first) = args.first() {
        return Err(CliError::Usage(format!(
            "unexpected argument `{first}` for `{cmd}`"
        )));
    }
    Ok(())
}

pub(super) fn parse_u64_flag(flag: &str, raw: &str) -> Result<u64, CliError> {
    raw.parse::<u64>()
        .map_err(|_| CliError::Usage(format!("invalid value `{raw}` for {flag} (expected u64)")))
}

pub(super) fn parse_usize_flag(flag: &str, raw: &str) -> Result<usize, CliError> {
    raw.parse::<usize>()
        .map_err(|_| CliError::Usage(format!("invalid value `{raw}` for {flag} (expected usize)")))
}

pub(super) fn parse_kv_opt(raw: &str) -> Result<(String, String), CliError> {
    let Some((k, v)) = raw.split_once('=') else {
        return Err(CliError::Usage(format!(
            "invalid option `{raw}` (expected `key=value`)"
        )));
    };
    if k.is_empty() || v.is_empty() {
        return Err(CliError::Usage(format!(
            "invalid option `{raw}` (key and value must be non-empty)"
        )));
    }
    Ok((k.to_owned(), v.to_owned()))
}
