use rvisor_guest::GuestInterface;
use rvisor_guest::json::JsonValue;

use super::CliError;
use super::args::{parse_u64_flag, reject_extra_args};

pub(super) fn cmd_info(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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
        .filter(|(k, _)| !matches!(k.as_str(), "job_id" | "template" | "region" | "tier"))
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
            match ev.reason_str() {
                Some(reason) => {
                    println!("  {} {} {}ms {reason}", ev.id, ev.kind, ev.remaining_ms);
                }
                None => println!("  {} {} {}ms", ev.id, ev.kind, ev.remaining_ms),
            }
        }
    }
    Ok(())
}

pub(super) fn cmd_meta(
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

pub(super) fn cmd_lifetime(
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

pub(super) fn cmd_load(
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

pub(super) fn cmd_limits(
    guest: &GuestInterface,
    args: &[String],
    json: bool,
) -> Result<(), CliError> {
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
