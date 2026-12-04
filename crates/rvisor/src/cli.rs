//! Command-line interface for `rvisor`.

use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rvisor_protocol::constraints::fields as constraint_fields;
use rvisor_sdk::{
    ApiVersionInfo, AttachKind, AttachOptions, AttachTicketRequest, AttachTicketResponse, Client,
    ClientConfig, CreateCronTriggerRequest, CreateFunctionPoolRequest, CreateSandboxRequest,
    CreateTenantRequest, CreateWorkflowRequest, CronTrigger, Error, ExecRequest, ForkRequest,
    FunctionPool, FunctionStatus, GpuRequirement, GuestArch, GuestOs, JobId,
    JobSchedulingConstraints, JsonObject, JsonValue, PatchWorkflowRequest,
    RecordWorkflowStepRequest, ResourceRange, SandboxInfo, ServiceAuthMode, ServiceTokenScope,
    SnapshotMode, SnapshotRequest, StartWorkflowRunRequest, StoreCertificateRequest, TunnelAuth,
    TunnelInfo, UpdateCronTriggerRequest, UpdateFunctionPoolRequest, UpsertIngressRouteRequest,
    WaitOptions, WorkerInfo, WorkflowDefinition, WorkflowRun, WorkflowRunStatus,
    WorkflowStepStatus, exit_reason_str, format_worker_id, job_runtime_str, job_tier_str,
    parse_create_mode, parse_digest, parse_job_id, parse_job_runtime, parse_job_tier,
    parse_preemption_outcome, parse_request_id, preemption_outcome_str,
};

use crate::dashboard::{
    DEFAULT_MAX_UPSTREAM_BYTES, DEFAULT_UPSTREAM_DEADLINE_SECS, DashboardConfig, parse_api_url,
    run_foreground as run_dashboard_foreground,
};
use crate::local::{
    EgressUplinkMode, LocalMode, LocalStack, LocalUpOptions, MAX_LOCAL_WORKERS, WorkerKind,
    create_api_key_file_if_missing, run_local_smoke, validate_ip_cidr, validate_net_egress_block,
};
#[cfg(unix)]
use crate::shell;

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_NOT_IMPLEMENTED: i32 = 4;
/// `shell` and `attach` lost the console (dropped stream, silent past the heartbeat timeout)
/// or were left with `~.`, as ssh does.
pub const EXIT_CONNECTION_LOST: i32 = 255;

/// Digest of the spec `rvisor shell` starts when `--spec-digest` is not given.
pub const ENV_SPEC_DIGEST: &str = "RVISOR_SPEC_DIGEST";
/// The shell spec a stack seeds, used when nothing else names one.
pub const ENV_SHELL_SPEC_DIGEST: &str = "RVISOR_SHELL_SPEC_DIGEST";

/// No frame for this long, after the server has shown it sends heartbeats (every 2 s), and
/// the console counts as dead: five missed heartbeats, longer than TCP takes to recover a
/// lost segment with three retransmissions (1 + 2 + 4 s).
#[cfg(unix)]
const DEFAULT_HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(10);

const UNAVAILABLE_RETRIES: [u64; 5] = [100, 200, 400, 800, 1600];

fn worker_unavailable(err: &Error) -> bool {
    matches!(err, Error::HttpStatus { status: 503, error: Some(code), .. } if code == "worker_unavailable")
}

/// Run `call` again while it answers `503 worker_unavailable` (the worker is busy or
/// restarting), with backoff, until `stop` says to give up.
pub(crate) fn retry_unavailable<T>(
    mut call: impl FnMut() -> Result<T, Error>,
    stop: impl Fn() -> bool,
) -> Result<T, Error> {
    for delay in UNAVAILABLE_RETRIES {
        match call() {
            Err(e) if worker_unavailable(&e) && !stop() => {
                let until = std::time::Instant::now() + Duration::from_millis(delay);
                while std::time::Instant::now() < until && !stop() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            other => return other,
        }
    }
    call()
}

#[derive(Default)]
struct GlobalOpts {
    url: Option<String>,
    api_key: Option<String>,
    json: bool,
    request_timeout_ms: Option<u64>,
}

impl GlobalOpts {
    fn build_client(&self) -> Result<Client, CliExit> {
        let mut cfg =
            ClientConfig::from_env_with_overrides(self.url.as_deref(), self.api_key.as_deref())
                .map_err(CliExit::from_sdk)?;
        if let Some(ms) = self.request_timeout_ms {
            cfg = cfg.with_request_timeout(Duration::from_millis(ms));
        }
        Client::new(cfg).map_err(CliExit::from_sdk)
    }

    /// A client for the way out of `rvisor shell`: it must not hold the terminal for long
    /// when the server has gone.
    #[cfg(unix)]
    fn build_exit_client(&self) -> Result<Client, CliExit> {
        let cfg =
            ClientConfig::from_env_with_overrides(self.url.as_deref(), self.api_key.as_deref())
                .map_err(CliExit::from_sdk)?
                .with_connect_timeout(Duration::from_secs(2))
                .with_request_timeout(Duration::from_secs(5));
        Client::new(cfg).map_err(CliExit::from_sdk)
    }
}

#[derive(Debug)]
struct CliExit {
    code: i32,
    message: Option<String>,
}

impl CliExit {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: Some(msg.into()),
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: Some(msg.into()),
        }
    }

    /// [`Self::from_sdk`] for the console routes, saying what their statuses mean.
    fn from_console(err: Error) -> Self {
        let hint = match &err {
            Error::NotImplemented { .. } => {
                "the worker hosting this sandbox, or its control plane, predates the console"
            }
            e if worker_unavailable(e) => {
                "the worker is busy or restarting; gave up after retrying for 3 s"
            }
            e if e.status_code() == Some(409) && e.error_code() == Some("worker_job_not_found") => {
                "a worker on another machine also answers this when it does not have the API's --peer-key-file"
            }
            _ => return Self::from_sdk(err),
        };
        let mut exit = Self::from_sdk(err);
        exit.message = exit.message.map(|m| format!("{m} ({hint})"));
        exit
    }

    fn from_sdk(err: Error) -> Self {
        let code = match &err {
            Error::InvalidConfig(_) | Error::InvalidInput(_) => EXIT_USAGE,
            Error::NotFound { .. } | Error::TunnelGone { .. } => EXIT_NOT_FOUND,
            Error::NotImplemented { .. } => EXIT_NOT_IMPLEMENTED,
            _ => EXIT_ERROR,
        };
        Self {
            code,
            message: Some(err.to_string()),
        }
    }
}

/// Entry point returning the process exit code.
pub fn run(args: &[String]) -> i32 {
    match dispatch(args) {
        Ok(code) => code,
        Err(exit) => {
            if let Some(msg) = exit.message {
                eprintln!("error: {msg}");
            }
            exit.code
        }
    }
}

fn dispatch(args: &[String]) -> Result<i32, CliExit> {
    let mut global = GlobalOpts::default();
    let mut i = 0;

    // Parse leading global options before the subcommand.
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_root_help();
                return Ok(EXIT_OK);
            }
            "-V" | "--version" => {
                println!("{}", binary_version_line());
                return Ok(EXIT_OK);
            }
            "--json" => {
                global.json = true;
                i += 1;
            }
            "--url" => {
                global.url = Some(next_value(args, &mut i, "--url")?);
                i += 1;
            }
            "--api-key" => {
                global.api_key = Some(next_value(args, &mut i, "--api-key")?);
                i += 1;
            }
            "--request-timeout-ms" => {
                let raw = next_value(args, &mut i, "--request-timeout-ms")?;
                global.request_timeout_ms = Some(parse_u64(&raw, "--request-timeout-ms")?);
                i += 1;
            }
            arg if arg.starts_with('-') => {
                return Err(CliExit::usage(format!(
                    "unknown global option `{arg}` (run `rvisor --help`)"
                )));
            }
            _ => break,
        }
    }

    let Some(cmd) = args.get(i).map(String::as_str) else {
        print_root_help();
        return Ok(EXIT_USAGE);
    };
    let rest = &args[i + 1..];
    let (cmd, rest) = match rest.split_first() {
        Some((sub, rest)) if cmd == "sandbox" => (sub.as_str(), rest),
        _ => (cmd, rest),
    };

    match cmd {
        "help" => {
            if let Some(sub) = rest.first().map(String::as_str) {
                print_subcommand_help(sub);
            } else {
                print_root_help();
            }
            Ok(EXIT_OK)
        }
        "health" => cmd_health(&mut global, rest),
        "version" => cmd_version(&mut global, rest),
        "create" => cmd_create(&mut global, rest),
        "ls" | "list" => cmd_ls(&mut global, rest),
        "get" | "inspect" => cmd_get(&mut global, rest),
        "wait" => cmd_wait(&mut global, rest),
        "terminate" => cmd_terminate(&mut global, rest),
        "exec" => cmd_exec(&mut global, rest),
        "shell" => cmd_shell(&mut global, rest),
        "attach" => cmd_attach(&mut global, rest),
        "attach-ticket" => cmd_attach_ticket(&mut global, rest),
        "tunnel" => cmd_tunnel(&mut global, rest),
        "tunnels" => cmd_tunnels(&mut global, rest),
        "untunnel" => cmd_untunnel(&mut global, rest),
        "tunnel-rotate" => cmd_tunnel_rotate(&mut global, rest),
        "output" => cmd_output(&mut global, rest),
        "snapshot" | "snapshots" => cmd_snapshot(&mut global, rest),
        "clone" => cmd_clone(&mut global, rest),
        "resume" => cmd_resume(&mut global, rest),
        "fork" => cmd_fork(&mut global, rest),
        "workers" => cmd_workers(&mut global, rest),
        "frontend" => cmd_frontend(&mut global, rest),
        "quotas" => cmd_frontend_quotas(&mut global, rest),
        "alias" | "aliases" => cmd_alias(&mut global, rest),
        "tenant" | "tenants" => cmd_tenant(&mut global, rest),
        "ingress" => cmd_ingress(&mut global, rest),
        "token" | "tokens" => cmd_token(&mut global, rest),
        "function" | "functions" | "fn" => cmd_function(&mut global, rest),
        "cron" | "crons" => cmd_cron(&mut global, rest),
        "workflow" | "workflows" => cmd_workflow(&mut global, rest),
        "machines" | "machine" => crate::machines::run(global.json, rest).map_err(|e| CliExit {
            code: e.code,
            message: Some(e.message),
        }),
        "dashboard" => cmd_dashboard(&mut global, rest),
        "up" => cmd_local_up(&mut global, rest),
        "local" => cmd_local(&mut global, rest),
        other => Err(CliExit::usage(format!(
            "unknown command `{other}` (run `rvisor --help`)"
        ))),
    }
}

fn try_consume_global(
    args: &[String],
    i: &mut usize,
    global: &mut GlobalOpts,
) -> Result<bool, CliExit> {
    match args[*i].as_str() {
        "--json" => {
            global.json = true;
            Ok(true)
        }
        "--url" => {
            global.url = Some(next_value(args, i, "--url")?);
            Ok(true)
        }
        "--api-key" => {
            global.api_key = Some(next_value(args, i, "--api-key")?);
            Ok(true)
        }
        "--request-timeout-ms" => {
            let raw = next_value(args, i, "--request-timeout-ms")?;
            global.request_timeout_ms = Some(parse_u64(&raw, "--request-timeout-ms")?);
            Ok(true)
        }
        _ => Ok(false),
    }
}

fn cmd_health(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("health");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!("unexpected argument `{}`", args[i])));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let resp = client.health().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!("{}", resp.status);
    }
    Ok(EXIT_OK)
}

fn binary_version_line() -> String {
    format!("rvisor {}", rvisor_protocol::BINARY_VERSION_TAG)
}

fn format_version_json(server: &ApiVersionInfo) -> JsonValue {
    let mut client_obj = JsonObject::new();
    client_obj.insert(
        constraint_fields::BINARY_VERSION.into(),
        JsonValue::from(rvisor_protocol::BINARY_VERSION),
    );
    client_obj.insert(
        constraint_fields::BINARY_VERSION_TAG.into(),
        JsonValue::from(rvisor_protocol::BINARY_VERSION_TAG),
    );

    let mut server_obj = match server.to_json_value() {
        JsonValue::Object(obj) => obj,
        _ => JsonObject::new(),
    };
    if let Some(ref hdr) = server.header_tag {
        server_obj.insert("header_tag".into(), JsonValue::from(hdr.as_str()));
    }

    let mut root = JsonObject::new();
    root.insert("client".into(), JsonValue::Object(client_obj));
    root.insert("server".into(), JsonValue::Object(server_obj));
    JsonValue::Object(root)
}

fn format_version_human(server: &ApiVersionInfo) -> String {
    let mut server_parts = vec![format!("binary_version={}", server.binary_version)];
    if let Some(p) = server.protocol_version {
        server_parts.push(format!("protocol_version={p}"));
    }
    if let Some(r) = server.record_version {
        server_parts.push(format!("record_version={r}"));
    }
    if let Some(ref h) = server.header_tag {
        server_parts.push(format!("header={h}"));
    }
    format!(
        "client: {} (binary_version={})\nserver: {} ({})",
        rvisor_protocol::BINARY_VERSION_TAG,
        rvisor_protocol::BINARY_VERSION,
        server.binary_version_tag,
        server_parts.join(", ")
    )
}

fn cmd_version(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("version");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `version`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let info = client.version().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", format_version_json(&info).to_json_string());
    } else {
        println!("{}", format_version_human(&info));
    }
    Ok(EXIT_OK)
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

fn parse_f64(raw: &str, flag: &str) -> Result<f64, CliExit> {
    raw.parse::<f64>()
        .map_err(|_| CliExit::usage(format!("invalid number for {flag}: `{raw}`")))
}

fn parse_vcpus_millis(raw: &str, flag: &str) -> Result<u32, CliExit> {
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

fn parse_gpu_spec(raw: &str) -> Result<GpuRequirement, CliExit> {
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

fn parse_create_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<CreateSandboxRequest>, CliExit> {
    let mut req = CreateSandboxRequest::new();
    let mut cf = CreateConstraintFlags::default();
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
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                req.mode = parse_create_mode(&raw).map_err(CliExit::from_sdk)?;
            }
            "--runtime" => {
                let raw = next_value(args, &mut i, "--runtime")?;
                req.runtime = Some(parse_job_runtime(&raw).map_err(CliExit::from_sdk)?);
            }
            "--job-id" | "--sandbox-id" => {
                let flag = args[i].clone();
                let raw = next_value(args, &mut i, &flag)?;
                req.job_id = Some(parse_job_id(&raw).map_err(CliExit::from_sdk)?);
            }
            "--image" => {
                req.image = Some(next_value(args, &mut i, "--image")?);
            }
            "--image-digest" => {
                let raw = next_value(args, &mut i, "--image-digest")?;
                req.image_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--spec-digest" => {
                let raw = next_value(args, &mut i, "--spec-digest")?;
                req.spec_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--manifest-digest" => {
                let raw = next_value(args, &mut i, "--manifest-digest")?;
                req.manifest_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--within-ms" => {
                let raw = next_value(args, &mut i, "--within-ms")?;
                req.within_ms = Some(parse_u64(&raw, "--within-ms")?);
            }
            "--preemption-outcome" => {
                let raw = next_value(args, &mut i, "--preemption-outcome")?;
                req.preemption_outcome =
                    Some(parse_preemption_outcome(&raw).map_err(CliExit::from_sdk)?);
            }
            "--cpu-millis" => {
                let raw = next_value(args, &mut i, "--cpu-millis")?;
                req.cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
            }
            "--memory-mib" => {
                let raw = next_value(args, &mut i, "--memory-mib")?;
                req.memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
            }
            "--shape-class" => {
                let raw = next_value(args, &mut i, "--shape-class")?;
                req.shape_class = Some(parse_u32(&raw, "--shape-class")?);
            }
            "--deadline-unix-ms" => {
                let raw = next_value(args, &mut i, "--deadline-unix-ms")?;
                req.deadline_unix_ms = Some(parse_u64(&raw, "--deadline-unix-ms")?);
            }
            "--name" => {
                req.name = Some(next_value(args, &mut i, "--name")?);
            }
            "--wait" | "--wait-ready" => req.wait_ready = Some(true),
            "--no-wait" => req.wait_ready = Some(false),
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
            "--cpu" | "--cpu-class" => {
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
            "--vcpus" => {
                let raw = next_value(args, &mut i, "--vcpus")?;
                cf.vcpus_millis = Some(parse_vcpus_millis(&raw, "--vcpus")?);
                cf.any_set = true;
            }
            "--vcpus-limit" => {
                let raw = next_value(args, &mut i, "--vcpus-limit")?;
                cf.vcpus_millis_limit = Some(parse_vcpus_millis(&raw, "--vcpus-limit")?);
                cf.any_set = true;
            }
            "--ram-mib" => {
                let raw = next_value(args, &mut i, "--ram-mib")?;
                cf.ram_mib = Some(parse_u64(&raw, "--ram-mib")?);
                cf.any_set = true;
            }
            "--ram-mib-limit" => {
                let raw = next_value(args, &mut i, "--ram-mib-limit")?;
                cf.ram_mib_limit = Some(parse_u64(&raw, "--ram-mib-limit")?);
                cf.any_set = true;
            }
            "--disk-mib" => {
                if cf.disk_set_by_gib {
                    return Err(CliExit::usage(
                        "cannot specify both `--disk-mib` and `--disk-gib`",
                    ));
                }
                let raw = next_value(args, &mut i, "--disk-mib")?;
                cf.disk_mib = Some(parse_u64(&raw, "--disk-mib")?);
                cf.disk_set_by_mib = true;
                cf.any_set = true;
            }
            "--disk-gib" => {
                if cf.disk_set_by_mib {
                    return Err(CliExit::usage(
                        "cannot specify both `--disk-mib` and `--disk-gib`",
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
            "--sensitive" => {
                cf.sensitive = true;
                cf.any_set = true;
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
        let mut c = JobSchedulingConstraints {
            arch: cf.arch,
            cpu_caps: cf.cpu_caps,
            cpu_perf: cf.cpu_perf,
            cpu_class: cf.cpu_class,
            gpu: cf.gpu,
            region: cf.region,
            sensitive: cf.sensitive,
            ..JobSchedulingConstraints::default()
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

fn cmd_create(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(req) = parse_create_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let info = client.create_sandbox(&req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

fn cmd_ls(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("ls");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `ls`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let list = client.list_sandboxes().map_err(CliExit::from_sdk)?;
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert(
            "sandboxes".into(),
            JsonValue::Array(list.iter().map(SandboxInfo::to_json_value).collect()),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else if list.is_empty() {
        println!("(no sandboxes)");
    } else {
        println!(
            "{:<20} {:<16} {:<8} {:<20} {:<10} {:<10}",
            "JOB_ID", "STATE", "RUNTIME", "WORKER", "TIER", "EXIT_CODE"
        );
        for sb in &list {
            let runtime = sb.runtime.map_or("-", job_runtime_str);
            let worker = sb
                .worker_id
                .map_or_else(|| "-".to_owned(), |w| format_worker_id(w).to_string());
            let tier = sb.tier.map_or("-", job_tier_str);
            let exit = sb
                .exit
                .as_ref()
                .map_or_else(|| "-".to_owned(), |e| e.exit_code.to_string());
            println!(
                "{:<20} {:<16} {:<8} {:<20} {:<10} {:<10}",
                sb.id_string(),
                sb.state,
                runtime,
                worker,
                tier,
                exit
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_get(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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

fn cmd_wait(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut opts = WaitOptions::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("wait");
                return Ok(EXIT_OK);
            }
            "--timeout-ms" => {
                let raw = next_value(args, &mut i, "--timeout-ms")?;
                opts.timeout = Some(Duration::from_millis(parse_u64(&raw, "--timeout-ms")?));
            }
            "--timeout" => {
                let raw = next_value(args, &mut i, "--timeout")?;
                opts.timeout = Some(Duration::from_secs(parse_u64(&raw, "--timeout")?));
            }
            "--poll-ms" => {
                let raw = next_value(args, &mut i, "--poll-ms")?;
                opts.poll_interval = Duration::from_millis(parse_u64(&raw, "--poll-ms")?);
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

fn cmd_terminate(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut grace_ms: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("terminate");
                return Ok(EXIT_OK);
            }
            "--grace-ms" => {
                let raw = next_value(args, &mut i, "--grace-ms")?;
                grace_ms = Some(parse_u64(&raw, "--grace-ms")?);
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
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!("{}: {}", resp.job_id, resp.status.as_str());
    }
    Ok(EXIT_OK)
}

#[cfg(not(unix))]
fn cmd_shell(_: &mut GlobalOpts, _: &[String]) -> Result<i32, CliExit> {
    Err(CliExit::err("`rvisor shell` needs a Unix terminal"))
}

#[cfg(not(unix))]
fn cmd_attach(_: &mut GlobalOpts, _: &[String]) -> Result<i32, CliExit> {
    Err(CliExit::err("`rvisor attach` needs a Unix terminal"))
}

#[cfg(unix)]
fn negotiate_direct_ticket(
    client: &Client,
    id: JobId,
    options: &AttachOptions,
) -> Result<(), CliExit> {
    let req = AttachTicketRequest {
        kind: AttachKind::Pty,
        offset: options.offset,
        kill_on_close: options.kill_on_close,
    };
    match client.issue_attach_ticket(id, &req) {
        Ok(ticket) => {
            eprintln!(
                "direct attach ticket minted: target={} ({}) expires_at_unix_ms={} fallback={}; using fallback console attach",
                ticket.target_addr,
                ticket.target_kind,
                ticket.expires_at_unix_ms,
                ticket.fallback_attach_url
            );
            Ok(())
        }
        Err(Error::NotImplemented { .. }) => {
            eprintln!(
                "direct attach tickets are not enabled on this server; falling back to standard console attach"
            );
            Ok(())
        }
        Err(err) => Err(CliExit::from_console(err)),
    }
}

#[cfg(unix)]
fn cmd_shell(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut req = CreateSandboxRequest::new().with_wait_ready(true);
    let mut no_tty = false;
    let mut direct_ticket = false;
    let mut heartbeat_timeout = Some(DEFAULT_HEARTBEAT_TIMEOUT);
    let mut cmd_argv: Option<Vec<String>> = None;
    let mut cmd_env = std::collections::BTreeMap::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("shell");
                return Ok(EXIT_OK);
            }
            "--" => {
                cmd_argv = Some(args[i + 1..].to_vec());
                break;
            }
            "--spec-digest" => {
                let raw = next_value(args, &mut i, "--spec-digest")?;
                req.spec_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
            }
            "--image" => {
                let raw = next_value(args, &mut i, "--image")?;
                if raw.trim().is_empty() {
                    return Err(CliExit::usage("`--image` must not be empty"));
                }
                req.image = Some(raw);
            }
            "-e" | "--env" => {
                let raw = next_value(args, &mut i, "--env")?;
                let (k, v) = raw.split_once('=').ok_or_else(|| {
                    CliExit::usage(format!("invalid --env `{raw}`: expected `KEY=VALUE`"))
                })?;
                if k.is_empty() {
                    return Err(CliExit::usage(format!(
                        "invalid --env `{raw}`: key must not be empty"
                    )));
                }
                cmd_env.insert(k.to_owned(), v.to_owned());
            }
            "--tier" => {
                let raw = next_value(args, &mut i, "--tier")?;
                req.tier = parse_job_tier(&raw).map_err(CliExit::from_sdk)?;
            }
            "--cpu-millis" => {
                let raw = next_value(args, &mut i, "--cpu-millis")?;
                req.cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
            }
            "--memory-mib" => {
                let raw = next_value(args, &mut i, "--memory-mib")?;
                req.memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
            }
            "--no-tty" => no_tty = true,
            "--direct-ticket" => direct_ticket = true,
            "--heartbeat-timeout" => {
                let raw = next_value(args, &mut i, "--heartbeat-timeout")?;
                heartbeat_timeout = parse_timeout_secs(&raw, "--heartbeat-timeout")?;
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unknown option for `shell`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let raw = !no_tty && shell::stdin_is_tty();
    if req.image.is_some() {
        if req.spec_digest.is_some() {
            return Err(CliExit::usage(
                "pass only one of `--image` and `--spec-digest`",
            ));
        }
        // `tty` puts the create body in PR #409's inline-spec form even when no `-- <cmd>` is given.
        // Use `raw` (`!no_tty && stdin_is_tty()`) so piped stdin requests `tty=false` while a real terminal requests `tty=true`.
        req.tty = Some(raw);
        if let Some(argv) = cmd_argv {
            req.argv = Some(argv);
        }
        if !cmd_env.is_empty() {
            req.env = Some(cmd_env);
        }
    } else {
        if cmd_argv.is_some() || !cmd_env.is_empty() {
            return Err(CliExit::usage(
                "`-- <cmd>` and `--env` require `--image <alias|66-HEX>`",
            ));
        }
        if req.spec_digest.is_none() {
            let raw_digest = [ENV_SPEC_DIGEST, ENV_SHELL_SPEC_DIGEST]
                .into_iter()
                .find_map(|name| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
                .ok_or_else(|| {
                    CliExit::usage(format!(
                        "`rvisor shell` needs `--image <alias|66-HEX>` or `--spec-digest <64-HEX>` (or set {ENV_SPEC_DIGEST} / {ENV_SHELL_SPEC_DIGEST})"
                    ))
                })?;
            req.spec_digest = Some(parse_digest(raw_digest.trim()).map_err(CliExit::from_sdk)?);
        }
    }

    let client = global.build_client()?;
    if rvisor_sdk::is_rpc_url(client.base_url()) {
        return Err(CliExit::usage(format!(
            "`rvisor shell` attaches over HTTP: set {} (RVRP alone has no console)",
            rvisor_sdk::ENV_API_URL
        )));
    }
    let exit_client = global.build_exit_client()?;
    let signals = shell::Signals::install().map_err(|e| CliExit::err(e.to_string()))?;
    let options = AttachOptions {
        offset: 0,
        kill_on_close: true,
        heartbeat_timeout,
    };
    let (id, attached) = if direct_ticket {
        (
            client
                .create_sandbox(&req)
                .map_err(CliExit::from_sdk)?
                .job_id,
            None,
        )
    } else {
        client
            .create_interactive_sandbox(&req, &options)
            .map_err(CliExit::from_sdk)?
    };
    let ephemeral = shell::Ephemeral::new(exit_client, id);
    if let Some(signal) = signals.exit_signal() {
        ephemeral.terminate();
        return Ok(128 + signal);
    }
    if direct_ticket && let Err(err) = negotiate_direct_ticket(&client, id, &options) {
        ephemeral.terminate();
        return Err(err);
    }
    shell::interact(
        &client,
        id,
        &options,
        raw,
        signals,
        Some(ephemeral),
        attached,
    )
    .map_err(CliExit::from_console)
}

#[cfg(unix)]
fn cmd_attach(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut options = AttachOptions {
        heartbeat_timeout: Some(DEFAULT_HEARTBEAT_TIMEOUT),
        ..AttachOptions::default()
    };
    let mut no_tty = false;
    let mut direct_ticket = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("attach");
                return Ok(EXIT_OK);
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                options.offset = parse_u64(&raw, "--offset")?;
            }
            "--kill-on-close" => options.kill_on_close = true,
            "--no-tty" => no_tty = true,
            "--direct-ticket" => direct_ticket = true,
            "--heartbeat-timeout" => {
                let raw = next_value(args, &mut i, "--heartbeat-timeout")?;
                options.heartbeat_timeout = parse_timeout_secs(&raw, "--heartbeat-timeout")?;
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `attach`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor attach <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    if direct_ticket {
        negotiate_direct_ticket(&client, id, &options)?;
    }
    let signals = shell::Signals::install().map_err(|e| CliExit::err(e.to_string()))?;
    let raw = !no_tty && shell::stdin_is_tty();
    shell::interact(&client, id, &options, raw, signals, None, None).map_err(CliExit::from_console)
}

fn parse_attach_ticket_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<(JobId, AttachTicketRequest)>, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut kind = AttachKind::Pty;
    let mut offset = 0u64;
    let mut kill_on_close = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("attach-ticket");
                return Ok(None);
            }
            "--kind" => {
                let raw = next_value(args, &mut i, "--kind")?;
                kind = AttachKind::parse(&raw).map_err(|e| CliExit::usage(e.to_string()))?;
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                offset = parse_u64(&raw, "--offset")?;
            }
            "--kill-on-close" => kill_on_close = true,
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `attach-ticket`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str =
        id_arg.ok_or_else(|| CliExit::usage("usage: rvisor sandbox attach-ticket <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    Ok(Some((
        id,
        AttachTicketRequest {
            kind,
            offset,
            kill_on_close,
        },
    )))
}

fn format_attach_ticket_json(id: JobId, resp: &AttachTicketResponse) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("job_id".into(), JsonValue::from(id.to_string()));
    obj.insert(
        constraint_fields::ATTACH_TICKET.into(),
        JsonValue::from(resp.ticket.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_TARGET_ADDR.into(),
        JsonValue::from(resp.target_addr.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_TARGET_KIND.into(),
        JsonValue::from(resp.target_kind.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_SESSION_ID.into(),
        JsonValue::from(resp.session_id.as_str()),
    );
    obj.insert(
        constraint_fields::ATTACH_EXPIRES_AT_UNIX_MS.into(),
        JsonValue::from(resp.expires_at_unix_ms),
    );
    obj.insert(
        constraint_fields::ATTACH_FALLBACK_ATTACH_URL.into(),
        JsonValue::from(resp.fallback_attach_url.as_str()),
    );
    JsonValue::Object(obj)
}

fn format_attach_ticket_human(id: JobId, resp: &AttachTicketResponse) -> String {
    format!(
        "job_id: {}\ntarget_addr: {}\ntarget_kind: {}\nsession_id: {}\nexpires_at_unix_ms: {}\nfallback_attach_url: {}\nticket: {}",
        id,
        resp.target_addr,
        resp.target_kind,
        resp.session_id,
        resp.expires_at_unix_ms,
        resp.fallback_attach_url,
        resp.ticket,
    )
}

fn cmd_attach_ticket(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((id, req)) = parse_attach_ticket_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = client
        .issue_attach_ticket(id, &req)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", format_attach_ticket_json(id, &resp).to_json_string());
    } else {
        println!("{}", format_attach_ticket_human(id, &resp));
    }
    Ok(EXIT_OK)
}

fn parse_tunnel_port_arg(raw: &str) -> Result<u16, CliExit> {
    let port = raw.parse::<u16>().map_err(|_| {
        CliExit::usage(format!(
            "invalid port `{raw}`: expected an integer in 1..=65535"
        ))
    })?;
    if port == 0 {
        return Err(CliExit::usage(
            "invalid port `0`: expected an integer in 1..=65535",
        ));
    }
    Ok(port)
}

fn format_tunnel_human(info: &TunnelInfo) -> String {
    let mut out = format!(
        "tunnel_id: {}\nport: {}\nauth: {}\ngeneration: {}\nhostname: {}\nurl: {}",
        info.tunnel_id, info.port, info.auth, info.generation, info.hostname, info.url
    );
    if let Some(ref tok) = info.token {
        out.push_str("\ntoken: ");
        out.push_str(tok.expose());
    }
    out
}

fn cmd_tunnel(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut public = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnel");
                return Ok(EXIT_OK);
            }
            "--public" => public = true,
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox tunnel <shard:sequence> <port> [--public]")
    })?;
    let port_str = port_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox tunnel <shard:sequence> <port> [--public]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;
    let auth = if public {
        TunnelAuth::Public
    } else {
        TunnelAuth::Token
    };

    let client = global.build_client()?;
    let info = client
        .create_tunnel(id, port, auth)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", info.to_json_value().to_json_string());
    } else {
        println!("{}", format_tunnel_human(&info));
    }
    Ok(EXIT_OK)
}

fn cmd_tunnels(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut show_tokens = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnels");
                return Ok(EXIT_OK);
            }
            "--show-tokens" => show_tokens = true,
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnels`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox tunnels <shard:sequence> [--show-tokens]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let listing = client.list_tunnels(id).map_err(CliExit::from_sdk)?;
    if global.json {
        let json = if show_tokens {
            listing.to_json_value()
        } else {
            listing.to_json_value_redacted()
        };
        println!("{}", json.to_json_string());
    } else if listing.tunnels.is_empty() {
        println!("(no tunnels)");
    } else if show_tokens {
        println!(
            "{:<6} {:<32} {:<8} {:<4} {:<40} TOKEN",
            "PORT", "TUNNEL_ID", "AUTH", "GEN", "URL"
        );
        for t in &listing.tunnels {
            let tok = t.token.as_ref().map_or("-", |tok| tok.expose());
            println!(
                "{:<6} {:<32} {:<8} {:<4} {:<40} {}",
                t.port, t.tunnel_id, t.auth, t.generation, t.url, tok
            );
        }
    } else {
        println!(
            "{:<6} {:<32} {:<8} {:<4} URL",
            "PORT", "TUNNEL_ID", "AUTH", "GEN"
        );
        for t in &listing.tunnels {
            println!(
                "{:<6} {:<32} {:<8} {:<4} {}",
                t.port, t.tunnel_id, t.auth, t.generation, t.url
            );
        }
    }
    Ok(EXIT_OK)
}

fn cmd_untunnel(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("untunnel");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `untunnel`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `untunnel`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox untunnel <shard:sequence> <port>"))?;
    let port_str = port_arg
        .ok_or_else(|| CliExit::usage("usage: rvisor sandbox untunnel <shard:sequence> <port>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;

    let client = global.build_client()?;
    let resp = client
        .delete_tunnel(id, port, None)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!("removed: {}", resp.removed);
    }
    Ok(EXIT_OK)
}

fn cmd_tunnel_rotate(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut port_arg: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("tunnel-rotate");
                return Ok(EXIT_OK);
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else if port_arg.is_none() {
                    port_arg = Some(arg.to_owned());
                } else {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel-rotate`: `{arg}`"
                    )));
                }
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `tunnel-rotate`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox tunnel-rotate <shard:sequence> <port>")
    })?;
    let port_str = port_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor sandbox tunnel-rotate <shard:sequence> <port>")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let port = parse_tunnel_port_arg(&port_str)?;

    let client = global.build_client()?;
    let current = client.get_tunnel(id, port).map_err(CliExit::from_sdk)?;
    let rotated = client
        .rotate_tunnel(id, port, &current.tunnel_id, current.generation)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", rotated.to_json_value().to_json_string());
    } else {
        println!("{}", format_tunnel_human(&rotated));
    }
    Ok(EXIT_OK)
}

fn cmd_output(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut offset = 0u64;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("output");
                return Ok(EXIT_OK);
            }
            "--offset" => {
                let raw = next_value(args, &mut i, "--offset")?;
                offset = parse_u64(&raw, "--offset")?;
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `output`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| CliExit::usage("usage: rvisor output <job_id>"))?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let out = retry_unavailable(|| client.sandbox_output(id, offset), || false)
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
    Ok(EXIT_OK)
}

fn cmd_exec(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
                req.cmd.extend(args[i + 1..].iter().cloned());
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
            "--timeout-ms" => {
                let raw = next_value(args, &mut i, "--timeout-ms")?;
                req.timeout_ms = Some(parse_u64(&raw, "--timeout-ms")?);
            }
            "--snapshot" => {
                req.snapshot = true;
            }
            arg if !arg.starts_with('-') => {
                if id_arg.is_none() {
                    id_arg = Some(arg.to_owned());
                } else {
                    // First command token starts the guest argv verbatim.
                    req.cmd.extend(args[i..].iter().cloned());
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
    if req.cmd.is_empty() {
        return Err(CliExit::usage("exec requires a command to run"));
    }

    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client.exec_sandbox(id, &req).map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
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

fn cmd_snapshot(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    if matches!(args.first().map(String::as_str), Some("delete" | "rm")) {
        return cmd_snapshot_delete(global, &args[1..]);
    }
    let mut id_arg: Option<String> = None;
    let mut mode = SnapshotMode::Stop;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("snapshot");
                return Ok(EXIT_OK);
            }
            "--mode" => {
                let raw = next_value(args, &mut i, "--mode")?;
                mode = SnapshotMode::parse(&raw).map_err(CliExit::from_sdk)?;
            }
            arg if !arg.starts_with('-') && id_arg.is_none() => {
                id_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `snapshot`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let id_str = id_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor snapshot <job_id> [--mode stop|fork|template|pass]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client
        .snapshot_sandbox(id, &SnapshotRequest::new(mode))
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        if let Some(job_id) = resp.job_id {
            println!("job_id: {}", job_id);
        }
        if let Some(mode) = resp.mode {
            println!("mode: {}", mode.as_str());
        }
        println!("snapshot_id: {}", resp.snapshot_id);
        println!("manifest_digest: {}", resp.manifest_digest);
        if let Some(parts) = resp.captured_parts {
            println!("captured_parts: {parts}");
        }
    }
    Ok(EXIT_OK)
}

fn parse_snapshot_delete_args(
    global: &mut GlobalOpts,
    args: &[String],
) -> Result<Option<(String, Option<u64>)>, CliExit> {
    let mut digest_arg: Option<String> = None;
    let mut tenant_id: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("snapshot-delete");
                return Ok(None);
            }
            "--tenant-id" => {
                let raw = next_value(args, &mut i, "--tenant-id")?;
                tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
            }
            arg if !arg.starts_with('-') && digest_arg.is_none() => {
                digest_arg = Some(arg.to_owned());
            }
            _ => {
                if !try_consume_global(args, &mut i, global)? {
                    return Err(CliExit::usage(format!(
                        "unexpected argument for `snapshot delete`: `{}`",
                        args[i]
                    )));
                }
            }
        }
        i += 1;
    }

    let digest_raw = digest_arg.ok_or_else(|| {
        CliExit::usage("usage: rvisor snapshot delete <64-HEX> [--tenant-id N] [--json]")
    })?;
    let digest_bytes = parse_digest(&digest_raw).map_err(CliExit::from_sdk)?;
    let mut digest_hex = String::with_capacity(64);
    for b in digest_bytes {
        use std::fmt::Write as _;
        let _ = write!(digest_hex, "{b:02x}");
    }
    Ok(Some((digest_hex, tenant_id)))
}

fn cmd_snapshot_delete(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some((digest_hex, tenant_id)) = parse_snapshot_delete_args(global, args)? else {
        return Ok(EXIT_OK);
    };
    let client = global.build_client()?;
    let resp = match tenant_id {
        Some(tid) => client.delete_snapshot_for_tenant(&digest_hex, tid),
        None => client.delete_snapshot(&digest_hex),
    }
    .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!("deleted: {}", resp.deleted);
        println!("manifest_digest: {}", resp.manifest_digest);
    }
    Ok(EXIT_OK)
}

fn cmd_clone(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut manifest_digest = None;
    let mut req = CreateSandboxRequest::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("clone");
                return Ok(EXIT_OK);
            }
            "--manifest-digest" => {
                let raw = next_value(args, &mut i, "--manifest-digest")?;
                manifest_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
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
            "--cpu-millis" => {
                let raw = next_value(args, &mut i, "--cpu-millis")?;
                req.cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
            }
            "--memory-mib" => {
                let raw = next_value(args, &mut i, "--memory-mib")?;
                req.memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
            }
            "--name" => {
                req.name = Some(next_value(args, &mut i, "--name")?);
            }
            "--wait" | "--wait-ready" => req.wait_ready = Some(true),
            "--no-wait" => req.wait_ready = Some(false),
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

    let digest = manifest_digest.ok_or_else(|| {
        CliExit::usage("usage: rvisor clone --manifest-digest <64-HEX> [OPTIONS]")
    })?;
    req.mode = rvisor_sdk::CreateMode::Clone;
    req.manifest_digest = Some(digest);

    let client = global.build_client()?;
    let info = client.create_sandbox(&req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

fn cmd_resume(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_arg: Option<String> = None;
    let mut req = CreateSandboxRequest::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_subcommand_help("resume");
                return Ok(EXIT_OK);
            }
            "--manifest-digest" => {
                let raw = next_value(args, &mut i, "--manifest-digest")?;
                req.manifest_digest = Some(parse_digest(&raw).map_err(CliExit::from_sdk)?);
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
            "--cpu-millis" => {
                let raw = next_value(args, &mut i, "--cpu-millis")?;
                req.cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
            }
            "--memory-mib" => {
                let raw = next_value(args, &mut i, "--memory-mib")?;
                req.memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
            }
            "--name" => {
                req.name = Some(next_value(args, &mut i, "--name")?);
            }
            "--wait" | "--wait-ready" => req.wait_ready = Some(true),
            "--no-wait" => req.wait_ready = Some(false),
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
        CliExit::usage("usage: rvisor resume <job_id> [--manifest-digest <64-HEX>] [OPTIONS]")
    })?;
    let id = parse_job_id(&id_str).map_err(CliExit::from_sdk)?;
    req.mode = rvisor_sdk::CreateMode::Resume;
    req.job_id = Some(id);

    let client = global.build_client()?;
    let info = client.create_sandbox(&req).map_err(CliExit::from_sdk)?;
    print_sandbox(&info, global.json);
    Ok(EXIT_OK)
}

fn cmd_fork(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
            "--wait" | "--wait-ready" => req.wait_ready = Some(true),
            "--no-wait" => req.wait_ready = Some(false),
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
    let workers = client.list_workers().map_err(CliExit::from_sdk)?;
    if global.json {
        let mut obj = JsonObject::new();
        obj.insert(
            "workers".into(),
            JsonValue::Array(workers.iter().map(WorkerInfo::to_json_value).collect()),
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

fn cmd_frontend(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("frontend");
        return Ok(EXIT_USAGE);
    };
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("frontend");
            Ok(EXIT_OK)
        }
        "sandboxes" | "ls" => cmd_frontend_sandboxes(global, &args[1..]),
        "sandbox" | "get" => cmd_frontend_sandbox(global, &args[1..]),
        "workers" => cmd_frontend_workers(global, &args[1..]),
        "quotas" => cmd_frontend_quotas(global, &args[1..]),
        other => Err(CliExit::usage(format!(
            "unknown `frontend` subcommand `{other}` (expected `sandboxes`, `sandbox`, `workers`, or `quotas`)"
        ))),
    }
}

fn cmd_frontend_sandboxes(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("frontend");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `frontend sandboxes`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let resp = client.frontend_sandboxes().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        if resp.summary.region_blackout > 0 || resp.summary.missing > 0 {
            println!(
                "surface={} total={} running={} pending={} placed={} exited={} region_blackout={} missing={} shards={}",
                resp.surface,
                resp.summary.total,
                resp.summary.running,
                resp.summary.pending,
                resp.summary.placed,
                resp.summary.exited,
                resp.summary.region_blackout,
                resp.summary.missing,
                resp.summary.shard_count
            );
        } else {
            println!(
                "surface={} total={} running={} pending={} placed={} exited={} shards={}",
                resp.surface,
                resp.summary.total,
                resp.summary.running,
                resp.summary.pending,
                resp.summary.placed,
                resp.summary.exited,
                resp.summary.shard_count
            );
        }
        if resp.sandboxes.is_empty() {
            println!("(no sandboxes)");
        } else {
            println!(
                "{:<20} {:<16} {:<10} {:<20} {:<10}",
                "JOB_ID", "STATE", "TENANT", "WORKER", "TIER"
            );
            for item in &resp.sandboxes {
                let tenant = item
                    .tenant_id
                    .map_or_else(|| "-".to_owned(), |t| t.to_string());
                let worker = item
                    .info
                    .worker_id
                    .map_or_else(|| "-".to_owned(), |w| format_worker_id(w).to_string());
                let tier = item.info.tier.map_or("-", job_tier_str);
                println!(
                    "{:<20} {:<16} {:<10} {:<20} {:<10}",
                    item.info.id_string(),
                    item.info.state,
                    tenant,
                    worker,
                    tier
                );
            }
        }
    }
    Ok(EXIT_OK)
}

fn cmd_frontend_sandbox(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut id_str: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("frontend");
            return Ok(EXIT_OK);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        if id_str.is_none() && !args[i].starts_with('-') {
            id_str = Some(args[i].clone());
        } else {
            return Err(CliExit::usage(format!(
                "unexpected argument for `frontend sandbox`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let raw_id = id_str.ok_or_else(|| CliExit::usage("`frontend sandbox` requires <job_id>"))?;
    let id = parse_job_id(&raw_id).map_err(CliExit::from_sdk)?;
    let client = global.build_client()?;
    let resp = client.frontend_sandbox(id).map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!("surface: {}", resp.surface);
        print_sandbox(&resp.sandbox.info, false);
        if let Some(tid) = resp.sandbox.tenant_id {
            println!("tenant_id: {tid}");
        }
        if let Some(cpu) = resp.sandbox.cpu_millis {
            println!("cpu_millis: {cpu}");
        }
        if let Some(mem) = resp.sandbox.memory_mib {
            println!("memory_mib: {mem}");
        }
    }
    Ok(EXIT_OK)
}

fn cmd_frontend_workers(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help("frontend");
            return Ok(EXIT_OK);
        }
        if !try_consume_global(args, &mut i, global)? {
            return Err(CliExit::usage(format!(
                "unexpected argument for `frontend workers`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }

    let client = global.build_client()?;
    let resp = client.frontend_workers().map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
    } else {
        println!(
            "surface={} total={} ready={} draining={} reclaimable={}",
            resp.surface,
            resp.summary.total,
            resp.summary.ready,
            resp.summary.draining,
            resp.summary.reclaimable
        );
        if resp.workers.is_empty() {
            println!("(no workers)");
        } else {
            println!(
                "{:<20} {:<10} {:<24} {:<10} {:<12} {:<12} {:<12} {:<8}",
                "WORKER_ID", "STATE", "ENDPOINT", "ARCH", "REGION", "AZ", "RECLAIMABLE", "ACTIVE"
            );
            for w in &resp.workers {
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
        .frontend_quotas(tenant_id)
        .map_err(CliExit::from_sdk)?;
    if global.json {
        println!("{}", resp.to_json_value().to_json_string());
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
                println!("{}", resp.to_json_value().to_json_string());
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
                println!("{}", binding.to_json_value().to_json_string());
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
                println!("{}", binding.to_json_value().to_json_string());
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
                println!("{}", resp.to_json_value().to_json_string());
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
            let tenants = client.list_tenants().map_err(CliExit::from_sdk)?;
            if global.json {
                let mut obj = JsonObject::new();
                obj.insert(
                    "tenants".into(),
                    JsonValue::Array(tenants.iter().map(|t| t.to_json_value()).collect()),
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
            let rec = client.create_tenant(&req).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
            let rec = client.get_tenant(tid).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
            let keys = client.list_tenant_keys(tid).map_err(CliExit::from_sdk)?;
            if global.json {
                let mut obj = JsonObject::new();
                obj.insert("tenant_id".into(), JsonValue::from(tid));
                obj.insert(
                    "keys".into(),
                    JsonValue::Array(keys.iter().map(|k| k.to_json_value()).collect()),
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
                .issue_tenant_key(tid, label.as_deref(), custom_key.as_deref())
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", issued.to_json_value().to_json_string());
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
            let q = client.get_tenant_quotas(tid).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", q.to_json_value().to_json_string());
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

fn parse_single_u64_arg(
    global: &mut GlobalOpts,
    args: &[String],
    help_topic: &str,
    label: &str,
) -> Result<Option<u64>, CliExit> {
    let mut val: Option<u64> = None;
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help(help_topic);
            return Ok(None);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        if val.is_none() && !args[i].starts_with('-') {
            val = Some(parse_u64(&args[i], "<tenant_id>")?);
        } else {
            return Err(CliExit::usage(format!(
                "unexpected argument for `{label}`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }
    val.map(Some)
        .ok_or_else(|| CliExit::usage(format!("`{label}` requires <TENANT_ID>")))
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
                .upsert_ingress_route(&req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .delete_ingress_route(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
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
            let resp = client.lookup_ingress(&host).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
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
                .register_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .get_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .verify_ingress_domain(&host, &tok)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .revoke_ingress_domain(&host)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .set_acme_http01(&positionals[0], &positionals[1], &positionals[2])
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
                .lookup_acme_http01(&positionals[0], &positionals[1])
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", rec.to_json_value().to_json_string());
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
            let meta = client.store_ingress_cert(&req).map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", meta.to_json_value().to_json_string());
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
                .list_ingress_certs(tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", list.to_json_value().to_json_string());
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
                .get_ingress_cert(cert_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", meta.to_json_value().to_json_string());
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

fn parse_single_str_arg(
    global: &mut GlobalOpts,
    args: &[String],
    help_topic: &str,
    label: &str,
) -> Result<Option<String>, CliExit> {
    let mut val: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "-h" | "--help") {
            print_subcommand_help(help_topic);
            return Ok(None);
        }
        if try_consume_global(args, &mut i, global)? {
            i += 1;
            continue;
        }
        if val.is_none() && !args[i].starts_with('-') {
            val = Some(args[i].clone());
        } else {
            return Err(CliExit::usage(format!(
                "unexpected argument for `{label}`: `{}`",
                args[i]
            )));
        }
        i += 1;
    }
    val.map(Some)
        .ok_or_else(|| CliExit::usage(format!("`{label}` requires <HOSTNAME>")))
}

fn cmd_token(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
        "issue" => {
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
                    .issue_service_token(sid, label.as_deref(), tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .issue_workspace_service_token(label.as_deref(), tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", issued.to_json_value().to_json_string());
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
                    .list_service_tokens(sid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .list_workspace_service_tokens(tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", list.to_json_value().to_json_string());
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
        "revoke" => {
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
                    .revoke_service_token(sid, &tid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
                None => client
                    .revoke_workspace_service_token(&tid, tenant_id)
                    .map_err(CliExit::from_sdk)?,
            };
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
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

fn cmd_function(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
            let mut queue_object_id: Option<u64> = None;
            let mut image: Option<String> = None;
            let mut spec_digest: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut shape_class: Option<u32> = None;
            let mut cpu_millis: Option<u32> = None;
            let mut memory_mib: Option<u32> = None;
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
                    "--queue-object-id" => {
                        let raw = next_value(rest, &mut i, "--queue-object-id")?;
                        queue_object_id = Some(parse_u64(&raw, "--queue-object-id")?);
                    }
                    "--image" => image = Some(next_value(rest, &mut i, "--image")?),
                    "--spec-digest" => {
                        spec_digest = Some(next_value(rest, &mut i, "--spec-digest")?);
                    }
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--shape-class" => {
                        let raw = next_value(rest, &mut i, "--shape-class")?;
                        shape_class = Some(parse_u32(&raw, "--shape-class")?);
                    }
                    "--cpu-millis" => {
                        let raw = next_value(rest, &mut i, "--cpu-millis")?;
                        cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
                    }
                    "--memory-mib" => {
                        let raw = next_value(rest, &mut i, "--memory-mib")?;
                        memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        runtime = Some(
                            rvisor_sdk::functions::parse_job_runtime(&raw)
                                .map_err(CliExit::from_sdk)?,
                        );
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
                    "--scaleup-window-ms" => {
                        let raw = next_value(rest, &mut i, "--scaleup-window-ms")?;
                        scaleup_window_ms = Some(parse_u64(&raw, "--scaleup-window-ms")?);
                    }
                    "--scaledown-window-ms" => {
                        let raw = next_value(rest, &mut i, "--scaledown-window-ms")?;
                        scaledown_window_ms = Some(parse_u64(&raw, "--scaledown-window-ms")?);
                    }
                    "--stale-after-ms" => {
                        let raw = next_value(rest, &mut i, "--stale-after-ms")?;
                        stale_after_ms = Some(parse_u64(&raw, "--stale-after-ms")?);
                    }
                    "--queue-age-target-ms" => {
                        let raw = next_value(rest, &mut i, "--queue-age-target-ms")?;
                        queue_age_target_ms = Some(parse_u64(&raw, "--queue-age-target-ms")?);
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
            let qid = queue_object_id.ok_or_else(|| {
                CliExit::usage("`function create` requires --queue-object-id <ID>")
            })?;
            let mut req = CreateFunctionPoolRequest::new(name, qid);
            req.image = image;
            req.spec_digest = spec_digest;
            req.tenant_id = tenant_id;
            req.shape_class = shape_class;
            req.cpu_millis = cpu_millis;
            req.memory_mib = memory_mib;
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
            let client = global.build_client()?;
            let list = if internal {
                client
                    .list_internal_functions()
                    .map_err(CliExit::from_sdk)?
            } else {
                client
                    .list_functions(tenant_id)
                    .map_err(CliExit::from_sdk)?
            };
            if global.json {
                println!("{}", list.to_json_value().to_json_string());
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
                    "--queue-object-id" => {
                        let raw = next_value(rest, &mut i, "--queue-object-id")?;
                        req.queue_object_id = Some(parse_u64(&raw, "--queue-object-id")?);
                    }
                    "--shape-class" => {
                        let raw = next_value(rest, &mut i, "--shape-class")?;
                        req.shape_class = Some(parse_u32(&raw, "--shape-class")?);
                    }
                    "--cpu-millis" => {
                        let raw = next_value(rest, &mut i, "--cpu-millis")?;
                        req.cpu_millis = Some(parse_u32(&raw, "--cpu-millis")?);
                    }
                    "--memory-mib" => {
                        let raw = next_value(rest, &mut i, "--memory-mib")?;
                        req.memory_mib = Some(parse_u32(&raw, "--memory-mib")?);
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
                    "--scaleup-window-ms" => {
                        let raw = next_value(rest, &mut i, "--scaleup-window-ms")?;
                        req.scaleup_window_ms = Some(parse_u64(&raw, "--scaleup-window-ms")?);
                    }
                    "--scaledown-window-ms" => {
                        let raw = next_value(rest, &mut i, "--scaledown-window-ms")?;
                        req.scaledown_window_ms = Some(parse_u64(&raw, "--scaledown-window-ms")?);
                    }
                    "--stale-after-ms" => {
                        let raw = next_value(rest, &mut i, "--stale-after-ms")?;
                        req.stale_after_ms = Some(parse_u64(&raw, "--stale-after-ms")?);
                    }
                    "--queue-age-target-ms" => {
                        let raw = next_value(rest, &mut i, "--queue-age-target-ms")?;
                        req.queue_age_target_ms =
                            Some(Some(parse_u64(&raw, "--queue-age-target-ms")?));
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
                println!("{}", resp.to_json_value().to_json_string());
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
                println!("{}", resp.to_json_value().to_json_string());
            } else {
                println!("deleted function {}", resp.name);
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
        println!("{}", pool.to_json_value().to_json_string());
        return;
    }
    println!("name: {}", pool.name);
    println!("tenant_id: {}", pool.tenant_id);
    println!("revision: {}", pool.revision);
    if let Some(next_rev) = pool.next_revision {
        println!("next_revision: {next_rev}");
    }
    if let Some(current) = pool.current {
        println!("current: {current}");
    }
    if let Some(ref image) = pool.image {
        println!("image: {image}");
    }
    if let Some(ref digest) = pool.spec_digest {
        println!("spec_digest: {digest}");
    }
    println!("queue_object_id: {}", pool.queue_object_id);
    println!("shape_class: {}", pool.shape_class);
    println!("cpu_millis: {}", pool.cpu_millis);
    println!("memory_mib: {}", pool.memory_mib);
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
    println!("created_at_unix_ms: {}", pool.created_at_unix_ms);
    println!("updated_at_unix_ms: {}", pool.updated_at_unix_ms);
    if let Some(ref revs) = pool.revisions
        && !revs.is_empty()
    {
        println!("revisions:");
        for r in revs {
            let target = r
                .image
                .as_deref()
                .or(r.spec_digest.as_deref())
                .unwrap_or("-");
            println!(
                "  rev={} current={} queue={} target={}",
                r.revision, r.current, r.queue_object_id, target
            );
        }
    }
}

fn print_function_status(status: &FunctionStatus, json: bool) {
    if json {
        println!("{}", status.to_json_value().to_json_string());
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

fn cmd_cron(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
            let client = global.build_client()?;
            let list = if internal {
                client
                    .list_internal_cron_triggers(tenant_id)
                    .map_err(CliExit::from_sdk)?
            } else {
                client
                    .list_cron_triggers(tenant_id)
                    .map_err(CliExit::from_sdk)?
            };
            if global.json {
                println!("{}", list.to_json_value().to_json_string());
            } else if list.triggers.is_empty() {
                println!("(no cron triggers)");
            } else {
                println!(
                    "{:<24} {:<8} {:<16} {:<8} {:<24}",
                    "NAME", "TENANT", "EXPR", "ENABLED", "TARGET"
                );
                for t in &list.triggers {
                    let target = t
                        .target_function
                        .as_deref()
                        .or(t.target_image.as_deref())
                        .or(t.spec_digest.as_deref())
                        .unwrap_or("-");
                    println!(
                        "{:<24} {:<8} {:<16} {:<8} {:<24}",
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
            let name = name.ok_or_else(|| CliExit::usage("`cron get` requires <NAME>"))?;
            let client = global.build_client()?;
            let trig = client
                .get_cron_trigger(&name, tenant_id)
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
            let name = name.ok_or_else(|| CliExit::usage("`cron update` requires <NAME>"))?;
            let client = global.build_client()?;
            let trig = client
                .update_cron_trigger(&name, &req, tenant_id)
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
            let name = name.ok_or_else(|| CliExit::usage("`cron rm` requires <NAME>"))?;
            let client = global.build_client()?;
            let resp = client
                .delete_cron_trigger(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
            } else {
                println!("deleted cron trigger {}", resp.name);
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
        println!("{}", trig.to_json_value().to_json_string());
        return;
    }
    println!("schedule_id: {}", trig.schedule_id);
    println!("name: {}", trig.name);
    println!("tenant_id: {}", trig.tenant_id);
    println!("expr: {}", trig.expr);
    if let Some(ref f) = trig.target_function {
        println!("target_function: {f}");
    }
    if let Some(ref img) = trig.target_image {
        println!("target_image: {img}");
    }
    if let Some(ref d) = trig.spec_digest {
        println!("spec_digest: {d}");
    }
    println!("at_least_once: {}", trig.at_least_once);
    println!("cancel_existing_run: {}", trig.cancel_existing_run);
    println!("enabled: {}", trig.enabled);
    if let Some(ts) = trig.next_firing_unix_sec {
        println!("next_firing_unix_sec: {ts}");
    }
    if let Some(ts) = trig.last_fired_unix_sec {
        println!("last_fired_unix_sec: {ts}");
    }
    println!("created_at_unix_ms: {}", trig.created_at_unix_ms);
    println!("updated_at_unix_ms: {}", trig.updated_at_unix_ms);
}

fn cmd_workflow(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_subcommand_help("workflow");
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" | "help" => {
            print_subcommand_help("workflow");
            Ok(EXIT_OK)
        }
        "create" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut description: Option<String> = None;
            let mut entry_function: Option<String> = None;
            let mut steps: Vec<String> = Vec::new();
            let mut max_retries: Option<u32> = None;
            let mut timeout_ms: Option<u64> = None;
            let mut enabled: Option<bool> = None;
            let mut tier = None;
            let mut runtime = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    "--description" => {
                        description = Some(next_value(rest, &mut i, "--description")?);
                    }
                    "--entry-function" => {
                        entry_function = Some(next_value(rest, &mut i, "--entry-function")?);
                    }
                    "--step" => {
                        steps.push(next_value(rest, &mut i, "--step")?);
                    }
                    "--max-retries" => {
                        let raw = next_value(rest, &mut i, "--max-retries")?;
                        max_retries = Some(parse_u32(&raw, "--max-retries")?);
                    }
                    "--timeout-ms" => {
                        let raw = next_value(rest, &mut i, "--timeout-ms")?;
                        timeout_ms = Some(parse_u64(&raw, "--timeout-ms")?);
                    }
                    "--enabled" => {
                        if enabled == Some(false) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        enabled = Some(true);
                    }
                    "--disabled" => {
                        if enabled == Some(true) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        enabled = Some(false);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        runtime = Some(
                            rvisor_sdk::workflows::parse_job_runtime(&raw)
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow create`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow create` requires <NAME>"))?;
            let mut req = CreateWorkflowRequest::new(name);
            req.tenant_id = tenant_id;
            req.description = description;
            req.entry_function = entry_function;
            req.steps = steps;
            req.max_retries = max_retries;
            req.timeout_ms = timeout_ms;
            req.enabled = enabled;
            req.tier = tier;
            req.runtime = runtime;
            let client = global.build_client()?;
            let def = client.create_workflow(&req).map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "get" | "inspect" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                            "unexpected argument for `workflow get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow get` requires <NAME>"))?;
            let client = global.build_client()?;
            let def = client
                .get_workflow(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "ls" | "list" => {
            let mut tenant_id: Option<u64> = None;
            let mut internal = false;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    "--internal" => internal = true,
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow ls`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let client = global.build_client()?;
            let resp = if internal {
                client
                    .list_internal_workflows(tenant_id)
                    .map_err(CliExit::from_sdk)?
            } else {
                client
                    .list_workflows(tenant_id)
                    .map_err(CliExit::from_sdk)?
            };
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
            } else if resp.workflows.is_empty() {
                println!("(no workflows)");
            } else {
                println!(
                    "{:<24} {:<10} {:<10} {:<8} {:<8} {:<6}",
                    "NAME", "TENANT", "TIER", "RUNTIME", "ENABLED", "STEPS"
                );
                for wf in &resp.workflows {
                    println!(
                        "{:<24} {:<10} {:<10} {:<8} {:<8} {:<6}",
                        wf.name,
                        wf.tenant_id,
                        job_tier_str(wf.tier),
                        job_runtime_str(wf.runtime),
                        wf.enabled,
                        wf.steps.len()
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "update" | "patch" => {
            let mut name: Option<String> = None;
            let mut req = PatchWorkflowRequest::new();
            let mut set_desc = false;
            let mut clear_desc = false;
            let mut set_entry = false;
            let mut clear_entry = false;
            let mut steps: Vec<String> = Vec::new();
            let mut has_steps = false;
            let mut clear_steps = false;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        req.tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--description" => {
                        if clear_desc {
                            return Err(CliExit::usage(
                                "cannot pass both `--description` and `--clear-description`",
                            ));
                        }
                        set_desc = true;
                        req.description = Some(Some(next_value(rest, &mut i, "--description")?));
                    }
                    "--clear-description" => {
                        if set_desc {
                            return Err(CliExit::usage(
                                "cannot pass both `--description` and `--clear-description`",
                            ));
                        }
                        clear_desc = true;
                        req.description = Some(None);
                    }
                    "--entry-function" => {
                        if clear_entry {
                            return Err(CliExit::usage(
                                "cannot pass both `--entry-function` and `--clear-entry-function`",
                            ));
                        }
                        set_entry = true;
                        req.entry_function =
                            Some(Some(next_value(rest, &mut i, "--entry-function")?));
                    }
                    "--clear-entry-function" => {
                        if set_entry {
                            return Err(CliExit::usage(
                                "cannot pass both `--entry-function` and `--clear-entry-function`",
                            ));
                        }
                        clear_entry = true;
                        req.entry_function = Some(None);
                    }
                    "--step" => {
                        if clear_steps {
                            return Err(CliExit::usage(
                                "cannot pass both `--step` and `--clear-steps`",
                            ));
                        }
                        has_steps = true;
                        steps.push(next_value(rest, &mut i, "--step")?);
                    }
                    "--clear-steps" => {
                        if has_steps {
                            return Err(CliExit::usage(
                                "cannot pass both `--step` and `--clear-steps`",
                            ));
                        }
                        clear_steps = true;
                    }
                    "--max-retries" => {
                        let raw = next_value(rest, &mut i, "--max-retries")?;
                        req.max_retries = Some(parse_u32(&raw, "--max-retries")?);
                    }
                    "--timeout-ms" => {
                        let raw = next_value(rest, &mut i, "--timeout-ms")?;
                        req.timeout_ms = Some(parse_u64(&raw, "--timeout-ms")?);
                    }
                    "--enabled" => {
                        if req.enabled == Some(false) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        req.enabled = Some(true);
                    }
                    "--disabled" => {
                        if req.enabled == Some(true) {
                            return Err(CliExit::usage(
                                "cannot pass both `--enabled` and `--disabled`",
                            ));
                        }
                        req.enabled = Some(false);
                    }
                    "--tier" => {
                        let raw = next_value(rest, &mut i, "--tier")?;
                        req.tier = Some(parse_job_tier(&raw).map_err(CliExit::from_sdk)?);
                    }
                    "--runtime" => {
                        let raw = next_value(rest, &mut i, "--runtime")?;
                        req.runtime = Some(
                            rvisor_sdk::workflows::parse_job_runtime(&raw)
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow update`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            if has_steps {
                req.steps = Some(steps);
            } else if clear_steps {
                req.steps = Some(Vec::new());
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow update` requires <NAME>"))?;
            let client = global.build_client()?;
            let def = client
                .patch_workflow(&name, &req)
                .map_err(CliExit::from_sdk)?;
            print_workflow_def(&def, global.json);
            Ok(EXIT_OK)
        }
        "delete" | "rm" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                            "unexpected argument for `workflow delete`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow delete` requires <NAME>"))?;
            let client = global.build_client()?;
            let resp = client
                .delete_workflow(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
            } else {
                println!(
                    "deleted workflow {} (tenant={}, cancelled_runs={})",
                    resp.name, resp.tenant_id, resp.cancelled_runs
                );
            }
            Ok(EXIT_OK)
        }
        "run" | "start" => {
            let mut name: Option<String> = None;
            let mut req = StartWorkflowRunRequest::new();
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
                    return Ok(EXIT_OK);
                }
                if try_consume_global(rest, &mut i, global)? {
                    i += 1;
                    continue;
                }
                match rest[i].as_str() {
                    "--tenant-id" => {
                        let raw = next_value(rest, &mut i, "--tenant-id")?;
                        req.tenant_id = Some(parse_u64(&raw, "--tenant-id")?);
                    }
                    "--idempotency-key" => {
                        req.idempotency_key = Some(next_value(rest, &mut i, "--idempotency-key")?);
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow run` requires <NAME>"))?;
            let client = global.build_client()?;
            let run = client
                .start_workflow_run(&name, &req)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "runs" => {
            let mut name: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut status_filter: Option<WorkflowRunStatus> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    "--status" => {
                        let raw = next_value(rest, &mut i, "--status")?;
                        status_filter = Some(
                            raw.parse::<WorkflowRunStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow runs`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| CliExit::usage("`workflow runs` requires <NAME>"))?;
            let client = global.build_client()?;
            let mut resp = client
                .list_workflow_runs(&name, tenant_id)
                .map_err(CliExit::from_sdk)?;
            if let Some(st) = status_filter {
                resp.runs.retain(|r| r.status == st);
                resp.count = resp.runs.len() as u64;
            }
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
            } else if resp.runs.is_empty() {
                println!("(no workflow runs)");
            } else {
                println!(
                    "{:<24} {:<12} {:<6} {:<6}",
                    "RUN_ID", "STATUS", "GEN", "STEPS"
                );
                for run in &resp.runs {
                    println!(
                        "{:<24} {:<12} {:<6} {:<6}",
                        run.run_id,
                        run.status.as_str(),
                        run.workflow_generation,
                        run.steps.len()
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "run-get" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run-get`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name =
                name.ok_or_else(|| CliExit::usage("`workflow run-get` requires <NAME> <RUN_ID>"))?;
            let run_id = run_id
                .ok_or_else(|| CliExit::usage("`workflow run-get` requires <NAME> <RUN_ID>"))?;
            let client = global.build_client()?;
            let run = client
                .get_workflow_run(&name, &run_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "run-cancel" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow run-cancel`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name
                .ok_or_else(|| CliExit::usage("`workflow run-cancel` requires <NAME> <RUN_ID>"))?;
            let run_id = run_id
                .ok_or_else(|| CliExit::usage("`workflow run-cancel` requires <NAME> <RUN_ID>"))?;
            let client = global.build_client()?;
            let run = client
                .cancel_workflow_run(&name, &run_id, tenant_id)
                .map_err(CliExit::from_sdk)?;
            print_workflow_run(&run, global.json);
            Ok(EXIT_OK)
        }
        "step" => {
            let mut name: Option<String> = None;
            let mut run_id: Option<String> = None;
            let mut step_key: Option<String> = None;
            let mut tenant_id: Option<u64> = None;
            let mut status: Option<WorkflowStepStatus> = None;
            let mut output_digest: Option<String> = None;
            let mut error_msg: Option<String> = None;
            let mut attempt: Option<u32> = None;
            let mut complete_run: Option<WorkflowRunStatus> = None;
            let mut i = 0;
            while i < rest.len() {
                if matches!(rest[i].as_str(), "-h" | "--help") {
                    print_subcommand_help("workflow");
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
                    "--status" => {
                        let raw = next_value(rest, &mut i, "--status")?;
                        status = Some(
                            raw.parse::<WorkflowStepStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    "--output-digest" => {
                        output_digest = Some(next_value(rest, &mut i, "--output-digest")?);
                    }
                    "--error" => {
                        error_msg = Some(next_value(rest, &mut i, "--error")?);
                    }
                    "--attempt" => {
                        let raw = next_value(rest, &mut i, "--attempt")?;
                        attempt = Some(parse_u32(&raw, "--attempt")?);
                    }
                    "--complete-run" => {
                        let raw = next_value(rest, &mut i, "--complete-run")?;
                        complete_run = Some(
                            raw.parse::<WorkflowRunStatus>()
                                .map_err(CliExit::from_sdk)?,
                        );
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && run_id.is_none() => {
                        run_id = Some(arg.to_owned());
                    }
                    arg if !arg.starts_with('-') && step_key.is_none() => {
                        step_key = Some(arg.to_owned());
                    }
                    other => {
                        return Err(CliExit::usage(format!(
                            "unexpected argument for `workflow step`: `{other}`"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let run_id = run_id.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let step_key = step_key.ok_or_else(|| {
                CliExit::usage("`workflow step` requires <NAME> <RUN_ID> <STEP_KEY> --status <S>")
            })?;
            let status = status.ok_or_else(|| {
                CliExit::usage(
                    "`workflow step` requires --status <pending|running|succeeded|failed>",
                )
            })?;
            let mut req = RecordWorkflowStepRequest::new(status);
            req.tenant_id = tenant_id;
            req.output_digest = output_digest;
            req.error = error_msg;
            req.attempt = attempt;
            req.complete_run = complete_run;
            let client = global.build_client()?;
            let resp = client
                .record_workflow_step(&name, &run_id, &step_key, &req)
                .map_err(CliExit::from_sdk)?;
            if global.json {
                println!("{}", resp.to_json_value().to_json_string());
            } else if let Some(job_id) = resp.step.job_id {
                println!(
                    "step {} attempt={} status={} job_id={} run={} run_status={}",
                    resp.step.step_key,
                    resp.step.attempt,
                    resp.step.status.as_str(),
                    job_id,
                    resp.run_id,
                    resp.run_status.as_str()
                );
            } else {
                println!(
                    "step {} attempt={} status={} run={} run_status={}",
                    resp.step.step_key,
                    resp.step.attempt,
                    resp.step.status.as_str(),
                    resp.run_id,
                    resp.run_status.as_str()
                );
            }
            Ok(EXIT_OK)
        }
        other => Err(CliExit::usage(format!(
            "unknown `workflow` subcommand `{other}` (expected `create`, `get`, `ls`, `update`, `delete`, `run`, `runs`, `run-get`, `run-cancel`, or `step`)"
        ))),
    }
}

fn print_workflow_def(def: &WorkflowDefinition, json: bool) {
    if json {
        println!("{}", def.to_json_value().to_json_string());
    } else {
        println!(
            "workflow {} (tenant={}, gen={}, enabled={}, tier={}, runtime={}, retries={}, timeout_ms={})",
            def.name,
            def.tenant_id,
            def.generation,
            def.enabled,
            job_tier_str(def.tier),
            job_runtime_str(def.runtime),
            def.max_retries,
            def.timeout_ms
        );
        if let Some(ref desc) = def.description {
            println!("  description: {desc}");
        }
        if let Some(ref func) = def.entry_function {
            println!("  entry_function: {func}");
        }
        if !def.steps.is_empty() {
            println!("  steps: {}", def.steps.join(", "));
        }
    }
}

fn print_workflow_run(run: &WorkflowRun, json: bool) {
    if json {
        println!("{}", run.to_json_value().to_json_string());
    } else {
        println!(
            "run {} workflow={} status={} tenant={} gen={}",
            run.run_id,
            run.workflow_name,
            run.status.as_str(),
            run.tenant_id,
            run.workflow_generation
        );
        if let Some(ref idem) = run.idempotency_key {
            println!("  idempotency_key: {idem}");
        }
        if let Some(runner_job_id) = run.runner_job_id {
            println!(
                "  runner_job_id: {runner_job_id} (attempt={})",
                run.runner_attempt
            );
        }
        for step in &run.steps {
            if let Some(job_id) = step.job_id {
                println!(
                    "  step {}: attempt={} status={} job_id={job_id}",
                    step.step_key,
                    step.attempt,
                    step.status.as_str()
                );
            } else {
                println!(
                    "  step {}: attempt={} status={}",
                    step.step_key,
                    step.attempt,
                    step.status.as_str()
                );
            }
        }
    }
}

fn cmd_local(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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
        other => Err(CliExit::usage(format!(
            "unknown `local` subcommand `{other}` (expected `up` or `smoke`)"
        ))),
    }
}

fn parse_local_opts(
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
                opts.workers = parse_local_workers(&raw)?;
            }
            arg if arg.starts_with("--workers=") => {
                let raw = &arg["--workers=".len()..];
                opts.workers = parse_local_workers(raw)?;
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
            "--strict-g1" => {
                opts.strict_g1 = true;
            }
            "--api-key" => {
                opts.api_key = Some(next_value(args, &mut i, "--api-key")?);
            }
            "--startup-timeout-ms" => {
                let raw = next_value(args, &mut i, "--startup-timeout-ms")?;
                opts.startup_timeout =
                    Duration::from_millis(parse_u64(&raw, "--startup-timeout-ms")?);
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
    if explicit_net && (opts.mode == LocalMode::Sim || opts.worker == WorkerKind::Null) {
        return Err(CliExit::usage(
            "worker networking flags (`--net`, `--egress-uplink*`, `--net-tenant`, `--net-egress-block`) require `--worker real` and are not supported with `--worker null` or `--mode sim`",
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
struct DashboardCliOpts {
    config: DashboardConfig,
    addr_file: Option<PathBuf>,
    exit_on_stdin_eof: bool,
    quiet: bool,
}

fn parse_dashboard_args_with_env<F>(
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
            "--upstream-deadline-secs" => {
                let raw = next_value(args, &mut i, "--upstream-deadline-secs")?;
                let secs = raw
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0)
                    .ok_or_else(|| {
                        CliExit::usage(format!(
                            "invalid --upstream-deadline-secs `{raw}`: must be > 0"
                        ))
                    })?;
                let dur = Duration::try_from_secs_f64(secs).map_err(|_| {
                    CliExit::usage(format!("--upstream-deadline-secs `{raw}` is out of range"))
                })?;
                if dur.is_zero() {
                    return Err(CliExit::usage("--upstream-deadline-secs must be > 0"));
                }
                upstream_deadline = dur;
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

fn cmd_dashboard(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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

fn cmd_local_up(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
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

fn cmd_local_smoke(global: &mut GlobalOpts, args: &[String]) -> Result<i32, CliExit> {
    let Some(opts) = parse_local_opts(global, args, "local smoke")? else {
        return Ok(EXIT_OK);
    };

    let report = run_local_smoke(&opts).map_err(CliExit::err)?;
    if global.json {
        println!("{}", report.to_json_value().to_json_string());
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

fn print_sandbox(info: &SandboxInfo, json: bool) {
    if json {
        println!("{}", info.to_json_value().to_json_string());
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
    if let Some(ref snap) = info.last_snapshot {
        println!("last_snapshot: {snap}");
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

fn next_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, CliExit> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| CliExit::usage(format!("{flag} requires a value")))
}

fn parse_u32(raw: &str, flag: &str) -> Result<u32, CliExit> {
    raw.parse::<u32>()
        .map_err(|_| CliExit::usage(format!("invalid integer for {flag}: `{raw}`")))
}

fn parse_local_workers(raw: &str) -> Result<usize, CliExit> {
    let n = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| CliExit::usage(format!("invalid integer for --workers: `{raw}`")))?;
    if n == 0 || n > MAX_LOCAL_WORKERS {
        return Err(CliExit::usage(format!(
            "invalid --workers `{n}`: must be between 1 and {MAX_LOCAL_WORKERS}"
        )));
    }
    Ok(n)
}

/// Seconds, fractions allowed; `0` is `None` (off).
#[cfg(unix)]
fn parse_timeout_secs(raw: &str, flag: &str) -> Result<Option<Duration>, CliExit> {
    let secs: f64 = raw
        .trim()
        .parse()
        .ok()
        .filter(|s: &f64| s.is_finite() && *s >= 0.0)
        .ok_or_else(|| CliExit::usage(format!("{flag} takes seconds, got `{raw}`")))?;
    if secs == 0.0 {
        return Ok(None);
    }
    Duration::try_from_secs_f64(secs)
        .map(Some)
        .map_err(|_| CliExit::usage(format!("{flag} of `{raw}` seconds is out of range")))
}

fn parse_u64(raw: &str, flag: &str) -> Result<u64, CliExit> {
    raw.parse::<u64>()
        .map_err(|_| CliExit::usage(format!("invalid integer for {flag}: `{raw}`")))
}

fn print_root_help() {
    println!(
        "rvisor — CLI and local stack for rvisor sandboxes\n\n\
         USAGE:\n\
         \x20 rvisor [GLOBAL OPTIONS] <COMMAND> [OPTIONS]\n\n\
         GLOBAL OPTIONS:\n\
         \x20 --url <URL>                  API URL (env: RVISOR_API_URL, fallback RVISOR_GATEWAY_URL, RVISOR_PLATFORM_GATEWAY_URL);\n\
         \x20                              an rvrp:// or rvrps:// URL talks RVRP only\n\
         \x20                              (env RVISOR_RPC_URL routes create/ls/get/wait/terminate over RVRP;\n\
         \x20                              RVISOR_RPC_CA_CERT, RVISOR_RPC_SERVER_NAME for rvrps://)\n\
         \x20 --api-key <KEY>              Bearer API key (env: RVISOR_API_KEY, or RVISOR_API_KEY_FILE naming a file)\n\
         \x20 --json                       Emit machine-readable JSON output (fields known to this CLI)\n\
         \x20 --request-timeout-ms <MS>    HTTP request timeout in milliseconds\n\
         \x20 -h, --help                   Show help\n\
         \x20 -V, --version                Show version\n\n\
         COMMANDS:\n\
         \x20 health                       Check API health (GET /healthz)\n\
         \x20 version                      Show client and API binary versions (GET /v1/version)\n\
         \x20 create                       Create or resume a sandbox (POST /v1/sandboxes)\n\
         \x20 ls                           List sandboxes (GET /v1/sandboxes)\n\
         \x20 get <ID>                     Get sandbox details (GET /v1/sandboxes/<id>)\n\
         \x20 wait <ID>                    Wait for a sandbox to exit\n\
         \x20 terminate <ID>               Terminate a sandbox (POST /v1/sandboxes/<id>/terminate)\n\
         \x20 exec <ID> -- <CMD...>        Execute a command in a sandbox (M2+)\n\
         \x20 shell                        Start an ephemeral sandbox and attach this terminal to its console\n\
         \x20 attach <ID>                  Attach this terminal to a running sandbox's console\n\
         \x20 attach-ticket <ID>           Mint a direct interactive attach ticket (POST /v1/sandboxes/<id>/attach-ticket)\n\
         \x20 tunnel <ID> <PORT>           Expose a sandbox port at a public URL (PUT /v1/sandboxes/<id>/tunnels/<port>)\n\
         \x20 tunnels <ID>                 List active tunnels for a sandbox (GET /v1/sandboxes/<id>/tunnels)\n\
         \x20 untunnel <ID> <PORT>         Stop a sandbox port tunnel (DELETE /v1/sandboxes/<id>/tunnels/<port>)\n\
         \x20 tunnel-rotate <ID> <PORT>    Rotate a tunnel's token (POST /v1/sandboxes/<id>/tunnels/<port>/rotate)\n\
         \x20 output <ID>                  Print what a sandbox has written (GET /v1/sandboxes/<id>/output)\n\
         \x20 snapshot <ID> | delete <DIG> Snapshot a sandbox (stop|fork|template|pass) or delete a snapshot manifest\n\
         \x20 clone                        Clone a new sandbox from a snapshot manifest digest\n\
         \x20 resume <ID>                  Resume a stopped sandbox keeping its job ID\n\
         \x20 fork <ID>                    Fork a sandbox (M3+)\n\
         \x20 workers                      List workers (GET /v1/workers)\n\
         \x20 frontend <SUBCMD>            Read-only /v1/frontend/* JSON display views (sandboxes|sandbox|workers|quotas)\n\
         \x20 quotas                       Show tenant quota usage (GET /v1/frontend/quotas)\n\
         \x20 alias <SUBCMD>               Manage sandbox aliases (list|get|set|delete)\n\
         \x20 tenant <SUBCMD>              Manage tenants, API keys, and quotas (list|create|get|keys|issue-key|quotas)\n\
         \x20 ingress <SUBCMD>             Manage ingress routes and custom domains\n\
         \x20 token <SUBCMD>               Manage service and workspace bearer tokens (issue|list|revoke)\n\
         \x20 function <SUBCMD>            Manage function pools (create|ls|get|status|update|rollback|retire|rm|internal-ls)\n\
         \x20 cron <SUBCMD>                Manage cron triggers (create|ls|get|update|rm|internal-ls)\n\
         \x20 workflow <SUBCMD>            Manage workflow definitions, runs, and durable step checkpoints\n\
         \x20 machines <SUBCMD>            Inspect Machine Registry, probe host hardware, and run AMI hillclimb (ls|show|cpu-class|check-version|probe|hillclimb)\n\
         \x20 dashboard                    Serve the static dashboard UI and read-only /v1/* loopback proxy\n\
         \x20 local up | up                Start a one-command local stack (real or sim)\n\
         \x20 local smoke                  Start an ephemeral local stack and run an end-to-end smoke check\n\n\
         EXIT CODES:\n\
         \x20 0  Success\n\
         \x20 1  API, transport, or runtime error\n\
         \x20 2  CLI usage or invalid argument\n\
         \x20 3  Resource not found (HTTP 404)\n\
         \x20 4  Endpoint not implemented (HTTP 501)\n\
         \x20 `shell` and `attach` exit with the status of the sandbox's main process (128 + N after signal N),\n\
         \x20 or 255 when the console was lost or left with `~.`"
    );
}

fn print_subcommand_help(cmd: &str) {
    match cmd {
        "health" => println!("Usage: rvisor health [--url URL] [--api-key KEY] [--json]"),
        "version" => println!("Usage: rvisor version [--url URL] [--api-key KEY] [--json]"),
        "create" => println!(
            "Usage: rvisor create [OPTIONS]\n\n\
             Options:\n\
             \x20 --request-id <32-HEX>                   Explicit idempotency request ID\n\
             \x20 --mode <create|resume>                  Create new or resume existing sandbox (default: create)\n\
             \x20 --runtime <rvisor|bare|vivid>           Isolation runtime (default: rvisor; bare requires admin key; vivid runs a VM with no network in this slice)\n\
             \x20 --job-id <SHARD:SEQ>                    Target job ID when --mode resume (alias: --sandbox-id)\n\
             \x20 --image <REF>                           Image reference\n\
             \x20 --image-digest <64-HEX>                 Content digest of image\n\
             \x20 --spec-digest <64-HEX>                  Content digest of spec\n\
             \x20 --manifest-digest <64-HEX>              Content digest of manifest\n\
             \x20 --tier <on-demand|spot|batch>           Scheduling tier (default: on-demand)\n\
             \x20 --within-ms <MS>                        Batch start deadline window in ms (required for --tier batch)\n\
             \x20 --preemption-outcome <move|stop|terminate>\n\
             \x20 --cpu-millis <N>                        Legacy CPU allocation in millicores\n\
             \x20 --memory-mib <N>                        Legacy memory allocation in MiB\n\
             \x20 --shape-class <N>                       Shape class ID\n\
             \x20 --deadline-unix-ms <MS>                 Request deadline timestamp\n\
             \x20 --name <NAME>                           Optional sandbox name\n\
             \x20 --wait | --no-wait                      Wait for readiness (sends ?wait=false for --no-wait)\n\n\
             Scheduling Constraints (#794):\n\
             \x20 --arch <x86_64|aarch64>                 Target guest CPU architecture\n\
             \x20 --os <linux>                            Target guest OS (default: linux)\n\
             \x20 --cpu-caps <CAP1,CAP2>                  Required CPU capabilities (repeatable, comma-separated)\n\
             \x20 --cpu-score <F64>                       Minimum normalized CPU score (alias: --cpu-perf)\n\
             \x20 --cpu <CLASS>                           Required CPU microarchitecture class (alias: --cpu-class)\n\
             \x20 --gpu <KIND[:COUNT]>                    Required GPU kind and optional count (default: 1)\n\
             \x20 --region <REGION>                       Logical placement region (e.g. us-west)\n\
             \x20 --vcpus <F64>                           Requested vCPUs (min 0.125)\n\
             \x20 --vcpus-limit <F64>                     Burst vCPU ceiling (>= --vcpus)\n\
             \x20 --ram-mib <N>                           Requested RAM in MiB (min 256)\n\
             \x20 --ram-mib-limit <N>                     Burst RAM ceiling in MiB (>= --ram-mib)\n\
             \x20 --disk-mib <N> | --disk-gib <N>         Root disk size (min 10240 MiB / 10 GiB)\n\
             \x20 --sensitive                             Disallow CPU/RAM bursting (limit must equal requested)\n\
             \x20 --json                                  Emit JSON output"
        ),
        "ls" | "list" => println!("Usage: rvisor ls [--url URL] [--api-key KEY] [--json]"),
        "get" | "inspect" => {
            println!("Usage: rvisor get <job_id> [--url URL] [--api-key KEY] [--json]")
        }
        "wait" => println!(
            "Usage: rvisor wait <job_id> [--timeout SECS | --timeout-ms MS] [--poll-ms MS] [--wait-through-blackout] [--json]"
        ),
        "terminate" => {
            println!("Usage: rvisor terminate <job_id> [--grace-ms MS] [--url URL] [--json]")
        }
        "exec" => println!(
            "Usage: rvisor exec <job_id> [-e KEY=VAL]... [--workdir DIR] [--timeout-ms MS] [--snapshot] [--json] -- <CMD> [ARGS...]"
        ),
        "shell" => println!(
            "Usage: rvisor shell (--image <ALIAS|66-HEX> | --spec-digest <64-HEX>) [OPTIONS] [-- <CMD> [ARGS...]]\n\n\
             Creates an ephemeral sandbox running a shell, attaches this terminal to its console,\n\
             exits with the shell's status and terminates the sandbox on the way out.\n\
             With a terminal on stdin the terminal is put in raw mode for the session and its size\n\
             is forwarded; otherwise stdin is sent as it is read and its end is forwarded.\n\n\
             Options:\n\
             \x20 --image <ALIAS|66-HEX>      Image alias (e.g. `ubuntu`) or 66-hex image id (API composes spec)\n\
             \x20 -e, --env <KEY=VALUE>       Environment variable for `--image` (repeatable)\n\
             \x20 --spec-digest <64-HEX>      Pre-built spec to start (env: RVISOR_SPEC_DIGEST, then RVISOR_SHELL_SPEC_DIGEST)\n\
             \x20 --tier <on-demand|spot>     Scheduling tier (default: on-demand)\n\
             \x20 --cpu-millis <N>            CPU allocation in millicores\n\
             \x20 --memory-mib <N>            Memory allocation in MiB\n\
             \x20 --no-tty                    Leave the local terminal in line mode and request `tty=false`\n\
             \x20 --direct-ticket             Mint a direct attach ticket before attaching (falls back to standard console attach)\n\
             \x20 --heartbeat-timeout <SECS>  Give up on a server that sends heartbeats once it is silent this long\n\
             \x20                             (default 10, 0 = never); a server that sends none is never given up on\n\n\
             Escape (raw mode only): `~.` at the start of a line ends the session and terminates the\n\
             sandbox, `~~` sends one `~`. Exit status: the shell's, or 255 when the console was lost\n\
             or left with `~.`."
        ),
        "attach" => println!(
            "Usage: rvisor attach <job_id> [--offset N] [--kill-on-close] [--no-tty] [--direct-ticket] [--heartbeat-timeout SECS]\n\n\
             Attaches this terminal to the console of a running sandbox and exits with the status\n\
             of its main process. The sandbox is left alone when the command ends first, unless\n\
             --kill-on-close is given. --offset replays output from that byte offset. --direct-ticket\n\
             requests a direct attach ticket first and falls back to the standard console attach URL.\n\
             In raw mode `~.` at the start of a line detaches (exit 255) and `~~` sends one `~`."
        ),
        "attach-ticket" => println!(
            "Usage: rvisor sandbox attach-ticket <job_id> [--kind pty|exec] [--offset N] [--kill-on-close] [--json]\n\n\
             Mints a short-lived direct interactive attach ticket (POST /v1/sandboxes/<id>/attach-ticket).\n\
             Prints target_addr, target_kind, session_id, expires_at_unix_ms, fallback_attach_url, and ticket."
        ),
        "tunnel" => println!(
            "Usage: rvisor sandbox tunnel <shard:sequence> <port> [--public] [--json]\n\n\
             Gets or creates a tunnel exposing <port> (PUT /v1/sandboxes/<id>/tunnels/<port>).\n\
             Defaults to token auth; pass --public for unauthenticated exposure."
        ),
        "tunnels" => println!(
            "Usage: rvisor sandbox tunnels <shard:sequence> [--show-tokens] [--json]\n\n\
             Lists active tunnels on a sandbox (GET /v1/sandboxes/<id>/tunnels).\n\
             Tokens are hidden unless --show-tokens is passed."
        ),
        "untunnel" => println!(
            "Usage: rvisor sandbox untunnel <shard:sequence> <port> [--json]\n\n\
             Removes whatever tunnel is currently on <port> (DELETE /v1/sandboxes/<id>/tunnels/<port>)."
        ),
        "tunnel-rotate" => println!(
            "Usage: rvisor sandbox tunnel-rotate <shard:sequence> <port> [--json]\n\n\
             Rotates the token of the active tunnel on <port> (POST /v1/sandboxes/<id>/tunnels/<port>/rotate)."
        ),
        "output" => println!(
            "Usage: rvisor output <job_id> [--offset N] [--json]\n\n\
             Prints what the sandbox has written to its console from byte offset N (default 0),\n\
             while it runs and after it has exited. With --json the bytes are shown as UTF-8,\n\
             invalid sequences replaced; `offset` and `next` count the original bytes."
        ),
        "snapshot" | "snapshots" => println!(
            "Usage:\n\
             \x20 rvisor snapshot <job_id> [--mode stop|fork|template|pass] [--json]\n\
             \x20 rvisor snapshot delete <64-HEX> [--tenant-id N] [--json]"
        ),
        "snapshot-delete" => println!(
            "Usage: rvisor snapshot delete <64-HEX> [--tenant-id N] [--json]\n\n\
             Deletes a snapshot manifest via DELETE /v1/snapshots/<manifest_hex64>.\n\
             Pass --tenant-id N when deleting on behalf of a specific tenant with an admin key."
        ),
        "clone" => println!(
            "Usage: rvisor clone --manifest-digest <64-HEX> [--tier on-demand|spot] [--preemption-outcome move|stop|terminate] [--cpu-millis N] [--memory-mib N] [--name NAME] [--wait-ready|--no-wait] [--json]"
        ),
        "resume" => println!(
            "Usage: rvisor resume <job_id> [--manifest-digest <64-HEX>] [--tier on-demand|spot] [--preemption-outcome move|stop|terminate] [--cpu-millis N] [--memory-mib N] [--name NAME] [--wait-ready|--no-wait] [--json]"
        ),
        "fork" => println!(
            "Usage: rvisor fork <job_id> [--request-id 32-HEX] [--tier on-demand|spot] [--preemption-outcome move|stop|terminate] [--wait|--no-wait] [--json]"
        ),
        "workers" => println!("Usage: rvisor workers [--url URL] [--api-key KEY] [--json]"),
        "frontend" => println!(
            "Usage:\n\
             \x20 rvisor frontend sandboxes [--url URL] [--api-key KEY] [--json]\n\
             \x20 rvisor frontend sandbox <job_id> [--url URL] [--api-key KEY] [--json]\n\
             \x20 rvisor frontend workers [--url URL] [--api-key KEY] [--json]\n\
             \x20 rvisor frontend quotas [--tenant-id ID] [--url URL] [--api-key KEY] [--json]"
        ),
        "quotas" => {
            println!("Usage: rvisor quotas [--tenant-id ID] [--url URL] [--api-key KEY] [--json]")
        }
        "alias" | "aliases" => println!(
            "Usage:\n\
             \x20 rvisor alias list [--json]\n\
             \x20 rvisor alias get <ALIAS> [--json]\n\
             \x20 rvisor alias set <ALIAS> <SHARD:SEQ> [--network-id ID] [--json]\n\
             \x20 rvisor alias delete <ALIAS> [--json]"
        ),
        "tenant" | "tenants" => println!(
            "Usage:\n\
             \x20 rvisor tenant list [--json]\n\
             \x20 rvisor tenant create <TENANT_ID> [--name NAME] [--quota-mode home_shard|split_across_shards] [--issue-key] [--initial-api-key KEY] [--json]\n\
             \x20 rvisor tenant get <TENANT_ID> [--json]\n\
             \x20 rvisor tenant keys <TENANT_ID> [--json]\n\
             \x20 rvisor tenant issue-key <TENANT_ID> [--label LABEL] [--custom-key KEY] [--json]\n\
             \x20 rvisor tenant quotas <TENANT_ID> [--json]"
        ),
        "ingress" => println!(
            "Usage:\n\
             \x20 rvisor ingress route-set <HOSTNAME> --job-id <SHARD:SEQ> [--port 8080] [--network-id ID] [--exposure shared_proxy|public_ipv6|dedicated_url] [--tls-mode terminate|passthrough] [--auth-mode public|bearer_token] [--cert-id ID] [--json]\n\
             \x20 rvisor ingress route-delete <HOSTNAME> [--json]\n\
             \x20 rvisor ingress lookup <HOSTNAME> [--json]\n\
             \x20 rvisor ingress domain-register <HOSTNAME> [--json]\n\
             \x20 rvisor ingress domain-get <HOSTNAME> [--json]\n\
             \x20 rvisor ingress domain-verify <HOSTNAME> --txt-token <TOKEN> [--json]\n\
             \x20 rvisor ingress domain-revoke <HOSTNAME> [--json]\n\
             \x20 rvisor ingress acme-set <HOSTNAME> <TOKEN> <KEY_AUTHORIZATION> [--json]\n\
             \x20 rvisor ingress acme-get <HOSTNAME> <TOKEN> [--json]\n\
             \x20 rvisor ingress cert-store <CERT_ID> --cert-file <PATH> --key-file <PATH> [--hostname <HOST>] [--wildcard] [--tenant <ID>] [--expires-at-unix-ms <MS>] [--json]\n\
             \x20 rvisor ingress cert-list [--tenant <ID>] [--json]\n\
             \x20 rvisor ingress cert-get <CERT_ID> [--tenant <ID>] [--json]"
        ),
        "token" | "tokens" => println!(
            "Usage:\n\
             \x20 rvisor token issue [--service <SERVICE_ID>] [--label <LABEL>] [--tenant-id <ID>] [--json]\n\
             \x20 rvisor token list [--service <SERVICE_ID>] [--tenant-id <ID>] [--json]\n\
             \x20 rvisor token revoke <TOKEN_ID> [--service <SERVICE_ID>] [--tenant-id <ID>] [--json]"
        ),
        "function" | "functions" | "fn" => println!(
            "Usage:\n\
             \x20 rvisor function create <NAME> --queue-object-id <ID> (--image <REF> | --spec-digest <DIGEST>) [OPTIONS] [--json]\n\
             \x20 rvisor function ls [--tenant-id <ID>] [--internal] [--json]\n\
             \x20 rvisor function internal-ls [--json]\n\
             \x20 rvisor function get <NAME> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor function status <NAME> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor function update <NAME> [OPTIONS] [--tenant-id <ID>] [--json]\n\
             \x20 rvisor function rollback <NAME> --to <REVISION> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor function retire <NAME> <REVISION> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor function rm <NAME> [--tenant-id <ID>] [--json]\n\n\
             Create/Update Options:\n\
             \x20 --image <REF> | --clear-image             Image reference (clear on update)\n\
             \x20 --spec-digest <DIGEST> | --clear-spec-digest\n\
             \x20 --queue-object-id <ID>                    Backing queue object ID (> 0)\n\
             \x20 --shape-class <N>                         Shape class ID\n\
             \x20 --cpu-millis <N>                          CPU allocation in millicores\n\
             \x20 --memory-mib <N>                          Memory allocation in MiB\n\
             \x20 --tier <on-demand|spot|batch>             Scheduling tier (default: spot)\n\
             \x20 --runtime <rvisor|bare>                   Isolation runtime (create only; bare is admin-only)\n\
             \x20 --target-concurrency <N>                  Target concurrency per replica (>= 1)\n\
             \x20 --max-concurrency <N>                     Hard concurrency limit per replica (>= target)\n\
             \x20 --expected-revision <N>                   Expected next revision (update only; 409 on mismatch)\n\
             \x20 --min-replicas <N>                        Minimum replicas\n\
             \x20 --max-replicas <N>                        Maximum replicas\n\
             \x20 --buffer-replicas <N>                     Warm buffer replicas\n\
             \x20 --scaleup-window-ms <MS>                  Scale-up window in ms (<= 3600000)\n\
             \x20 --scaledown-window-ms <MS>                Scale-down window in ms (<= 3600000)\n\
             \x20 --stale-after-ms <MS>                     Stale metric horizon in ms (> 0)\n\
             \x20 --queue-age-target-ms <MS> | --clear-queue-age-target-ms\n\n\
             Output:\n\
             \x20 --json prints the fields known to this CLI (not the raw server body)."
        ),
        "cron" | "crons" => println!(
            "Usage:\n\
             \x20 rvisor cron create <NAME> --expr <5-FIELD-UTC> (--target-function <FN> | --target-image <IMG> | --spec-digest <DIGEST>) [OPTIONS] [--json]\n\
             \x20 rvisor cron ls [--tenant-id <ID>] [--internal] [--json]\n\
             \x20 rvisor cron internal-ls [--tenant-id <ID>] [--json]\n\
             \x20 rvisor cron get <NAME> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor cron update <NAME> [OPTIONS] [--tenant-id <ID>] [--json]\n\
             \x20 rvisor cron rm <NAME> [--tenant-id <ID>] [--json]\n\n\
             Create/Update Options:\n\
             \x20 --expr <5-FIELD-UTC>                      5-field UTC cron schedule (e.g. '0 2 * * *')\n\
             \x20 --target-function <FN> | --clear-target-function\n\
             \x20 --target-image <IMG> | --clear-target-image\n\
             \x20 --spec-digest <DIGEST> | --clear-spec-digest\n\
             \x20 --at-least-once | --no-at-least-once      Catch up missed slots (default: true)\n\
             \x20 --cancel-existing-run | --no-cancel-existing-run\n\
             \x20 --enabled | --disabled                    Enable or pause trigger (default: enabled)\n\
             \x20 --tenant-id <ID>                          Target tenant ID (admin)"
        ),
        "workflow" | "workflows" => println!(
            "Usage:\n\
             \x20 rvisor workflow create <NAME> [--tenant-id <ID>] [--description <TEXT>] [--entry-function <FN>] [--step <KEY>]... [--max-retries <N>] [--timeout-ms <MS>] [--enabled|--disabled] [--tier on-demand|spot|batch] [--runtime rvisor|bare] [--json]\n\
             \x20 rvisor workflow get <NAME> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor workflow ls [--tenant-id <ID>] [--internal] [--json]\n\
             \x20 rvisor workflow update <NAME> [--tenant-id <ID>] [--description <TEXT>|--clear-description] [--entry-function <FN>|--clear-entry-function] [--step <KEY>...|--clear-steps] [--max-retries <N>] [--timeout-ms <MS>] [--enabled|--disabled] [--tier on-demand|spot|batch] [--runtime rvisor|bare] [--json]\n\
             \x20 rvisor workflow delete <NAME> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor workflow run <NAME> [--tenant-id <ID>] [--idempotency-key <KEY>] [--json]\n\
             \x20 rvisor workflow runs <NAME> [--tenant-id <ID>] [--status running|succeeded|failed|cancelled] [--json]\n\
             \x20 rvisor workflow run-get <NAME> <RUN_ID> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor workflow run-cancel <NAME> <RUN_ID> [--tenant-id <ID>] [--json]\n\
             \x20 rvisor workflow step <NAME> <RUN_ID> <STEP_KEY> --status pending|running|succeeded|failed [--output-digest <64-HEX>] [--error <TEXT>] [--attempt <N>] [--complete-run succeeded|failed] [--tenant-id <ID>] [--json]"
        ),
        "machines" | "machine" => crate::machines::print_help(),
        "dashboard" => println!(
            "Usage: rvisor dashboard [OPTIONS]\n\n\
             Serves the built static dashboard bundle and proxies read-only GET/HEAD /v1/*\n\
             requests to the upstream HTTP API with Bearer authentication.\n\n\
             Options:\n\
             \x20 --url <URL>                      Upstream HTTP API URL (env: RVISOR_API_URL)\n\
             \x20 --api-key <KEY>                  Bearer API key (env: RVISOR_API_KEY / RVISOR_API_KEY_FILE)\n\
             \x20 --api-key-file <PATH>            Read bearer API key from PATH (conflicts with --api-key)\n\
             \x20 --host <ADDR>                    Bind IP address (default: 127.0.0.1)\n\
             \x20 --port <PORT>                    Bind port (default: 0 for ephemeral)\n\
             \x20 --dist <DIR>                     Static bundle directory (default: dashboard/dist)\n\
             \x20 --max-upstream-bytes <BYTES>     Max upstream response body bytes (default: 67108864)\n\
             \x20 --upstream-deadline-secs <SECS>  Total upstream request deadline in seconds (default: 30)\n\
             \x20 --addr-file <PATH>               Write listening URL atomically to PATH once bound\n\
             \x20 --exit-on-stdin-eof              Exit cleanly when stdin reaches EOF\n\
             \x20 --quiet                          Suppress missing-dist startup warning on stderr\n\
             \x20 -h, --help                       Show help"
        ),
        "local" | "up" | "local up" | "local smoke" => println!(
            "Usage:\n\
             \x20 rvisor local up [OPTIONS]    (alias: rvisor up)\n\
             \x20 rvisor local smoke [OPTIONS]\n\n\
             Options:\n\
             \x20 --mode <auto|real|sim>       Stack backend (default: auto; real when binaries are ready)\n\
             \x20 --worker <real|null>         Worker for real mode: rvisor-worker + rvisor-warden, or rvisor-bench null-worker (default: real)\n\
             \x20 --workers <N>                Number of worker processes in real mode (default: 1, max: 16)\n\
             \x20 --listen <IP|IP:PORT>        API client-facing address (default: 127.0.0.1:0); everything else stays on loopback\n\
             \x20 --bind-host <IP>             API bind address (default: 127.0.0.1)\n\
             \x20 --port <0|PORT>              API listen port (default: 0 ephemeral)\n\
             \x20 --env-file <PATH>            Write RVISOR_API_URL=... (and RVISOR_RPC_URL / RVISOR_DATA_URL / RVISOR_DATA_WORKER_SOCKET / RVISOR_EDGE_*) atomically to PATH\n\
             \x20 --addr-file <PATH>           Write <host:port> atomically to PATH\n\
             \x20 --pid-file <PATH>            Write started child processes as JSON lines ({{\"name\", \"pid\"}}) atomically to PATH\n\
             \x20 --log-dir <DIR>              Append each started process's stdout and stderr to DIR/<name>.out and DIR/<name>.err\n\
             \x20 --state-dir <DIR>            Persistent state directory (default: fresh temp dir)\n\
             \x20 --bin-dir <DIR>              Directory containing real rvisor binaries\n\
             \x20 --fixtures-dir <DIR>         Musl guest fixtures seeded for --worker real (default: target/fixtures/<arch>-linux-musl)\n\
             \x20 --shell                      Import the pinned Ubuntu 24.04 tarball into the worker blob dir and print RVISOR_SHELL_SPEC_DIGEST / RVISOR_UBUNTU_IMAGE_ID\n\
             \x20 --ubuntu-tarball <PATH>      Explicit Ubuntu rootfs tarball for --shell (default: $RVISOR_UBUNTU_FIXTURE_DIR/ubuntu-base.tar.gz)\n\
             \x20 --strict-g1                  Return HTTP 501 for M2/M3 endpoints in sim mode\n\
             \x20 --api-key <KEY>              Require Bearer auth key (API, sim, smoke client)\n\
             \x20 --api-key-file <PATH>        Read that key from PATH, written with a fresh random key (mode 0600) if missing;\n\
             \x20                              the env file names PATH, never the key\n\
             \x20 --insecure-no-auth           Allow a non-loopback --listen without a key\n\
             \x20 --client-env <PATH>          Write RVISOR_API_URL, RVISOR_RPC_URL, RVISOR_API_KEY and RVISOR_SPEC_DIGEST (mode 0600) to PATH,\n\
             \x20                              the one file a client on another machine needs\n\
             \x20 --startup-timeout-ms <MS>    Startup readiness timeout (default: 10000)\n\
             \x20 --capacity <N>               Null-worker capacity when --worker null (default: 64)\n\
             \x20 --net                        Enable virtual-switch networking on --worker real (default: enabled)\n\
             \x20 --edge                       local up only: start a service router (Linux CAP_NET_ADMIN, real networked workers)\n\
             \x20 --edge-service-id <ID>       local up only: service served by --edge (default: default)\n\
             \x20 --no-net                     Disable virtual-switch networking on --worker real\n\
             \x20 --egress-uplink <none|host>  Internet egress uplink mode on --worker real (default: host)\n\
             \x20 --egress-uplink-allow <CIDR> CIDR permitted by host egress uplink (repeatable; requires --egress-uplink host)\n\
             \x20 --egress-uplink-deny <CIDR>  CIDR denied by host egress uplink (repeatable; requires --egress-uplink host)\n\
             \x20 --net-tenant <U64>           Default network tenant ID forwarded to rvisor-worker --net-tenant\n\
             \x20 --net-egress-block <IP:P:N>  Egress port block forwarded to rvisor-worker --net-egress-block (repeatable)\n\
             \x20 --data-relay                 Run local `rvisor-worker --personality data` relay and wire workers with --data-worker-socket (requires --worker real)\n\
             \x20 --vivid                      Enable Vivid VM runtime on real workers (auto-discovers rvisor-vivid-monitor and target/fixtures/<arch>-vivid)\n\
             \x20 --vivid-fixture <DIR>        Explicit Vivid fixture directory (implies --vivid)\n\
             \x20 --vivid-monitor-bin <PATH>   Explicit rvisor-vivid-monitor binary path (implies --vivid)\n\
             \x20 --vivid-upper-mib <N>        Private Vivid upper ext4 size in MiB (2..=16777215; implies --vivid)\n\
             \x20 --exit-on-stdin-eof          Exit cleanly when stdin reaches EOF\n\
             \x20 --json                       Emit JSON output (for `local smoke`)"
        ),
        _ => print_root_help(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn local_edge_options() {
        let parse =
            |args: &[&str]| parse_local_opts(&mut GlobalOpts::default(), &s(args), "local up");
        assert!(!parse(&[]).unwrap().unwrap().edge);
        for args in [
            &["--bin-dir", ".", "--edge", "--edge-service-id", "web"][..],
            &["--bin-dir", ".", "--edge-service-id=web", "--edge"],
        ] {
            let opts = parse(args).unwrap().unwrap();
            assert!(opts.edge);
            assert_eq!(opts.edge_service_id.as_deref(), Some("web"));
        }
        for args in [
            &["--edge", "--mode", "sim"][..],
            &["--worker", "null", "--edge"],
            &["--edge", "--no-net"],
            &["--edge-service-id", "web"],
            &["--edge", "--edge-service-id"],
            &["--edge", "--edge-service-id="],
            &["--edge", "--edge-service-id=bad/path"],
        ] {
            assert_eq!(parse(args).unwrap_err().code, EXIT_USAGE);
        }
    }

    #[test]
    fn parse_local_workers_accepts_valid_counts_and_rejects_invalid() {
        let mut global = GlobalOpts::default();
        let opts = parse_local_opts(&mut global, &s(&["--workers", "2"]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(opts.workers, 2);

        let opts_eq = parse_local_opts(&mut global, &s(&["--workers=16"]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(opts_eq.workers, MAX_LOCAL_WORKERS);

        for bad in [
            &["--workers", "0"][..],
            &["--workers", "abc"][..],
            &["--workers", "99"][..],
            &["--workers=17"][..],
        ] {
            let err = parse_local_opts(&mut global, &s(bad), "local up")
                .expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn parse_local_pid_file_flag() {
        let mut global = GlobalOpts::default();
        let default_opts = parse_local_opts(&mut global, &s(&[]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(default_opts.pid_file, None);

        let opts = parse_local_opts(&mut global, &s(&["--pid-file", "stack.pids"]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(opts.pid_file, Some(PathBuf::from("stack.pids")));

        let opts_eq = parse_local_opts(&mut global, &s(&["--pid-file=other.pids"]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(opts_eq.pid_file, Some(PathBuf::from("other.pids")));

        for bad in [
            &["--pid-file"][..],
            &["--pid-file", ""][..],
            &["--pid-file="][..],
        ] {
            let err = parse_local_opts(&mut global, &s(bad), "local up")
                .expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn parse_local_log_dir_flag() {
        let mut global = GlobalOpts::default();
        let default_opts = parse_local_opts(&mut global, &s(&[]), "local up")
            .unwrap()
            .unwrap();
        assert_eq!(default_opts.log_dir, None);

        for args in [&["--log-dir", "logs"][..], &["--log-dir=logs"][..]] {
            let opts = parse_local_opts(&mut global, &s(args), "local up")
                .unwrap()
                .unwrap();
            assert_eq!(opts.log_dir, Some(PathBuf::from("logs")));
        }

        for bad in [
            &["--log-dir"][..],
            &["--log-dir", ""][..],
            &["--log-dir="][..],
        ] {
            let err = parse_local_opts(&mut global, &s(bad), "local up")
                .expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn parse_local_net_flags_defaults_and_forwarding() {
        let mut global = GlobalOpts::default();
        let default_opts = parse_local_opts(&mut global, &s(&[]), "local up")
            .unwrap()
            .unwrap();
        assert!(default_opts.net);
        assert_eq!(
            default_opts.effective_egress_uplink(),
            Some(EgressUplinkMode::Host)
        );

        let no_net = parse_local_opts(&mut global, &s(&["--no-net"]), "local up")
            .unwrap()
            .unwrap();
        assert!(!no_net.net);
        assert_eq!(no_net.effective_egress_uplink(), None);

        let uplink_none = parse_local_opts(
            &mut global,
            &s(&["--net", "--egress-uplink", "none"]),
            "local smoke",
        )
        .unwrap()
        .unwrap();
        assert!(uplink_none.net);
        assert_eq!(
            uplink_none.effective_egress_uplink(),
            Some(EgressUplinkMode::None)
        );

        let full = parse_local_opts(
            &mut global,
            &s(&[
                "--mode",
                "real",
                "--worker",
                "real",
                "--egress-uplink=host",
                "--egress-uplink-allow",
                "10.0.0.0/8",
                "--egress-uplink-allow=2001:db8::/32",
                "--egress-uplink-deny",
                "169.254.169.254/32",
                "--egress-uplink-deny=100.64.0.0/10",
                "--net-tenant=7",
                "--net-egress-block",
                "198.51.100.1:40000:64",
                "--net-egress-block=198.51.100.2:41000:32",
            ]),
            "local up",
        )
        .unwrap()
        .unwrap();
        assert!(full.net);
        assert_eq!(full.egress_uplink, Some(EgressUplinkMode::Host));
        assert_eq!(
            full.egress_uplink_allow,
            vec!["10.0.0.0/8", "2001:db8::/32"]
        );
        assert_eq!(
            full.egress_uplink_deny,
            vec!["169.254.169.254/32", "100.64.0.0/10"]
        );
        assert_eq!(full.net_tenant, Some(7));
        assert_eq!(
            full.net_egress_blocks,
            vec!["198.51.100.1:40000:64", "198.51.100.2:41000:32"]
        );

        // Default --mode sim and --worker null with no explicit net flags succeed.
        assert!(
            parse_local_opts(&mut global, &s(&["--mode", "sim"]), "local up")
                .unwrap()
                .is_some()
        );
        assert!(
            parse_local_opts(
                &mut global,
                &s(&["--mode", "real", "--worker", "null"]),
                "local up"
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn parse_local_net_flags_rejects_invalid_combinations() {
        let mut global = GlobalOpts::default();
        let cases: &[&[&str]] = &[
            &["--net", "--no-net"],
            &["--no-net", "--egress-uplink", "host"],
            &["--no-net", "--egress-uplink-allow", "1.2.3.4/32"],
            &["--no-net", "--egress-uplink-deny", "10.0.0.0/8"],
            &["--no-net", "--net-tenant", "1"],
            &["--no-net", "--net-egress-block", "198.51.100.1:40000:16"],
            &[
                "--egress-uplink",
                "none",
                "--egress-uplink-allow",
                "1.2.3.4/32",
            ],
            &[
                "--egress-uplink",
                "none",
                "--egress-uplink-deny",
                "10.0.0.0/8",
            ],
            &["--egress-uplink", "bogus"],
            &["--egress-uplink-allow", "not-a-cidr"],
            &["--egress-uplink-deny", "1.2.3.4/33"],
            &["--net-tenant", "not-a-u64"],
            &["--net-egress-block", "198.51.100.1:40000:0"],
            &["--net-egress-block", "bad"],
            &["--worker", "null", "--net"],
            &["--worker", "null", "--egress-uplink", "host"],
            &["--worker", "null", "--net-tenant", "1"],
            &["--mode", "sim", "--net"],
            &["--mode", "sim", "--egress-uplink", "host"],
            &["--mode", "sim", "--egress-uplink-allow", "1.2.3.4/32"],
            &["--mode", "sim", "--data-relay"],
            &["--worker", "null", "--data-relay"],
            &["--mode", "real", "--worker", "null", "--data-relay"],
        ];
        for bad in cases {
            let err = parse_local_opts(&mut global, &s(bad), "local up")
                .expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn parse_local_data_relay_flag_defaults_false_and_enables_on_real() {
        let mut global = GlobalOpts::default();
        let default_opts = parse_local_opts(&mut global, &s(&[]), "local up")
            .unwrap()
            .unwrap();
        assert!(!default_opts.data_relay);

        let auto_relay = parse_local_opts(&mut global, &s(&["--data-relay"]), "local up")
            .unwrap()
            .unwrap();
        assert!(auto_relay.data_relay);

        let real_relay = parse_local_opts(
            &mut global,
            &s(&["--mode", "real", "--worker", "real", "--data-relay"]),
            "local up",
        )
        .unwrap()
        .unwrap();
        assert!(real_relay.data_relay);
        assert_eq!(real_relay.mode, LocalMode::Real);
        assert_eq!(real_relay.worker, WorkerKind::Warden);
    }

    #[test]
    fn binary_version_tag_format_and_dispatch() {
        assert_eq!(
            binary_version_line(),
            format!("rvisor {}", rvisor_protocol::BINARY_VERSION_TAG)
        );
        assert_eq!(dispatch(&s(&["-V"])).unwrap(), EXIT_OK);
        assert_eq!(dispatch(&s(&["--version"])).unwrap(), EXIT_OK);
    }

    #[test]
    fn version_output_formatting() {
        let info = ApiVersionInfo {
            binary_version: 1,
            binary_version_tag: "v1".into(),
            protocol_version: Some(1),
            record_version: Some(2),
            header_tag: Some("v1".into()),
        };
        let json = format_version_json(&info);
        let root = json.as_object().expect("root object");
        let client = root.get("client").and_then(JsonValue::as_object).unwrap();
        assert_eq!(
            client.get("binary_version").and_then(JsonValue::as_u64),
            Some(rvisor_protocol::BINARY_VERSION)
        );
        assert_eq!(
            client.get("binary_version_tag").and_then(JsonValue::as_str),
            Some(rvisor_protocol::BINARY_VERSION_TAG)
        );
        let server = root.get("server").and_then(JsonValue::as_object).unwrap();
        assert_eq!(
            server.get("binary_version_tag").and_then(JsonValue::as_str),
            Some("v1")
        );
        assert_eq!(
            server.get("protocol_version").and_then(JsonValue::as_u64),
            Some(1)
        );
        assert_eq!(
            server.get("record_version").and_then(JsonValue::as_u64),
            Some(2)
        );
        assert_eq!(
            server.get("header_tag").and_then(JsonValue::as_str),
            Some("v1")
        );

        let human = format_version_human(&info);
        assert!(human.contains("client: v1"));
        assert!(human.contains("server: v1"));
        assert!(human.contains("protocol_version=1"));
        assert!(human.contains("record_version=2"));
    }

    #[test]
    fn create_constraints_parse_all_valid_flags() {
        let mut global = GlobalOpts::default();
        let req = parse_create_args(
            &mut global,
            &s(&[
                "--arch",
                "x86_64",
                "--os",
                "linux",
                "--cpu-caps",
                "avx2,fma",
                "--cpu-caps",
                "avx512f",
                "--cpu-score",
                "1.75",
                "--cpu",
                "zen5",
                "--gpu",
                "h100:2",
                "--region",
                "us-west",
                "--vcpus",
                "1.5",
                "--vcpus-limit",
                "4.0",
                "--ram-mib",
                "512",
                "--ram-mib-limit",
                "2048",
                "--disk-gib",
                "20",
            ]),
        )
        .unwrap()
        .unwrap();
        let c = req.constraints.expect("constraints populated");
        assert_eq!(c.arch, Some(GuestArch::X86_64));
        assert_eq!(c.os, GuestOs::Linux);
        assert_eq!(c.cpu_caps, vec!["avx2", "fma", "avx512f"]);
        assert_eq!(c.cpu_perf, Some(175));
        assert_eq!(c.cpu_class.as_deref(), Some("zen5"));
        assert_eq!(
            c.gpu,
            Some(GpuRequirement {
                kind: "h100".into(),
                count: 2
            })
        );
        assert_eq!(c.region.as_deref(), Some("us-west"));
        assert_eq!(c.vcpus_millis, ResourceRange::burstable(1500, 4000));
        assert_eq!(c.ram_mib, ResourceRange::burstable(512, 2048));
        assert_eq!(c.disk_mib, 20_480);
        assert!(!c.sensitive);

        // Aliases, default GPU count, fixed sensitive, and limit-before-request order.
        let req2 = parse_create_args(
            &mut global,
            &s(&[
                "--arch",
                "aarch64",
                "--cpu-perf",
                "1.25",
                "--cpu-class",
                "graviton4",
                "--gpu",
                "l4",
                "--vcpus-limit",
                "2.0",
                "--vcpus",
                "2.0",
                "--ram-mib-limit",
                "1024",
                "--ram-mib",
                "1024",
                "--disk-mib",
                "16384",
                "--sensitive",
            ]),
        )
        .unwrap()
        .unwrap();
        let c2 = req2.constraints.expect("constraints populated");
        assert_eq!(c2.arch, Some(GuestArch::Aarch64));
        assert_eq!(c2.cpu_perf, Some(125));
        assert_eq!(c2.cpu_class.as_deref(), Some("graviton4"));
        assert_eq!(
            c2.gpu,
            Some(GpuRequirement {
                kind: "l4".into(),
                count: 1
            })
        );
        assert_eq!(c2.vcpus_millis, ResourceRange::fixed(2000));
        assert_eq!(c2.ram_mib, ResourceRange::fixed(1024));
        assert_eq!(c2.disk_mib, 16_384);
        assert!(c2.sensitive);

        // Legacy create without #794 flags leaves constraints as None.
        let legacy = parse_create_args(
            &mut global,
            &s(&["--cpu-millis", "500", "--memory-mib", "256"]),
        )
        .unwrap()
        .unwrap();
        assert!(legacy.constraints.is_none());
        assert_eq!(legacy.cpu_millis, Some(500));
        assert_eq!(legacy.memory_mib, Some(256));
    }

    #[test]
    fn create_constraints_reject_invalid_edge_cases() {
        let cases: &[&[&str]] = &[
            &["--arch", "arm64"],
            &["--os", "windows"],
            &["--cpu-caps", ""],
            &["--cpu-caps", "avx2,"],
            &["--cpu-caps", "avx2,avx2"],
            &["--cpu-score", "0"],
            &["--cpu-score", "-1.5"],
            &["--cpu-score", "NaN"],
            &["--cpu-score", "0.001"],
            &["--cpu-class", "bad class!"],
            &["--gpu", ""],
            &["--gpu", "h100:0"],
            &["--gpu", "h100:abc"],
            &["--gpu", ":2"],
            &["--region", "US-WEST"],
            &["--region", "-west"],
            &["--vcpus", "0"],
            &["--vcpus", "-1"],
            &["--vcpus", "0.05"],
            &["--vcpus", "2.0", "--vcpus-limit", "1.0"],
            &["--ram-mib", "64"],
            &["--ram-mib", "512", "--ram-mib-limit", "256"],
            &["--disk-mib", "1024"],
            &["--disk-gib", "5"],
            &["--disk-mib", "10240", "--disk-gib", "10"],
            &["--sensitive", "--vcpus", "1.0", "--vcpus-limit", "2.0"],
            &["--sensitive", "--ram-mib", "512", "--ram-mib-limit", "1024"],
            &["--cpu-millis", "500", "--vcpus", "1.0"],
            &["--memory-mib", "512", "--ram-mib", "512"],
        ];
        for bad in cases {
            let mut global = GlobalOpts::default();
            let err = parse_create_args(&mut global, &s(bad))
                .expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}, err={err:?}");
        }
    }

    #[test]
    fn attach_ticket_parse_and_format() {
        let mut global = GlobalOpts::default();
        let (id, req) = parse_attach_ticket_args(&mut global, &s(&["job-000000000000001a"]))
            .unwrap()
            .unwrap();
        assert_eq!(id, JobId::new(0, 42));
        assert_eq!(req.kind, AttachKind::Pty);
        assert_eq!(req.offset, 0);
        assert!(!req.kill_on_close);
        assert!(!global.json);

        let (id2, req2) = parse_attach_ticket_args(
            &mut global,
            &s(&[
                "job-000g000000000007",
                "--kind",
                "exec",
                "--offset",
                "128",
                "--kill-on-close",
                "--json",
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(id2, JobId::new(1, 7));
        assert_eq!(req2.kind, AttachKind::Exec);
        assert_eq!(req2.offset, 128);
        assert!(req2.kill_on_close);
        assert!(global.json);

        for bad in [
            &[][..],
            &["not-a-job-id"][..],
            &["job-0000000000000001", "--kind", "bogus"][..],
            &["job-0000000000000001", "--ttl-secs", "30"][..],
            &["job-0000000000000001", "extra"][..],
        ] {
            let mut g = GlobalOpts::default();
            let err = parse_attach_ticket_args(&mut g, &s(bad))
                .expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }

        let resp = AttachTicketResponse {
            ticket: "tok-abc123".into(),
            target_addr: "127.0.0.1:7443".into(),
            target_kind: rvisor_sdk::AttachTargetKind::Worker,
            session_id: "0123456789abcdef0123456789abcdef".into(),
            expires_at_unix_ms: 1_700_000_000_000,
            fallback_attach_url: "/v1/sandboxes/job-000000000000001a/attach".into(),
        };
        let json = format_attach_ticket_json(JobId::new(0, 42), &resp);
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.get("job_id").and_then(JsonValue::as_str),
            Some("job-000000000000001a")
        );
        assert_eq!(
            obj.get("ticket").and_then(JsonValue::as_str),
            Some("tok-abc123")
        );
        assert_eq!(
            obj.get("target_addr").and_then(JsonValue::as_str),
            Some("127.0.0.1:7443")
        );
        assert_eq!(
            obj.get("target_kind").and_then(JsonValue::as_str),
            Some("worker")
        );
        assert_eq!(
            obj.get("fallback_attach_url").and_then(JsonValue::as_str),
            Some("/v1/sandboxes/job-000000000000001a/attach")
        );

        let human = format_attach_ticket_human(JobId::new(0, 42), &resp);
        assert!(human.contains("job_id: job-000000000000001a"));
        assert!(human.contains("target_addr: 127.0.0.1:7443"));
        assert!(human.contains("fallback_attach_url: /v1/sandboxes/job-000000000000001a/attach"));
        assert!(human.contains("ticket: tok-abc123"));
    }

    #[test]
    fn snapshot_delete_parse_and_validate() {
        let upper = "AA".repeat(32);
        let lower = "aa".repeat(32);
        let mut global = GlobalOpts::default();

        let parsed = parse_snapshot_delete_args(&mut global, &s(&[upper.as_str()]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed, (lower.clone(), None));
        assert!(!global.json);

        let parsed2 = parse_snapshot_delete_args(
            &mut global,
            &s(&[lower.as_str(), "--tenant-id", "42", "--json"]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(parsed2, (lower.clone(), Some(42)));
        assert!(global.json);

        let mut help_global = GlobalOpts::default();
        assert!(
            parse_snapshot_delete_args(&mut help_global, &s(&["--help"]))
                .unwrap()
                .is_none()
        );

        for bad in [
            &[][..],
            &["not-a-digest"][..],
            &["aa"][..],
            &[lower.as_str(), "--tenant-id", "abc"][..],
            &[lower.as_str(), "extra"][..],
            &[lower.as_str(), "--unknown"][..],
        ] {
            let mut g = GlobalOpts::default();
            let err = parse_snapshot_delete_args(&mut g, &s(bad))
                .expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn create_parses_vivid_runtime() {
        let mut global = GlobalOpts::default();
        let req = parse_create_args(&mut global, &s(&["--runtime", "vivid"]))
            .unwrap()
            .unwrap();
        assert_eq!(req.runtime, Some(rvisor_sdk::JobRuntime::Vivid));

        let req_upper = parse_create_args(&mut global, &s(&["--runtime", " VIVID "]))
            .unwrap()
            .unwrap();
        assert_eq!(req_upper.runtime, Some(rvisor_sdk::JobRuntime::Vivid));
    }

    #[test]
    fn parse_local_vivid_flags_and_reject_invalid() {
        let parse =
            |args: &[&str]| parse_local_opts(&mut GlobalOpts::default(), &s(args), "local up");

        let default_opts = parse(&[]).unwrap().unwrap();
        assert!(!default_opts.vivid);
        assert_eq!(default_opts.vivid_fixture, None);
        assert_eq!(default_opts.vivid_monitor_bin, None);
        assert_eq!(default_opts.vivid_upper_mib, None);

        // Pass `--bin-dir .` so macOS test hosts do not hit macOS Docker rejection.
        let basic = parse(&["--bin-dir", ".", "--mode", "real", "--vivid"])
            .unwrap()
            .unwrap();
        assert!(basic.vivid);
        assert!(basic.want_vivid());

        // `local smoke` must reject Vivid flags rather than silently running a non-Vivid smoke.
        for smoke_args in [
            &["--bin-dir", ".", "--vivid"][..],
            &["--bin-dir", ".", "--vivid-fixture", "/tmp/vivid-fix"],
            &["--bin-dir", ".", "--vivid-fixture=/tmp/vivid-fix"],
            &["--bin-dir", ".", "--vivid-monitor-bin", "/tmp/monitor"],
            &["--bin-dir", ".", "--vivid-monitor-bin=/tmp/monitor"],
            &["--bin-dir", ".", "--vivid-upper-mib", "128"],
            &["--bin-dir", ".", "--vivid-upper-mib=128"],
        ] {
            let err = parse_local_opts(&mut GlobalOpts::default(), &s(smoke_args), "local smoke")
                .unwrap_err();
            assert_eq!(
                err.code, EXIT_USAGE,
                "expected usage error for {smoke_args:?}"
            );
        }

        for args in [
            &[
                "--bin-dir",
                ".",
                "--mode",
                "real",
                "--vivid-fixture",
                "/tmp/vivid-fix",
                "--vivid-monitor-bin",
                "/tmp/rvisor-vivid-monitor",
                "--vivid-upper-mib",
                "128",
            ][..],
            &[
                "--bin-dir",
                ".",
                "--mode",
                "real",
                "--vivid-fixture=/tmp/vivid-fix",
                "--vivid-monitor-bin=/tmp/rvisor-vivid-monitor",
                "--vivid-upper-mib=128",
            ],
        ] {
            let opts = parse(args).unwrap().unwrap();
            assert!(opts.vivid);
            assert_eq!(opts.vivid_fixture, Some(PathBuf::from("/tmp/vivid-fix")));
            assert_eq!(
                opts.vivid_monitor_bin,
                Some(PathBuf::from("/tmp/rvisor-vivid-monitor"))
            );
            assert_eq!(opts.vivid_upper_mib, Some(128));
        }

        for bad in [
            &["--bin-dir", ".", "--vivid-upper-mib", "0"][..],
            &["--bin-dir", ".", "--vivid-upper-mib", "1"],
            &["--bin-dir", ".", "--vivid-upper-mib", "16777216"],
            &["--bin-dir", ".", "--vivid-upper-mib=0"],
            &["--bin-dir", ".", "--vivid-upper-mib=abc"],
            &["--bin-dir", ".", "--vivid-fixture="],
            &["--bin-dir", ".", "--vivid-monitor-bin="],
            &["--bin-dir", ".", "--mode", "sim", "--vivid"],
            &[
                "--bin-dir",
                ".",
                "--mode",
                "sim",
                "--vivid-fixture",
                "/tmp/v",
            ],
            &["--bin-dir", ".", "--worker", "null", "--vivid"],
            &[
                "--bin-dir",
                ".",
                "--mode",
                "real",
                "--worker",
                "null",
                "--vivid-upper-mib",
                "128",
            ],
        ] {
            let err = parse(bad).expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn dashboard_help_and_valid_args() {
        assert_eq!(dispatch(&s(&["dashboard", "--help"])).unwrap(), EXIT_OK);
        assert_eq!(dispatch(&s(&["dashboard", "-h"])).unwrap(), EXIT_OK);

        let mut global = GlobalOpts::default();
        let parsed = parse_dashboard_args_with_env(
            &mut global,
            &s(&[
                "--url",
                "http://127.0.0.1:8080",
                "--api-key",
                "secret-key",
                "--host",
                "::1",
                "--port",
                "9090",
                "--dist",
                "/tmp/dist",
                "--max-upstream-bytes",
                "1048576",
                "--upstream-deadline-secs",
                "15.5",
                "--addr-file",
                "/tmp/dash.addr",
                "--exit-on-stdin-eof",
                "--quiet",
            ]),
            |_| None,
        )
        .unwrap()
        .unwrap();

        assert_eq!(parsed.config.api_url, "http://127.0.0.1:8080");
        assert_eq!(parsed.config.api_key.as_deref(), Some("secret-key"));
        assert_eq!(
            parsed.config.bind_host,
            "::1".parse::<IpAddr>().expect("ipv6 loopback")
        );
        assert_eq!(parsed.config.port, 9090);
        assert_eq!(parsed.config.dist_dir, PathBuf::from("/tmp/dist"));
        assert_eq!(parsed.config.max_upstream_bytes, 1_048_576);
        assert_eq!(
            parsed.config.upstream_deadline,
            Duration::from_millis(15_500)
        );
        assert_eq!(parsed.addr_file, Some(PathBuf::from("/tmp/dash.addr")));
        assert!(parsed.exit_on_stdin_eof);
        assert!(parsed.quiet);
    }

    #[test]
    fn dashboard_validation_rejects_bad_flags_and_urls() {
        // Missing URL -> EXIT_USAGE
        let mut g = GlobalOpts::default();
        let err = parse_dashboard_args_with_env(&mut g, &s(&[]), |_| None).unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);

        // https:// rejected with clear message and EXIT_USAGE
        let mut g = GlobalOpts::default();
        let err = parse_dashboard_args_with_env(
            &mut g,
            &s(&["--url", "https://api.example.com"]),
            |_| None,
        )
        .unwrap_err();
        assert_eq!(err.code, EXIT_USAGE);
        assert!(
            err.message
                .as_deref()
                .unwrap_or("")
                .contains("https:// URLs are not supported")
        );

        let bad_cases: &[&[&str]] = &[
            &["--url", "ftp://127.0.0.1:8080"],
            &["--url", "http://"],
            &[
                "--url",
                "http://127.0.0.1:8080",
                "--max-upstream-bytes",
                "0",
            ],
            &[
                "--url",
                "http://127.0.0.1:8080",
                "--upstream-deadline-secs",
                "0",
            ],
            &[
                "--url",
                "http://127.0.0.1:8080",
                "--upstream-deadline-secs",
                "-5",
            ],
            &[
                "--url",
                "http://127.0.0.1:8080",
                "--upstream-deadline-secs",
                "NaN",
            ],
            &[
                "--url",
                "http://127.0.0.1:8080",
                "--api-key",
                "k1",
                "--api-key-file",
                "/tmp/key",
            ],
            &["--url", "http://127.0.0.1:8080", "--unknown-flag"],
            &["--url", "http://127.0.0.1:8080", "positional"],
        ];
        for bad in bad_cases {
            let mut global = GlobalOpts::default();
            let err = parse_dashboard_args_with_env(&mut global, &s(bad), |_| None)
                .expect_err(&format!("expected usage error for {bad:?}"));
            assert_eq!(err.code, EXIT_USAGE, "bad args: {bad:?}");
        }
    }

    #[test]
    fn dashboard_api_key_file_overrides_env() {
        let dir = crate::local::TempDirGuard::new("rvisor-cli-dash-key").unwrap();
        let key_path = dir.path().join("api.key");
        std::fs::write(&key_path, "from-explicit-file\n").unwrap();

        let mut global = GlobalOpts::default();
        let parsed = parse_dashboard_args_with_env(
            &mut global,
            &s(&[
                "--url",
                "http://127.0.0.1:8080",
                "--api-key-file",
                key_path.to_str().unwrap(),
            ]),
            |k| match k {
                "RVISOR_API_KEY" => Some("from-env-key".to_owned()),
                _ => None,
            },
        )
        .unwrap()
        .unwrap();

        assert_eq!(parsed.config.api_key.as_deref(), Some("from-explicit-file"));
    }
}
