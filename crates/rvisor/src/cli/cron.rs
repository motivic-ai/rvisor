use rvisor_sdk::{CreateCronTriggerRequest, CronTrigger, UpdateCronTriggerRequest};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;

pub(crate) fn cmd_cron(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("cron");
        return Ok(EXIT_USAGE);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_subcommand_help("cron");
        return Ok(EXIT_OK);
    }
    let rest = &args[1..];
    match sub {
        "create" => {
            let mut name: Option<String> = None;
            let mut expr: Option<String> = None;
            let mut target_function: Option<String> = None;
            let mut target_image: Option<String> = None;
            let mut spec_digest: Option<String> = None;
            let mut at_least_once: Option<bool> = None;
            let mut cancel_existing_run: Option<bool> = None;
            let mut enabled: Option<bool> = None;
            let mut tenant_id: Option<u64> = None;

            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("cron");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--expr" => expr = Some(next_value(rest, &mut i, "--expr")?),
                    "--target-function" => {
                        target_function = Some(next_value(rest, &mut i, "--target-function")?);
                    }
                    "--target-image" => {
                        target_image = Some(next_value(rest, &mut i, "--target-image")?);
                    }
                    "--spec-digest" => {
                        spec_digest = Some(next_value(rest, &mut i, "--spec-digest")?);
                    }
                    "--at-least-once" => at_least_once = Some(true),
                    "--no-at-least-once" => at_least_once = Some(false),
                    "--cancel-existing-run" => cancel_existing_run = Some(true),
                    "--no-cancel-existing-run" => cancel_existing_run = Some(false),
                    "--enabled" => enabled = Some(true),
                    "--disabled" => enabled = Some(false),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `cron create`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`cron create` requires <NAME>"))?;
            let expr =
                expr.ok_or_else(|| CliExit::usage("`cron create` requires --expr <CRON_EXPR>"))?;
            let mut req = CreateCronTriggerRequest::new(name, expr);
            req.target_function = target_function;
            req.target_image = target_image;
            req.spec_digest = spec_digest;
            req.at_least_once = at_least_once;
            req.cancel_existing_run = cancel_existing_run;
            req.enabled = enabled;
            req.tenant_id = tenant_id;

            let client = global.build_client()?;
            let trig = client
                .create_cron_trigger(&req)
                .map_err(CliExit::from_sdk)?;
            print_cron_trigger(&trig, global.json);
            Ok(EXIT_OK)
        }
        "ls" | "list" | "internal-ls" => {
            let mut internal = sub == "internal-ls";
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("cron");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--internal" => internal = true,
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `cron {sub}`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let list = if internal {
                global
                    .build_admin_client()?
                    .list_internal_cron_triggers(tenant_id)
                    .map_err(CliExit::from_sdk)?
            } else {
                global
                    .build_client()?
                    .list_cron_triggers(tenant_id)
                    .map_err(CliExit::from_sdk)?
            };
            if global.json {
                println!("{}", list.to_json_string());
            } else if list.triggers.is_empty() {
                println!("(no cron triggers)");
            } else {
                println!(
                    "{:<24} {:<24} {:<8} {:<16} {:<8} {:<24}",
                    "ID", "NAME", "TENANT", "EXPR", "ENABLED", "TARGET"
                );
                for t in &list.triggers {
                    let target = t
                        .target_function
                        .as_deref()
                        .or(t.target_image.as_deref())
                        .or(t.spec_digest.as_deref())
                        .unwrap_or("-");
                    println!(
                        "{:<24} {:<24} {:<8} {:<16} {:<8} {:<24}",
                        t.id,
                        t.name,
                        t.tenant_id,
                        t.expr,
                        if t.enabled { "yes" } else { "no" },
                        target
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "get" | "inspect" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("cron");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `cron get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let id = name.ok_or_else(|| CliExit::usage("`cron get` requires <ID>"))?;
            let client = global.build_client()?;
            let trig = client
                .get_cron_trigger(&id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_cron_trigger(&trig, global.json);
            Ok(EXIT_OK)
        }
        "update" | "patch" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut req = UpdateCronTriggerRequest::new();
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("cron");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--expr" => req.expr = Some(next_value(rest, &mut i, "--expr")?),
                    "--target-function" => {
                        req.target_function =
                            Some(Some(next_value(rest, &mut i, "--target-function")?));
                    }
                    "--clear-target-function" => req.target_function = Some(None),
                    "--target-image" => {
                        req.target_image = Some(Some(next_value(rest, &mut i, "--target-image")?));
                    }
                    "--clear-target-image" => req.target_image = Some(None),
                    "--spec-digest" => {
                        req.spec_digest = Some(Some(next_value(rest, &mut i, "--spec-digest")?));
                    }
                    "--clear-spec-digest" => req.spec_digest = Some(None),
                    "--at-least-once" => req.at_least_once = Some(true),
                    "--no-at-least-once" => req.at_least_once = Some(false),
                    "--cancel-existing-run" => req.cancel_existing_run = Some(true),
                    "--no-cancel-existing-run" => req.cancel_existing_run = Some(false),
                    "--enabled" => req.enabled = Some(true),
                    "--disabled" => req.enabled = Some(false),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `cron update`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let id = name.ok_or_else(|| CliExit::usage("`cron update` requires <ID>"))?;
            let client = global.build_client()?;
            let trig = client
                .update_cron_trigger(&id, &req, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_cron_trigger(&trig, global.json);
            Ok(EXIT_OK)
        }
        "rm" | "delete" | "del" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("cron");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `cron rm`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let id = name.ok_or_else(|| CliExit::usage("`cron rm` requires <ID>"))?;
            let client = global.build_client()?;
            let resp = client
                .delete_cron_trigger(&id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("deleted cron trigger {}", resp.id);
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `cron` subcommand `{other}` (expected `create`, `ls`, `internal-ls`, `get`, `update`, or `rm`)"
        ))),
    }
}

fn print_cron_trigger(trig: &CronTrigger, json: bool) {
    if json {
        println!("{}", trig.to_json_string());
        return;
    }
    println!("id: {}", trig.id);
    println!("name: {}", trig.name);
    println!("tenant_id: {}", trig.tenant_id);
    println!("expr: {}", trig.expr);
    if let Some(ref f) = trig.target_function {
        println!("target_function: {f}");
    }
    if let Some(ref img) = trig.target_image {
        println!("target_image: {img}");
    }
    if let Some(ref cmd) = trig.command {
        println!("command: {}", cmd.join(" "));
    }
    if let Some(ref d) = trig.spec_digest {
        println!("spec_digest: {d}");
    }
    println!("at_least_once: {}", trig.at_least_once);
    println!("cancel_existing_run: {}", trig.cancel_existing_run);
    println!("enabled: {}", trig.enabled);
    if let Some(ts) = trig.next_firing_unix_ms {
        println!("next_firing_unix_ms: {ts}");
    }
    if let Some(ts) = trig.last_fired_unix_ms {
        println!("last_fired_unix_ms: {ts}");
    }
    println!("created_at_unix_ms: {}", trig.created_at_unix_ms);
    println!("updated_at_unix_ms: {}", trig.updated_at_unix_ms);
}
