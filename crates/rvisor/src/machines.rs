//! Offline Machine Registry, host hardware probing, AMI hillclimbing, and binary rollout
//! version inspection CLI (`rvisor machines`).
//!
//! Backed by `rvisor-infra-ami` (`MachineRegistry`, `MachineCatalogSnapshot`, `MachineQuery`,
//! `resolve_cpu_class`, `cpu_caps`, `BinaryVersion`, `VersionRolloutWindow`, `probe`, `verify`,
//! and `hillclimb`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::json::{JsonNumber, JsonObject, JsonValue, parse_json};
#[cfg(target_os = "linux")]
use rvisor_infra_ami::collect_linux_host_facts;
use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, AmiManifest, BinaryVersion, BootStageBudget, BootSummary, BootTrace,
    CloudProvider, CpuClassRequirement, HelloVerifyError, HillclimbPolicy, HillclimbReport,
    HillclimbVerdict, HostFeatures, HostHardwareFacts, MachineCatalogEntry, MachineCatalogSnapshot,
    MachineQuery, MachineRegistry, StagePercentiles, SysfsProbePaths, VerifyTolerances,
    VersionRolloutWindow, collect_host_hardware_facts, cpu_caps, evaluate_ami_candidate,
};

use crate::cli::{EXIT_ERROR, EXIT_NOT_FOUND, EXIT_OK, EXIT_USAGE};

/// Canonical built-in `cpu_class` aliases supported by `rvisor_infra_ami::resolve_cpu_class`.
const BUILTIN_CPU_CLASSES: &[&str] = &[
    "baseline",
    "zen3",
    "zen4",
    "zen5",
    "sapphire-rapids",
    "emerald-rapids",
    "graviton3",
    "graviton4",
    "axion",
];

/// Default maximum allowed version skew (`N` / `N-1` rollout window).
const DEFAULT_MAX_SKEW: u64 = 1;

/// Error returned by `rvisor machines` subcommands, carrying an exit code and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachinesError {
    pub code: i32,
    pub message: String,
}

impl MachinesError {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_USAGE,
            message: msg.into(),
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_NOT_FOUND,
            message: msg.into(),
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            code: EXIT_ERROR,
            message: msg.into(),
        }
    }
}

/// Dispatch `rvisor machines <subcommand> ...`.
pub fn run(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let Some(sub) = args.first().map(String::as_str) else {
        print_help();
        return Ok(EXIT_USAGE);
    };
    let rest = &args[1..];
    match sub {
        "-h" | "--help" => {
            print_help();
            Ok(EXIT_OK)
        }
        "help" => {
            match rest.first().map(String::as_str) {
                Some("ls" | "list") => print_ls_help(),
                Some("show") => print_show_help(),
                Some("cpu-class") => print_cpu_class_help(),
                Some("check-version") => print_check_version_help(),
                Some("probe") => print_probe_help(),
                Some("hillclimb") => print_hillclimb_help(),
                _ => print_help(),
            }
            Ok(EXIT_OK)
        }
        "ls" | "list" => cmd_ls(global_json, rest),
        "show" => cmd_show(global_json, rest),
        "cpu-class" => cmd_cpu_class(global_json, rest),
        "check-version" => cmd_check_version(global_json, rest),
        "probe" => cmd_probe(global_json, rest),
        "hillclimb" => cmd_hillclimb(global_json, rest),
        other => Err(MachinesError::usage(format!(
            "unknown `machines` subcommand `{other}` (run `rvisor machines --help`)"
        ))),
    }
}

/// Print top-level help for `rvisor machines`.
pub fn print_help() {
    println!(
        "Usage:\n\
         \x20 rvisor machines ls [OPTIONS]\n\
         \x20 rvisor machines show <MACHINE_TYPE> [--catalog <PATH>] [--json]\n\
         \x20 rvisor machines cpu-class <CLASS_NAME> [--catalog <PATH>] [--json]\n\
         \x20 rvisor machines check-version --current <vN> --target <vN> [--max-skew <N>] [--json]\n\
         \x20 rvisor machines probe [OPTIONS] [--verify <MACHINE_TYPE>] [--json]\n\
         \x20 rvisor machines hillclimb --baseline <PATH> --candidate <PATH> [OPTIONS] [--json]\n\n\
         Subcommands:\n\
         \x20 ls             List and filter offline Machine Registry entries\n\
         \x20 show           Show detailed profile for a single machine type\n\
         \x20 cpu-class      Resolve a symbolic cpu_class alias and list matching machines\n\
         \x20 check-version  Validate monotonic vN binary version rollout skew\n\
         \x20 probe          Probe host hardware facts and optionally verify against a profile\n\
         \x20 hillclimb      Evaluate candidate AMI boot telemetry against a baseline\n\n\
         Run `rvisor machines <subcommand> --help` for subcommand options."
    );
}

fn print_ls_help() {
    println!(
        "Usage: rvisor machines ls [OPTIONS]\n\n\
         List matching entries from the built-in or custom offline Machine Registry.\n\n\
         Options:\n\
         \x20 --catalog <PATH>                 Load offline MachineCatalogSnapshot JSON file\n\
         \x20 --provider <aws|gcp|bare-metal>  Filter by cloud/infrastructure provider\n\
         \x20 --arch <x86_64|aarch64>          Filter by CPU architecture\n\
         \x20 --min-cpu-perf <SCORE>           Minimum baseline cpu_perf_score (finite >= 0)\n\
         \x20 --cpu-class <NAME>               Filter by symbolic CPU class (e.g. zen5, graviton4)\n\
         \x20 --gpu <KIND[:COUNT]>             Filter by GPU model and optional min count (>= 1)\n\
         \x20 --sensitive                      Only show sensitive-pool-eligible machines\n\
         \x20 --json                           Emit machine-readable JSON output\n\
         \x20 -h, --help                       Show this help"
    );
}

fn print_show_help() {
    println!(
        "Usage: rvisor machines show <MACHINE_TYPE> [--catalog <PATH>] [--json]\n\n\
         Inspect a single machine type in the built-in or custom offline Machine Registry.\n\n\
         Options:\n\
         \x20 --catalog <PATH>  Load offline MachineCatalogSnapshot JSON file\n\
         \x20 --json            Emit machine-readable JSON output\n\
         \x20 -h, --help        Show this help"
    );
}

fn print_cpu_class_help() {
    println!(
        "Usage: rvisor machines cpu-class <CLASS_NAME> [--catalog <PATH>] [--json]\n\n\
         Resolve a symbolic cpu_class alias into architecture, minimum cpu_perf_score,\n\
         required CPU capabilities, and matching machine types.\n\n\
         Options:\n\
         \x20 --catalog <PATH>  Load offline MachineCatalogSnapshot JSON file\n\
         \x20 --json            Emit machine-readable JSON output\n\
         \x20 -h, --help        Show this help"
    );
}

fn print_check_version_help() {
    println!(
        "Usage: rvisor machines check-version --current <vN> --target <vN> [--max-skew <N>] [--json]\n\n\
         Validate that `--current` lies within the rollout window `[target - max_skew, target]`\n\
         (floored at v1). Default `--max-skew` is 1 (standard N/N-1 rollout policy).\n\n\
         Options:\n\
         \x20 --current <vN>    Observed/current binary version tag (e.g. v9)\n\
         \x20 --target <vN>     Target rollout binary version tag (e.g. v10)\n\
         \x20 --max-skew <N>    Maximum allowed version skew behind target (default: 1)\n\
         \x20 --json            Emit machine-readable JSON output\n\
         \x20 -h, --help        Show this help"
    );
}

fn print_probe_help() {
    println!(
        "Usage: rvisor machines probe [OPTIONS] [--json]\n\n\
         Collect fast Linux sysfs/procfs/PCI hardware facts and optionally verify them\n\
         against a Machine Registry profile.\n\n\
         Options:\n\
         \x20 --verify <MACHINE_TYPE>  Verify probed facts against a named registry profile\n\
         \x20 --catalog <PATH>         Load offline MachineCatalogSnapshot JSON file for --verify\n\
         \x20 --sysfs-root <DIR>       Custom sysfs root directory (default: /sys on Linux)\n\
         \x20 --proc-root <DIR>        Custom procfs root directory (default: /proc on Linux)\n\
         \x20 --arch <x86_64|aarch64>  Override detected CPU architecture\n\
         \x20 --disk-mib <MIB>         Override probed ephemeral disk capacity in MiB\n\
         \x20 --binary-version <vN>    Worker binary version tag for verification (default: v1)\n\
         \x20 --strict-numa            Require exact NUMA node count match for all profiles\n\
         \x20 --json                   Emit machine-readable JSON output\n\
         \x20 -h, --help               Show this help"
    );
}

fn print_hillclimb_help() {
    println!(
        "Usage: rvisor machines hillclimb --baseline <PATH> --candidate <PATH> [OPTIONS] [--json]\n\n\
         Evaluate candidate AMI launch-to-join boot telemetry against a baseline AMI and\n\
         stage latency budget. Exits 0 on promote/hold, 1 on reject, 2 on invalid input.\n\n\
         Each input JSON file must contain a `manifest` object and either a `summary` object\n\
         or a non-empty `traces` array of per-boot latency samples.\n\n\
         Options:\n\
         \x20 --baseline <PATH>                   Baseline AMI scorecard JSON file (required)\n\
         \x20 --candidate <PATH>                  Candidate AMI scorecard JSON file (required)\n\
         \x20 --budget <PATH>                     Optional BootStageBudget override JSON file\n\
         \x20 --max-stage-p95-regression-ms <MS>  Max per-stage p95 regression (default: 250)\n\
         \x20 --max-total-p95-regression-ms <MS>  Max total p95 regression (default: 500)\n\
         \x20 --min-total-p95-improvement-ms <MS> Min total p95 gain to promote (default: 100)\n\
         \x20 --allow-budget-violations           Do not reject on stage budget violations\n\
         \x20 --allow-cross-arch-region           Allow comparing different arch/region manifests\n\
         \x20 --markdown                          Render GitHub-flavored Markdown comparison table\n\
         \x20 --json                              Emit machine-readable JSON output\n\
         \x20 -h, --help                          Show this help"
    );
}

/// Decode a `cpu_caps` bitmask into human-readable capability names in deterministic bit order.
pub fn decode_cpu_caps(mask: u64) -> Vec<&'static str> {
    const CAPS: &[(u64, &str)] = &[
        (cpu_caps::X86_SSE4_2, "sse4.2"),
        (cpu_caps::X86_AES_NI, "aes_ni"),
        (cpu_caps::X86_PCLMULQDQ, "pclmulqdq"),
        (cpu_caps::X86_AVX2, "avx2"),
        (cpu_caps::X86_AVX512F, "avx512f"),
        (cpu_caps::X86_AVX512_VNNI, "avx512_vnni"),
        (cpu_caps::X86_AVX512_BF16, "avx512_bf16"),
        (cpu_caps::X86_AMX_TILE, "amx_tile"),
        (cpu_caps::ARM64_NEON, "neon"),
        (cpu_caps::ARM64_CRYPTO_AES, "crypto_aes"),
        (cpu_caps::ARM64_LSE, "lse"),
        (cpu_caps::ARM64_DOTPROD, "dotprod"),
        (cpu_caps::ARM64_BF16, "bf16"),
        (cpu_caps::ARM64_SVE, "sve"),
        (cpu_caps::ARM64_SVE2, "sve2"),
    ];

    CAPS.iter()
        .filter_map(|&(bit, name)| if (mask & bit) != 0 { Some(name) } else { None })
        .collect()
}

/// Format hourly millicents (`100_000` = `$1.00/hr`) cleanly, returning `"-"` when `0`.
pub fn format_hourly_millicents(millicents: u64) -> String {
    if millicents == 0 {
        return "-".to_owned();
    }
    let dollars = millicents / 100_000;
    let rem = millicents % 100_000;
    if rem.is_multiple_of(10) {
        format!("${dollars}.{:04}", rem / 10)
    } else {
        format!("${dollars}.{rem:05}")
    }
}

fn next_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, MachinesError> {
    *i += 1;
    args.get(*i)
        .cloned()
        .ok_or_else(|| MachinesError::usage(format!("{flag} requires a value")))
}

fn parse_arch(raw: &str) -> Result<&'static str, MachinesError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" => Ok(ARCH_X86_64),
        "aarch64" => Ok(ARCH_AARCH64),
        _ => Err(MachinesError::usage(format!(
            "invalid --arch `{raw}`: expected `x86_64` or `aarch64`"
        ))),
    }
}

fn parse_min_cpu_perf(raw: &str) -> Result<f32, MachinesError> {
    let val = raw.trim().parse::<f32>().map_err(|_| {
        MachinesError::usage(format!(
            "invalid --min-cpu-perf `{raw}`: expected a finite non-negative number"
        ))
    })?;
    if !val.is_finite() || val < 0.0 {
        return Err(MachinesError::usage(format!(
            "invalid --min-cpu-perf `{raw}`: expected a finite non-negative number"
        )));
    }
    Ok(val)
}

fn parse_gpu_spec(raw: &str) -> Result<(String, u16), MachinesError> {
    let trimmed = raw.trim();
    if let Some((kind_raw, count_raw)) = trimmed.split_once(':') {
        let kind = kind_raw.trim();
        if kind.is_empty() {
            return Err(MachinesError::usage(format!(
                "invalid --gpu `{raw}`: GPU kind must not be empty"
            )));
        }
        let count = count_raw.trim().parse::<u16>().map_err(|_| {
            MachinesError::usage(format!(
                "invalid --gpu `{raw}`: GPU count must be a positive integer"
            ))
        })?;
        if count == 0 {
            return Err(MachinesError::usage(format!(
                "invalid --gpu `{raw}`: GPU count must be >= 1"
            )));
        }
        Ok((kind.to_owned(), count))
    } else {
        if trimmed.is_empty() {
            return Err(MachinesError::usage(
                "invalid --gpu: GPU kind must not be empty",
            ));
        }
        Ok((trimmed.to_owned(), 1))
    }
}

fn f32_to_json(val: f32) -> JsonValue {
    let as_f64 = val
        .to_string()
        .parse::<f64>()
        .unwrap_or_else(|_| f64::from(val));
    JsonValue::Number(JsonNumber::Float(as_f64))
}

fn entry_to_json(entry: &MachineCatalogEntry) -> JsonValue {
    let mut numa = JsonObject::new();
    numa.insert(
        "nodes".into(),
        JsonValue::from(u64::from(entry.numa_topology.nodes)),
    );
    numa.insert(
        "cores_per_node".into(),
        JsonValue::from(u64::from(entry.numa_topology.cores_per_node)),
    );
    numa.insert(
        "ram_mib_per_node".into(),
        JsonValue::from(entry.numa_topology.ram_mib_per_node),
    );
    numa.insert(
        "chiplets_per_node".into(),
        JsonValue::from(u64::from(entry.numa_topology.chiplets_per_node)),
    );
    numa.insert(
        "total_chiplets".into(),
        JsonValue::from(u64::from(entry.numa_topology.total_chiplets())),
    );

    let caps: Vec<JsonValue> = decode_cpu_caps(entry.cpu_caps_mask)
        .into_iter()
        .map(JsonValue::from)
        .collect();

    let mut obj = JsonObject::new();
    obj.insert(
        "machine_type".into(),
        JsonValue::from(entry.profile.machine_type.as_str()),
    );
    obj.insert("provider".into(), JsonValue::from(entry.provider.as_str()));
    obj.insert("arch".into(), JsonValue::from(entry.profile.arch.as_str()));
    obj.insert(
        "cpu_millis".into(),
        JsonValue::from(entry.profile.cpu_millis),
    );
    obj.insert("vcpus".into(), JsonValue::from(entry.vcpus()));
    obj.insert("ram_mib".into(), JsonValue::from(entry.profile.ram_mib));
    obj.insert("disk_mib".into(), JsonValue::from(entry.profile.disk_mib));
    obj.insert(
        "cpu_perf_score".into(),
        f32_to_json(entry.profile.cpu_perf_score),
    );
    obj.insert(
        "cpu_class".into(),
        JsonValue::from(entry.cpu_class.as_str()),
    );
    obj.insert("cpu_caps_mask".into(), JsonValue::from(entry.cpu_caps_mask));
    obj.insert("cpu_caps".into(), JsonValue::Array(caps));
    obj.insert("numa".into(), JsonValue::Object(numa));
    obj.insert(
        "gpu_kind".into(),
        match &entry.profile.gpu_kind {
            Some(kind) => JsonValue::from(kind.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "gpu_count".into(),
        JsonValue::from(u64::from(entry.profile.gpu_count)),
    );
    obj.insert(
        "sensitive_pool_eligible".into(),
        JsonValue::from(entry.sensitive_pool_eligible),
    );
    obj.insert(
        "hourly_on_demand_millicents".into(),
        JsonValue::from(entry.hourly_on_demand_millicents),
    );
    obj.insert(
        "hourly_spot_millicents".into(),
        JsonValue::from(entry.hourly_spot_millicents),
    );
    JsonValue::Object(obj)
}

fn format_gpu_cell(entry: &MachineCatalogEntry) -> String {
    match (&entry.profile.gpu_kind, entry.profile.gpu_count) {
        (Some(kind), count) if count > 0 => format!("{count}x {kind}"),
        _ => "-".to_owned(),
    }
}

fn render_machines_table(entries: &[&MachineCatalogEntry]) -> String {
    const HEADERS: [&str; 12] = [
        "MACHINE_TYPE",
        "PROVIDER",
        "ARCH",
        "VCPU",
        "RAM_MIB",
        "DISK_MIB",
        "CPU_CLASS",
        "PERF",
        "GPU",
        "SENSITIVE",
        "OD_$/HR",
        "SPOT_$/HR",
    ];

    let rows: Vec<[String; 12]> = entries
        .iter()
        .map(|e| {
            [
                e.profile.machine_type.clone(),
                e.provider.as_str().to_owned(),
                e.profile.arch.clone(),
                e.vcpus().to_string(),
                e.profile.ram_mib.to_string(),
                e.profile.disk_mib.to_string(),
                e.cpu_class.clone(),
                format!("{:.2}", e.profile.cpu_perf_score),
                format_gpu_cell(e),
                if e.sensitive_pool_eligible {
                    "yes".to_owned()
                } else {
                    "no".to_owned()
                },
                format_hourly_millicents(e.hourly_on_demand_millicents),
                format_hourly_millicents(e.hourly_spot_millicents),
            ]
        })
        .collect();

    let mut widths = [0usize; 12];
    for (col, header) in HEADERS.iter().enumerate() {
        widths[col] = header.len();
    }
    for row in &rows {
        for (col, cell) in row.iter().enumerate() {
            widths[col] = widths[col].max(cell.len());
        }
    }

    let mut out = String::new();
    let write_row = |buf: &mut String, cols: &[&str; 12]| {
        let mut line = String::new();
        for (idx, cell) in cols.iter().enumerate() {
            if idx > 0 {
                line.push_str("  ");
            }
            if idx + 1 == cols.len() {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<width$}", width = widths[idx]);
            }
        }
        buf.push_str(line.trim_end());
        buf.push('\n');
    };

    write_row(&mut out, &HEADERS);
    for row in &rows {
        let refs: [&str; 12] = std::array::from_fn(|i| row[i].as_str());
        write_row(&mut out, &refs);
    }
    out
}

fn load_registry(catalog_path: Option<&Path>) -> Result<MachineRegistry, MachinesError> {
    let Some(path) = catalog_path else {
        return Ok(MachineRegistry::builtin());
    };
    let raw = fs::read_to_string(path).map_err(|e| {
        MachinesError::usage(format!(
            "failed to read catalog file `{}`: {e}",
            path.display()
        ))
    })?;
    let snapshot = MachineCatalogSnapshot::from_json(&raw).map_err(|e| {
        MachinesError::usage(format!(
            "invalid catalog snapshot `{}`: {e}",
            path.display()
        ))
    })?;
    snapshot.into_registry().map_err(|e| {
        MachinesError::usage(format!(
            "invalid catalog registry `{}`: {e}",
            path.display()
        ))
    })
}

fn cmd_ls(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut catalog_path: Option<PathBuf> = None;
    let mut query = MachineQuery::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_ls_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--catalog" => {
                catalog_path = Some(PathBuf::from(next_value(args, &mut i, "--catalog")?))
            }
            "--provider" => {
                let raw = next_value(args, &mut i, "--provider")?;
                let provider = CloudProvider::from_str(&raw).map_err(|_| {
                    MachinesError::usage(format!(
                        "invalid --provider `{raw}`: expected `aws`, `gcp`, or `bare-metal`"
                    ))
                })?;
                query = query.with_provider(provider);
            }
            "--arch" => {
                let raw = next_value(args, &mut i, "--arch")?;
                query = query.with_arch(parse_arch(&raw)?);
            }
            "--min-cpu-perf" => {
                let raw = next_value(args, &mut i, "--min-cpu-perf")?;
                query = query.with_min_cpu_perf(parse_min_cpu_perf(&raw)?);
            }
            "--cpu-class" => {
                let raw = next_value(args, &mut i, "--cpu-class")?;
                if raw.trim().is_empty() {
                    return Err(MachinesError::usage("--cpu-class must not be empty"));
                }
                query = query.with_cpu_class(raw.trim().to_owned());
            }
            "--gpu" => {
                let raw = next_value(args, &mut i, "--gpu")?;
                let (kind, count) = parse_gpu_spec(&raw)?;
                query = query.with_gpu(kind, count);
            }
            "--sensitive" => {
                query = query.with_sensitive(true);
            }
            other => {
                return Err(MachinesError::usage(format!(
                    "unexpected argument for `machines ls`: `{other}` (run `rvisor machines ls --help`)"
                )));
            }
        }
        i += 1;
    }

    let registry = load_registry(catalog_path.as_deref())?;
    let matches = registry.query(&query);

    if json {
        let mut obj = JsonObject::new();
        obj.insert("count".into(), JsonValue::from(matches.len() as u64));
        obj.insert(
            "machines".into(),
            JsonValue::Array(matches.iter().map(|e| entry_to_json(e)).collect()),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else {
        print!("{}", render_machines_table(&matches));
    }

    Ok(EXIT_OK)
}

fn cmd_show(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut catalog_path: Option<PathBuf> = None;
    let mut machine_type: Option<String> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_show_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--catalog" => {
                catalog_path = Some(PathBuf::from(next_value(args, &mut i, "--catalog")?))
            }
            arg if arg.starts_with('-') => {
                return Err(MachinesError::usage(format!(
                    "unknown option for `machines show`: `{arg}` (run `rvisor machines show --help`)"
                )));
            }
            pos => {
                if machine_type.is_some() {
                    return Err(MachinesError::usage(format!(
                        "unexpected positional argument `{pos}` (expected single <machine-type>)"
                    )));
                }
                machine_type = Some(pos.to_owned());
            }
        }
        i += 1;
    }

    let Some(machine_type) = machine_type else {
        return Err(MachinesError::usage(
            "missing required <machine-type> (run `rvisor machines show --help`)",
        ));
    };

    let registry = load_registry(catalog_path.as_deref())?;
    let Some(entry) = registry.get(&machine_type) else {
        return Err(MachinesError::not_found(format!(
            "machine type `{machine_type}` not found in registry (run `rvisor machines ls` to list available types)"
        )));
    };

    if json {
        println!("{}", entry_to_json(entry).to_json_string());
    } else {
        let caps = decode_cpu_caps(entry.cpu_caps_mask);
        let caps_display = if caps.is_empty() {
            "none".to_owned()
        } else {
            caps.join(", ")
        };
        let gpu_display = match (&entry.profile.gpu_kind, entry.profile.gpu_count) {
            (Some(kind), count) if count > 0 => format!("{count}x {kind}"),
            _ => "none".to_owned(),
        };
        let od_display = format!(
            "{} ({} millicents)",
            format_hourly_millicents(entry.hourly_on_demand_millicents),
            entry.hourly_on_demand_millicents
        );
        let spot_display = if entry.hourly_spot_millicents > 0 {
            format!(
                "{} ({} millicents)",
                format_hourly_millicents(entry.hourly_spot_millicents),
                entry.hourly_spot_millicents
            )
        } else {
            "not offered (0 millicents)".to_owned()
        };

        println!("machine_type: {}", entry.profile.machine_type);
        println!("provider: {}", entry.provider);
        println!("arch: {}", entry.profile.arch);
        println!("cpu_class: {}", entry.cpu_class);
        println!("cpu_perf_score: {:.2}", entry.profile.cpu_perf_score);
        println!(
            "vcpus: {} ({} cpu_millis)",
            entry.vcpus(),
            entry.profile.cpu_millis
        );
        println!("ram_mib: {}", entry.profile.ram_mib);
        println!("disk_mib: {}", entry.profile.disk_mib);
        println!("cpu_caps_mask: 0x{:016x}", entry.cpu_caps_mask);
        println!("cpu_caps: {caps_display}");
        println!(
            "numa: nodes={} cores_per_node={} ram_mib_per_node={} chiplets_per_node={} total_chiplets={}",
            entry.numa_topology.nodes,
            entry.numa_topology.cores_per_node,
            entry.numa_topology.ram_mib_per_node,
            entry.numa_topology.chiplets_per_node,
            entry.numa_topology.total_chiplets()
        );
        println!("gpu: {gpu_display}");
        println!(
            "sensitive_pool_eligible: {}",
            if entry.sensitive_pool_eligible {
                "yes"
            } else {
                "no"
            }
        );
        println!("hourly_on_demand: {od_display}");
        println!("hourly_spot: {spot_display}");
    }

    Ok(EXIT_OK)
}

fn cpu_class_to_json(req: &CpuClassRequirement, machines: &[&MachineCatalogEntry]) -> JsonValue {
    let caps: Vec<JsonValue> = decode_cpu_caps(req.required_cpu_caps_mask)
        .into_iter()
        .map(JsonValue::from)
        .collect();
    let machine_names: Vec<JsonValue> = machines
        .iter()
        .map(|e| JsonValue::from(e.profile.machine_type.as_str()))
        .collect();

    let mut obj = JsonObject::new();
    obj.insert(
        "class_name".into(),
        JsonValue::from(req.class_name.as_str()),
    );
    obj.insert(
        "arch".into(),
        match &req.arch {
            Some(arch) => JsonValue::from(arch.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "min_cpu_perf_score".into(),
        f32_to_json(req.min_cpu_perf_score),
    );
    obj.insert(
        "required_cpu_caps_mask".into(),
        JsonValue::from(req.required_cpu_caps_mask),
    );
    obj.insert("required_cpu_caps".into(), JsonValue::Array(caps));
    obj.insert(
        "machine_count".into(),
        JsonValue::from(machine_names.len() as u64),
    );
    obj.insert("machines".into(), JsonValue::Array(machine_names));
    JsonValue::Object(obj)
}

fn cmd_cpu_class(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut catalog_path: Option<PathBuf> = None;
    let mut class_name: Option<String> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_cpu_class_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--catalog" => {
                catalog_path = Some(PathBuf::from(next_value(args, &mut i, "--catalog")?))
            }
            arg if arg.starts_with('-') => {
                return Err(MachinesError::usage(format!(
                    "unknown option for `machines cpu-class`: `{arg}` (run `rvisor machines cpu-class --help`)"
                )));
            }
            pos => {
                if class_name.is_some() {
                    return Err(MachinesError::usage(format!(
                        "unexpected positional argument `{pos}` (expected single <class-name>)"
                    )));
                }
                class_name = Some(pos.to_owned());
            }
        }
        i += 1;
    }

    let Some(class_name) = class_name else {
        return Err(MachinesError::usage(
            "missing required <class-name> (run `rvisor machines cpu-class --help`)",
        ));
    };

    let registry = load_registry(catalog_path.as_deref())?;
    let Some(req) = registry.resolve_cpu_class(&class_name) else {
        return Err(MachinesError::not_found(format!(
            "unknown cpu class `{class_name}` (valid classes: {})",
            BUILTIN_CPU_CLASSES.join(", ")
        )));
    };

    let machines = registry.query(&MachineQuery::new().with_cpu_class(&req.class_name));

    if json {
        println!("{}", cpu_class_to_json(&req, &machines).to_json_string());
    } else {
        let caps = decode_cpu_caps(req.required_cpu_caps_mask);
        let caps_display = if caps.is_empty() {
            "none".to_owned()
        } else {
            caps.join(", ")
        };
        let machines_display = if machines.is_empty() {
            "none".to_owned()
        } else {
            machines
                .iter()
                .map(|m| m.profile.machine_type.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };

        println!("class_name: {}", req.class_name);
        println!("arch: {}", req.arch.as_deref().unwrap_or("any"));
        println!("min_cpu_perf_score: {:.2}", req.min_cpu_perf_score);
        println!(
            "required_cpu_caps_mask: 0x{:016x}",
            req.required_cpu_caps_mask
        );
        println!("required_cpu_caps: {caps_display}");
        println!("machines ({}): {machines_display}", machines.len());
    }

    Ok(EXIT_OK)
}

fn cmd_check_version(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut current_raw: Option<String> = None;
    let mut target_raw: Option<String> = None;
    let mut max_skew: u64 = DEFAULT_MAX_SKEW;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_check_version_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--current" => current_raw = Some(next_value(args, &mut i, "--current")?),
            "--target" => target_raw = Some(next_value(args, &mut i, "--target")?),
            "--max-skew" => {
                let raw = next_value(args, &mut i, "--max-skew")?;
                max_skew = raw.trim().parse::<u64>().map_err(|_| {
                    MachinesError::usage(format!(
                        "invalid --max-skew `{raw}`: expected a non-negative integer"
                    ))
                })?;
            }
            other => {
                return Err(MachinesError::usage(format!(
                    "unexpected argument for `machines check-version`: `{other}` (run `rvisor machines check-version --help`)"
                )));
            }
        }
        i += 1;
    }

    let Some(current_raw) = current_raw else {
        return Err(MachinesError::usage(
            "missing required `--current <vN>` (run `rvisor machines check-version --help`)",
        ));
    };
    let Some(target_raw) = target_raw else {
        return Err(MachinesError::usage(
            "missing required `--target <vN>` (run `rvisor machines check-version --help`)",
        ));
    };

    let current = BinaryVersion::parse_tag(&current_raw)
        .map_err(|e| MachinesError::usage(format!("invalid --current `{current_raw}`: {e}")))?;
    let target = BinaryVersion::parse_tag(&target_raw)
        .map_err(|e| MachinesError::usage(format!("invalid --target `{target_raw}`: {e}")))?;

    let window = if max_skew == 1 {
        VersionRolloutWindow::n_minus_one(target)
    } else {
        let min_raw = target.raw().saturating_sub(max_skew).max(1);
        let min_supported = BinaryVersion::new(min_raw).expect("floored min_raw is always >= 1");
        VersionRolloutWindow::new(min_supported, target)
    }
    .map_err(|e| MachinesError::err(e.to_string()))?;

    let skew = current.raw().abs_diff(target.raw());
    let check_res = window.check(current);

    if json {
        let mut obj = JsonObject::new();
        obj.insert("compatible".into(), JsonValue::from(check_res.is_ok()));
        obj.insert("current".into(), JsonValue::from(current.to_string()));
        obj.insert("target".into(), JsonValue::from(target.to_string()));
        obj.insert("max_skew".into(), JsonValue::from(max_skew));
        obj.insert(
            "min_supported".into(),
            JsonValue::from(window.min_supported().to_string()),
        );
        obj.insert("skew".into(), JsonValue::from(skew));
        obj.insert(
            "error".into(),
            match &check_res {
                Ok(()) => JsonValue::Null,
                Err(e) => JsonValue::from(e.to_string()),
            },
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
        return Ok(if check_res.is_ok() {
            EXIT_OK
        } else {
            EXIT_ERROR
        });
    }

    match check_res {
        Ok(()) => {
            println!(
                "OK: current {current} is within rollout window [{}, {}] (max_skew={max_skew}, skew={skew})",
                window.min_supported(),
                window.current()
            );
            Ok(EXIT_OK)
        }
        Err(e) => Err(MachinesError::err(format!(
            "{e} (current={current}, target={target}, max_skew={max_skew})"
        ))),
    }
}

fn format_hex_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn parse_hex_32(raw: &str, field: &str) -> Result<[u8; 32], MachinesError> {
    let trimmed = raw.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MachinesError::usage(format!(
            "invalid `{field}`: expected 64-character hex SHA-256 digest"
        )));
    }
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let start = idx * 2;
        *slot = u8::from_str_radix(&trimmed[start..start + 2], 16).map_err(|_| {
            MachinesError::usage(format!(
                "invalid `{field}`: malformed hex byte at offset {start}"
            ))
        })?;
    }
    Ok(out)
}

fn parse_u64_flag(raw: &str, flag: &str) -> Result<u64, MachinesError> {
    raw.trim().parse::<u64>().map_err(|_| {
        MachinesError::usage(format!(
            "invalid {flag} `{raw}`: expected a non-negative integer"
        ))
    })
}

fn facts_to_json_fields(obj: &mut JsonObject, facts: &HostHardwareFacts) {
    let caps: Vec<JsonValue> = decode_cpu_caps(facts.observed_cpu_caps_mask)
        .into_iter()
        .map(JsonValue::from)
        .collect();

    obj.insert("arch".into(), JsonValue::from(facts.arch.as_str()));
    obj.insert("vcpus".into(), JsonValue::from(facts.observed_vcpus));
    obj.insert("ram_mib".into(), JsonValue::from(facts.observed_ram_mib));
    obj.insert("disk_mib".into(), JsonValue::from(facts.observed_disk_mib));
    obj.insert(
        "numa_nodes".into(),
        JsonValue::from(u64::from(facts.observed_numa_nodes)),
    );
    obj.insert(
        "cpu_caps_mask".into(),
        JsonValue::from(facts.observed_cpu_caps_mask),
    );
    obj.insert("cpu_caps".into(), JsonValue::Array(caps));
    obj.insert(
        "gpu_kind".into(),
        match &facts.observed_gpu_kind {
            Some(kind) => JsonValue::from(kind.as_str()),
            None => JsonValue::Null,
        },
    );
    obj.insert(
        "gpu_count".into(),
        JsonValue::from(u64::from(facts.observed_gpu_count)),
    );
}

fn print_facts_human(facts: &HostHardwareFacts) {
    let caps = decode_cpu_caps(facts.observed_cpu_caps_mask);
    let caps_display = if caps.is_empty() {
        "none".to_owned()
    } else {
        caps.join(", ")
    };
    let gpu_display = match (&facts.observed_gpu_kind, facts.observed_gpu_count) {
        (Some(kind), count) if count > 0 => format!("{count}x {kind}"),
        _ => "none".to_owned(),
    };

    println!("arch: {}", facts.arch);
    println!("vcpus: {}", facts.observed_vcpus);
    println!("ram_mib: {}", facts.observed_ram_mib);
    println!("disk_mib: {}", facts.observed_disk_mib);
    println!("numa_nodes: {}", facts.observed_numa_nodes);
    println!("cpu_caps_mask: 0x{:016x}", facts.observed_cpu_caps_mask);
    println!("cpu_caps: {caps_display}");
    println!("gpu: {gpu_display}");
}

fn verify_error_to_json(err: &HelloVerifyError) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("message".into(), JsonValue::from(err.to_string()));
    match err {
        HelloVerifyError::UnknownMachineType { machine_type } => {
            obj.insert("kind".into(), JsonValue::from("unknown_machine_type"));
            obj.insert(
                "machine_type".into(),
                JsonValue::from(machine_type.as_str()),
            );
        }
        HelloVerifyError::ArchMismatch { expected, observed } => {
            obj.insert("kind".into(), JsonValue::from("arch_mismatch"));
            obj.insert("expected".into(), JsonValue::from(expected.as_str()));
            obj.insert("observed".into(), JsonValue::from(observed.as_str()));
        }
        HelloVerifyError::CpuCountMismatch {
            expected_vcpus,
            observed_vcpus,
        } => {
            obj.insert("kind".into(), JsonValue::from("cpu_count_mismatch"));
            obj.insert("expected_vcpus".into(), JsonValue::from(*expected_vcpus));
            obj.insert("observed_vcpus".into(), JsonValue::from(*observed_vcpus));
        }
        HelloVerifyError::RamOutOfBounds {
            expected_mib,
            min_allowed_mib,
            max_allowed_mib,
            observed_mib,
        } => {
            obj.insert("kind".into(), JsonValue::from("ram_out_of_bounds"));
            obj.insert("expected_mib".into(), JsonValue::from(*expected_mib));
            obj.insert("min_allowed_mib".into(), JsonValue::from(*min_allowed_mib));
            obj.insert("max_allowed_mib".into(), JsonValue::from(*max_allowed_mib));
            obj.insert("observed_mib".into(), JsonValue::from(*observed_mib));
        }
        HelloVerifyError::DiskOutOfBounds {
            expected_mib,
            min_allowed_mib,
            max_allowed_mib,
            observed_mib,
        } => {
            obj.insert("kind".into(), JsonValue::from("disk_out_of_bounds"));
            obj.insert("expected_mib".into(), JsonValue::from(*expected_mib));
            obj.insert("min_allowed_mib".into(), JsonValue::from(*min_allowed_mib));
            obj.insert("max_allowed_mib".into(), JsonValue::from(*max_allowed_mib));
            obj.insert("observed_mib".into(), JsonValue::from(*observed_mib));
        }
        HelloVerifyError::MissingCpuCaps {
            required_mask,
            observed_mask,
            missing_mask,
        } => {
            obj.insert("kind".into(), JsonValue::from("missing_cpu_caps"));
            obj.insert("required_mask".into(), JsonValue::from(*required_mask));
            obj.insert("observed_mask".into(), JsonValue::from(*observed_mask));
            obj.insert("missing_mask".into(), JsonValue::from(*missing_mask));
            let missing_caps: Vec<JsonValue> = decode_cpu_caps(*missing_mask)
                .into_iter()
                .map(JsonValue::from)
                .collect();
            obj.insert("missing_caps".into(), JsonValue::Array(missing_caps));
        }
        HelloVerifyError::NumaMismatch {
            expected_nodes,
            observed_nodes,
            strict,
        } => {
            obj.insert("kind".into(), JsonValue::from("numa_mismatch"));
            obj.insert(
                "expected_nodes".into(),
                JsonValue::from(u64::from(*expected_nodes)),
            );
            obj.insert(
                "observed_nodes".into(),
                JsonValue::from(u64::from(*observed_nodes)),
            );
            obj.insert("strict".into(), JsonValue::from(*strict));
        }
        HelloVerifyError::GpuMismatch {
            expected_kind,
            expected_count,
            observed_kind,
            observed_count,
        } => {
            obj.insert("kind".into(), JsonValue::from("gpu_mismatch"));
            obj.insert(
                "expected_kind".into(),
                match expected_kind {
                    Some(k) => JsonValue::from(k.as_str()),
                    None => JsonValue::Null,
                },
            );
            obj.insert(
                "expected_count".into(),
                JsonValue::from(u64::from(*expected_count)),
            );
            obj.insert(
                "observed_kind".into(),
                match observed_kind {
                    Some(k) => JsonValue::from(k.as_str()),
                    None => JsonValue::Null,
                },
            );
            obj.insert(
                "observed_count".into(),
                JsonValue::from(u64::from(*observed_count)),
            );
        }
        HelloVerifyError::UnsupportedBinaryVersion {
            observed,
            min_supported,
            max_supported,
        } => {
            obj.insert("kind".into(), JsonValue::from("unsupported_binary_version"));
            obj.insert("observed".into(), JsonValue::from(observed.to_string()));
            obj.insert(
                "min_supported".into(),
                match min_supported {
                    Some(v) => JsonValue::from(v.to_string()),
                    None => JsonValue::Null,
                },
            );
            obj.insert(
                "max_supported".into(),
                match max_supported {
                    Some(v) => JsonValue::from(v.to_string()),
                    None => JsonValue::Null,
                },
            );
        }
    }
    JsonValue::Object(obj)
}

fn format_verify_error_human(err: &HelloVerifyError) -> String {
    match err {
        HelloVerifyError::MissingCpuCaps { missing_mask, .. } => {
            let missing_names = decode_cpu_caps(*missing_mask);
            if missing_names.is_empty() {
                err.to_string()
            } else {
                format!("{err} (missing flags: {})", missing_names.join(", "))
            }
        }
        _ => err.to_string(),
    }
}

fn cmd_probe(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut verify_target: Option<String> = None;
    let mut catalog_path: Option<PathBuf> = None;
    let mut sysfs_root: Option<PathBuf> = None;
    let mut proc_root: Option<PathBuf> = None;
    let mut arch_override: Option<&'static str> = None;
    let mut disk_mib_override: Option<u64> = None;
    let mut binary_version = BinaryVersion(1);
    let mut strict_numa = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_probe_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--verify" => {
                let raw = next_value(args, &mut i, "--verify")?;
                if raw.trim().is_empty() {
                    return Err(MachinesError::usage("--verify must not be empty"));
                }
                verify_target = Some(raw.trim().to_owned());
            }
            "--catalog" => {
                catalog_path = Some(PathBuf::from(next_value(args, &mut i, "--catalog")?))
            }
            "--sysfs-root" => {
                sysfs_root = Some(PathBuf::from(next_value(args, &mut i, "--sysfs-root")?));
            }
            "--proc-root" => {
                proc_root = Some(PathBuf::from(next_value(args, &mut i, "--proc-root")?));
            }
            "--arch" => {
                let raw = next_value(args, &mut i, "--arch")?;
                arch_override = Some(parse_arch(&raw)?);
            }
            "--disk-mib" => {
                let raw = next_value(args, &mut i, "--disk-mib")?;
                disk_mib_override = Some(parse_u64_flag(&raw, "--disk-mib")?);
            }
            "--binary-version" => {
                let raw = next_value(args, &mut i, "--binary-version")?;
                binary_version = BinaryVersion::parse_tag(&raw).map_err(|e| {
                    MachinesError::usage(format!("invalid --binary-version `{raw}`: {e}"))
                })?;
            }
            "--strict-numa" => strict_numa = true,
            other => {
                return Err(MachinesError::usage(format!(
                    "unexpected argument for `machines probe`: `{other}` (run `rvisor machines probe --help`)"
                )));
            }
        }
        i += 1;
    }

    let machine_type_label = verify_target
        .clone()
        .unwrap_or_else(|| "local-host".to_owned());

    let facts = if sysfs_root.is_none() && proc_root.is_none() {
        #[cfg(target_os = "linux")]
        {
            if arch_override.is_none() && disk_mib_override.is_none() {
                collect_linux_host_facts(&machine_type_label, binary_version)
            } else {
                let mut paths = SysfsProbePaths::linux_default();
                if let Some(arch) = arch_override {
                    paths = paths.with_arch(arch);
                }
                if let Some(disk_mib) = disk_mib_override {
                    paths = paths.with_ephemeral_disk_mib(disk_mib);
                }
                collect_host_hardware_facts(&machine_type_label, binary_version, &paths)
            }
            .map_err(|e| MachinesError::err(format!("host hardware probe failed: {e}")))?
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                &machine_type_label,
                binary_version,
                arch_override,
                disk_mib_override,
            );
            return Err(MachinesError::err(
                "live host probing requires Linux `/proc` and `/sys`; pass `--sysfs-root <dir>` and `--proc-root <dir>` to probe a fixture directory",
            ));
        }
    } else {
        #[cfg(not(target_os = "linux"))]
        let (proc_dir, sys_dir) = match (proc_root, sysfs_root) {
            (Some(p), Some(s)) => (p, s),
            _ => {
                return Err(MachinesError::usage(
                    "both `--sysfs-root` and `--proc-root` are required on non-Linux hosts",
                ));
            }
        };
        #[cfg(target_os = "linux")]
        let (proc_dir, sys_dir) = (
            proc_root.unwrap_or_else(|| PathBuf::from("/proc")),
            sysfs_root.unwrap_or_else(|| PathBuf::from("/sys")),
        );

        let mut paths = SysfsProbePaths::from_roots(proc_dir, sys_dir);
        if let Some(arch) = arch_override {
            paths = paths.with_arch(arch);
        }
        if let Some(disk_mib) = disk_mib_override {
            paths = paths.with_ephemeral_disk_mib(disk_mib);
        }
        collect_host_hardware_facts(&machine_type_label, binary_version, &paths)
            .map_err(|e| MachinesError::err(format!("host hardware probe failed: {e}")))?
    };

    let Some(target_machine_type) = verify_target else {
        if json {
            let mut obj = JsonObject::new();
            facts_to_json_fields(&mut obj, &facts);
            println!("{}", JsonValue::Object(obj).to_json_string());
        } else {
            print_facts_human(&facts);
        }
        return Ok(EXIT_OK);
    };

    let registry = load_registry(catalog_path.as_deref())?;
    let tolerances = VerifyTolerances::default().with_strict_numa(strict_numa);

    match registry.verify_hello_facts(&facts, &tolerances) {
        Ok(verified) => {
            let digest_hex = format_hex_32(&verified.registry_digest);
            if json {
                let mut obj = JsonObject::new();
                facts_to_json_fields(&mut obj, &facts);
                obj.insert(
                    "machine_type".into(),
                    JsonValue::from(verified.entry.machine_type()),
                );
                obj.insert("verified".into(), JsonValue::from(true));
                obj.insert("registry_digest".into(), JsonValue::from(digest_hex));
                obj.insert("profile".into(), entry_to_json(&verified.entry));
                obj.insert("mismatch".into(), JsonValue::Null);
                println!("{}", JsonValue::Object(obj).to_json_string());
            } else {
                print_facts_human(&facts);
                println!(
                    "verify: PASS (machine_type={}, provider={}, cpu_class={}, registry_digest={digest_hex})",
                    verified.entry.machine_type(),
                    verified.entry.provider,
                    verified.entry.cpu_class,
                );
            }
            Ok(EXIT_OK)
        }
        Err(HelloVerifyError::UnknownMachineType { machine_type }) => {
            Err(MachinesError::not_found(format!(
                "machine type `{machine_type}` not found in registry (run `rvisor machines ls` to list available types)"
            )))
        }
        Err(verify_err) => {
            if json {
                let mut obj = JsonObject::new();
                facts_to_json_fields(&mut obj, &facts);
                obj.insert(
                    "machine_type".into(),
                    JsonValue::from(target_machine_type.as_str()),
                );
                obj.insert("verified".into(), JsonValue::from(false));
                obj.insert("mismatch".into(), verify_error_to_json(&verify_err));
                println!("{}", JsonValue::Object(obj).to_json_string());
                Ok(EXIT_ERROR)
            } else {
                print_facts_human(&facts);
                Err(MachinesError::err(format!(
                    "verification failed against `{target_machine_type}`: {}",
                    format_verify_error_human(&verify_err)
                )))
            }
        }
    }
}

fn json_req_str<'a>(obj: &'a JsonObject, key: &str, ctx: &str) -> Result<&'a str, MachinesError> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .ok_or_else(|| MachinesError::usage(format!("{ctx}: missing or non-string field `{key}`")))
}

fn json_req_u64(obj: &JsonObject, key: &str, ctx: &str) -> Result<u64, MachinesError> {
    obj.get(key).and_then(JsonValue::as_u64).ok_or_else(|| {
        MachinesError::usage(format!(
            "{ctx}: missing or non-unsigned-integer field `{key}`"
        ))
    })
}

fn json_req_binary_version(
    obj: &JsonObject,
    key: &str,
    ctx: &str,
) -> Result<BinaryVersion, MachinesError> {
    let val = obj
        .get(key)
        .ok_or_else(|| MachinesError::usage(format!("{ctx}: missing required field `{key}`")))?;
    if let Some(s) = val.as_str() {
        BinaryVersion::parse_tag(s)
            .map_err(|e| MachinesError::usage(format!("{ctx}: invalid `{key}` tag `{s}`: {e}")))
    } else if let Some(n) = val.as_u64() {
        BinaryVersion::new(n).ok_or_else(|| {
            MachinesError::usage(format!("{ctx}: invalid `{key}` version {n}: must be >= 1"))
        })
    } else {
        Err(MachinesError::usage(format!(
            "{ctx}: field `{key}` must be a `vN` string or positive integer"
        )))
    }
}

fn parse_manifest_json(val: &JsonValue, ctx: &str) -> Result<AmiManifest, MachinesError> {
    let obj = val
        .as_object()
        .ok_or_else(|| MachinesError::usage(format!("{ctx}: `manifest` must be a JSON object")))?;

    let ami_id = json_req_str(obj, "ami_id", ctx)?.to_owned();
    let region = json_req_str(obj, "region", ctx)?.to_owned();
    let arch = json_req_str(obj, "arch", ctx)?.to_owned();
    let kernel_version = json_req_str(obj, "kernel_version", ctx)?.to_owned();
    let worker_version = json_req_binary_version(obj, "worker_version", ctx)?;
    let warden_version = json_req_binary_version(obj, "warden_version", ctx)?;
    let rootfs_sha256 = parse_hex_32(json_req_str(obj, "rootfs_sha256", ctx)?, "rootfs_sha256")?;
    let registry_digest = parse_hex_32(
        json_req_str(obj, "registry_digest", ctx)?,
        "registry_digest",
    )?;

    let kernel_cmdline = match obj.get("kernel_cmdline") {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                MachinesError::usage(format!(
                    "{ctx}: `kernel_cmdline` must be an array of strings"
                ))
            })?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    MachinesError::usage(format!("{ctx}: `kernel_cmdline` entries must be strings"))
                })?;
                out.push(s.to_owned());
            }
            out
        }
    };

    let sysctl_profile = match obj.get("sysctl_profile") {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(JsonValue::Object(map)) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let val_str = v.as_str().ok_or_else(|| {
                    MachinesError::usage(format!(
                        "{ctx}: `sysctl_profile.{k}` value must be a string"
                    ))
                })?;
                out.push((k.clone(), val_str.to_owned()));
            }
            out
        }
        Some(JsonValue::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for pair in arr {
                let items = pair.as_array().ok_or_else(|| {
                    MachinesError::usage(format!(
                        "{ctx}: `sysctl_profile` array entries must be [key, value] pairs"
                    ))
                })?;
                if items.len() != 2 {
                    return Err(MachinesError::usage(format!(
                        "{ctx}: `sysctl_profile` pair must have length 2"
                    )));
                }
                let k = items[0].as_str().ok_or_else(|| {
                    MachinesError::usage(format!("{ctx}: `sysctl_profile` key must be a string"))
                })?;
                let v = items[1].as_str().ok_or_else(|| {
                    MachinesError::usage(format!("{ctx}: `sysctl_profile` value must be a string"))
                })?;
                out.push((k.to_owned(), v.to_owned()));
            }
            out
        }
        Some(_) => {
            return Err(MachinesError::usage(format!(
                "{ctx}: `sysctl_profile` must be an object or array of [key, value] pairs"
            )));
        }
    };

    let mut host_features = HostFeatures::NONE;
    match obj.get("host_features") {
        None | Some(JsonValue::Null) => {}
        Some(v) => {
            let arr = v.as_array().ok_or_else(|| {
                MachinesError::usage(format!(
                    "{ctx}: `host_features` must be an array of strings"
                ))
            })?;
            for item in arr {
                let name = item.as_str().ok_or_else(|| {
                    MachinesError::usage(format!("{ctx}: `host_features` entries must be strings"))
                })?;
                let feature = HostFeatures::from_name(name).ok_or_else(|| {
                    MachinesError::usage(format!("{ctx}: unknown `host_features` entry `{name}`"))
                })?;
                host_features = host_features.with(feature);
            }
        }
    }

    Ok(AmiManifest {
        ami_id,
        region,
        arch,
        kernel_version,
        worker_version,
        warden_version,
        rootfs_sha256,
        kernel_cmdline,
        sysctl_profile,
        registry_digest,
        host_features,
    })
}

fn parse_stage_percentiles_json(
    obj: &JsonObject,
    key: &str,
    ctx: &str,
) -> Result<StagePercentiles, MachinesError> {
    let stage_obj = obj.get(key).and_then(JsonValue::as_object).ok_or_else(|| {
        MachinesError::usage(format!("{ctx}: missing or non-object stage `{key}`"))
    })?;
    let stage_ctx = format!("{ctx}.{key}");
    Ok(StagePercentiles {
        p50_ms: json_req_u64(stage_obj, "p50_ms", &stage_ctx)?,
        p95_ms: json_req_u64(stage_obj, "p95_ms", &stage_ctx)?,
        max_ms: json_req_u64(stage_obj, "max_ms", &stage_ctx)?,
    })
}

fn parse_boot_summary_json(val: &JsonValue, ctx: &str) -> Result<BootSummary, MachinesError> {
    let obj = val
        .as_object()
        .ok_or_else(|| MachinesError::usage(format!("{ctx}: `summary` must be a JSON object")))?;
    let sample_count_u64 = json_req_u64(obj, "sample_count", ctx)?;
    let sample_count = usize::try_from(sample_count_u64)
        .map_err(|_| MachinesError::usage(format!("{ctx}: `sample_count` overflows usize")))?;
    Ok(BootSummary {
        sample_count,
        instance_launch: parse_stage_percentiles_json(obj, "instance_launch", ctx)?,
        kernel_boot: parse_stage_percentiles_json(obj, "kernel_boot", ctx)?,
        init_to_worker: parse_stage_percentiles_json(obj, "init_to_worker", ctx)?,
        svid_attest: parse_stage_percentiles_json(obj, "svid_attest", ctx)?,
        hello_join: parse_stage_percentiles_json(obj, "hello_join", ctx)?,
        first_job_ready: parse_stage_percentiles_json(obj, "first_job_ready", ctx)?,
        total: parse_stage_percentiles_json(obj, "total", ctx)?,
    })
}

fn parse_boot_traces_json(val: &JsonValue, ctx: &str) -> Result<BootSummary, MachinesError> {
    let arr = val
        .as_array()
        .ok_or_else(|| MachinesError::usage(format!("{ctx}: `traces` must be a JSON array")))?;
    let mut traces = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| {
            MachinesError::usage(format!("{ctx}: `traces[{idx}]` must be a JSON object"))
        })?;
        let item_ctx = format!("{ctx}.traces[{idx}]");
        traces.push(BootTrace {
            instance_launch_ms: json_req_u64(obj, "instance_launch_ms", &item_ctx)?,
            kernel_boot_ms: json_req_u64(obj, "kernel_boot_ms", &item_ctx)?,
            init_to_worker_ms: json_req_u64(obj, "init_to_worker_ms", &item_ctx)?,
            svid_attest_ms: json_req_u64(obj, "svid_attest_ms", &item_ctx)?,
            hello_join_ms: json_req_u64(obj, "hello_join_ms", &item_ctx)?,
            first_job_ready_ms: json_req_u64(obj, "first_job_ready_ms", &item_ctx)?,
        });
    }
    BootTrace::summarize(&traces).ok_or_else(|| {
        MachinesError::usage(format!("{ctx}: `traces` must contain at least one sample"))
    })
}

fn load_hillclimb_input(
    path: &Path,
    label: &str,
) -> Result<(AmiManifest, BootSummary), MachinesError> {
    let raw = fs::read_to_string(path).map_err(|e| {
        MachinesError::usage(format!(
            "failed to read {label} file `{}`: {e}",
            path.display()
        ))
    })?;
    let val = parse_json(&raw).map_err(|e| {
        MachinesError::usage(format!(
            "failed to parse {label} JSON `{}`: {e}",
            path.display()
        ))
    })?;
    let obj = val.as_object().ok_or_else(|| {
        MachinesError::usage(format!("{label}: root JSON value must be an object"))
    })?;

    let manifest_val = obj
        .get("manifest")
        .ok_or_else(|| MachinesError::usage(format!("{label}: missing required `manifest`")))?;
    let manifest = parse_manifest_json(manifest_val, label)?;

    let summary = match (obj.get("summary"), obj.get("traces")) {
        (Some(summary_val), None) => parse_boot_summary_json(summary_val, label)?,
        (None, Some(traces_val)) => parse_boot_traces_json(traces_val, label)?,
        (Some(_), Some(_)) => {
            return Err(MachinesError::usage(format!(
                "{label}: specify either `summary` or `traces`, not both"
            )));
        }
        (None, None) => {
            return Err(MachinesError::usage(format!(
                "{label}: missing required `summary` object or `traces` array"
            )));
        }
    };

    Ok((manifest, summary))
}

fn load_budget_override(path: &Path) -> Result<BootStageBudget, MachinesError> {
    let raw = fs::read_to_string(path).map_err(|e| {
        MachinesError::usage(format!(
            "failed to read budget file `{}`: {e}",
            path.display()
        ))
    })?;
    let val = parse_json(&raw).map_err(|e| {
        MachinesError::usage(format!(
            "failed to parse budget JSON `{}`: {e}",
            path.display()
        ))
    })?;
    let obj = val
        .as_object()
        .ok_or_else(|| MachinesError::usage("budget: root JSON value must be an object"))?;

    let mut budget = BootStageBudget::default();
    for (k, v) in obj {
        let ms = v.as_u64().ok_or_else(|| {
            MachinesError::usage(format!("budget: `{k}` must be a non-negative integer"))
        })?;
        match k.as_str() {
            "max_instance_launch_ms" => budget.max_instance_launch_ms = ms,
            "max_kernel_boot_ms" => budget.max_kernel_boot_ms = ms,
            "max_init_to_worker_ms" => budget.max_init_to_worker_ms = ms,
            "max_svid_attest_ms" => budget.max_svid_attest_ms = ms,
            "max_hello_join_ms" => budget.max_hello_join_ms = ms,
            "max_first_job_ready_ms" => budget.max_first_job_ready_ms = ms,
            "max_total_ms" => budget.max_total_ms = ms,
            other => {
                return Err(MachinesError::usage(format!(
                    "budget: unknown field `{other}`"
                )));
            }
        }
    }
    Ok(budget)
}

fn hillclimb_report_to_json(report: &HillclimbReport) -> JsonValue {
    let stage_deltas: Vec<JsonValue> = report
        .stage_deltas
        .iter()
        .map(|d| {
            let mut s = JsonObject::new();
            s.insert("stage".into(), JsonValue::from(d.stage.as_str()));
            s.insert("baseline_p50_ms".into(), JsonValue::from(d.baseline_p50_ms));
            s.insert(
                "candidate_p50_ms".into(),
                JsonValue::from(d.candidate_p50_ms),
            );
            s.insert("delta_p50_ms".into(), JsonValue::from(d.delta_p50_ms));
            s.insert("baseline_p95_ms".into(), JsonValue::from(d.baseline_p95_ms));
            s.insert(
                "candidate_p95_ms".into(),
                JsonValue::from(d.candidate_p95_ms),
            );
            s.insert("delta_p95_ms".into(), JsonValue::from(d.delta_p95_ms));
            s.insert("regressed".into(), JsonValue::from(d.regressed));
            JsonValue::Object(s)
        })
        .collect();

    let top_bottlenecks: Vec<JsonValue> = report
        .top_bottlenecks(3)
        .into_iter()
        .map(|(stage, candidate_p95_ms)| {
            let mut b = JsonObject::new();
            b.insert("stage".into(), JsonValue::from(stage.as_str()));
            b.insert("candidate_p95_ms".into(), JsonValue::from(candidate_p95_ms));
            JsonValue::Object(b)
        })
        .collect();

    let budget_violations: Vec<JsonValue> = report
        .budget_violations
        .iter()
        .map(|v| {
            let mut bv = JsonObject::new();
            bv.insert("stage".into(), JsonValue::from(v.stage.as_str()));
            bv.insert("observed_ms".into(), JsonValue::from(v.observed_ms));
            bv.insert("budget_ms".into(), JsonValue::from(v.budget_ms));
            JsonValue::Object(bv)
        })
        .collect();

    let reasons: Vec<JsonValue> = report
        .reasons
        .iter()
        .map(|r| JsonValue::from(r.as_str()))
        .collect();

    let mut obj = JsonObject::new();
    obj.insert("verdict".into(), JsonValue::from(report.verdict.as_str()));
    obj.insert(
        "baseline_ami_id".into(),
        JsonValue::from(report.baseline_ami_id.as_str()),
    );
    obj.insert(
        "candidate_ami_id".into(),
        JsonValue::from(report.candidate_ami_id.as_str()),
    );
    obj.insert(
        "baseline_digest".into(),
        JsonValue::from(format_hex_32(&report.baseline_digest)),
    );
    obj.insert(
        "candidate_digest".into(),
        JsonValue::from(format_hex_32(&report.candidate_digest)),
    );
    obj.insert(
        "baseline_total_p50_ms".into(),
        JsonValue::from(report.baseline_total_p50_ms),
    );
    obj.insert(
        "candidate_total_p50_ms".into(),
        JsonValue::from(report.candidate_total_p50_ms),
    );
    obj.insert(
        "delta_total_p50_ms".into(),
        JsonValue::from(report.delta_total_p50_ms),
    );
    obj.insert(
        "baseline_total_p95_ms".into(),
        JsonValue::from(report.baseline_total_p95_ms),
    );
    obj.insert(
        "candidate_total_p95_ms".into(),
        JsonValue::from(report.candidate_total_p95_ms),
    );
    obj.insert(
        "delta_total_p95_ms".into(),
        JsonValue::from(report.delta_total_p95_ms),
    );
    obj.insert("stage_deltas".into(), JsonValue::Array(stage_deltas));
    obj.insert("top_bottlenecks".into(), JsonValue::Array(top_bottlenecks));
    obj.insert(
        "budget_violations".into(),
        JsonValue::Array(budget_violations),
    );
    obj.insert("reasons".into(), JsonValue::Array(reasons));
    JsonValue::Object(obj)
}

fn render_hillclimb_human(report: &HillclimbReport) -> String {
    const HEADERS: [&str; 8] = [
        "STAGE",
        "BASE_P50",
        "CAND_P50",
        "DELTA_P50",
        "BASE_P95",
        "CAND_P95",
        "DELTA_P95",
        "STATUS",
    ];

    let mut rows: Vec<[String; 8]> = report
        .stage_deltas
        .iter()
        .map(|d| {
            [
                d.stage.as_str().to_owned(),
                format!("{}ms", d.baseline_p50_ms),
                format!("{}ms", d.candidate_p50_ms),
                format!("{:+}ms", d.delta_p50_ms),
                format!("{}ms", d.baseline_p95_ms),
                format!("{}ms", d.candidate_p95_ms),
                format!("{:+}ms", d.delta_p95_ms),
                if d.regressed {
                    "REGRESSED".to_owned()
                } else {
                    "ok".to_owned()
                },
            ]
        })
        .collect();
    rows.push([
        "total".to_owned(),
        format!("{}ms", report.baseline_total_p50_ms),
        format!("{}ms", report.candidate_total_p50_ms),
        format!("{:+}ms", report.delta_total_p50_ms),
        format!("{}ms", report.baseline_total_p95_ms),
        format!("{}ms", report.candidate_total_p95_ms),
        format!("{:+}ms", report.delta_total_p95_ms),
        report.verdict.as_str().to_ascii_uppercase(),
    ]);

    let mut widths = [0usize; 8];
    for (col, header) in HEADERS.iter().enumerate() {
        widths[col] = header.len();
    }
    for row in &rows {
        for (col, cell) in row.iter().enumerate() {
            widths[col] = widths[col].max(cell.len());
        }
    }

    let mut out = String::new();
    let _ = writeln!(out, "baseline: {}", report.baseline_ami_id);
    let _ = writeln!(out, "candidate: {}", report.candidate_ami_id);
    let _ = writeln!(
        out,
        "verdict: {}",
        report.verdict.as_str().to_ascii_uppercase()
    );
    out.push('\n');

    let write_row = |buf: &mut String, cols: &[&str; 8]| {
        let mut line = String::new();
        for (idx, cell) in cols.iter().enumerate() {
            if idx > 0 {
                line.push_str("  ");
            }
            if idx + 1 == cols.len() {
                line.push_str(cell);
            } else {
                let _ = write!(line, "{cell:<width$}", width = widths[idx]);
            }
        }
        buf.push_str(line.trim_end());
        buf.push('\n');
    };

    write_row(&mut out, &HEADERS);
    for row in &rows {
        let refs: [&str; 8] = std::array::from_fn(|i| row[i].as_str());
        write_row(&mut out, &refs);
    }

    let bottlenecks = report.top_bottlenecks(3);
    if !bottlenecks.is_empty() {
        let formatted: Vec<String> = bottlenecks
            .into_iter()
            .map(|(stage, ms)| format!("{stage}={ms}ms"))
            .collect();
        let _ = writeln!(out, "\ntop_bottlenecks: {}", formatted.join(", "));
    }

    if !report.reasons.is_empty() {
        out.push_str("reasons:\n");
        for reason in &report.reasons {
            let _ = writeln!(out, "  - {reason}");
        }
    }

    out
}

fn cmd_hillclimb(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut markdown = false;
    let mut baseline_path: Option<PathBuf> = None;
    let mut candidate_path: Option<PathBuf> = None;
    let mut budget_path: Option<PathBuf> = None;
    let mut policy = HillclimbPolicy::default();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_hillclimb_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
            "--markdown" => markdown = true,
            "--baseline" => {
                baseline_path = Some(PathBuf::from(next_value(args, &mut i, "--baseline")?));
            }
            "--candidate" => {
                candidate_path = Some(PathBuf::from(next_value(args, &mut i, "--candidate")?));
            }
            "--budget" => {
                budget_path = Some(PathBuf::from(next_value(args, &mut i, "--budget")?));
            }
            "--max-stage-p95-regression-ms" => {
                let raw = next_value(args, &mut i, "--max-stage-p95-regression-ms")?;
                policy.max_stage_p95_regression_ms =
                    parse_u64_flag(&raw, "--max-stage-p95-regression-ms")?;
            }
            "--max-total-p95-regression-ms" => {
                let raw = next_value(args, &mut i, "--max-total-p95-regression-ms")?;
                policy.max_total_p95_regression_ms =
                    parse_u64_flag(&raw, "--max-total-p95-regression-ms")?;
            }
            "--min-total-p95-improvement-ms" => {
                let raw = next_value(args, &mut i, "--min-total-p95-improvement-ms")?;
                policy.min_total_p95_improvement_ms =
                    parse_u64_flag(&raw, "--min-total-p95-improvement-ms")?;
            }
            "--allow-budget-violations" => policy.require_budget_pass = false,
            "--allow-cross-arch-region" => policy.require_same_arch_and_region = false,
            other => {
                return Err(MachinesError::usage(format!(
                    "unexpected argument for `machines hillclimb`: `{other}` (run `rvisor machines hillclimb --help`)"
                )));
            }
        }
        i += 1;
    }

    let Some(baseline_path) = baseline_path else {
        return Err(MachinesError::usage(
            "missing required `--baseline <path.json>` (run `rvisor machines hillclimb --help`)",
        ));
    };
    let Some(candidate_path) = candidate_path else {
        return Err(MachinesError::usage(
            "missing required `--candidate <path.json>` (run `rvisor machines hillclimb --help`)",
        ));
    };

    let (baseline_manifest, baseline_summary) = load_hillclimb_input(&baseline_path, "baseline")?;
    let (candidate_manifest, candidate_summary) =
        load_hillclimb_input(&candidate_path, "candidate")?;
    let budget = match budget_path.as_deref() {
        Some(path) => load_budget_override(path)?,
        None => BootStageBudget::default(),
    };

    let report = evaluate_ami_candidate(
        &baseline_manifest,
        &baseline_summary,
        &candidate_manifest,
        &candidate_summary,
        &budget,
        &policy,
    )
    .map_err(|e| MachinesError::usage(format!("hillclimb evaluation failed: {e}")))?;

    if json {
        println!("{}", hillclimb_report_to_json(&report).to_json_string());
    } else if markdown {
        print!("{}", report.to_markdown_table());
    } else {
        print!("{}", render_hillclimb_human(&report));
    }

    let exit_code = match report.verdict {
        HillclimbVerdict::Promote | HillclimbVerdict::Hold => EXIT_OK,
        HillclimbVerdict::Reject => EXIT_ERROR,
    };
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn decode_cpu_caps_covers_x86_and_arm64() {
        assert_eq!(
            decode_cpu_caps(cpu_caps::X86_BASELINE),
            vec!["sse4.2", "aes_ni", "pclmulqdq", "avx2"]
        );
        assert_eq!(
            decode_cpu_caps(cpu_caps::X86_AVX512_AI | cpu_caps::X86_AMX_TILE),
            vec![
                "sse4.2",
                "aes_ni",
                "pclmulqdq",
                "avx2",
                "avx512f",
                "avx512_vnni",
                "avx512_bf16",
                "amx_tile",
            ]
        );
        assert_eq!(
            decode_cpu_caps(cpu_caps::ARM64_NEOVERSE_V2_SET),
            vec![
                "neon",
                "crypto_aes",
                "lse",
                "dotprod",
                "bf16",
                "sve",
                "sve2"
            ]
        );
        assert!(decode_cpu_caps(0).is_empty());
    }

    #[test]
    fn format_hourly_millicents_formats_cleanly() {
        assert_eq!(format_hourly_millicents(0), "-");
        assert_eq!(format_hourly_millicents(116_000), "$1.1600");
        assert_eq!(format_hourly_millicents(123_450), "$1.2345");
        assert_eq!(format_hourly_millicents(9_832_200), "$98.3220");
        assert_eq!(format_hourly_millicents(123_456), "$1.23456");
    }

    #[test]
    fn parse_gpu_spec_validates_kind_and_count() {
        assert_eq!(
            parse_gpu_spec("nvidia-h100").unwrap(),
            ("nvidia-h100".to_owned(), 1)
        );
        assert_eq!(
            parse_gpu_spec("nvidia-h100:8").unwrap(),
            ("nvidia-h100".to_owned(), 8)
        );
        for bad in [
            "",
            ":",
            ":2",
            "nvidia-h100:",
            "nvidia-h100:0",
            "nvidia-h100:abc",
        ] {
            let err = parse_gpu_spec(bad).expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE, "bad gpu spec: {bad}");
        }
    }

    #[test]
    fn parse_min_cpu_perf_rejects_nan_inf_and_negative() {
        assert_eq!(parse_min_cpu_perf("1.25").unwrap(), 1.25);
        assert_eq!(parse_min_cpu_perf("0").unwrap(), 0.0);
        for bad in ["-0.1", "NaN", "inf", "-inf", "abc"] {
            let err = parse_min_cpu_perf(bad).expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE, "bad perf: {bad}");
        }
    }

    #[test]
    fn parse_arch_validates_supported_architectures() {
        assert_eq!(parse_arch("x86_64").unwrap(), ARCH_X86_64);
        assert_eq!(parse_arch("AARCH64").unwrap(), ARCH_AARCH64);
        let err = parse_arch("riscv64").expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);
    }

    #[test]
    fn run_rejects_unknown_subcommand_and_flags() {
        let err = run(false, &s(&["bogus"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err = run(false, &s(&["ls", "--unknown"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err = run(false, &s(&["show", "no-such-machine"])).expect_err("expected not found");
        assert_eq!(err.code, EXIT_NOT_FOUND);

        let err = run(false, &s(&["cpu-class", "no-such-class"])).expect_err("expected not found");
        assert_eq!(err.code, EXIT_NOT_FOUND);
        assert!(err.message.contains("zen5"));
        assert!(err.message.contains("graviton4"));
    }

    #[test]
    fn check_version_validates_window_and_skew() {
        assert_eq!(
            run(
                false,
                &s(&["check-version", "--current", "v9", "--target", "v10"])
            )
            .unwrap(),
            EXIT_OK
        );
        assert_eq!(
            run(
                false,
                &s(&["check-version", "--current", "v10", "--target", "v10"])
            )
            .unwrap(),
            EXIT_OK
        );
        assert_eq!(
            run(
                false,
                &s(&[
                    "check-version",
                    "--current",
                    "v8",
                    "--target",
                    "v10",
                    "--max-skew",
                    "2",
                ])
            )
            .unwrap(),
            EXIT_OK
        );

        let err = run(
            false,
            &s(&["check-version", "--current", "v8", "--target", "v10"]),
        )
        .expect_err("expected skew error");
        assert_eq!(err.code, EXIT_ERROR);

        let err = run(
            false,
            &s(&["check-version", "--current", "v11", "--target", "v10"]),
        )
        .expect_err("expected skew error");
        assert_eq!(err.code, EXIT_ERROR);

        let err = run(
            false,
            &s(&["check-version", "--current", "v0", "--target", "v10"]),
        )
        .expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);
    }

    #[test]
    fn parse_hex_32_valid_and_invalid() {
        let hex = "11".repeat(32);
        let parsed = parse_hex_32(&hex, "rootfs_sha256").unwrap();
        assert_eq!(parsed, [0x11; 32]);
        assert_eq!(format_hex_32(&parsed), hex);

        for bad in ["", "1234", &"zz".repeat(32), &"11".repeat(31)] {
            let err = parse_hex_32(bad, "digest").expect_err("expected usage error");
            assert_eq!(err.code, EXIT_USAGE);
        }
    }

    #[test]
    fn verify_error_to_json_covers_mismatch_variants() {
        let err = HelloVerifyError::MissingCpuCaps {
            required_mask: cpu_caps::X86_AVX512_AI,
            observed_mask: cpu_caps::X86_BASELINE,
            missing_mask: cpu_caps::X86_AVX512F
                | cpu_caps::X86_AVX512_VNNI
                | cpu_caps::X86_AVX512_BF16,
        };
        let json = verify_error_to_json(&err);
        let obj = json.as_object().unwrap();
        assert_eq!(
            obj.get("kind").and_then(JsonValue::as_str),
            Some("missing_cpu_caps")
        );
        let missing: Vec<&str> = obj
            .get("missing_caps")
            .and_then(JsonValue::as_array)
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(missing, vec!["avx512f", "avx512_vnni", "avx512_bf16"]);
    }

    #[test]
    fn probe_and_hillclimb_reject_invalid_args() {
        let err = run(false, &s(&["probe", "--unknown-flag"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err =
            run(false, &s(&["probe", "--arch", "riscv64"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err =
            run(false, &s(&["probe", "--binary-version", "v0"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err = run(false, &s(&["hillclimb"])).expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err = run(
            false,
            &s(&["hillclimb", "--baseline", "/nonexistent/base.json"]),
        )
        .expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);

        let err = run(
            false,
            &s(&[
                "hillclimb",
                "--baseline",
                "/nonexistent/base.json",
                "--candidate",
                "/nonexistent/cand.json",
            ]),
        )
        .expect_err("expected usage error");
        assert_eq!(err.code, EXIT_USAGE);
    }
}
