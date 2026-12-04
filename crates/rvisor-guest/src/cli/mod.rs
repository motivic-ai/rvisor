mod args;
mod events;
mod inspect;
mod lifecycle;
#[cfg(test)]
mod tests;

use std::process;

use rvisor_guest::json::JsonValue;
use rvisor_guest::{BINARY_VERSION, BINARY_VERSION_TAG, GuestError, GuestInterface};

use args::{parse_global_args, reject_extra_args};
use events::{cmd_events, cmd_maintenance, cmd_signal};
use inspect::{cmd_info, cmd_lifetime, cmd_limits, cmd_load, cmd_meta};
use lifecycle::{cmd_fork, cmd_hold, cmd_snapshot};

const BINARY_NAME: &str = "rvisor-guest";

#[derive(Debug)]
pub(crate) enum CliError {
    Usage(String),
    Guest(GuestError),
}

impl From<GuestError> for CliError {
    fn from(err: GuestError) -> Self {
        Self::Guest(err)
    }
}

pub(crate) fn run(args: &[String]) -> Result<(), CliError> {
    let (global, subcommand, sub_args) = parse_global_args(args)?;

    if global.help {
        print_usage();
        return Ok(());
    }

    if global.version {
        println!("{}", format_version_text());
        return Ok(());
    }

    let Some(cmd) = subcommand else {
        print_usage_to_stderr();
        process::exit(2);
    };

    if cmd == "help" {
        print_usage();
        return Ok(());
    }

    if cmd == "version" {
        return cmd_version(&sub_args, global.json);
    }

    let defaults = GuestInterface::from_env();
    let guest_dir = global
        .root
        .unwrap_or_else(|| defaults.guest_dir().to_path_buf());
    let cgroup_dir = global
        .cgroup_root
        .unwrap_or_else(|| defaults.cgroup_dir().to_path_buf());
    let guest = GuestInterface::from_paths(guest_dir, cgroup_dir);

    match cmd.as_str() {
        "info" => cmd_info(&guest, &sub_args, global.json),
        "meta" => cmd_meta(&guest, &sub_args, global.json),
        "events" => cmd_events(&guest, &sub_args, global.json),
        "maintenance" => cmd_maintenance(&guest, &sub_args, global.json),
        "signal" => cmd_signal(&guest, &sub_args, global.json),
        "hold" => cmd_hold(&guest, &sub_args, global.json),
        "snapshot" => cmd_snapshot(&guest, &sub_args, global.json),
        "fork" => cmd_fork(&guest, &sub_args, global.json),
        "lifetime" => cmd_lifetime(&guest, &sub_args, global.json),
        "load" => cmd_load(&guest, &sub_args, global.json),
        "limits" => cmd_limits(&guest, &sub_args, global.json),
        other => Err(CliError::Usage(format!("unknown subcommand `{other}`"))),
    }
}

fn cmd_version(args: &[String], json: bool) -> Result<(), CliError> {
    reject_extra_args("version", args)?;
    if json {
        println!("{}", version_json().to_pretty_string());
    } else {
        println!("{}", format_version_text());
    }
    Ok(())
}

fn format_version_text() -> String {
    format!("{BINARY_NAME} {BINARY_VERSION_TAG}")
}

fn version_json() -> JsonValue {
    JsonValue::Object(vec![
        ("binary".into(), JsonValue::str(BINARY_NAME)),
        ("binary_version".into(), JsonValue::Number(BINARY_VERSION)),
        (
            "binary_version_tag".into(),
            JsonValue::str(BINARY_VERSION_TAG),
        ),
    ])
}

const USAGE_TEXT: &str = "\
Usage: rvisor-guest [global options] <subcommand> [options]

Global options:
  --root <dir>           Guest interface root (default: $RVISOR_GUEST_DIR or /run/rvisor)
  --cgroup-root <dir>    Cgroup v2 root (default: $RVISOR_CGROUP_DIR or /sys/fs/cgroup)
  --json                 Format output as JSON
  -V, --version          Show binary version
  -h, --help             Show this help message

Subcommands:
  info                                    Show combined sandbox metadata, events, and maintenance
  meta [key]                              Read one metadata key or list all meta/* values
  events [--watch] [--interval-ms N] [--timeout-ms N] [--count N]
                                          Read or watch monotonic event counters
  maintenance                             List active maintenance and preemption notices
  signal [get | set <event> <signal> | clear <event>]
                                          Read, register, or clear event signals (/run/rvisor/signal)
  hold <kind> <max-ms> [--wait-ms N] [--ack <event-id>]
                                          Acquire an open-file-scoped hold guard
  snapshot [--mode <mode>] [--option k=v] Trigger a snapshot transaction
  fork [--option k=v]                     Trigger a fork transaction
  lifetime [value]                        Read or update the sandbox lifetime attribute
  load [get | [set] <score>]              Read or report the replica numeric load score (/run/rvisor/load)
  limits                                  Read cgroup v2 resource limits and usage
  version                                 Print binary version (supports --json)";

fn print_usage() {
    println!("{USAGE_TEXT}");
}

fn print_usage_to_stderr() {
    eprintln!("{USAGE_TEXT}");
}
