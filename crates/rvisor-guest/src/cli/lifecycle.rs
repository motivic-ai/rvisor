use std::thread;
use std::time::Duration;

use rvisor_guest::json::JsonValue;
use rvisor_guest::{ForkRequest, GuestInterface, HoldRequest, SnapshotRequest, TransactionResult};

use super::CliError;
use super::args::{parse_kv_opt, parse_u64_flag};

pub(super) fn cmd_hold(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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

pub(super) fn cmd_snapshot(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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

pub(super) fn cmd_fork(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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
