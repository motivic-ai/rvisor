use std::io::{self, Write};
use std::time::{Duration, Instant};

use rvisor_guest::json::JsonValue;
use rvisor_guest::{
    GuestError, GuestInterface, MaintenanceEvent, SignalEvent, validate_signal_spec,
};

use super::CliError;
use super::args::{parse_u64_flag, parse_usize_flag, reject_extra_args};

const DEFAULT_WATCH_INTERVAL_MS: u64 = 50;

pub(super) fn cmd_events(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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

pub(super) fn cmd_maintenance(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
    reject_extra_args("maintenance", args)?;
    let events = guest.read_maintenance()?;
    if json {
        let items = events.iter().map(MaintenanceEvent::to_json).collect();
        println!("{}", JsonValue::Array(items).to_pretty_string());
    } else {
        for ev in events {
            match ev.reason_str() {
                Some(reason) => println!("{} {} {}ms {reason}", ev.id, ev.kind, ev.remaining_ms),
                None => println!("{} {} {}ms", ev.id, ev.kind, ev.remaining_ms),
            }
        }
    }
    Ok(())
}

pub(super) fn cmd_signal(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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
