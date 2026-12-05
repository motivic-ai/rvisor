use rvisor_sdk::{
    CreateFunctionPoolRequest, FunctionPool, FunctionStatus, UpdateFunctionPoolRequest,
    job_runtime_str, job_tier_str, parse_job_runtime, parse_job_tier,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_u32, parse_u64, try_consume_global,
};
use super::duration::{parse_cpu_millis, parse_duration_ms, parse_size_mib};
use super::help::print_subcommand_help;

pub(crate) fn cmd_function(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("function");
        return Ok(EXIT_USAGE);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        print_subcommand_help("function");
        return Ok(EXIT_OK);
    }
    let rest = &args[1..];
    match sub {
        "create" => {
            let mut name: Option<String> = None;
            let mut image: Option<String> = None;
            let mut spec_digest: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut vcpus: Option<f64> = None;
            let mut ram_mib: Option<u32> = None;
            let mut tier = None;
            let mut runtime = None;
            let mut target_concurrency: Option<u32> = None;
            let mut max_concurrency: Option<u32> = None;
            let mut min_replicas: Option<u32> = None;
            let mut max_replicas: Option<u32> = None;
            let mut buffer_replicas: Option<u32> = None;
            let mut scaleup_window_ms: Option<u64> = None;
            let mut scaledown_window_ms: Option<u64> = None;
            let mut stale_after_ms: Option<u64> = None;
            let mut queue_age_target_ms: Option<u64> = None;
            let mut max_queued: Option<u32> = None;

            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--image" => image = Some(next_value(rest, &mut i, "--image")?),
                    "--spec-digest" => {
                        spec_digest = Some(next_value(rest, &mut i, "--spec-digest")?);
                    }
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--cpu" => {
                        let raw = next_value(rest, &mut i, "--cpu")?;
                        vcpus = Some(parse_cpu_millis(&raw, "--cpu")? as f64 / 1000.0);
                    }
                    "--memory" => {
                        let raw = next_value(rest, &mut i, "--memory")?;
                        ram_mib = Some(parse_size_mib(&raw, "--memory")?);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        let parsed = parse_job_runtime(&raw).map_err(CliExit::from_sdk)?;
                        if parsed == rvisor_sdk::JobRuntime::Vivid {
                            return Err(CliExit::usage(
                                "runtime `vivid` is not supported for functions: expected `warden` or `bare`",
                            ));
                        }
                        runtime = Some(parsed);
                    }
                    "--target-concurrency" => {
                        let raw = next_value(rest, &mut i, "--target-concurrency")?;
                        target_concurrency = Some(parse_u32(&raw, "--target-concurrency")?);
                    }
                    "--max-concurrency" => {
                        let raw = next_value(rest, &mut i, "--max-concurrency")?;
                        max_concurrency = Some(parse_u32(&raw, "--max-concurrency")?);
                    }
                    "--min-replicas" => {
                        let raw = next_value(rest, &mut i, "--min-replicas")?;
                        min_replicas = Some(parse_u32(&raw, "--min-replicas")?);
                    }
                    "--max-replicas" => {
                        let raw = next_value(rest, &mut i, "--max-replicas")?;
                        max_replicas = Some(parse_u32(&raw, "--max-replicas")?);
                    }
                    "--buffer-replicas" => {
                        let raw = next_value(rest, &mut i, "--buffer-replicas")?;
                        buffer_replicas = Some(parse_u32(&raw, "--buffer-replicas")?);
                    }
                    "--scaleup-window" => {
                        let raw = next_value(rest, &mut i, "--scaleup-window")?;
                        scaleup_window_ms = Some(parse_duration_ms(&raw, "--scaleup-window")?);
                    }
                    "--scaledown-window" => {
                        let raw = next_value(rest, &mut i, "--scaledown-window")?;
                        scaledown_window_ms = Some(parse_duration_ms(&raw, "--scaledown-window")?);
                    }
                    "--stale-after-ms" => {
                        let raw = next_value(rest, &mut i, "--stale-after-ms")?;
                        stale_after_ms = Some(parse_u64(&raw, "--stale-after-ms")?);
                    }
                    "--queue-age-target" => {
                        let raw = next_value(rest, &mut i, "--queue-age-target")?;
                        queue_age_target_ms = Some(parse_duration_ms(&raw, "--queue-age-target")?);
                    }
                    "--max-queued" => {
                        let raw = next_value(rest, &mut i, "--max-queued")?;
                        max_queued = Some(parse_u32(&raw, "--max-queued")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `function create`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function create` requires <NAME>"))?;
            let mut req = CreateFunctionPoolRequest::new(name);
            req.image = image;
            req.spec_digest = spec_digest;
            req.tenant_id = tenant_id;
            req.vcpus = vcpus;
            req.ram_mib = ram_mib;
            req.tier = tier;
            req.runtime = runtime;
            req.target_concurrency = target_concurrency;
            req.max_concurrency = max_concurrency;
            req.min_replicas = min_replicas;
            req.max_replicas = max_replicas;
            req.buffer_replicas = buffer_replicas;
            req.scaleup_window_ms = scaleup_window_ms;
            req.scaledown_window_ms = scaledown_window_ms;
            req.stale_after_ms = stale_after_ms;
            req.queue_age_target_ms = queue_age_target_ms;
            req.max_queued = max_queued;

            let client = global.build_client()?;
            let pool = client.create_function(&req).map_err(CliExit::from_sdk)?;
            print_function_pool(&pool, global.json);
            Ok(EXIT_OK)
        }
        "ls" | "list" | "internal-ls" => {
            let mut internal = sub == "internal-ls";
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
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
                            "unexpected argument for `function {sub}`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            if internal && tenant_id.is_some() {
                return Err(CliExit::usage(
                    "`--internal` lists all tenants and cannot be combined with `--tenant-id`",
                ));
            }
            if internal {
                let admin = global.build_admin_client()?;
                let list = admin.list_internal_functions().map_err(CliExit::from_sdk)?;
                if global.json {
                    println!("{}", list.to_json_string());
                } else if list.functions.is_empty() {
                    println!("(no functions)");
                } else {
                    println!(
                        "{:<24} {:<8} {:<5} {:<10} {:<8} {:<10} {:<10} {:<24}",
                        "NAME", "TENANT", "REV", "TIER", "RUNTIME", "REPLICAS", "QUEUE", "IMAGE"
                    );
                    for f in &list.functions {
                        let replicas = format!("{}-{}", f.min_replicas, f.max_replicas);
                        let img = f
                            .image
                            .as_deref()
                            .or(f.spec_digest.as_deref())
                            .unwrap_or("-");
                        println!(
                            "{:<24} {:<8} {:<5} {:<10} {:<8} {:<10} {:<10} {:<24}",
                            f.name,
                            f.tenant_id,
                            f.revision,
                            job_tier_str(f.tier),
                            job_runtime_str(f.runtime),
                            replicas,
                            f.queue_object_id,
                            img
                        );
                    }
                }
            } else {
                let client = global.build_client()?;
                let list = client
                    .list_functions(tenant_id)
                    .map_err(CliExit::from_sdk)?;
                if global.json {
                    println!("{}", list.to_json_string());
                } else if list.functions.is_empty() {
                    println!("(no functions)");
                } else {
                    println!(
                        "{:<24} {:<24} {:<8} {:<5} {:<10} {:<8} {:<10} {:<24}",
                        "ID", "NAME", "TENANT", "REV", "TIER", "RUNTIME", "REPLICAS", "IMAGE"
                    );
                    for f in &list.functions {
                        let replicas = format!("{}-{}", f.min_replicas, f.max_replicas);
                        let img = f.image.as_deref().unwrap_or("-");
                        println!(
                            "{:<24} {:<24} {:<8} {:<5} {:<10} {:<8} {:<10} {:<24}",
                            f.id,
                            f.name,
                            f.tenant_id,
                            f.revision,
                            job_tier_str(f.tier),
                            job_runtime_str(f.runtime),
                            replicas,
                            img
                        );
                    }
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
                    print_subcommand_help("function");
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
                            "unexpected argument for `function get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function get` requires <NAME>"))?;
            let client = global.build_client()?;
            let pool = client
                .get_function(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_function_pool(&pool, global.json);
            Ok(EXIT_OK)
        }
        "update" | "patch" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut req = UpdateFunctionPoolRequest::new();
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--image" => req.image = Some(Some(next_value(rest, &mut i, "--image")?)),
                    "--clear-image" => req.image = Some(None),
                    "--spec-digest" => {
                        req.spec_digest = Some(Some(next_value(rest, &mut i, "--spec-digest")?));
                    }
                    "--clear-spec-digest" => req.spec_digest = Some(None),
                    "--cpu" => {
                        let raw = next_value(rest, &mut i, "--cpu")?;
                        req.vcpus = Some(parse_cpu_millis(&raw, "--cpu")? as f64 / 1000.0);
                    }
                    "--memory" => {
                        let raw = next_value(rest, &mut i, "--memory")?;
                        req.ram_mib = Some(parse_size_mib(&raw, "--memory")?);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        req.tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--target-concurrency" => {
                        let raw = next_value(rest, &mut i, "--target-concurrency")?;
                        req.target_concurrency = Some(parse_u32(&raw, "--target-concurrency")?);
                    }
                    "--max-concurrency" => {
                        let raw = next_value(rest, &mut i, "--max-concurrency")?;
                        req.max_concurrency = Some(parse_u32(&raw, "--max-concurrency")?);
                    }
                    "--expected-revision" => {
                        let raw = next_value(rest, &mut i, "--expected-revision")?;
                        req.expected_revision = Some(parse_u64(&raw, "--expected-revision")?);
                    }
                    "--min-replicas" => {
                        let raw = next_value(rest, &mut i, "--min-replicas")?;
                        req.min_replicas = Some(parse_u32(&raw, "--min-replicas")?);
                    }
                    "--max-replicas" => {
                        let raw = next_value(rest, &mut i, "--max-replicas")?;
                        req.max_replicas = Some(parse_u32(&raw, "--max-replicas")?);
                    }
                    "--buffer-replicas" => {
                        let raw = next_value(rest, &mut i, "--buffer-replicas")?;
                        req.buffer_replicas = Some(parse_u32(&raw, "--buffer-replicas")?);
                    }
                    "--scaleup-window" => {
                        let raw = next_value(rest, &mut i, "--scaleup-window")?;
                        req.scaleup_window_ms = Some(parse_duration_ms(&raw, "--scaleup-window")?);
                    }
                    "--scaledown-window" => {
                        let raw = next_value(rest, &mut i, "--scaledown-window")?;
                        req.scaledown_window_ms =
                            Some(parse_duration_ms(&raw, "--scaledown-window")?);
                    }
                    "--stale-after-ms" => {
                        let raw = next_value(rest, &mut i, "--stale-after-ms")?;
                        req.stale_after_ms = Some(parse_u64(&raw, "--stale-after-ms")?);
                    }
                    "--queue-age-target" => {
                        let raw = next_value(rest, &mut i, "--queue-age-target")?;
                        req.queue_age_target_ms =
                            Some(Some(parse_duration_ms(&raw, "--queue-age-target")?));
                    }
                    "--clear-queue-age-target-ms" => req.queue_age_target_ms = Some(None),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `function update`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function update` requires <NAME>"))?;
            let client = global.build_client()?;
            let pool = client
                .update_function(&name, &req, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_function_pool(&pool, global.json);
            Ok(EXIT_OK)
        }
        "status" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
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
                            "unexpected argument for `function status`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function status` requires <NAME>"))?;
            let client = global.build_client()?;
            let status = client
                .get_function_status(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_function_status(&status, global.json);
            Ok(EXIT_OK)
        }
        "rollback" => {
            let mut name: Option<String> = None;
            let mut to_revision: Option<u64> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--to" => {
                        let raw = next_value(rest, &mut i, "--to")?;
                        to_revision = Some(parse_u64(&raw, "--to")?);
                    }
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `function rollback`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function rollback` requires <NAME>"))?;
            let rev = to_revision
                .ok_or_else(|| CliExit::usage("`function rollback` requires --to <REVISION>"))?;
            let client = global.build_client()?;
            let pool = client
                .rollback_function(&name, rev, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_function_pool(&pool, global.json);
            Ok(EXIT_OK)
        }
        "retire" => {
            let mut name: Option<String> = None;
            let mut revision: Option<u64> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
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
                    arg if !arg.starts_with('-') && revision.is_none() => {
                        revision = Some(parse_u64(arg, "<REVISION>")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `function retire`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function retire` requires <NAME>"))?;
            let rev =
                revision.ok_or_else(|| CliExit::usage("`function retire` requires <REVISION>"))?;
            let client = global.build_client()?;
            let resp = client
                .retire_function_revision(&name, rev, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("retired function {} revision {}", resp.name, resp.revision);
            }
            Ok(EXIT_OK)
        }
        "rm" | "delete" | "del" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("function");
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
                            "unexpected argument for `function rm`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`function rm` requires <NAME>"))?;
            let client = global.build_client()?;
            let resp = client
                .delete_function(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("deleted function {}", resp.id);
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `function` subcommand `{other}` (expected `create`, `ls`, `internal-ls`, `get`, `status`, `update`, `rollback`, `retire`, or `rm`)"
        ))),
    }
}

fn print_function_pool(pool: &FunctionPool, json: bool) {
    if json {
        println!("{}", pool.to_json_string());
        return;
    }
    println!("id: {}", pool.id);
    println!("name: {}", pool.name);
    println!("tenant_id: {}", pool.tenant_id);
    println!("revision: {}", pool.revision);
    if let Some(ref image) = pool.image {
        println!("image: {image}");
    }
    println!("vcpus: {}", pool.vcpus);
    println!("ram_mib: {}", pool.ram_mib);
    println!("tier: {}", job_tier_str(pool.tier));
    println!("runtime: {}", job_runtime_str(pool.runtime));
    println!(
        "concurrency: target={} max={}",
        pool.target_concurrency, pool.max_concurrency
    );
    println!(
        "replicas: min={} max={} buffer={}",
        pool.min_replicas, pool.max_replicas, pool.buffer_replicas
    );
    println!(
        "windows_ms: scaleup={} scaledown={} stale_after={}",
        pool.scaleup_window_ms, pool.scaledown_window_ms, pool.stale_after_ms
    );
    if let Some(ms) = pool.queue_age_target_ms {
        println!("queue_age_target_ms: {ms}");
    }
    if let Some(mq) = pool.max_queued {
        println!("max_queued: {mq}");
    }
    println!("created_at_unix_ms: {}", pool.created_at_unix_ms);
    println!("updated_at_unix_ms: {}", pool.updated_at_unix_ms);
    if !pool.revisions.is_empty() {
        println!("revisions:");
        for r in &pool.revisions {
            let target = r.image.as_deref().unwrap_or("-");
            println!(
                "  rev={} current={} image={}",
                r.revision, r.current, target
            );
        }
    }
}

fn print_function_status(status: &FunctionStatus, json: bool) {
    if json {
        println!("{}", status.to_json_string());
        return;
    }
    if status.revisions.is_empty() {
        println!("(no revisions)");
        return;
    }
    println!(
        "{:<6} {:<7} {:<7} {:<8} {:<5} {:<8} {:<8} {:<9} {:<13} {:<14}",
        "REV",
        "CURRENT",
        "DESIRED",
        "STARTING",
        "READY",
        "STOPPING",
        "QUEUED",
        "IN_FLIGHT",
        "OLDEST_AGE_MS",
        "SAMPLED_AT_MS"
    );
    for r in &status.revisions {
        let (queued, in_flight, age, sampled) = match &r.sample {
            Some(s) => (
                s.queued.to_string(),
                s.in_flight.to_string(),
                s.oldest_queued_age_ms.to_string(),
                s.sampled_at_unix_ms.to_string(),
            ),
            None => ("-".into(), "-".into(), "-".into(), "-".into()),
        };
        println!(
            "{:<6} {:<7} {:<7} {:<8} {:<5} {:<8} {:<8} {:<9} {:<13} {:<14}",
            r.revision,
            r.current,
            r.desired,
            r.starting,
            r.ready,
            r.stopping,
            queued,
            in_flight,
            age,
            sampled
        );
    }
}
