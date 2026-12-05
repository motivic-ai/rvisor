use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::dashboard::{
    DEFAULT_MAX_UPSTREAM_BYTES, DEFAULT_UPSTREAM_DEADLINE_SECS, DashboardConfig, parse_api_url,
    run_foreground as run_dashboard_foreground,
};
use crate::local::{
    EgressUplinkMode, LocalMode, LocalStack, LocalUpOptions, WorkerKind,
    create_api_key_file_if_missing, run_local_smoke, validate_ip_cidr, validate_net_egress_block,
};

use super::args::{
    CliExit, EXIT_OK, EXIT_USAGE, GlobalOpts, next_value, parse_local_workers, parse_u32, parse_u64,
};
use super::duration::parse_duration;
use super::help::print_subcommand_help;

pub(crate) fn cmd_local(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("local");
        return Ok(EXIT_USAGE);
    };
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("local");
            Ok(EXIT_OK)
        }
        "up" => cmd_local_up(global, &args[1..]),
        "smoke" => cmd_local_smoke(global, &args[1..]),
        "dashboard" => cmd_dashboard(global, &args[1..]),
        other => Err(CliExit::usage(format!(
            "unknown `local` subcommand `{other}` (expected `up` or `smoke`)"
        ))),
    }
}

pub(crate) fn parse_local_opts(
    global: &mut GlobalOpts,
    args: &[String],
    subcommand_name: &str,
) -> Result<Option<LocalUpOptions>, CliExit> {
    let mut opts = LocalUpOptions::default();
    if let Some(ref key) = global.api_key {
        opts.api_key = Some(key.clone());
    }
    let mut explicit_net = false;
    let mut explicit_no_net = false;
    let mut explicit_pager = false;
    let mut explicit_no_pager = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help(subcommand_name);
                return Ok(None);
            }
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                opts.mode = LocalMode::parse(&raw).map_err(CliExit::usage)?;
            }
            arg if arg.starts_with("--mode=") => {
                let raw = &arg["--mode=".len()..];
                opts.mode = LocalMode::parse(raw).map_err(CliExit::usage)?;
            }
            "--worker" => {
                let raw = next_value(args, &mut i, "--worker")?;
                opts.worker = WorkerKind::parse(&raw).map_err(CliExit::usage)?;
            }
            arg if arg.starts_with("--worker=") => {
                let raw = &arg["--worker=".len()..];
                opts.worker = WorkerKind::parse(raw).map_err(CliExit::usage)?;
            }
            "--workers" => {
                let raw = next_value(args, &mut i, "--workers")?;
                opts.workers = parse_local_workers(&raw, "--workers")?;
            }
            arg if arg.starts_with("--workers=") => {
                let raw = &arg["--workers=".len()..];
                opts.workers = parse_local_workers(raw, "--workers")?;
            }
            "--bind-host" => {
                let raw = next_value(args, &mut i, "--bind-host")?;
                opts.bind_host = raw
                    .parse::<IpAddr>()
                    .map_err(|_| CliExit::usage(format!("invalid --bind-host IP `{raw}`")))?;
            }
            "--port" => {
                let raw = next_value(args, &mut i, "--port")?;
                opts.port = raw
                    .parse::<u16>()
                    .map_err(|_| CliExit::usage(format!("invalid --port `{raw}`")))?;
            }
            "--listen" => {
                let raw = next_value(args, &mut i, "--listen")?;
                let addr = raw
                    .parse::<SocketAddr>()
                    .or_else(|_| raw.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 0)))
                    .map_err(|_| {
                        CliExit::usage(format!("invalid --listen `{raw}`: expected IP or IP:PORT"))
                    })?;
                opts.bind_host = addr.ip();
                opts.port = addr.port();
            }
            "--api-key-file" => {
                opts.api_key_file =
                    Some(PathBuf::from(next_value(args, &mut i, "--api-key-file")?));
            }
            "--insecure-no-auth" => {
                opts.insecure_no_auth = true;
            }
            "--client-env" => {
                opts.client_env = Some(PathBuf::from(next_value(args, &mut i, "--client-env")?));
            }
            "--env-file" => {
                opts.env_file = Some(PathBuf::from(next_value(args, &mut i, "--env-file")?));
            }
            "--addr-file" => {
                opts.addr_file = Some(PathBuf::from(next_value(args, &mut i, "--addr-file")?));
            }
            "--pid-file" => {
                let raw = next_value(args, &mut i, "--pid-file")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--pid-file requires a non-empty path"));
                }
                opts.pid_file = Some(PathBuf::from(raw));
            }
            arg if arg.starts_with("--pid-file=") => {
                let raw = &arg["--pid-file=".len()..];
                if raw.is_empty() {
                    return Err(CliExit::usage("--pid-file requires a non-empty path"));
                }
                opts.pid_file = Some(PathBuf::from(raw));
            }
            "--log-dir" => {
                let raw = next_value(args, &mut i, "--log-dir")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--log-dir requires a non-empty path"));
                }
                opts.log_dir = Some(PathBuf::from(raw));
            }
            arg if arg.starts_with("--log-dir=") => {
                let raw = &arg["--log-dir=".len()..];
                if raw.is_empty() {
                    return Err(CliExit::usage("--log-dir requires a non-empty path"));
                }
                opts.log_dir = Some(PathBuf::from(raw));
            }
            "--state-dir" => {
                opts.state_dir = Some(PathBuf::from(next_value(args, &mut i, "--state-dir")?));
            }
            "--bin-dir" => {
                opts.bin_dir = Some(PathBuf::from(next_value(args, &mut i, "--bin-dir")?));
            }
            "--fixtures-dir" => {
                opts.fixtures_dir =
                    Some(PathBuf::from(next_value(args, &mut i, "--fixtures-dir")?));
            }
            "--shell" => {
                opts.shell = true;
            }
            "--ubuntu-tarball" => {
                opts.ubuntu_tarball =
                    Some(PathBuf::from(next_value(args, &mut i, "--ubuntu-tarball")?));
                opts.shell = true;
            }
            "--api-key" => {
                opts.api_key = Some(next_value(args, &mut i, "--api-key")?);
            }
            "--startup-timeout" => {
                let raw = next_value(args, &mut i, "--startup-timeout")?;
                opts.startup_timeout = parse_duration(&raw, "--startup-timeout")?;
            }
            "--capacity" => {
                let raw = next_value(args, &mut i, "--capacity")?;
                opts.null_worker_capacity = parse_u32(&raw, "--capacity")?;
            }
            "--exit-on-stdin-eof" => {
                opts.exit_on_stdin_eof = true;
            }
            "--edge" if subcommand_name == "local up" => opts.edge = true,
            "--edge-service-id" if subcommand_name == "local up" => {
                opts.edge_service_id = Some(next_value(args, &mut i, "--edge-service-id")?);
            }
            arg if subcommand_name == "local up" && arg.starts_with("--edge-service-id=") => {
                opts.edge_service_id = Some(arg["--edge-service-id=".len()..].to_owned());
            }
            "--data-relay" => {
                opts.data_relay = true;
            }
            "--pager" => {
                explicit_pager = true;
                opts.pager = true;
            }
            "--no-pager" => {
                explicit_no_pager = true;
                opts.pager = false;
            }
            "--vivid" if subcommand_name == "local up" => {
                opts.vivid = true;
            }
            "--vivid-fixture" if subcommand_name == "local up" => {
                let raw = next_value(args, &mut i, "--vivid-fixture")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--vivid-fixture requires a non-empty path"));
                }
                opts.vivid_fixture = Some(PathBuf::from(raw));
                opts.vivid = true;
            }
            arg if subcommand_name == "local up" && arg.starts_with("--vivid-fixture=") => {
                let raw = &arg["--vivid-fixture=".len()..];
                if raw.is_empty() {
                    return Err(CliExit::usage("--vivid-fixture requires a non-empty path"));
                }
                opts.vivid_fixture = Some(PathBuf::from(raw));
                opts.vivid = true;
            }
            "--vivid-monitor-bin" if subcommand_name == "local up" => {
                let raw = next_value(args, &mut i, "--vivid-monitor-bin")?;
                if raw.is_empty() {
                    return Err(CliExit::usage(
                        "--vivid-monitor-bin requires a non-empty path",
                    ));
                }
                opts.vivid_monitor_bin = Some(PathBuf::from(raw));
                opts.vivid = true;
            }
            arg if subcommand_name == "local up" && arg.starts_with("--vivid-monitor-bin=") => {
                let raw = &arg["--vivid-monitor-bin=".len()..];
                if raw.is_empty() {
                    return Err(CliExit::usage(
                        "--vivid-monitor-bin requires a non-empty path",
                    ));
                }
                opts.vivid_monitor_bin = Some(PathBuf::from(raw));
                opts.vivid = true;
            }
            "--vivid-upper-mib" if subcommand_name == "local up" => {
                let raw = next_value(args, &mut i, "--vivid-upper-mib")?;
                let mib = parse_u64(&raw, "--vivid-upper-mib")?;
                LocalUpOptions::validate_vivid_upper_mib(mib).map_err(CliExit::usage)?;
                opts.vivid_upper_mib = Some(mib);
                opts.vivid = true;
            }
            arg if subcommand_name == "local up" && arg.starts_with("--vivid-upper-mib=") => {
                let raw = &arg["--vivid-upper-mib=".len()..];
                let mib = parse_u64(raw, "--vivid-upper-mib")?;
                LocalUpOptions::validate_vivid_upper_mib(mib).map_err(CliExit::usage)?;
                opts.vivid_upper_mib = Some(mib);
                opts.vivid = true;
            }
            "--net" => {
                explicit_net = true;
                opts.net = true;
            }
            "--no-net" => {
                explicit_no_net = true;
                opts.net = false;
            }
            "--egress-uplink" => {
                let raw = next_value(args, &mut i, "--egress-uplink")?;
                opts.egress_uplink = Some(EgressUplinkMode::parse(&raw).map_err(CliExit::usage)?);
            }
            arg if arg.starts_with("--egress-uplink=") => {
                let raw = &arg["--egress-uplink=".len()..];
                opts.egress_uplink = Some(EgressUplinkMode::parse(raw).map_err(CliExit::usage)?);
            }
            "--egress-uplink-allow" => {
                let raw = next_value(args, &mut i, "--egress-uplink-allow")?;
                validate_ip_cidr(&raw)
                    .map_err(|e| CliExit::usage(format!("--egress-uplink-allow: {e}")))?;
                opts.egress_uplink_allow.push(raw);
            }
            arg if arg.starts_with("--egress-uplink-allow=") => {
                let raw = &arg["--egress-uplink-allow=".len()..];
                validate_ip_cidr(raw)
                    .map_err(|e| CliExit::usage(format!("--egress-uplink-allow: {e}")))?;
                opts.egress_uplink_allow.push(raw.to_owned());
            }
            "--egress-uplink-deny" => {
                let raw = next_value(args, &mut i, "--egress-uplink-deny")?;
                validate_ip_cidr(&raw)
                    .map_err(|e| CliExit::usage(format!("--egress-uplink-deny: {e}")))?;
                opts.egress_uplink_deny.push(raw);
            }
            arg if arg.starts_with("--egress-uplink-deny=") => {
                let raw = &arg["--egress-uplink-deny=".len()..];
                validate_ip_cidr(raw)
                    .map_err(|e| CliExit::usage(format!("--egress-uplink-deny: {e}")))?;
                opts.egress_uplink_deny.push(raw.to_owned());
            }
            "--net-tenant" => {
                let raw = next_value(args, &mut i, "--net-tenant")?;
                opts.net_tenant = Some(parse_u64(&raw, "--net-tenant")?);
            }
            arg if arg.starts_with("--net-tenant=") => {
                let raw = &arg["--net-tenant=".len()..];
                opts.net_tenant = Some(parse_u64(raw, "--net-tenant")?);
            }
            "--net-egress-block" => {
                let raw = next_value(args, &mut i, "--net-egress-block")?;
                validate_net_egress_block(&raw).map_err(CliExit::usage)?;
                opts.net_egress_blocks.push(raw);
            }
            arg if arg.starts_with("--net-egress-block=") => {
                let raw = &arg["--net-egress-block=".len()..];
                validate_net_egress_block(raw).map_err(CliExit::usage)?;
                opts.net_egress_blocks.push(raw.to_owned());
            }
            "--json" => {
                global.json = true;
            }
            other => {
                return Err(CliExit::usage(format!(
                    "unknown option for `{subcommand_name}`: `{other}`"
                )));
            }
        }
        i += 1;
    }

    if explicit_net && explicit_no_net {
        return Err(CliExit::usage("pass only one of `--net` and `--no-net`"));
    }
    if explicit_pager && explicit_no_pager {
        return Err(CliExit::usage(
            "pass only one of `--pager` and `--no-pager`",
        ));
    }
    if explicit_net && (opts.mode == LocalMode::Sim || opts.worker == WorkerKind::Null) {
        return Err(CliExit::usage(
            "worker networking flags (`--net`, `--egress-uplink*`, `--net-tenant`, `--net-egress-block`) require `--worker real` and are not supported with `--worker null` or `--mode sim`",
        ));
    }
    if explicit_pager && (opts.mode == LocalMode::Sim || opts.worker == WorkerKind::Null) {
        return Err(CliExit::usage(
            "`--pager` requires `--worker real` and real mode (`--mode real` or `--mode auto`); it is not supported with `--mode sim` or `--worker null`",
        ));
    }
    opts.validate().map_err(CliExit::usage)?;

    if let Some(ref path) = opts.api_key_file {
        if opts.api_key.is_some() {
            return Err(CliExit::usage(
                "pass only one of `--api-key` and `--api-key-file`",
            ));
        }
        create_api_key_file_if_missing(path).map_err(CliExit::usage)?;
        opts.api_key = Some(rvisor_sdk::read_api_key_file(path).map_err(CliExit::from_sdk)?);
    }
    Ok(Some(opts))
}

#[derive(Debug)]
pub(crate) struct DashboardCliOpts {
    pub(super) config: DashboardConfig,
    addr_file: Option<PathBuf>,
    exit_on_stdin_eof: bool,
    quiet: bool,
}

pub(super) fn parse_dashboard_args_with_env<F>(
    global: &mut GlobalOpts,
    args: &[String],
    mut get_var: F,
) -> Result<Option<DashboardCliOpts>, CliExit>
where
    F: FnMut(&str) -> Option<String>,
{
    let mut bind_host: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut port: u16 = 0;
    let mut dist_dir = PathBuf::from("dashboard/dist");
    let mut api_key_file: Option<PathBuf> = None;
    let mut max_upstream_bytes: usize = DEFAULT_MAX_UPSTREAM_BYTES;
    let mut upstream_deadline = Duration::from_secs(DEFAULT_UPSTREAM_DEADLINE_SECS);
    let mut addr_file: Option<PathBuf> = None;
    let mut exit_on_stdin_eof = false;
    let mut quiet = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("dashboard");
                return Ok(None);
            }
            "--url" => {
                global.url = Some(next_value(args, &mut i, "--url")?);
            }
            "--api-key" => {
                global.api_key = Some(next_value(args, &mut i, "--api-key")?);
            }
            "--host" => {
                let raw = next_value(args, &mut i, "--host")?;
                bind_host = raw
                    .parse::<IpAddr>()
                    .map_err(|_| CliExit::usage(format!("invalid --host `{raw}`: expected IP")))?;
            }
            "--port" => {
                let raw = next_value(args, &mut i, "--port")?;
                port = raw
                    .parse::<u16>()
                    .map_err(|_| CliExit::usage(format!("invalid --port `{raw}`")))?;
            }
            "--dist" => {
                let raw = next_value(args, &mut i, "--dist")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--dist requires a non-empty path"));
                }
                dist_dir = PathBuf::from(raw);
            }
            "--api-key-file" => {
                let raw = next_value(args, &mut i, "--api-key-file")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--api-key-file requires a non-empty path"));
                }
                api_key_file = Some(PathBuf::from(raw));
            }
            "--max-upstream-bytes" => {
                let raw = next_value(args, &mut i, "--max-upstream-bytes")?;
                let parsed = raw.parse::<usize>().map_err(|_| {
                    CliExit::usage(format!("invalid integer for --max-upstream-bytes: `{raw}`"))
                })?;
                if parsed == 0 {
                    return Err(CliExit::usage("--max-upstream-bytes must be > 0"));
                }
                max_upstream_bytes = parsed;
            }
            "--upstream-deadline" => {
                let raw = next_value(args, &mut i, "--upstream-deadline")?;
                upstream_deadline = parse_duration(&raw, "--upstream-deadline")?;
            }
            "--addr-file" => {
                let raw = next_value(args, &mut i, "--addr-file")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("--addr-file requires a non-empty path"));
                }
                addr_file = Some(PathBuf::from(raw));
            }
            "--exit-on-stdin-eof" => {
                exit_on_stdin_eof = true;
            }
            "--quiet" => {
                quiet = true;
            }
            other => {
                return Err(CliExit::usage(format!(
                    "unexpected argument for `dashboard`: `{other}`"
                )));
            }
        }
        i += 1;
    }

    if global.api_key.is_some() && api_key_file.is_some() {
        return Err(CliExit::usage(
            "pass only one of `--api-key` and `--api-key-file`",
        ));
    }

    let api_url = match global
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(u) => u.to_owned(),
        None => rvisor_sdk::resolve_api_url_with(&mut get_var).ok_or_else(|| {
            CliExit::usage("API URL not configured; pass --url or set RVISOR_API_URL")
        })?,
    };
    parse_api_url(&api_url).map_err(CliExit::usage)?;

    let api_key = if let Some(ref raw_key) = global.api_key {
        let trimmed = raw_key.trim();
        if trimmed.is_empty() {
            return Err(CliExit::usage("--api-key must not be empty"));
        }
        Some(trimmed.to_owned())
    } else if let Some(ref path) = api_key_file {
        Some(rvisor_sdk::read_api_key_file(path).map_err(CliExit::from_sdk)?)
    } else if let Some(env_key) = get_var(rvisor_sdk::ENV_API_KEY)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        Some(env_key)
    } else if let Some(env_path) = get_var(rvisor_sdk::ENV_API_KEY_FILE)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        Some(rvisor_sdk::read_api_key_file(Path::new(&env_path)).map_err(CliExit::from_sdk)?)
    } else {
        None
    };

    let config = DashboardConfig {
        bind_host,
        port,
        dist_dir,
        api_url,
        api_key,
        max_upstream_bytes,
        upstream_deadline,
    };
    config.validate().map_err(CliExit::usage)?;

    Ok(Some(DashboardCliOpts {
        config,
        addr_file,
        exit_on_stdin_eof,
        quiet,
    }))
}

pub(crate) fn cmd_dashboard(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(opts) = parse_dashboard_args_with_env(global, args, |k| std::env::var(k).ok())? else {
        return Ok(EXIT_OK);
    };
    run_dashboard_foreground(
        opts.config,
        opts.exit_on_stdin_eof,
        opts.addr_file.as_deref(),
        opts.quiet,
    )
    .map_err(CliExit::err)?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_local_up(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(opts) = parse_local_opts(global, args, "local up")? else {
        return Ok(EXIT_OK);
    };

    let shutdown = crate::local::install_termination_flag();
    let mut stack =
        LocalStack::start_with_shutdown(&opts, Some(&shutdown)).map_err(CliExit::err)?;
    stack.print_ready_banner();
    let res = stack.wait_foreground_until(opts.exit_on_stdin_eof, &shutdown);
    stack.stop();
    res.map_err(CliExit::err)?;
    Ok(EXIT_OK)
}

pub(crate) fn cmd_local_smoke(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(opts) = parse_local_opts(global, args, "local smoke")? else {
        return Ok(EXIT_OK);
    };

    let report = run_local_smoke(&opts).map_err(CliExit::err)?;
    if global.json {
        println!("{}", report.to_json_string());
    } else {
        println!("smoke: PASS ({} ms)", report.elapsed_ms);
        println!("backend: {}", report.backend.as_str());
        println!("api_url: {}", report.api_url);
        println!("rpc_url: {}", report.rpc_url.as_deref().unwrap_or("-"));
        println!("job_id: {}", report.job_id);
        println!(
            "idempotent_retry: {}",
            if report.idempotent_retry_matched {
                "ok"
            } else {
                "mismatch"
            }
        );
        println!("workers: {}", report.workers_count);
        println!(
            "exit: code={} count={} (terminate={})",
            report.exit_code, report.exit_count, report.terminate_status
        );
        println!("m2_m3: {}", report.m2_m3_status);
        if let Some(ref guest) = report.guest {
            println!("guest: {guest}");
        }
        if report.sigterm_retried {
            println!("sigterm_retried: yes (first guest exited 143 before its SIGTERM handler)");
        }
        if let (Some(ready), Some(exit)) = (report.create_to_ready_us, report.terminate_to_exit_us)
        {
            println!(
                "latency: create_to_ready_ms={:.2} terminate_to_exit_ms={:.2}",
                ready as f64 / 1000.0,
                exit as f64 / 1000.0
            );
        }
    }
    Ok(EXIT_OK)
}
