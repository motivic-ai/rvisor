use rvisor_sdk::{
    CreateTenantRequest, ServiceAuthMode, ServiceTokenScope, StoreCertificateRequest,
    UpsertIngressRouteRequest, format_worker_id, parse_job_id,
};

use crate::json::{JsonObject, JsonValue, parse_json};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_single_str_arg,
    parse_single_u64_arg, parse_u64, try_consume_global,
};
use super::help::print_subcommand_help;

pub(crate) fn cmd_admin(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("admin");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("admin");
            Ok(EXIT_OK)
        }
        "workers" | "worker" => cmd_workers(global, rest),
        "quotas" | "quota" => cmd_frontend_quotas(global, rest),
        "alias" | "aliases" => cmd_alias(global, rest),
        "tenant" | "tenants" => cmd_tenant(global, rest),
        "ingress" => cmd_ingress(global, rest),
        "machines" | "machine" => crate::machines::run(global.json, rest).map_err(|e| CliExit {
            code: e.code,
            message: Some(e.message),
        }),
        other => Err(CliExit::usage(format!(
            "unknown `admin` subcommand `{other}` (run `rvisor admin --help`)"
        ))),
    }
}

pub(crate) fn cmd_domain(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("domain");
        return Ok(EXIT_OK);
    };
    let mapped = match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("domain");
            return Ok(EXIT_OK);
        }
        "create" | "register" => "domain-register",
        "get" => "domain-get",
        "verify" => "domain-verify",
        "revoke" | "rm" | "delete" => "domain-revoke",
        other => {
            return Err(CliExit::usage(format!(
                "unknown `domain` subcommand `{other}` (expected `create`, `get`, `verify`, or `revoke`)"
            )));
        }
    };
    let mut forwarded = Vec::with_capacity(rest.len() + 1);
    forwarded.push(mapped.to_owned());
    forwarded.extend_from_slice(rest);
    cmd_ingress(global, &forwarded)
}

fn cmd_workers(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("workers");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `workers`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let workers = client.admin().list_workers().map_err(CliExit::from_sdk)?;
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert(
            "workers".into(),
            JsonValue::Array(
                workers
                    .iter()
                    .map(|w| parse_json(&w.to_json_string()).expect("valid worker json"))
                    .collect(),
            ),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else if workers.is_empty() {
        println!("(no workers)");
    } else {
        println!(
            "{:<20} {:<10} {:<24} {:<10} {:<12} {:<12} {:<12} {:<8}",
            "WORKER_ID", "STATE", "ENDPOINT", "ARCH", "REGION", "AZ", "RECLAIMABLE", "ACTIVE"
        );
        for w in &workers {
            let endpoint = w.endpoint.as_deref().unwrap_or("-");
            let arch = w.arch.as_deref().unwrap_or("-");
            let region = w.region_id.as_deref().unwrap_or("-");
            let az = w.az_id.as_deref().unwrap_or("-");
            let reclaim = w
                .reclaimable
                .map_or_else(|| "-".to_owned(), |b| b.to_string());
            let active = w
                .active_jobs
                .map_or_else(|| "-".to_owned(), |n| n.to_string());
            println!(
                "{:<20} {:<10} {:<24} {:<10} {:<12} {:<12} {:<12} {:<8}",
                format_worker_id(w.worker_id),
                w.state,
                endpoint,
                arch,
                region,
                az,
                reclaim,
                active
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_frontend_quotas(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut tenant_id: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("quotas");
            return Ok(EXIT_OK);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        if args[i] == "--tenant-id" {
            let raw = next_value(args, &mut i, "--tenant-id")?;
            tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
        } else {
            return Err(CliExit::usage(format!(
                "unexpected argument for `quotas`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let resp = client
        .admin()
        .frontend_quotas(tenant_id)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else if resp.quotas.is_empty() {
        println!("(no tenant quotas)");
    } else {
        println!(
            "{:<10} {:<14} {:<12} {:<18} {:<18}",
            "TENANT_ID", "NAME", "MODE", "ON_DEMAND(JOBS)", "SPOT(JOBS)"
        );
        for q in &resp.quotas {
            let od = format!(
                "{}/{}",
                q.on_demand.active_jobs, q.on_demand.configured.max_concurrent_jobs
            );
            let sp = format!(
                "{}/{}",
                q.spot.active_jobs, q.spot.configured.max_concurrent_jobs
            );
            println!(
                "{:<10} {:<14} {:<12} {:<18} {:<18}",
                q.tenant_id, q.name, q.quota_mode, od, sp
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_alias(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("alias");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("alias");
            Ok(EXIT_OK)
        }
        "ls" | "list" => {
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("alias");
                    return Ok(EXIT_OK);
                }
                if !try_consume_global(rest, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `alias list`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let client = global.build_client()?;
            let resp = client.list_aliases().map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else if resp.aliases.is_empty() {
                println!("(no aliases for tenant {})", resp.tenant_id);
            } else {
                println!(
                    "{:<24} {:<20} {:<10} {:<10}",
                    "ALIAS", "JOB_ID", "TENANT", "NETWORK"
                );
                for a in &resp.aliases {
                    println!(
                        "{:<24} {:<20} {:<10} {:<10}",
                        a.alias, a.job_id, a.tenant_id, a.network_id
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "get" => {
            let mut alias: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("alias");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if alias.is_none() && !rest[i].starts_with('-') {
                    alias = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `alias get`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let alias = alias.ok_or_else(|| CliExit::usage("`alias get` requires <ALIAS>"))?;
            let client = global.build_client()?;
            let binding = client.get_alias(&alias).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", binding.to_json_string());
            } else {
                println!("alias: {}", binding.alias);
                println!("job_id: {}", binding.job_id);
                println!("tenant_id: {}", binding.tenant_id);
                println!("network_id: {}", binding.network_id);
            }
            Ok(EXIT_OK)
        }
        "set" => {
            let mut alias: Option<String> = None;
            let mut job_id_raw: Option<String> = None;
            let mut network_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("alias");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if rest[i] == "--network-id" {
                    let raw = next_value(rest, &mut i, "--network-id")?;
                    network_id = Some(parse_u64(&raw, "--network-id")?);
                } else if !rest[i].starts_with('-') && alias.is_none() {
                    alias = Some(rest[i].clone());
                } else if !rest[i].starts_with('-') && job_id_raw.is_none() {
                    job_id_raw = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `alias set`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let alias = alias.ok_or_else(|| CliExit::usage("`alias set` requires <ALIAS> <ID>"))?;
            let raw_id =
                job_id_raw.ok_or_else(|| CliExit::usage("`alias set` requires <ALIAS> <ID>"))?;
            let job_id = parse_job_id(&raw_id).map_err(CliExit::from_sdk)?;
            let client = global.build_client()?;
            let binding = client
                .set_alias(&alias, job_id, network_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", binding.to_json_string());
            } else {
                println!(
                    "alias {} -> {} (tenant={}, network={})",
                    binding.alias, binding.job_id, binding.tenant_id, binding.network_id
                );
            }
            Ok(EXIT_OK)
        }
        "delete" | "rm" => {
            let mut alias: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("alias");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if alias.is_none() && !rest[i].starts_with('-') {
                    alias = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `alias delete`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let alias = alias.ok_or_else(|| CliExit::usage("`alias delete` requires <ALIAS>"))?;
            let client = global.build_client()?;
            let resp = client.delete_alias(&alias).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("deleted alias {} (job_id={})", resp.alias, resp.job_id);
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `alias` subcommand `{other}` (expected `list`, `get`, `set`, or `delete`)"
        ))),
    }
}

fn cmd_tenant(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("tenant");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("tenant");
            Ok(EXIT_OK)
        }
        "ls" | "list" => {
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("tenant");
                    return Ok(EXIT_OK);
                }
                if !try_consume_global(rest, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tenant list`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let client = global.build_client()?;
            let tenants = client.admin().list_tenants().map_err(CliExit::from_sdk)?;
            if global.json {
                let mut obj = JsonObject::new();
                obj.insert(
                    "tenants".into(),
                    JsonValue::Array(
                        tenants
                            .iter()
                            .map(|t| parse_json(&t.to_json_string()).expect("valid tenant json"))
                            .collect(),
                    ),
                );
                println!("{}", JsonValue::Object(obj).to_json_string());
            } else if tenants.is_empty() {
                println!("(no tenants)");
            } else {
                println!(
                    "{:<10} {:<18} {:<12} {:<8}",
                    "TENANT_ID", "NAME", "QUOTA_MODE", "ENABLED"
                );
                for t in &tenants {
                    println!(
                        "{:<10} {:<18} {:<12} {:<8}",
                        t.tenant_id, t.name, t.quota_mode, t.enabled
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "create" => {
            let mut tenant_id: Option<u64> = None;
            let mut name: Option<String> = None;
            let mut quota_mode: Option<String> = None;
            let mut issue_key = false;
            let mut custom_key: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("tenant");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--name" => name = Some(next_value(rest, &mut i, "--name")?),
                    "--quota-mode" => quota_mode = Some(next_value(rest, &mut i, "--quota-mode")?),
                    "--issue-key" => issue_key = true,
                    "--initial-api-key" => {
                        custom_key = Some(next_value(rest, &mut i, "--initial-api-key")?);
                    }
                    arg if !arg.starts_with('-') && tenant_id.is_none() => {
                        tenant_id = Some(parse_u64(arg, "<tenant_id>")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `tenant create`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let tid =
                tenant_id.ok_or_else(|| CliExit::usage("`tenant create` requires <TENANT_ID>"))?;
            let mut req = CreateTenantRequest::new(tid);
            req.name = name;
            req.quota_mode = quota_mode;
            req.issue_key = issue_key;
            req.api_key = custom_key;
            let client = global.build_client()?;
            let rec = client
                .admin()
                .create_tenant(&req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("tenant_id: {}", rec.tenant_id);
                println!("name: {}", rec.name);
                println!("quota_mode: {}", rec.quota_mode);
                if let Some(ref kid) = rec.key_id {
                    println!("key_id: {kid}");
                }
                if let Some(ref key) = rec.api_key {
                    println!("api_key: {key}");
                }
            }
            Ok(EXIT_OK)
        }
        "get" => {
            let tid = parse_single_u64_arg(global, rest, "tenant", "tenant get")?;
            let Some(tid) = tid else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let rec = client.admin().get_tenant(tid).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("tenant_id: {}", rec.tenant_id);
                println!("name: {}", rec.name);
                println!("quota_mode: {}", rec.quota_mode);
                println!("enabled: {}", rec.enabled);
                println!("keys: {}", rec.keys.len());
            }
            Ok(EXIT_OK)
        }
        "keys" => {
            let tid = parse_single_u64_arg(global, rest, "tenant", "tenant keys")?;
            let Some(tid) = tid else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let keys = client
                .admin()
                .list_tenant_keys(tid)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                let mut obj = JsonObject::new();
                obj.insert("tenant_id".into(), JsonValue::from(tid));
                obj.insert(
                    "keys".into(),
                    JsonValue::Array(
                        keys.iter()
                            .map(|k| parse_json(&k.to_json_string()).expect("valid key json"))
                            .collect(),
                    ),
                );
                println!("{}", JsonValue::Object(obj).to_json_string());
            } else if keys.is_empty() {
                println!("(no keys for tenant {tid})");
            } else {
                println!("{:<20} {:<16} {:<8}", "KEY_ID", "LABEL", "REVOKED");
                for k in &keys {
                    println!("{:<20} {:<16} {:<8}", k.key_id, k.label, k.revoked);
                }
            }
            Ok(EXIT_OK)
        }
        "issue-key" => {
            let mut tid: Option<u64> = None;
            let mut label: Option<String> = None;
            let mut custom_key: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("tenant");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--label" => label = Some(next_value(rest, &mut i, "--label")?),
                    "--custom-key" => custom_key = Some(next_value(rest, &mut i, "--custom-key")?),
                    arg if !arg.starts_with('-') && tid.is_none() => {
                        tid = Some(parse_u64(arg, "<tenant_id>")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `tenant issue-key`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let tid =
                tid.ok_or_else(|| CliExit::usage("`tenant issue-key` requires <TENANT_ID>"))?;
            let client = global.build_client()?;
            let issued = client
                .admin()
                .issue_tenant_key(tid, label.as_deref(), custom_key.as_deref())
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", issued.to_json_string());
            } else {
                println!("key_id: {}", issued.key_id);
                println!("tenant_id: {}", issued.tenant_id);
                println!("label: {}", issued.label);
                println!("api_key: {}", issued.api_key);
            }
            Ok(EXIT_OK)
        }
        "quotas" => {
            let tid = parse_single_u64_arg(global, rest, "tenant", "tenant quotas")?;
            let Some(tid) = tid else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let q = client
                .admin()
                .get_tenant_quotas(tid)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", q.to_json_string());
            } else {
                println!(
                    "tenant_id={} name={} mode={} on_demand={}/{} spot={}/{}",
                    q.tenant_id,
                    q.name,
                    q.quota_mode,
                    q.on_demand.active_jobs,
                    q.on_demand.configured.max_concurrent_jobs,
                    q.spot.active_jobs,
                    q.spot.configured.max_concurrent_jobs
                );
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `tenant` subcommand `{other}` (expected `list`, `create`, `get`, `keys`, `issue-key`, or `quotas`)"
        ))),
    }
}

fn cmd_ingress(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("ingress");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("ingress");
            Ok(EXIT_OK)
        }
        "route-set" => {
            let mut hostname: Option<String> = None;
            let mut job_id_raw: Option<String> = None;
            let mut port: u16 = 8080;
            let mut network_id: Option<u64> = None;
            let mut exposure_mode = "shared_proxy".to_owned();
            let mut tls_mode = "terminate".to_owned();
            let mut cert_id: Option<u64> = None;
            let mut auth_mode: Option<ServiceAuthMode> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--job-id" | "--sandbox-id" => {
                        job_id_raw = Some(next_value(rest, &mut i, "--job-id")?);
                    }
                    "--port" => {
                        let raw = next_value(rest, &mut i, "--port")?;
                        port = raw
                            .parse::<u16>()
                            .map_err(|_| CliExit::usage(format!("invalid --port `{raw}`")))?;
                    }
                    "--network-id" => {
                        let raw = next_value(rest, &mut i, "--network-id")?;
                        network_id = Some(parse_u64(&raw, "--network-id")?);
                    }
                    "--exposure" => exposure_mode = next_value(rest, &mut i, "--exposure")?,
                    "--tls-mode" => tls_mode = next_value(rest, &mut i, "--tls-mode")?,
                    "--cert-id" => {
                        let raw = next_value(rest, &mut i, "--cert-id")?;
                        cert_id = Some(parse_u64(&raw, "--cert-id")?);
                    }
                    "--auth-mode" => {
                        let raw = next_value(rest, &mut i, "--auth-mode")?;
                        auth_mode = Some(ServiceAuthMode::parse(&raw).map_err(CliExit::from_sdk)?);
                    }
                    arg if !arg.starts_with('-') && hostname.is_none() => {
                        hostname = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `ingress route-set`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let host = hostname.ok_or_else(|| {
                CliExit::usage("`ingress route-set` requires <HOSTNAME> --job-id <ID>")
            })?;
            let raw_id = job_id_raw
                .ok_or_else(|| CliExit::usage("`ingress route-set` requires --job-id <ID>"))?;
            let job_id = parse_job_id(&raw_id).map_err(CliExit::from_sdk)?;
            let mut req = UpsertIngressRouteRequest::single_job(host, job_id, port);
            req.network_id = network_id;
            req.exposure_mode = exposure_mode;
            req.tls_mode = tls_mode;
            req.cert_id = cert_id;
            req.auth_mode = auth_mode;
            let client = global.build_client()?;
            let rec = client
                .admin()
                .upsert_ingress_route(&req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!(
                    "route {} -> {} (port={}, exposure={}, version={})",
                    rec.hostname,
                    rec.job_id
                        .map_or_else(|| "-".to_owned(), |id| id.to_string()),
                    rec.port.map_or_else(|| "-".to_owned(), |p| p.to_string()),
                    rec.exposure_mode,
                    rec.directory_version
                );
            }
            Ok(EXIT_OK)
        }
        "route-delete" => {
            let Some(host) = parse_single_str_arg(global, rest, "ingress", "ingress route-delete")?
            else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let resp = client
                .admin()
                .delete_ingress_route(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!(
                    "deleted route {} (version={})",
                    resp.hostname, resp.directory_version
                );
            }
            Ok(EXIT_OK)
        }
        "lookup" => {
            let Some(host) = parse_single_str_arg(global, rest, "ingress", "ingress lookup")?
            else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let resp = client
                .admin()
                .lookup_ingress(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!(
                    "hostname={} routable={} exposure={} job_id={} port={} ownership={} version={}",
                    resp.hostname,
                    resp.routable,
                    resp.exposure_mode.as_deref().unwrap_or("-"),
                    resp.job_id
                        .map_or_else(|| "-".to_owned(), |id| id.to_string()),
                    resp.port.map_or_else(|| "-".to_owned(), |p| p.to_string()),
                    resp.ownership_state.as_deref().unwrap_or("-"),
                    resp.directory_version
                );
            }
            Ok(EXIT_OK)
        }
        "domain-register" => {
            let Some(host) =
                parse_single_str_arg(global, rest, "ingress", "ingress domain-register")?
            else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let rec = client
                .admin()
                .register_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("ownership_state: {}", rec.ownership_state);
                if let Some(ref tok) = rec.txt_token {
                    println!("txt_token: {tok}");
                }
            }
            Ok(EXIT_OK)
        }
        "domain-get" => {
            let Some(host) = parse_single_str_arg(global, rest, "ingress", "ingress domain-get")?
            else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let rec = client
                .admin()
                .get_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("ownership_state: {}", rec.ownership_state);
                if let Some(ref tok) = rec.txt_token {
                    println!("txt_token: {tok}");
                }
            }
            Ok(EXIT_OK)
        }
        "domain-verify" => {
            let mut host: Option<String> = None;
            let mut txt_token: Option<String> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if rest[i] == "--txt-token" {
                    txt_token = Some(next_value(rest, &mut i, "--txt-token")?);
                } else if !rest[i].starts_with('-') && host.is_none() {
                    host = Some(rest[i].clone());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `ingress domain-verify`: `{}`",
                        rest[i]
                    )));
                }
                i += 1;
            }
            let host = host.ok_or_else(|| {
                CliExit::usage("`ingress domain-verify` requires <HOSTNAME> --txt-token <TOKEN>")
            })?;
            let tok = txt_token.ok_or_else(|| {
                CliExit::usage("`ingress domain-verify` requires --txt-token <TOKEN>")
            })?;
            let client = global.build_client()?;
            let rec = client
                .admin()
                .verify_ingress_domain(&host, &tok)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("ownership_state: {}", rec.ownership_state);
            }
            Ok(EXIT_OK)
        }
        "domain-revoke" => {
            let Some(host) =
                parse_single_str_arg(global, rest, "ingress", "ingress domain-revoke")?
            else {
                return Ok(EXIT_OK);
            };
            let client = global.build_client()?;
            let rec = client
                .admin()
                .revoke_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("ownership_state: {}", rec.ownership_state);
            }
            Ok(EXIT_OK)
        }
        "acme-set" => {
            let mut positionals: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--" {
                    positionals.extend(rest[i + 1..].iter().cloned());
                    break;
                }
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if rest[i].starts_with('-') {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `ingress acme-set`: `{}`",
                        rest[i]
                    )));
                }
                positionals.push(rest[i].clone());
                i += 1;
            }
            if positionals.len() != 3 {
                return Err(CliExit::usage(
                    "`ingress acme-set` requires <HOSTNAME> <TOKEN> <KEY_AUTHORIZATION>",
                ));
            }
            let client = global.build_client()?;
            let rec = client
                .admin()
                .set_acme_http01(&positionals[0], &positionals[1], &positionals[2])
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("token: {}", rec.token);
                println!("key_authorization: {}", rec.key_authorization);
                println!("directory_version: {}", rec.directory_version);
            }
            Ok(EXIT_OK)
        }
        "acme-get" => {
            let mut positionals: Vec<String> = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--" {
                    positionals.extend(rest[i + 1..].iter().cloned());
                    break;
                }
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                if rest[i].starts_with('-') {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `ingress acme-get`: `{}`",
                        rest[i]
                    )));
                }
                positionals.push(rest[i].clone());
                i += 1;
            }
            if positionals.len() != 2 {
                return Err(CliExit::usage(
                    "`ingress acme-get` requires <HOSTNAME> <TOKEN>",
                ));
            }
            let client = global.build_client()?;
            let rec = client
                .admin()
                .lookup_acme_http01(&positionals[0], &positionals[1])
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_string());
            } else {
                println!("hostname: {}", rec.hostname);
                println!("token: {}", rec.token);
                println!("key_authorization: {}", rec.key_authorization);
                println!("directory_version: {}", rec.directory_version);
            }
            Ok(EXIT_OK)
        }
        "cert-store" => {
            let mut cert_id: Option<u64> = None;
            let mut cert_file: Option<String> = None;
            let mut cert_pem: Option<String> = None;
            let mut key_file: Option<String> = None;
            let mut key_pem: Option<String> = None;
            let mut hostname: Option<String> = None;
            let mut wildcard = false;
            let mut tenant_id: Option<u64> = None;
            let mut expires_at_unix_ms: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--cert-file" => cert_file = Some(next_value(rest, &mut i, "--cert-file")?),
                    "--cert-pem" => cert_pem = Some(next_value(rest, &mut i, "--cert-pem")?),
                    "--key-file" => key_file = Some(next_value(rest, &mut i, "--key-file")?),
                    "--key-pem" => key_pem = Some(next_value(rest, &mut i, "--key-pem")?),
                    "--hostname" => hostname = Some(next_value(rest, &mut i, "--hostname")?),
                    "--wildcard" => wildcard = true,
                    "--tenant" | "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant")?);
                    }
                    "--expires-at-unix-ms" => {
                        let raw = next_value(rest, &mut i, "--expires-at-unix-ms")?;
                        expires_at_unix_ms = Some(parse_u64(&raw, "--expires-at-unix-ms")?);
                    }
                    arg if !arg.starts_with('-') && cert_id.is_none() => {
                        cert_id = Some(parse_u64(arg, "<CERT_ID>")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `ingress cert-store`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let cert_id = cert_id.ok_or_else(|| {
                CliExit::usage(
                    "`ingress cert-store` requires <CERT_ID> --cert-file <PATH> --key-file <PATH>",
                )
            })?;
            let cert_chain = match (cert_file, cert_pem) {
                (Some(_), Some(_)) => {
                    return Err(CliExit::usage("pass only one of --cert-file or --cert-pem"));
                }
                (Some(path), None) => std::fs::read_to_string(&path).map_err(|err| {
                    CliExit::err(format!("failed to read --cert-file `{path}`: {err}"))
                })?,
                (None, Some(pem)) => pem,
                (None, None) => {
                    return Err(CliExit::usage(
                        "`ingress cert-store` requires --cert-file <PATH> (or --cert-pem <PEM>)",
                    ));
                }
            };
            let private_key = match (key_file, key_pem) {
                (Some(_), Some(_)) => {
                    return Err(CliExit::usage("pass only one of --key-file or --key-pem"));
                }
                (Some(path), None) => std::fs::read_to_string(&path).map_err(|err| {
                    CliExit::err(format!("failed to read --key-file `{path}`: {err}"))
                })?,
                (None, Some(pem)) => pem,
                (None, None) => {
                    return Err(CliExit::usage(
                        "`ingress cert-store` requires --key-file <PATH> (or --key-pem <PEM>)",
                    ));
                }
            };
            let mut req = StoreCertificateRequest::new(cert_id, cert_chain, private_key);
            if let Some(host) = hostname {
                req = req.hostname(host);
            }
            if wildcard {
                req = req.wildcard(true);
            }
            if let Some(tid) = tenant_id {
                req = req.tenant_id(tid);
            }
            if let Some(exp) = expires_at_unix_ms {
                req = req.expires_at_unix_ms(exp);
            }
            let client = global.build_client()?;
            let meta = client
                .admin()
                .store_ingress_cert(&req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", meta.to_json_string());
            } else {
                println!(
                    "cert_id={} tenant_id={} hostname={} wildcard={} created_at_unix_ms={}{}",
                    meta.cert_id,
                    meta.tenant_id,
                    meta.hostname.as_deref().unwrap_or("-"),
                    meta.is_wildcard,
                    meta.created_at_unix_ms,
                    meta.expires_at_unix_ms
                        .map_or_else(String::new, |exp| format!(" expires_at_unix_ms={exp}"))
                );
            }
            Ok(EXIT_OK)
        }
        "cert-list" => {
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant" | "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `ingress cert-list`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let list = client
                .admin()
                .list_ingress_certs(tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", list.to_json_string());
            } else if list.certificates.is_empty() {
                println!("no certificates for tenant {}", list.tenant_id);
            } else {
                for meta in &list.certificates {
                    println!(
                        "cert_id={} tenant_id={} hostname={} wildcard={} created_at_unix_ms={}{}",
                        meta.cert_id,
                        meta.tenant_id,
                        meta.hostname.as_deref().unwrap_or("-"),
                        meta.is_wildcard,
                        meta.created_at_unix_ms,
                        meta.expires_at_unix_ms
                            .map_or_else(String::new, |exp| format!(" expires_at_unix_ms={exp}"))
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "cert-get" => {
            let mut cert_id: Option<u64> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("ingress");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant" | "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant")?);
                    }
                    arg if !arg.starts_with('-') && cert_id.is_none() => {
                        cert_id = Some(parse_u64(arg, "<CERT_ID>")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `ingress cert-get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let cert_id =
                cert_id.ok_or_else(|| CliExit::usage("`ingress cert-get` requires <CERT_ID>"))?;
            let client = global.build_client()?;
            let meta = client
                .admin()
                .get_ingress_cert(cert_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", meta.to_json_string());
            } else {
                println!("cert_id: {}", meta.cert_id);
                println!("tenant_id: {}", meta.tenant_id);
                if let Some(ref host) = meta.hostname {
                    println!("hostname: {host}");
                }
                println!("is_wildcard: {}", meta.is_wildcard);
                println!("created_at_unix_ms: {}", meta.created_at_unix_ms);
                if let Some(exp) = meta.expires_at_unix_ms {
                    println!("expires_at_unix_ms: {exp}");
                }
                println!("cert_chain_pem_bytes: {}", meta.cert_chain_pem.len());
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `ingress` subcommand `{other}` (expected `route-set`, `route-delete`, `lookup`, `domain-register`, `domain-get`, `domain-verify`, `domain-revoke`, `acme-set`, `acme-get`, `cert-store`, `cert-list`, or `cert-get`)"
        ))),
    }
}

pub(crate) fn cmd_token(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("token");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("token");
            Ok(EXIT_OK)
        }
        "issue" | "create" => {
            let mut service: Option<String> = None;
            let mut label: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("token");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--service" => service = Some(next_value(rest, &mut i, "--service")?),
                    "--label" => label = Some(next_value(rest, &mut i, "--label")?),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `token issue`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let issued = match service.as_deref() {
                Some(sid) => client
                    .admin()
                    .issue_service_token(sid, label.as_deref(), tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .admin()
                    .issue_workspace_service_token(label.as_deref(), tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", issued.to_json_string());
            } else {
                println!("token_id: {}", issued.metadata.token_id);
                println!("tenant_id: {}", issued.metadata.tenant_id);
                println!("scope: {}", issued.metadata.scope.as_str());
                if let ServiceTokenScope::Service(ref sid) = issued.metadata.scope {
                    println!("service_id: {sid}");
                }
                if !issued.metadata.label.is_empty() {
                    println!("label: {}", issued.metadata.label);
                }
                println!("token: {}", issued.token);
            }
            Ok(EXIT_OK)
        }
        "list" | "ls" => {
            let mut service: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("token");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--service" => service = Some(next_value(rest, &mut i, "--service")?),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `token list`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let list = match service.as_deref() {
                Some(sid) => client
                    .admin()
                    .list_service_tokens(sid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .admin()
                    .list_workspace_service_tokens(tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", list.to_json_string());
            } else if list.tokens.is_empty() {
                println!("(no tokens)");
            } else {
                println!(
                    "{:<26} {:<10} {:<10} {:<16} {:<16}",
                    "TOKEN_ID", "TENANT", "SCOPE", "SERVICE", "LABEL"
                );
                for tok in &list.tokens {
                    println!(
                        "{:<26} {:<10} {:<10} {:<16} {:<16}",
                        tok.token_id,
                        tok.tenant_id,
                        tok.scope.as_str(),
                        tok.scope.service_id().unwrap_or("-"),
                        if tok.label.is_empty() {
                            "-"
                        } else {
                            tok.label.as_str()
                        }
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "revoke" | "rm" | "delete" | "rm" => {
            let mut token_id: Option<String> = None;
            let mut service: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("token");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--service" => service = Some(next_value(rest, &mut i, "--service")?),
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    arg if !arg.starts_with('-') && token_id.is_none() => {
                        token_id = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `token revoke`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let tid =
                token_id.ok_or_else(|| CliExit::usage("`token revoke` requires <TOKEN_ID>"))?;
            let client = global.build_client()?;
            let resp = match service.as_deref() {
                Some(sid) => client
                    .admin()
                    .revoke_service_token(sid, &tid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .admin()
                    .revoke_workspace_service_token(&tid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", resp.to_json_string());
            } else {
                println!("revoked token {}", resp.token_id);
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `token` subcommand `{other}` (expected `issue`, `list`, or `revoke`)"
        ))),
    }
}
