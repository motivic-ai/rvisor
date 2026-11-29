//! Offline audit of a native NVIDIA ioctl trace: replays what `tools/native_gpu_trace/nvtrace.c`
//! recorded through an ABI-wired `NvidiaProxy` and prints what the proxy handled, denied
//! and changed. Also emits the layout tables the recorder is compiled with. Driven by
//! `crates/rvisor-warden-gpu/tools/native_gpu_trace.sh`.
#![forbid(unsafe_code)]

mod audit;
mod gvisor;
mod trace;

use std::mem::offset_of;
use std::process::ExitCode;

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::structs::{
    NvIoctlXfer, Nvos21Parameters, Nvos32Parameters, Nvos54Parameters, Nvos64Parameters,
    RsAccessMask,
};
use rvisor_warden_gpu::abi::{DriverAbi, DriverVersion, IoctlKind};

const USAGE: &str = "\
Usage: nv_trace_audit (--driver VER | --proc-version FILE) [--abi-profile VER]
                      (--shim-tables | [--gvisor TSV] [--alias FROM=TO]... ([--label NAME] TRACE)...)

  --driver VER         driver version the trace was recorded on (e.g. 580.95.05)
  --proc-version FILE  read it from a copy of /proc/driver/nvidia/version
  --abi-profile VER    use this version-tree profile for layouts
  --shim-tables        print the C layout tables for the recorder and exit
  --newest-profile     print the newest driver version in the version tree and exit
  --label NAME         workload name of the next TRACE in the reports
  --gvisor TSV         gVisor nvproxy's allow tables for the trace's driver version
                       (tools/native_gpu_trace/gvisor_nvproxy_<version>.tsv)
  --alias FROM=TO      treat recorded paths starting with FROM as NVIDIA node TO
                       (e.g. /dev/null=/dev/nvidiactl), for traces of stand-in devices";

/// First whitespace token of the first line with three dot-separated parts.
fn parse_proc_version(text: &str) -> Option<DriverVersion> {
    text.lines()
        .next()?
        .split_whitespace()
        .find(|t| t.split('.').count() == 3)
        .and_then(|t| DriverVersion::parse(t).ok())
}

/// Oldest branch from which a newer driver may use the nearest older profile.
const NEAREST_LOWER_FLOOR: u32 = 570;

/// Exact version-tree match; else the newest profile of the same branch; else (R570+)
/// the nearest older profile; else fail closed. Same policy as `native_gpu_probe`.
fn resolve_abi(
    v: DriverVersion,
    profile_override: Option<DriverVersion>,
) -> Result<(DriverAbi, String), String> {
    let pick = |p: DriverVersion| DriverAbi::for_version(p, true).map_err(|e| e.to_string());
    if let Some(p) = profile_override {
        return Ok((
            pick(p)?,
            format!("--abi-profile override {p} (unqualified)"),
        ));
    }
    if let Ok(abi) = DriverAbi::for_version(v, true) {
        return Ok((abi, format!("{:?} in version tree", abi.status())));
    }
    let nodes = || DriverAbi::version_nodes().iter().map(|n| n.version);
    if let Some(b) = nodes().filter(|n| n.major == v.major).max() {
        return Ok((
            pick(b)?,
            format!("same-branch fallback to {b} (unqualified)"),
        ));
    }
    if v.major >= NEAREST_LOWER_FLOOR
        && let Some(b) = nodes().filter(|n| *n < v).max()
    {
        return Ok((
            pick(b)?,
            format!("unqualified, nearest-lower fallback to {b}"),
        ));
    }
    Err(format!(
        "driver {v}: no profile for branch R{} and below the R{NEAREST_LOWER_FLOOR} nearest-lower floor",
        v.major
    ))
}

fn payload(kind: IoctlKind, max_payload: u32) -> u32 {
    match kind {
        IoctlKind::Simple { size } => size,
        IoctlKind::Custom(_) => max_payload,
    }
}

/// C tables for `nvtrace.c`: where frontend ioctl blocks point, and block sizes of
/// the UVM ioctls (bare numbers) and RM allocation classes.
fn shim_tables(abi: &DriverAbi) -> String {
    const NONE: u32 = u32::MAX;
    let alloc = |size: usize, ptr: usize, len: usize, class: usize| {
        [
            c::NV_ESC_RM_ALLOC,
            size as u32,
            ptr as u32,
            len as u32,
            class as u32,
            0,
            NONE,
            0,
            NONE,
        ]
    };
    let nested = [
        [
            c::NV_ESC_RM_CONTROL,
            Nvos54Parameters::SIZE as u32,
            offset_of!(Nvos54Parameters, params) as u32,
            offset_of!(Nvos54Parameters, params_size) as u32,
            NONE,
            0,
            NONE,
            0,
            NONE,
        ],
        alloc(
            Nvos21Parameters::SIZE,
            offset_of!(Nvos21Parameters, p_alloc_parms),
            offset_of!(Nvos21Parameters, params_size),
            offset_of!(Nvos21Parameters, h_class),
        ),
        alloc(
            Nvos64Parameters::SIZE,
            offset_of!(Nvos64Parameters, p_alloc_parms),
            offset_of!(Nvos64Parameters, params_size),
            offset_of!(Nvos64Parameters, h_class),
        ),
        [
            c::NV_ESC_RM_ALLOC,
            Nvos64Parameters::SIZE as u32,
            offset_of!(Nvos64Parameters, p_rights_requested) as u32,
            NONE,
            NONE,
            RsAccessMask::SIZE as u32,
            NONE,
            0,
            NONE,
        ],
        [
            c::NV_ESC_RM_VID_HEAP_CONTROL,
            Nvos32Parameters::SIZE as u32,
            c::NVOS32_ALLOC_SIZE_ADDRESS_OFFSET,
            NONE,
            NONE,
            8,
            offset_of!(Nvos32Parameters, function) as u32,
            c::NVOS32_FUNCTION_ALLOC_SIZE,
            NONE,
        ],
        [
            c::NV_ESC_IOCTL_XFER_CMD,
            NvIoctlXfer::SIZE as u32,
            offset_of!(NvIoctlXfer, ptr) as u32,
            offset_of!(NvIoctlXfer, size) as u32,
            NONE,
            0,
            NONE,
            0,
            offset_of!(NvIoctlXfer, cmd) as u32,
        ],
    ];
    let mut o = format!(
        "// Generated by nv_trace_audit --shim-tables from rvisor-warden-gpu::abi.\n\
         #define NVT_PROFILE \"{}\"\n#define NVT_MAGIC {}u\n\
         #define NVT_ESC_RM_CONTROL {}u\n#define NVT_CONTROL_CMD_OFF {}u\n\
         #define NVT_ESC_RM_ALLOC {}u\n#define NVT_ALLOC_CLASS_OFF {}u\n\
         static const struct nvt_nested NVT_NESTED[] = {{\n",
        abi.version(),
        c::NV_IOCTL_MAGIC,
        c::NV_ESC_RM_CONTROL,
        offset_of!(Nvos54Parameters, cmd),
        c::NV_ESC_RM_ALLOC,
        offset_of!(Nvos64Parameters, h_class),
    );
    assert_eq!(
        offset_of!(Nvos21Parameters, h_class),
        offset_of!(Nvos64Parameters, h_class)
    );
    for row in nested {
        let row: Vec<String> = row.iter().map(|v| format!("{v:#x}u")).collect();
        o += &format!("    {{{}}},\n", row.join(", "));
    }
    o += "};\nstatic const struct nvt_size NVT_UVM[] = {\n";
    for s in abi.all_uvm_ioctls() {
        o += &format!(
            "    {{{:#x}u, {}u}},\n",
            s.cmd,
            payload(s.kind, s.max_payload)
        );
    }
    o += "    {0u, 0u},\n};\nstatic const struct nvt_size NVT_CLASS[] = {\n";
    for s in abi.all_rm_allocs() {
        o += &format!(
            "    {{{:#x}u, {}u}},\n",
            s.class_id.raw(),
            payload(s.kind, s.max_payload)
        );
    }
    o + "    {0u, 0u},\n};\n"
}

fn run(args: &[String]) -> Result<String, String> {
    let (mut driver, mut profile, mut tables) = (None, None, false);
    let (mut label, mut aliases, mut traces) = (None, Vec::new(), Vec::new());
    let mut gvisor = None;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or(format!("{arg} needs a value"));
        let version = |v: &String| DriverVersion::parse(v).map_err(|e| e.to_string());
        match arg.as_str() {
            "-h" | "--help" => return Ok(USAGE.to_string()),
            "--newest-profile" => {
                let newest = DriverAbi::version_nodes().iter().map(|n| n.version).max();
                return Ok(newest.map(|v| format!("{v}\n")).unwrap_or_default());
            }
            "--shim-tables" => tables = true,
            "--driver" => driver = Some(version(value()?)?),
            "--abi-profile" => profile = Some(version(value()?)?),
            "--label" => label = Some(value()?.clone()),
            "--gvisor" => {
                let path = value()?;
                let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
                let name = path.rsplit('/').next().unwrap_or(path);
                gvisor = Some(gvisor::Gvisor::parse(name, &text)?);
            }
            "--proc-version" => {
                let path = value()?;
                let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
                driver = Some(
                    parse_proc_version(&text).ok_or(format!("{path}: no driver version found"))?,
                );
            }
            "--alias" => {
                let (from, to) = value()?.split_once('=').ok_or("--alias needs FROM=TO")?;
                aliases.push((from.to_string(), to.to_string()));
            }
            other if other.starts_with('-') => return Err(format!("unknown argument: {other}")),
            other => traces.push((label.take().unwrap_or_else(|| other.to_string()), other)),
        }
    }
    let driver = driver.ok_or("one of --driver or --proc-version is required")?;
    let (abi, how) = resolve_abi(driver, profile)?;
    if tables {
        return Ok(shim_tables(&abi));
    }
    if traces.is_empty() {
        return Err("no trace file given".into());
    }
    let (mut out, mut all) = (String::new(), Vec::new());
    for (label, path) in traces {
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        let cfg = audit::Config {
            label: label.clone(),
            driver: driver.to_string(),
            abi,
            how: how.clone(),
            aliases: aliases.clone(),
        };
        let (report, rows) = audit::audit(&String::from_utf8_lossy(&bytes), &cfg);
        out += &report;
        all.push((label, rows));
    }
    Ok(out + &audit::combined(&all, gvisor.as_ref()))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(out) => {
            print!("{out}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("nv_trace_audit: {e}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
