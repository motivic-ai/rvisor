#![forbid(unsafe_code)]

//! CLI helper binary for processes running inside an rvisor sandbox.

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_guest::json::JsonValue;
use rvisor_guest::{
    BINARY_VERSION, BINARY_VERSION_TAG, ForkRequest, GuestError, GuestInterface, HoldRequest,
    MaintenanceEvent, SignalEvent, SnapshotRequest, TransactionResult, validate_signal_spec,
};

const BINARY_NAME: &str = "rvisor-guest";
const DEFAULT_WATCH_INTERVAL_MS: u64 = 50;

#[derive(Debug)]
enum CliError {
    Usage(String),
    Guest(GuestError),
}

impl From<GuestError> for CliError {
    fn from(err: GuestError) -> Self {
        Self::Guest(err)
    }
}

struct GlobalOpts {
    root: Option<PathBuf>,
    cgroup_root: Option<PathBuf>,
    json: bool,
    help: bool,
    version: bool,
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => {}
        Err(CliError::Usage(msg)) => {
            eprintln!("error: {msg}");
            eprintln!("run `rvisor-guest --help` for usage");
            process::exit(2);
        }
        Err(CliError::Guest(err)) => {
            eprintln!("error: {err}");
            process::exit(1);
        }
    }
}

fn run(args: &[String]) -> Result<(), CliError> {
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

fn parse_global_args(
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

fn reject_extra_args(cmd: &str, args: &[String]) -> Result<(), CliError> {
    if let Some(first) = args.first() {
        return Err(CliError::Usage(format!(
            "unexpected argument `{first}` for `{cmd}`"
        )));
    }
    Ok(())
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

fn cmd_info(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    reject_extra_args("info", args)?;
    let info = guest.sandbox_info()?;
    if json {
        println!("{}", info.to_json().to_pretty_string());
        return Ok(());
    }

    println!("job_id: {}", info.job_id.as_deref().unwrap_or("-"));
    println!("template: {}", info.template.as_deref().unwrap_or("-"));
    println!("region: {}", info.region.as_deref().unwrap_or("-"));
    println!("tier: {}", info.tier.as_deref().unwrap_or("-"));

    let extra_meta: Vec<(&String, &String)> = info
        .meta
        .iter()
        .filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "job_id" | "sandbox_id" | "template" | "region" | "tier"
            )
        })
        .collect();
    if !extra_meta.is_empty() {
        println!("meta:");
        for (k, v) in extra_meta {
            println!("  {k}={v}");
        }
    }

    println!("events:");
    if info.events.is_empty() {
        println!("  (none)");
    } else {
        for (k, v) in info.events.counters() {
            println!("  {k} {v}");
        }
    }

    println!("maintenance:");
    if info.maintenance.is_empty() {
        println!("  (none)");
    } else {
        for ev in &info.maintenance {
            println!("  {} {} {}ms", ev.id, ev.kind, ev.remaining_ms);
        }
    }
    Ok(())
}

fn cmd_meta(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut positional = Vec::new();
    let mut after_dd = false;
    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with('-') {
            return Err(CliError::Usage(format!("unknown `meta` option `{arg}`")));
        }
        positional.push(arg.as_str());
    }

    match positional.as_slice() {
        [] => {
            let meta = guest.read_all_meta()?;
            if json {
                let entries = meta
                    .into_iter()
                    .map(|(k, v)| (k, JsonValue::str(v)))
                    .collect();
                println!("{}", JsonValue::Object(entries).to_pretty_string());
            } else {
                for (k, v) in meta {
                    println!("{k}={v}");
                }
            }
            Ok(())
        }
        [key] => {
            let value = guest.read_meta(key)?;
            if json {
                let obj = JsonValue::Object(vec![
                    ("key".into(), JsonValue::str(*key)),
                    ("value".into(), JsonValue::str(value)),
                ]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{value}");
            }
            Ok(())
        }
        _ => Err(CliError::Usage(
            "`meta` takes at most one positional key".into(),
        )),
    }
}

fn cmd_events(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut watch = false;
    let mut interval_ms: Option<u64> = None;
    let mut timeout_ms: Option<u64> = None;
    let mut count: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--watch" => watch = true,
            "--interval-ms" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--interval-ms requires a number".into()))?;
                interval_ms = Some(parse_u64_flag("--interval-ms", raw)?);
            }
            s if s.starts_with("--interval-ms=") => {
                interval_ms = Some(parse_u64_flag(
                    "--interval-ms",
                    &s["--interval-ms=".len()..],
                )?);
            }
            "--timeout-ms" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--timeout-ms requires a number".into()))?;
                timeout_ms = Some(parse_u64_flag("--timeout-ms", raw)?);
            }
            s if s.starts_with("--timeout-ms=") => {
                timeout_ms = Some(parse_u64_flag("--timeout-ms", &s["--timeout-ms=".len()..])?);
            }
            "--count" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--count requires a number".into()))?;
                count = Some(parse_usize_flag("--count", raw)?);
            }
            s if s.starts_with("--count=") => {
                count = Some(parse_usize_flag("--count", &s["--count=".len()..])?);
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unknown `events` argument `{other}`"
                )));
            }
        }
        i += 1;
    }

    if !watch {
        if interval_ms.is_some() || timeout_ms.is_some() || count.is_some() {
            return Err(CliError::Usage(
                "`--interval-ms`, `--timeout-ms`, and `--count` require `--watch`".into(),
            ));
        }
        let events = guest.read_events()?;
        if json {
            println!("{}", events.to_json().to_pretty_string());
        } else {
            for (k, v) in events.counters() {
                println!("{k} {v}");
            }
        }
        return Ok(());
    }

    let interval = Duration::from_millis(interval_ms.unwrap_or(DEFAULT_WATCH_INTERVAL_MS));
    let target_count = count.unwrap_or(1);
    let deadline = timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    let mut watcher = guest.watch_events()?;

    let mut emitted = 0usize;
    let mut stdout = io::stdout();

    loop {
        let remaining = deadline.map(|dl| dl.saturating_duration_since(Instant::now()));
        match watcher.wait_for_change_optional(remaining, interval) {
            Ok(delta) => {
                let write_res: io::Result<()> = if json {
                    let rendered = if target_count == 1 {
                        delta.to_json().to_pretty_string()
                    } else {
                        delta.to_json().to_compact_string()
                    };
                    writeln!(stdout, "{rendered}")
                } else {
                    delta.changes.iter().try_for_each(|change| {
                        writeln!(
                            stdout,
                            "{} {} -> {} (+{})",
                            change.key,
                            change.previous,
                            change.current,
                            change.delta()
                        )
                    })
                };
                match write_res.and_then(|()| stdout.flush()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                    Err(err) => {
                        return Err(CliError::Guest(GuestError::Io {
                            path: None,
                            source: err,
                        }));
                    }
                }
                emitted += 1;
                if target_count > 0 && emitted >= target_count {
                    return Ok(());
                }
            }
            Err(GuestError::Timeout { .. }) if target_count == 0 && emitted > 0 => {
                return Ok(());
            }
            Err(err) => return Err(CliError::Guest(err)),
        }
    }
}

fn cmd_maintenance(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    reject_extra_args("maintenance", args)?;
    let events = guest.read_maintenance()?;
    if json {
        let items = events.iter().map(MaintenanceEvent::to_json).collect();
        println!("{}", JsonValue::Array(items).to_pretty_string());
    } else {
        for ev in events {
            println!("{} {} {}ms", ev.id, ev.kind, ev.remaining_ms);
        }
    }
    Ok(())
}

fn cmd_signal(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut positional = Vec::new();
    let mut after_dd = false;
    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with('-') {
            return Err(CliError::Usage(format!("unknown `signal` option `{arg}`")));
        }
        positional.push(arg.as_str());
    }

    match positional.as_slice() {
        [] | ["get"] => {
            let table = guest.read_signals()?;
            if json {
                println!("{}", table.to_json().to_pretty_string());
            } else {
                for (event, signo) in table.registrations() {
                    println!("{} {signo}", event.as_str());
                }
            }
            Ok(())
        }
        ["set", raw_event, raw_signal] => {
            let event = parse_signal_event(raw_event)?;
            let signo = validate_signal_spec(raw_signal)?;
            guest.set_signal(event, raw_signal)?;
            if json {
                let obj = JsonValue::Object(vec![
                    ("event".into(), JsonValue::str(event.as_str())),
                    ("signal".into(), JsonValue::str(*raw_signal)),
                    (
                        "signo".into(),
                        JsonValue::Number(u64::try_from(signo).unwrap_or(0)),
                    ),
                    ("updated".into(), JsonValue::Bool(true)),
                ]);
                println!("{}", obj.to_pretty_string());
            } else if signo == 0 {
                println!("{} cleared", event.as_str());
            } else {
                println!("{} {signo}", event.as_str());
            }
            Ok(())
        }
        ["set", ..] => Err(CliError::Usage(
            "usage: rvisor-guest signal set <event> <signal>".into(),
        )),
        ["clear", raw_event] => {
            let event = parse_signal_event(raw_event)?;
            guest.clear_signal(event)?;
            if json {
                let obj = JsonValue::Object(vec![
                    ("event".into(), JsonValue::str(event.as_str())),
                    ("signo".into(), JsonValue::Number(0)),
                    ("cleared".into(), JsonValue::Bool(true)),
                ]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{} cleared", event.as_str());
            }
            Ok(())
        }
        ["clear", ..] => Err(CliError::Usage(
            "usage: rvisor-guest signal clear <event>".into(),
        )),
        _ => Err(CliError::Usage(
            "`signal` expects `[get | set <event> <signal> | clear <event>]`".into(),
        )),
    }
}

fn parse_signal_event(raw: &str) -> Result<SignalEvent, CliError> {
    SignalEvent::parse(raw).ok_or_else(|| {
        CliError::Usage(format!(
            "invalid signal event `{raw}` (expected `cloned`, `resumed`, or `maintenance`)"
        ))
    })
}

fn cmd_hold(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut positional: Vec<String> = Vec::new();
    let mut wait_ms: Option<u64> = None;
    let mut ack_id: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--wait-ms" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--wait-ms requires a number".into()))?;
                wait_ms = Some(parse_u64_flag("--wait-ms", raw)?);
            }
            s if s.starts_with("--wait-ms=") => {
                wait_ms = Some(parse_u64_flag("--wait-ms", &s["--wait-ms=".len()..])?);
            }
            "--ack" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--ack requires an event ID".into()))?;
                ack_id = Some(raw.clone());
            }
            s if s.starts_with("--ack=") => {
                ack_id = Some(s["--ack=".len()..].to_owned());
            }
            other if other.starts_with('-') => {
                return Err(CliError::Usage(format!("unknown `hold` option `{other}`")));
            }
            other => positional.push(other.to_owned()),
        }
        i += 1;
    }

    if positional.len() != 2 {
        return Err(CliError::Usage(
            "usage: rvisor-guest hold <kind> <max-ms> [--wait-ms N] [--ack <event-id>]".into(),
        ));
    }

    let kind = &positional[0];
    let max_ms = positional[1].parse::<u64>().map_err(|_| {
        CliError::Usage(format!(
            "invalid `<max-ms>` value `{}` (expected u64)",
            positional[1]
        ))
    })?;

    let mut guard = guest.acquire_hold(HoldRequest::new(kind.clone(), max_ms))?;
    if let Some(ms) = wait_ms {
        thread::sleep(Duration::from_millis(ms));
    }
    if let Some(id) = &ack_id {
        guard.ack(id)?;
    }
    guard.release()?;

    if json {
        let obj = JsonValue::Object(vec![
            ("event_kind".into(), JsonValue::str(kind.clone())),
            ("max_ms".into(), JsonValue::Number(max_ms)),
            ("waited_ms".into(), JsonValue::Number(wait_ms.unwrap_or(0))),
            ("ack".into(), JsonValue::opt_str(ack_id.as_deref())),
            ("released".into(), JsonValue::Bool(true)),
        ]);
        println!("{}", obj.to_pretty_string());
    } else {
        let mut line = format!("hold kind={kind} max_ms={max_ms}");
        if let Some(ms) = wait_ms {
            line.push_str(&format!(" waited_ms={ms}"));
        }
        if let Some(id) = &ack_id {
            line.push_str(&format!(" ack={id}"));
        }
        line.push_str(" released=true");
        println!("{line}");
    }
    Ok(())
}

fn cmd_snapshot(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut req = SnapshotRequest::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--mode requires a value".into()))?;
                req.mode = Some(raw.clone());
            }
            s if s.starts_with("--mode=") => {
                req.mode = Some(s["--mode=".len()..].to_owned());
            }
            "--option" | "-o" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--option requires `key=value`".into()))?;
                let (k, v) = parse_kv_opt(raw)?;
                req.options.insert(k, v);
            }
            s if s.starts_with("--option=") => {
                let (k, v) = parse_kv_opt(&s["--option=".len()..])?;
                req.options.insert(k, v);
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unknown `snapshot` argument `{other}`"
                )));
            }
        }
        i += 1;
    }

    let result = guest.trigger_snapshot(req)?;
    print_transaction_result(&result, json);
    Ok(())
}

fn cmd_fork(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut req = ForkRequest::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--option" | "-o" => {
                i += 1;
                let raw = args
                    .get(i)
                    .ok_or_else(|| CliError::Usage("--option requires `key=value`".into()))?;
                let (k, v) = parse_kv_opt(raw)?;
                req.options.insert(k, v);
            }
            s if s.starts_with("--option=") => {
                let (k, v) = parse_kv_opt(&s["--option=".len()..])?;
                req.options.insert(k, v);
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unknown `fork` argument `{other}`"
                )));
            }
        }
        i += 1;
    }

    let result = guest.trigger_fork(req)?;
    print_transaction_result(&result, json);
    Ok(())
}

fn print_transaction_result(result: &TransactionResult, json: bool) {
    if json {
        println!("{}", result.to_json().to_pretty_string());
        return;
    }
    println!("role: {}", result.role);
    if let Some(id) = &result.snapshot_id {
        println!("snapshot_id: {id}");
    }
    if let Some(digest) = &result.manifest_digest {
        println!("manifest_digest: {digest}");
    }
    for (k, v) in &result.extra {
        println!("{k}: {v}");
    }
}

fn cmd_lifetime(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut positional = Vec::new();
    let mut after_dd = false;
    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with('-') {
            return Err(CliError::Usage(format!(
                "unknown `lifetime` option `{arg}`"
            )));
        }
        positional.push(arg.as_str());
    }

    match positional.as_slice() {
        [] => {
            let value = guest.read_lifetime()?;
            if json {
                let obj = JsonValue::Object(vec![("lifetime".into(), JsonValue::str(value))]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{value}");
            }
            Ok(())
        }
        [value] => {
            guest.set_lifetime(value)?;
            if json {
                let obj = JsonValue::Object(vec![
                    ("lifetime".into(), JsonValue::str(*value)),
                    ("updated".into(), JsonValue::Bool(true)),
                ]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{value}");
            }
            Ok(())
        }
        _ => Err(CliError::Usage(
            "`lifetime` takes at most one positional value".into(),
        )),
    }
}

fn cmd_load(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    let mut positional = Vec::new();
    let mut after_dd = false;
    for arg in args {
        if !after_dd && arg == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && arg.starts_with('-') {
            return Err(CliError::Usage(format!("unknown `load` option `{arg}`")));
        }
        positional.push(arg.as_str());
    }

    match positional.as_slice() {
        [] | ["get"] => {
            let score = guest.read_load_score()?;
            if json {
                let obj = JsonValue::Object(vec![("load_score".into(), JsonValue::Number(score))]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{score}");
            }
            Ok(())
        }
        ["set"] => Err(CliError::Usage(
            "`load set` requires a `<u64-score>`".into(),
        )),
        [raw] | ["set", raw] => {
            let score = parse_u64_flag("load score", raw)?;
            guest.set_load_score(score)?;
            if json {
                let obj = JsonValue::Object(vec![
                    ("load_score".into(), JsonValue::Number(score)),
                    ("updated".into(), JsonValue::Bool(true)),
                ]);
                println!("{}", obj.to_pretty_string());
            } else {
                println!("{score}");
            }
            Ok(())
        }
        _ => Err(CliError::Usage(
            "`load` expects `[get | [set] <u64-score>]`".into(),
        )),
    }
}

fn cmd_limits(guest: &GuestInterface, args: &[String], json: bool) -> Result<(), CliError> {
    reject_extra_args("limits", args)?;
    let limits = guest.read_cgroup_limits()?;
    if json {
        println!("{}", limits.to_json().to_pretty_string());
        return Ok(());
    }

    match limits.memory_max {
        Some(v) => println!("memory.max: {v}"),
        None => println!("memory.max: -"),
    }
    match limits.memory_current {
        Some(v) => println!("memory.current: {v}"),
        None => println!("memory.current: -"),
    }
    match limits.cpu_max {
        Some(cpu) => println!("cpu.max: {} {}", cpu.quota_us, cpu.period_us),
        None => println!("cpu.max: -"),
    }
    match limits.pids_max {
        Some(v) => println!("pids.max: {v}"),
        None => println!("pids.max: -"),
    }
    match limits.pids_current {
        Some(v) => println!("pids.current: {v}"),
        None => println!("pids.current: -"),
    }
    println!("memory.events:");
    if limits.memory_events.is_empty() {
        println!("  (none)");
    } else {
        for (k, v) in &limits.memory_events {
            println!("  {k} {v}");
        }
    }
    Ok(())
}

fn parse_u64_flag(flag: &str, raw: &str) -> Result<u64, CliError> {
    raw.parse::<u64>()
        .map_err(|_| CliError::Usage(format!("invalid value `{raw}` for {flag} (expected u64)")))
}

fn parse_usize_flag(flag: &str, raw: &str) -> Result<usize, CliError> {
    raw.parse::<usize>()
        .map_err(|_| CliError::Usage(format!("invalid value `{raw}` for {flag} (expected usize)")))
}

fn parse_kv_opt(raw: &str) -> Result<(String, String), CliError> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_owned()).collect()
    }

    #[test]
    fn parse_version_flags_and_subcommand() {
        let (opts, sub, args) = parse_global_args(&s(&["-V"])).unwrap();
        assert!(opts.version);
        assert!(sub.is_none());
        assert!(args.is_empty());

        let (opts, sub, args) = parse_global_args(&s(&["--version"])).unwrap();
        assert!(opts.version);
        assert!(sub.is_none());
        assert!(args.is_empty());

        let (opts, sub, args) = parse_global_args(&s(&["version", "--json"])).unwrap();
        assert!(!opts.version);
        assert!(opts.json);
        assert_eq!(sub.as_deref(), Some("version"));
        assert!(args.is_empty());
    }

    #[test]
    fn version_text_and_json_match_protocol_constants() {
        assert_eq!(
            format_version_text(),
            format!("rvisor-guest {BINARY_VERSION_TAG}")
        );
        assert_eq!(
            version_json().to_compact_string(),
            format!(
                r#"{{"binary":"rvisor-guest","binary_version":{BINARY_VERSION},"binary_version_tag":"{BINARY_VERSION_TAG}"}}"#
            )
        );
    }

    #[test]
    fn cmd_version_rejects_extra_args() {
        let err = cmd_version(&s(&["extra"]), false).unwrap_err();
        assert!(matches!(err, CliError::Usage(_)));
    }
}
