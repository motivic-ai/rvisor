//! Offline Machine Registry and binary rollout version inspection CLI (`rvisor machines`).
//!
//! Backed by `rvisor-infra-ami` (`MachineRegistry::builtin()`, `MachineQuery`,
//! `resolve_cpu_class`, `cpu_caps`, `BinaryVersion`, and `VersionRolloutWindow`).

use std::fmt::Write as _;
use std::str::FromStr;

use rvisor_infra_ami::{
    ARCH_AARCH64, ARCH_X86_64, BinaryVersion, CloudProvider, CpuClassRequirement,
    MachineCatalogEntry, MachineQuery, MachineRegistry, VersionRolloutWindow, cpu_caps,
};
use rvisor_sdk::{JsonNumber, JsonObject, JsonValue};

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
                _ => print_help(),
            }
            Ok(EXIT_OK)
        }
        "ls" | "list" => cmd_ls(global_json, rest),
        "show" => cmd_show(global_json, rest),
        "cpu-class" => cmd_cpu_class(global_json, rest),
        "check-version" => cmd_check_version(global_json, rest),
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
         \x20 rvisor machines show <MACHINE_TYPE> [--json]\n\
         \x20 rvisor machines cpu-class <CLASS_NAME> [--json]\n\
         \x20 rvisor machines check-version --current <vN> --target <vN> [--max-skew <N>] [--json]\n\n\
         Subcommands:\n\
         \x20 ls             List and filter offline Machine Registry entries\n\
         \x20 show           Show detailed profile for a single machine type\n\
         \x20 cpu-class      Resolve a symbolic cpu_class alias and list matching machines\n\
         \x20 check-version  Validate monotonic vN binary version rollout skew\n\n\
         Run `rvisor machines <subcommand> --help` for subcommand options."
    );
}

fn print_ls_help() {
    println!(
        "Usage: rvisor machines ls [OPTIONS]\n\n\
         List matching entries from the built-in offline Machine Registry.\n\n\
         Options:\n\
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
        "Usage: rvisor machines show <MACHINE_TYPE> [--json]\n\n\
         Inspect a single machine type in the built-in offline Machine Registry.\n\n\
         Options:\n\
         \x20 --json      Emit machine-readable JSON output\n\
         \x20 -h, --help  Show this help"
    );
}

fn print_cpu_class_help() {
    println!(
        "Usage: rvisor machines cpu-class <CLASS_NAME> [--json]\n\n\
         Resolve a symbolic cpu_class alias into architecture, minimum cpu_perf_score,\n\
         required CPU capabilities, and matching machine types.\n\n\
         Options:\n\
         \x20 --json      Emit machine-readable JSON output\n\
         \x20 -h, --help  Show this help"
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

fn cmd_ls(global_json: bool, args: &[String]) -> Result<i32, MachinesError> {
    let mut json = global_json;
    let mut query = MachineQuery::new();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_ls_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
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

    let registry = MachineRegistry::builtin();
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
    let mut machine_type: Option<String> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_show_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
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

    let registry = MachineRegistry::builtin();
    let Some(entry) = registry.get(&machine_type) else {
        return Err(MachinesError::not_found(format!(
            "machine type `{machine_type}` not found in builtin registry (run `rvisor machines ls` to list available types)"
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
    let mut class_name: Option<String> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_cpu_class_help();
                return Ok(EXIT_OK);
            }
            "--json" => json = true,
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

    let registry = MachineRegistry::builtin();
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
}
