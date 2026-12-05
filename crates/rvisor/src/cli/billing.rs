use rvisor_sdk::{
    BillingLedgerQuery, BillingLedgerResponse, BillingUsageQuery, BillingUsageSummary,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;

pub(crate) fn parse_usage_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<BillingUsageQuery>, CliExit> {
    let mut query = BillingUsageQuery::new();
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("billing");
            return Ok(None);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--start-unix-ms" => {
                let raw = next_value(args, &mut i, "--start-unix-ms")?;
                query.start_unix_ms = Some(parse_u64(&raw, "--start-unix-ms")?);
            }
            "--end-unix-ms" => {
                let raw = next_value(args, &mut i, "--end-unix-ms")?;
                query.end_unix_ms = Some(parse_u64(&raw, "--end-unix-ms")?);
            }
            other => {
                return Err(CliExit::usage(format!(
                    "unexpected argument for `billing usage`: `{other}`"
                )));
            }
        }
        i += 1;
    }
    query.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(query))
}

pub(crate) fn parse_ledger_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<BillingLedgerQuery>, CliExit> {
    let mut query = BillingLedgerQuery::new();
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("billing");
            return Ok(None);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--start-unix-ms" => {
                let raw = next_value(args, &mut i, "--start-unix-ms")?;
                query.start_unix_ms = Some(parse_u64(&raw, "--start-unix-ms")?);
            }
            "--end-unix-ms" => {
                let raw = next_value(args, &mut i, "--end-unix-ms")?;
                query.end_unix_ms = Some(parse_u64(&raw, "--end-unix-ms")?);
            }
            "--cursor" => {
                query.cursor = Some(next_value(args, &mut i, "--cursor")?);
            }
            "--limit" => {
                let raw = next_value(args, &mut i, "--limit")?;
                let v = parse_u64(&raw, "--limit")?;
                query.limit = Some(
                    u32::try_from(v)
                        .map_err(|_| CliExit::usage(format!("`--limit {raw}` too large")))?,
                );
            }
            other => {
                return Err(CliExit::usage(format!(
                    "unexpected argument for `billing ledger`: `{other}`"
                )));
            }
        }
        i += 1;
    }
    query.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(query))
}

pub(crate) fn cmd_billing(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("billing");
        return Ok(EXIT_USAGE);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_subcommand_help("billing");
        return Ok(EXIT_OK);
    }
    let rest = &args[1..];
    match sub {
        "usage" => {
            let Some(query) = parse_usage_args(global, rest)? else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let summary = client.billing_usage(&query).map_err(CliExit::from_sdk)?;
            print_usage(&summary, global.json);
            Ok(EXIT_OK)
        }
        "ledger" => {
            let Some(query) = parse_ledger_args(global, rest)? else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let ledger = client.billing_ledger(&query).map_err(CliExit::from_sdk)?;
            print_ledger(&ledger, global.json);
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `billing` subcommand `{other}` (expected `usage` or `ledger`)"
        ))),
    }
}

fn print_usage(summary: &BillingUsageSummary, json: bool) {
    if json {
        println!("{}", summary.to_json_string());
        return;
    }
    println!("tenant_id: {}", summary.tenant_id);
    println!("period_start_unix_ms: {}", summary.period_start_unix_ms);
    println!("period_end_unix_ms: {}", summary.period_end_unix_ms);
    println!("cpu_ms: {}", summary.cpu_ms);
    println!("memory_mib_ms: {}", summary.memory_mib_ms);
    println!("gpu_ms: {}", summary.gpu_ms);
    println!("egress_bytes: {}", summary.egress_bytes);
    println!("storage_gib_hours: {}", summary.storage_gib_hours);
    println!("total_cost_micros: {}", summary.total_cost_micros);
    if let Some(bal) = summary.credit_balance_micros {
        println!("credit_balance_micros: {bal}");
    }
}

fn print_ledger(ledger: &BillingLedgerResponse, json: bool) {
    if json {
        println!("{}", ledger.to_json_string());
        return;
    }
    if ledger.items.is_empty() {
        println!("(no ledger entries)");
        return;
    }
    println!(
        "{:<16} {:<20} {:<12} {:<10} {:<12} {:<14} {:<16}",
        "ID", "JOB_ID", "RESOURCE", "QUANTITY", "UNIT", "AMOUNT_MICROS", "TIMESTAMP_MS"
    );
    for item in &ledger.items {
        let job_id = item.job_id.as_deref().unwrap_or("-");
        println!(
            "{:<16} {:<20} {:<12} {:<10} {:<12} {:<14} {:<16}",
            item.id,
            job_id,
            item.resource,
            item.quantity,
            item.unit,
            item.amount_micros,
            item.timestamp_unix_ms
        );
    }
    if let Some(ref cursor) = ledger.next_cursor {
        println!("next_cursor: {cursor}");
    }
}

#[cfg(test)]
#[path = "billing_test.rs"]
mod tests;
