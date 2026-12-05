use std::io::{self, Write};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{
    BucketMountMode, BucketProvider, CloudBucketMount, CreateSandboxRequest, ExecRequest,
    ForkRequest, GpuRequirement, GuestArch, GuestOs, ResourceRange, ResumeSandboxRequest,
    SandboxInfo, SchedulingConstraints, SecretMount, WaitOptions, exit_reason_str,
    format_worker_id, job_runtime_str, job_tier_str, parse_digest, parse_job_id, parse_job_runtime,
    parse_job_tier, parse_preemption_outcome, parse_request_id, preemption_outcome_str,
    validate_secret_name, validate_snapshot_id,
};

use crate::json::{JsonObject, JsonValue, parse_json};

use super::args::{
    CliExit, EXIT_ERROR, EXIT_OK, GlobalOpts, next_value, parse_f64, parse_u64, retry_unavailable,
    try_consume_global,
};
use super::console;
use super::duration::{parse_cpu_millis, parse_duration_ms, parse_size_mib};
use super::help::print_subcommand_help;
use super::snapshot;

pub(crate) fn cmd_sandbox(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((sub, rest)) = args.split_first() else {
        print_subcommand_help("sandbox");
        return Ok(EXIT_OK);
    };
    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_subcommand_help("sandbox");
            Ok(EXIT_OK)
        }
        "create" => cmd_create(global, rest),
        "ls" | "list" => cmd_ls(global, rest),
        "get" | "inspect" => cmd_get(global, rest),
        "wait" => cmd_wait(global, rest),
        "rm" | "terminate" | "delete" => cmd_terminate(global, rest),
        "clone" => cmd_clone(global, rest),
        "resume" => cmd_resume(global, rest),
        "fork" => cmd_fork(global, rest),
        "exec" => cmd_exec(global, rest),
        "shell" => console::cmd_shell(global, rest),
        "attach" => console::cmd_attach(global, rest),
        "logs" => cmd_logs(global, rest),
        "snapshot" => snapshot::cmd_snapshot_create(global, rest),
        other => Err(CliExit::usage(format!(
            "unknown `sandbox` subcommand `{other}` (run `rvisor sandbox --help`)"
        ))),
    }
}

#[derive(Default)]
struct CreateConstraintFlags {
    any_set: bool,
    arch: Option<GuestArch>,
    os: Option<GuestOs>,
    cpu_caps: Vec<String>,
    cpu_perf: Option<u32>,
    cpu_class: Option<String>,
    gpu: Option<GpuRequirement>,
    region: Option<String>,
    vcpus_millis: Option<u32>,
    vcpus_millis_limit: Option<u32>,
    ram_mib: Option<u64>,
    ram_mib_limit: Option<u64>,
    disk_mib: Option<u64>,
    disk_set_by_mib: bool,
    disk_set_by_gib: bool,
    sensitive: bool,
}

pub(crate) fn parse_vcpus_millis(raw: &str, flag: &str) -> Result<u32, CliExit> {
    let val = parse_f64(raw, flag)?;
    if !val.is_finite() || val <= 0.0 {
        return Err(CliExit::usage(format!(
            "invalid {flag} `{raw}`: must be finite and > 0"
        )));
    }
    rvisor_protocol::constraints::vcpus_f32_to_millis(val as f32)
        .map_err(|e| CliExit::usage(format!("invalid {flag} `{raw}`: {e}")))
}

fn parse_cpu_score_hundredths(raw: &str, flag: &str) -> Result<u32, CliExit> {
    let val = parse_f64(raw, flag)?;
    if !val.is_finite() || val <= 0.0 {
        return Err(CliExit::usage(format!(
            "invalid {flag} `{raw}`: must be finite and > 0"
        )));
    }
    rvisor_protocol::constraints::from_f32_score(val as f32)
        .map_err(|e| CliExit::usage(format!("invalid {flag} `{raw}`: {e}")))
}

pub(crate) fn parse_gpu_spec(raw: &str) -> Result<GpuRequirement, CliExit> {
    let (kind, count) = match raw.split_once(':') {
        Some((k, c)) => {
            let count = c.parse::<u16>().map_err(|_| {
                CliExit::usage(format!(
                    "invalid GPU count in `--gpu {raw}`: expected `<kind>` or `<kind>:<count>`"
                ))
            })?;
            (k.to_owned(), count)
        }
        None => (raw.to_owned(), 1),
    };
    let gpu = GpuRequirement { kind, count };
    gpu.validate().map_err(|e| CliExit::usage(e.to_string()))?;
    Ok(gpu)
}

pub(crate) fn parse_regions_csv(raw: &str) -> Result<Vec<String>, CliExit> {
    if raw.trim().is_empty() {
        return Err(CliExit::usage("`--regions` must not be empty"));
    }
    let mut out = Vec::new();
    for part in raw.split(',') {
        let region = part.trim();
        if region.is_empty() {
            return Err(CliExit::usage(format!(
                "invalid --regions `{raw}`: empty region entry"
            )));
        }
        out.push(region.to_owned());
    }
    Ok(out)
}

fn parse_egress_secret_spec(raw: &str) -> Result<SecretMount, CliExit> {
    let (name, hosts_raw) = raw.split_once(':').ok_or_else(|| {
        CliExit::usage(format!(
            "invalid `--egress-secret {raw}`: expected `<name>:<host1[,host2,...]>`"
        ))
    })?;
    let hosts: Vec<String> = hosts_raw.split(',').map(str::to_owned).collect();
    let mount = SecretMount::egress_proxy(name, hosts);
    mount.validate().map_err(CliExit::from_sdk)?;
    Ok(mount)
}

fn parse_env_secret_spec(raw: &str) -> Result<String, CliExit> {
    if raw.contains(':') {
        return Err(CliExit::usage(format!(
            "invalid `--env-secret {raw}`: pass secret `<name>` only (custom env var renaming is not supported by the API)"
        )));
    }
    validate_secret_name(raw).map_err(CliExit::from_sdk)?;
    Ok(raw.to_owned())
}

fn parse_bucket_mount_spec(raw: &str) -> Result<CloudBucketMount, CliExit> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return Err(CliExit::usage(format!(
            "invalid `--bucket-mount {raw}`: expected `<provider>:<bucket[/prefix]>:<mount_path>[:ro|rw]`"
        )));
    }
    let provider = BucketProvider::parse(parts[0]).map_err(CliExit::from_sdk)?;
    let (bucket, prefix) = match parts[1].split_once('/') {
        Some((b, p)) if !p.is_empty() => (b, Some(p)),
        Some((b, _)) => (b, None),
        None => (parts[1], None),
    };
    let mut mount = CloudBucketMount::new(provider, bucket, parts[2]);
    if let Some(p) = prefix {
        mount = mount.with_prefix(p);
    }
    if let Some(mode_raw) = parts.get(3) {
        let mode = BucketMountMode::parse(mode_raw).map_err(CliExit::from_sdk)?;
        mount = mount.with_mode(mode);
    }
    mount.validate().map_err(CliExit::from_sdk)?;
    Ok(mount)
}

pub(crate) fn parse_create_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<CreateSandboxRequest>, CliExit> {
    let mut req = CreateSandboxRequest::new();
    let mut cf = CreateConstraintFlags::default();
    let mut cpu_set_by_uniform = false;
    let mut cpu_set_by_vcpus = false;
    let mut mem_set_by_uniform = false;
    let mut mem_set_by_ram = false;
    let mut disk_set_by_uniform = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("create");
                return Ok(None);
            }
            "--request-id" => {
                let raw = next_value(args, &mut i, "--request-id")?;
                req.request_id = Some(parse_request_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--runtime" => {
                let raw = next_value(args, &mut i, "--runtime")?;
                req.runtime = Some(parse_job_runtime(&raw).map_err(CliExit::from_sdk)?);
            }
            "--image" => {
                req.image = Some(next_value(args, &mut i, "--image")?);
            }
            "--spec-digest" => {
                let raw = next_value(args, &mut i, "--spec-digest")?;
                req.spec_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--within" => {
                let raw = next_value(args, &mut i, "--within")?;
                req.within_ms = Some(parse_duration_ms(&raw, "--within")?);
            }
            "--preemption-outcome" => {
                let raw = next_value(args, &mut i, "--preemption-outcome")?;
                req.preemption_outcome =
                    Some(parse_preemption_outcome(&raw).map_err(CliExit::from_sdk)?);
            }
            "--cpu" => {
                if cpu_set_by_vcpus {
                    return Err(CliExit::usage("cannot specify both `--cpu` and `--vcpus`"));
                }
                let raw = next_value(args, &mut i, "--cpu")?;
                cf.vcpus_millis = Some(parse_cpu_millis(&raw, "--cpu")?);
                cpu_set_by_uniform = true;
                cf.any_set = true;
            }
            "--memory" => {
                if mem_set_by_ram {
                    return Err(CliExit::usage(
                        "cannot specify both `--memory` and `--ram-mib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--memory")?;
                cf.ram_mib = Some(u64::from(parse_size_mib(&raw, "--memory")?));
                mem_set_by_uniform = true;
                cf.any_set = true;
            }
            "--disk" => {
                if cf.disk_set_by_mib || cf.disk_set_by_gib {
                    return Err(CliExit::usage(
                        "cannot specify `--disk` together with `--disk-mib` or `--disk-gib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--disk")?;
                cf.disk_mib = Some(u64::from(parse_size_mib(&raw, "--disk")?));
                disk_set_by_uniform = true;
                cf.any_set = true;
            }
            "--deadline-unix-ms" => {
                let raw = next_value(args, &mut i, "--deadline-unix-ms")?;
                req.deadline_unix_ms = Some(parse_u64(&raw, "--deadline-unix-ms")?);
            }
            "--wait" => req.wait = Some(true),
            "--no-wait" => req.wait = Some(false),
            "--wait-timeout" => {
                let raw = next_value(args, &mut i, "--wait-timeout")?;
                req.wait_timeout_ms = Some(parse_duration_ms(&raw, "--wait-timeout")?);
            }
            "--arch" => {
                let raw = next_value(args, &mut i, "--arch")?;
                cf.arch = Some(GuestArch::parse(&raw).map_err(|e| CliExit::usage(e.to_string()))?);
                cf.any_set = true;
            }
            "--os" => {
                let raw = next_value(args, &mut i, "--os")?;
                cf.os = Some(GuestOs::parse(&raw).map_err(|e| CliExit::usage(e.to_string()))?);
                cf.any_set = true;
            }
            "--cpu-caps" => {
                let raw = next_value(args, &mut i, "--cpu-caps")?;
                if raw.is_empty() {
                    return Err(CliExit::usage("`--cpu-caps` must not be empty"));
                }
                for part in raw.split(',') {
                    let cap = part.trim();
                    if cap.is_empty() {
                        return Err(CliExit::usage(format!(
                            "invalid --cpu-caps `{raw}`: empty capability entry"
                        )));
                    }
                    cf.cpu_caps.push(cap.to_owned());
                }
                cf.any_set = true;
            }
            "--cpu-score" | "--cpu-perf" => {
                let flag = args[i].clone();
                let raw = next_value(args, &mut i, &flag)?;
                cf.cpu_perf = Some(parse_cpu_score_hundredths(&raw, &flag)?);
                cf.any_set = true;
            }
            "--cpu-class" => {
                let flag = args[i].clone();
                let raw = next_value(args, &mut i, &flag)?;
                cf.cpu_class = Some(raw);
                cf.any_set = true;
            }
            "--gpu" => {
                let raw = next_value(args, &mut i, "--gpu")?;
                cf.gpu = Some(parse_gpu_spec(&raw)?);
                cf.any_set = true;
            }
            "--region" => {
                let raw = next_value(args, &mut i, "--region")?;
                cf.region = Some(raw);
                cf.any_set = true;
            }
            "--regions" => {
                let raw = next_value(args, &mut i, "--regions")?;
                req.regions = parse_regions_csv(&raw)?;
            }
            "--region-fallback" => {
                req.region_fallback = Some(true);
            }
            "--vcpus" => {
                if cpu_set_by_uniform {
                    return Err(CliExit::usage("cannot specify both `--cpu` and `--vcpus`"));
                }
                let raw = next_value(args, &mut i, "--vcpus")?;
                cf.vcpus_millis = Some(parse_vcpus_millis(&raw, "--vcpus")?);
                cpu_set_by_vcpus = true;
                cf.any_set = true;
            }
            "--vcpus-limit" => {
                let raw = next_value(args, &mut i, "--vcpus-limit")?;
                cf.vcpus_millis_limit = Some(parse_vcpus_millis(&raw, "--vcpus-limit")?);
                cf.any_set = true;
            }
            "--ram-mib" => {
                if mem_set_by_uniform {
                    return Err(CliExit::usage(
                        "cannot specify both `--memory` and `--ram-mib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--ram-mib")?;
                cf.ram_mib = Some(parse_u64(&raw, "--ram-mib")?);
                mem_set_by_ram = true;
                cf.any_set = true;
            }
            "--ram-mib-limit" => {
                let raw = next_value(args, &mut i, "--ram-mib-limit")?;
                cf.ram_mib_limit = Some(parse_u64(&raw, "--ram-mib-limit")?);
                cf.any_set = true;
            }
            "--disk-mib" => {
                if disk_set_by_uniform || cf.disk_set_by_gib {
                    return Err(CliExit::usage(
                        "cannot combine `--disk`, `--disk-mib`, and `--disk-gib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--disk-mib")?;
                cf.disk_mib = Some(parse_u64(&raw, "--disk-mib")?);
                cf.disk_set_by_mib = true;
                cf.any_set = true;
            }
            "--disk-gib" => {
                if disk_set_by_uniform || cf.disk_set_by_mib {
                    return Err(CliExit::usage(
                        "cannot combine `--disk`, `--disk-mib`, and `--disk-gib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--disk-gib")?;
                let gib = parse_u64(&raw, "--disk-gib")?;
                let mib = gib
                    .checked_mul(1024)
                    .ok_or_else(|| CliExit::usage(format!("`--disk-gib {raw}` overflows MiB")))?;
                cf.disk_mib = Some(mib);
                cf.disk_set_by_gib = true;
                cf.any_set = true;
            }
            "--dedicated" => {
                cf.sensitive = true;
                cf.any_set = true;
            }
            "--idle-timeout-ms" => {
                let raw = next_value(args, &mut i, "--idle-timeout-ms")?;
                req.idle_timeout_ms = Some(parse_u64(&raw, "--idle-timeout-ms")?);
            }
            "--auto-pause" => req.auto_pause = Some(true),
            "--no-auto-pause" => req.auto_pause = Some(false),
            "--auto-resume" => req.auto_resume = Some(true),
            "--no-auto-resume" => req.auto_resume = Some(false),
            "--egress-secret" => {
                let raw = next_value(args, &mut i, "--egress-secret")?;
                let mount = parse_egress_secret_spec(&raw)?;
                req.egress_secrets.get_or_insert_with(Vec::new).push(mount);
            }
            "--env-secret" => {
                let raw = next_value(args, &mut i, "--env-secret")?;
                let name = parse_env_secret_spec(&raw)?;
                req.env_secrets.get_or_insert_with(Vec::new).push(name);
            }
            "--bucket-mount" => {
                let raw = next_value(args, &mut i, "--bucket-mount")?;
                let mount = parse_bucket_mount_spec(&raw)?;
                req.bucket_mounts.get_or_insert_with(Vec::new).push(mount);
            }
            "--" => {
                let cmd: Vec<String> = args[i + 1..].to_vec();
                if !cmd.is_empty() {
                    req.command = Some(cmd);
                }
                break;
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `create`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    if cf.any_set {
        let mut c = SchedulingConstraints {
            arch: cf.arch,
            cpu_caps: cf.cpu_caps,
            cpu_perf: cf.cpu_perf,
            cpu_class: cf.cpu_class,
            gpu: cf.gpu,
            region: cf.region,
            sensitive: cf.sensitive,
            ..SchedulingConstraints::default()
        };
        if let Some(os) = cf.os {
            c.os = os;
        }
        c.vcpus_millis = match (cf.vcpus_millis, cf.vcpus_millis_limit) {
            (Some(req_m), Some(lim_m)) => ResourceRange::burstable(req_m, lim_m),
            (Some(req_m), None) => ResourceRange::fixed(req_m),
            (None, Some(lim_m)) => ResourceRange::burstable(c.vcpus_millis.requested, lim_m),
            (None, None) => c.vcpus_millis,
        };
        c.ram_mib = match (cf.ram_mib, cf.ram_mib_limit) {
            (Some(req_r), Some(lim_r)) => ResourceRange::burstable(req_r, lim_r),
            (Some(req_r), None) => ResourceRange::fixed(req_r),
            (None, Some(lim_r)) => ResourceRange::burstable(c.ram_mib.requested, lim_r),
            (None, None) => c.ram_mib,
        };
        if let Some(disk) = cf.disk_mib {
            c.disk_mib = disk;
        }
        req.constraints = Some(c);
    }

    req.validate().map_err(CliExit::from_sdk)?;
    Ok(Some(req))
}

pub(crate) fn cmd_create(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(req) = parse_create_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let info = client.create_sandbox(&req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

pub(crate) fn cmd_ls(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut wide = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("ls");
                return Ok(EXIT_OK);
            }
            "--wide" | "-w" => wide = true,
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `sandbox ls`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let client = global.build_client()?;
    let list = client.list_sandboxes().map_err(CliExit::from_sdk)?;
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert(
            "sandboxes".into(),
            JsonValue::Array(
                list.iter()
                    .map(|s| parse_json(&s.to_json_string()).expect("valid sandbox json"))
                    .collect(),
            ),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else if list.is_empty() {
        println!("(no sandboxes)");
    } else if wide {
        println!(
            "{:<20} {:<12} {:<16} {:<16} {:<12} {:<10} {:<8} {:<20} {:<8}",
            "ID", "NAME", "STATE", "IMAGE", "REGION", "TIER", "AGE", "WORKER", "RUNTIME"
        );
        for sb in &list {
            let image = sb.image.as_deref().unwrap_or("-");
            let region = sb.region.as_deref().unwrap_or("-");
            let tier = sb.tier.map_or("-", job_tier_str);
            let worker = sb
                .worker_id
                .map_or_else(|| "-".to_owned(), |w| format_worker_id(w).to_string());
            let runtime = sb.runtime.map_or("-", job_runtime_str);
            println!(
                "{:<20} {:<12} {:<16} {:<16} {:<12} {:<10} {:<8} {:<20} {:<8}",
                sb.id_string(),
                "-",
                sb.state,
                image,
                region,
                tier,
                "-",
                worker,
                runtime
            );
        }
    } else {
        println!(
            "{:<20} {:<12} {:<16} {:<16} {:<12} {:<10} {:<8}",
            "ID", "NAME", "STATE", "IMAGE", "REGION", "TIER", "AGE"
        );
        for sb in &list {
            let image = sb.image.as_deref().unwrap_or("-");
            let region = sb.region.as_deref().unwrap_or("-");
            let tier = sb.tier.map_or("-", job_tier_str);
            println!(
                "{:<20} {:<12} {:<16} {:<16} {:<12} {:<10} {:<8}",
                sb.id_string(),
                "-",
                sb.state,
                image,
                region,
                tier,
                "-"
            );
        }
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_logs(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut offset = 0u64;
    let mut follow = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("logs");
                return Ok(EXIT_OK);
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                offset = parse_u64(&raw, "--offset")?;
            }
            "-f" | "--follow" => follow = true,
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `logs`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor logs <job_id> [-f]"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;

    if !follow {
        let out = retry_unavailable(|| client.sandbox_logs(id, offset), || false)
            .map_err(CliExit::from_console)?;
        if global.json {
            let mut obj = JsonObject::new();
            obj.insert("offset".into(), JsonValue::from(out.offset));
            obj.insert("next".into(), JsonValue::from(out.next));
            obj.insert(
                "output".into(),
                JsonValue::from(String::from_utf8_lossy(&out.data).into_owned()),
            );
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(&out.data)
                .and_then(|()| stdout.flush())
                .map_err(|e| CliExit::err(e.to_string()))?;
        }
        return Ok(EXIT_OK);
    }

    let mut cursor = offset;
    loop {
        let out = retry_unavailable(|| client.sandbox_logs(id, cursor), || false)
            .map_err(CliExit::from_console)?;
        if !out.data.is_empty() {
            let mut stdout = io::stdout().lock();
            stdout
                .write_all(&out.data)
                .and_then(|()| stdout.flush())
                .map_err(|e| CliExit::err(e.to_string()))?;
            cursor = out.next;
        }
        if let Ok(info) = client.get_sandbox(id)
            && info.is_terminal()
        {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_get(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("get");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `get`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor get <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let info = client.get_sandbox(id).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

pub(crate) fn cmd_wait(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut opts = WaitOptions::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("wait");
                return Ok(EXIT_OK);
            }
            "--timeout" => {
                let raw = next_value(args, &mut i, "--timeout")?;
                opts.timeout = Some(Duration::from_millis(parse_duration_ms(&raw, "--timeout")?));
            }
            "--poll" => {
                let raw = next_value(args, &mut i, "--poll")?;
                opts.poll_interval = Duration::from_millis(parse_duration_ms(&raw, "--poll")?);
            }
            "--wait-through-blackout" => {
                opts.wait_through_blackout = true;
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `wait`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor wait <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let info = client.wait_for_exit(id, opts).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    if info.is_region_blackout() {
        eprintln!(
            "warning: sandbox {} is unavailable (state=region_blackout); pass --wait-through-blackout to keep waiting",
            info.id_string()
        );
        return Ok(EXIT_ERROR);
    }
    if info.is_missing() {
        eprintln!(
            "warning: sandbox {} is unavailable (state=missing)",
            info.id_string()
        );
        return Ok(EXIT_ERROR);
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_terminate(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut grace_ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("terminate");
                return Ok(EXIT_OK);
            }
            "--grace" => {
                let raw = next_value(args, &mut i, "--grace")?;
                grace_ms = Some(parse_duration_ms(&raw, "--grace")?);
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `terminate`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str =
        id_arg.ok_or_else(|| CliExit::usage("usage: rvisor terminate <job_id> [--grace-ms MS]"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client
        .terminate_sandbox(id, grace_ms)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
    } else {
        println!("{}: {}", resp.job_id, resp.status.as_str());
    }
    Ok(EXIT_OK)
}

pub(crate) fn cmd_exec(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut req = ExecRequest::default();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("exec");
                return Ok(EXIT_OK);
            }
            "--" => {
                req.command.extend(args[i + 1..].iter().cloned());
                break;
            }
            "-e" | "--env" => {
                let raw = next_value(args, &mut i, "--env")?;
                let (k, v) = raw.split_once('=').ok_or_else(|| {
                    CliExit::usage(format!("invalid --env `{raw}`: expected `KEY=VALUE`"))
                })?;
                req.env.insert(k.to_owned(), v.to_owned());
            }
            "--workdir" => {
                req.workdir = Some(next_value(args, &mut i, "--workdir")?);
            }
            "--timeout" => {
                let raw = next_value(args, &mut i, "--timeout")?;
                req.timeout_ms = Some(parse_duration_ms(&raw, "--timeout")?);
            }
            "--snapshot" => {
                req.snapshot = true;
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else {
                    // First command token starts the guest argv verbatim.
                    req.command.extend(args[i..].iter().cloned());
                    break;
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `exec`: `{}` (use `--` before guest flags)",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor exec <job_id> [options] -- <cmd> [args...]")
    })?;
    if req.command.is_empty() {
        return Err(CliExit::usage("exec requires a command to run"));
    }

    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client.exec_sandbox(id, &req).map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_string());
        Ok(EXIT_OK)
    } else {
        let _ = io::stdout().write_all(resp.stdout.as_bytes());
        let _ = io::stdout().flush();
        let _ = io::stderr().write_all(resp.stderr.as_bytes());
        let _ = io::stderr().flush();
        if let Some(ref snap) = resp.snapshot_id {
            eprintln!("snapshot_id={snap}");
        }
        if resp.exit_code < 0 {
            Ok(EXIT_ERROR)
        } else {
            Ok(resp.exit_code.min(255))
        }
    }
}

pub(crate) fn cmd_clone(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut snapshot_id: Option<String> = None;
    let mut req = CreateSandboxRequest::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("clone");
                return Ok(EXIT_OK);
            }
            "--snapshot-id" => {
                let raw = next_value(args, &mut i, "--snapshot-id")?;
                snapshot_id = Some(validate_snapshot_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--request-id" => {
                let raw = next_value(args, &mut i, "--request-id")?;
                req.request_id = Some(parse_request_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--preemption-outcome" => {
                let raw = next_value(args, &mut i, "--preemption-outcome")?;
                req.preemption_outcome =
                    Some(parse_preemption_outcome(&raw).map_err(CliExit::from_sdk)?);
            }
            "--cpu" => {
                let raw = next_value(args, &mut i, "--cpu")?;
                let millis = parse_cpu_millis(&raw, "--cpu")?;
                req = req.with_vcpus(millis as f32 / 1000.0);
            }
            "--memory" => {
                let raw = next_value(args, &mut i, "--memory")?;
                let mib = parse_size_mib(&raw, "--memory")?;
                req = req.with_ram_mib(u64::from(mib));
            }
            "--disk" => {
                let raw = next_value(args, &mut i, "--disk")?;
                let disk_mib = u64::from(parse_size_mib(&raw, "--disk")?);
                req.constraints
                    .get_or_insert_with(SchedulingConstraints::default)
                    .disk_mib = disk_mib;
            }
            "--wait" => req.wait = Some(true),
            "--no-wait" => req.wait = Some(false),
            "--wait-timeout" => {
                let raw = next_value(args, &mut i, "--wait-timeout")?;
                req.wait_timeout_ms = Some(parse_duration_ms(&raw, "--wait-timeout")?);
            }
            arg if !arg.starts_with('-') && snapshot_id.is_none() => {
                snapshot_id = Some(validate_snapshot_id(arg).map_err(CliExit::from_sdk)?);
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `clone`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let snap_id = snapshot_id
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox clone <snap-...> [OPTIONS]"))?;

    let client = global.build_client()?;
    let info = client
        .clone_snapshot_with(&snap_id, &req)
        .map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

pub(crate) fn cmd_resume(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut req = ResumeSandboxRequest::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("resume");
                return Ok(EXIT_OK);
            }
            "--snapshot-id" => {
                let raw = next_value(args, &mut i, "--snapshot-id")?;
                req.snapshot_id = Some(validate_snapshot_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--request-id" => {
                let raw = next_value(args, &mut i, "--request-id")?;
                req.request_id = Some(parse_request_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--wait" => req.wait = Some(true),
            "--no-wait" => req.wait = Some(false),
            "--wait-timeout" => {
                let raw = next_value(args, &mut i, "--wait-timeout")?;
                req.wait_timeout_ms = Some(parse_duration_ms(&raw, "--wait-timeout")?);
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `resume`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox resume <job_id> [--snapshot-id <snap-...>] [OPTIONS]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;

    let client = global.build_client()?;
    let info = client.resume_sandbox(id, &req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

pub(crate) fn cmd_fork(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut req = ForkRequest::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("fork");
                return Ok(EXIT_OK);
            }
            "--request-id" => {
                let raw = next_value(args, &mut i, "--request-id")?;
                req.request_id = Some(parse_request_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
            }
            "--preemption-outcome" => {
                let raw = next_value(args, &mut i, "--preemption-outcome")?;
                req.preemption_outcome =
                    Some(parse_preemption_outcome(&raw).map_err(CliExit::from_sdk)?);
            }
            "--wait" => req.wait = Some(true),
            "--no-wait" => req.wait = Some(false),
            "--wait-timeout" => {
                let raw = next_value(args, &mut i, "--wait-timeout")?;
                req.wait_timeout_ms = Some(parse_duration_ms(&raw, "--wait-timeout")?);
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `fork`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor fork <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let info = client.fork_sandbox(id, &req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

fn print_sandbox(info: &SandboxInfo, json: bool) {
    if json {
        println!("{}", info.to_json_string());
        return;
    }
    println!("job_id: {}", info.id_string());
    println!("state: {}", info.state);
    if let Some(rt) = info.runtime {
        println!("runtime: {}", job_runtime_str(rt));
    }
    if let Some(w) = info.worker_id {
        println!("worker_id: {}", format_worker_id(w));
    }
    if let Some(a) = info.attempt {
        println!("attempt: {}", a.0);
    }
    if let Some(e) = info.epoch {
        println!("epoch: {}", e.0);
    }
    if let Some(ref ep) = info.control_endpoint {
        println!("control_endpoint: {ep}");
    }
    if let Some(t) = info.tier {
        println!("tier: {}", job_tier_str(t));
    }
    if let Some(ms) = info.batch_start_deadline_unix_ms {
        println!("batch_start_deadline_unix_ms: {ms}");
    }
    if let Some(p) = info.preemption_outcome {
        println!("preemption_outcome: {}", preemption_outcome_str(p));
    }
    if let Some(ref img) = info.image {
        println!("image: {img}");
    }
    if let Some(ref region) = info.region {
        println!("region: {region}");
    }
    if let Some(ref placed_region) = info.placed_region {
        println!("placed_region: {placed_region}");
    }
    if let Some(ref snap) = info.last_snapshot_id {
        println!("last_snapshot_id: {snap}");
    }
    if let Some(ms) = info.idle_timeout_ms {
        println!("idle_timeout_ms: {ms}");
    }
    if let Some(ap) = info.auto_pause {
        println!("auto_pause: {ap}");
    }
    if let Some(ar) = info.auto_resume {
        println!("auto_resume: {ar}");
    }
    if let Some(ref exit) = info.exit {
        println!(
            "exit: reason={} exit_code={} exit_count={} exited_at_unix_ms={}",
            exit_reason_str(exit.reason),
            exit.exit_code,
            exit.exit_count,
            exit.exited_at_unix_ms
        );
    }
}
