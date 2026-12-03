//! Probe orchestration, the `--self-test`, and the hidden child modes.

use std::io::Write;
use std::net::UdpSocket;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::linux::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use rvisor_warden_gpu::abi::constants as c;
use rvisor_warden_gpu::abi::{AbiProfile, DriverAbi, DriverVersion};

use crate::hop::{self, HopSpec};
use crate::issuer::{Broker, Direct, Issuer, Nested, broker_err};
use crate::nv;
use crate::share::{self, share_mapping};
use crate::sys;

const USAGE: &str = "\
Usage: native_gpu_probe [--self-test] [--only PROBE] [--abi-profile VER] [--rounds N] [--iters N] [--spin-ns NS[,NS,...]]

Probes the NVIDIA driver on this host: broker hop latency of a real RM control,
cross-process mmap of a device descriptor, and UVM process binding. Prints one raw
report. Exits 0 with a 'no NVIDIA device nodes' line when /dev/nvidiactl is absent.

  --self-test         exercise everything that needs no NVIDIA device and assert on it
  --only PROBE        run one of: env, identity, q2, q3-sysmem, q3-vidmem, q4-flags0, q4-mps
                      (default: all but identity, which prints each card's UUID,
                      in one process)
  --abi-profile VER   use this version-tree profile (e.g. 580.196.11) for layouts
                      (identity does not use a profile)
  --rounds N          latency rounds per transport (default 3)
  --iters N           timed calls per round (default 2000)
  --spin-ns NS,...    run q2 for count=256 and each time budget in nanoseconds";

const PROBES: &[&str] = &[
    "env",
    "identity",
    "q2",
    "q3-sysmem",
    "q3-vidmem",
    "q4-flags0",
    "q4-mps",
];

const FIONREAD: u64 = 0x541b;
const SIOCGIFCONF: u64 = 0x8912;

#[derive(Debug, PartialEq)]
struct Opts {
    self_test: bool,
    help: bool,
    only: Option<String>,
    abi_profile: Option<DriverVersion>,
    rounds: usize,
    iters: usize,
    spin_ns: Vec<u64>,
}

fn parse_args(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        self_test: false,
        help: false,
        only: None,
        abi_profile: None,
        rounds: 3,
        iters: 2000,
        spin_ns: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut num = |name: &str| -> Result<usize, String> {
            it.next()
                .and_then(|v| v.parse().ok())
                .filter(|&n| n > 0)
                .ok_or(format!("{name} needs a positive integer"))
        };
        match a.as_str() {
            "--self-test" => o.self_test = true,
            "-h" | "--help" => o.help = true,
            "--rounds" => o.rounds = num("--rounds")?,
            "--iters" => o.iters = num("--iters")?,
            "--only" => {
                let p = it.next().filter(|p| PROBES.contains(&p.as_str()));
                o.only = Some(p.ok_or(format!("--only needs one of {PROBES:?}"))?.clone());
            }
            "--abi-profile" => {
                let v = it.next().and_then(|v| DriverVersion::parse(v).ok());
                o.abi_profile = Some(v.ok_or("--abi-profile needs a version like 580.196.11")?);
            }
            "--spin-ns" => {
                let raw = it
                    .next()
                    .ok_or("--spin-ns needs a comma-separated list of nanoseconds")?;
                let parsed: Result<Vec<u64>, _> =
                    raw.split(',').map(|s| s.trim().parse::<u64>()).collect();
                let list = parsed
                    .ok()
                    .filter(|v| !v.is_empty())
                    .ok_or("--spin-ns needs non-negative integer nanoseconds")?;
                o.spin_ns = list;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(o)
}

pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--broker-child") => {
            return crate::issuer::broker_child_main(args.into_iter().skip(1));
        }
        Some("--map-child") => return share::map_child_main(),
        _ => {}
    }
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return 2;
        }
    };
    if opts.help {
        println!("{USAGE}");
        return 0;
    }
    if opts.self_test {
        return self_test(&opts);
    }
    if !Path::new(nv::CTL).exists() {
        println!(
            "native_gpu_probe: no NVIDIA device nodes ({} absent); nothing to probe",
            nv::CTL
        );
        return 0;
    }
    probe_nvidia(&opts)
}

fn section(name: &str) {
    println!("\n== {name} ==");
}

/// Runs one probe; a failure or panic is reported and never stops the others.
fn probe(failures: &mut usize, name: &str, f: impl FnOnce() -> Result<(), String>) {
    println!("  -- {name}");
    let _ = std::io::stdout().flush();
    let outcome = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => "ok".to_owned(),
        Ok(Err(e)) => format!("error: {e}"),
        Err(_) => "error: panicked".to_owned(),
    };
    if outcome != "ok" {
        *failures += 1;
    }
    println!("  RESULT {name}: {outcome}");
}

fn spawn_broker() -> Result<Broker, String> {
    Broker::spawn().map_err(|e| format!("spawn broker: {e}"))
}

/// Transport-only baseline: `FIONREAD` on a pipe holding one byte.
fn pipe_hop(broker: &Broker, rounds: usize, iters: usize) -> Result<(), String> {
    let (r, mut w) = std::io::pipe().map_err(|e| e.to_string())?;
    w.write_all(b"x").map_err(|e| e.to_string())?;
    let r = OwnedFd::from(r);
    let bfd = broker
        .client
        .import_fd(r.as_fd())
        .map_err(|e| e.to_string())?;
    let spec = HopSpec {
        request: FIONREAD,
        arg: vec![0; 4],
        nested: None,
        status_at: None,
    };
    hop::measure(
        "FIONREAD(pipe)",
        rounds,
        iters,
        r.as_raw_fd(),
        &spec,
        &broker.client,
        bfd.0 as i32,
        &spec,
    )
    .map_err(|e| e.to_string())
}

/// Q2: the same RM control issued directly and through the broker.
fn rm_hop(abi: &DriverAbi, rounds: usize, iters: usize) -> Result<(), String> {
    let mut direct = Direct::default();
    let mut broker = spawn_broker()?;
    pipe_hop(&broker, rounds, iters)?;
    let dctl = direct.open(nv::CTL).map_err(|e| e.to_string())?;
    let droot = nv::root_client(&direct, dctl)?;
    let bctl = broker.open(nv::CTL).map_err(|e| e.to_string())?;
    let broot = nv::root_client(&broker, bctl)?;
    println!("    root clients: direct={droot:#x} broker={broot:#x}");
    for cmd in [
        c::NV0000_CTRL_CMD_SYSTEM_GET_FEATURES,
        c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2,
    ] {
        let spec = abi
            .rm_control(cmd)
            .ok_or(format!("control {cmd:#x} not in ABI"))?;
        let rvisor_warden_gpu::abi::IoctlKind::Simple { size } = spec.kind else {
            return Err(format!("{} is not a flat control", spec.name()));
        };
        let hop_spec = |root: u32| HopSpec {
            request: nv::RM_CONTROL_REQUEST,
            arg: nv::rm_control_bytes(root, root, cmd, size as usize),
            nested: Some((nv::NVOS54_PARAMS_AT, vec![0; size as usize])),
            status_at: Some(nv::NVOS54_STATUS_AT),
        };
        let label = format!("RM_CONTROL({},{size}B)", spec.name());
        hop::measure(
            &label,
            rounds,
            iters,
            dctl,
            &hop_spec(droot),
            &broker.client,
            bctl,
            &hop_spec(broot),
        )
        .map_err(|e| format!("{label}: {e}"))?;
    }
    Ok(())
}

fn env_report(opts: &Opts, print: bool) -> Option<DriverAbi> {
    section("env (probe view)");
    let read = |p: &str| std::fs::read_to_string(p).unwrap_or_else(|e| format!("<{e}>"));
    println!("  kernel: {}", read("/proc/sys/kernel/osrelease").trim());
    let proc_version = read("/proc/driver/nvidia/version");
    println!(
        "  /proc/driver/nvidia/version: {}",
        proc_version.lines().next().unwrap_or("")
    );
    let mut nodes: Vec<String> = std::fs::read_dir("/dev")
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with("nvidia"))
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    for n in &nodes {
        let rdev = std::fs::metadata(format!("/dev/{n}")).map_or(0, |m| m.st_rdev());
        println!(
            "  /dev/{n} {}:{}",
            libc::major(rdev as libc::dev_t),
            libc::minor(rdev as libc::dev_t)
        );
    }
    let abi = match nv::parse_proc_version(&proc_version).ok_or("unparsable driver version") {
        Ok(v) => match nv::resolve_abi(v, opts.abi_profile) {
            Ok((abi, how)) => {
                println!("  abi: driver {v} -> profile {:?} ({how})", abi.profile());
                Some(abi)
            }
            Err(e) => {
                println!("  abi: FAIL CLOSED: {e}");
                None
            }
        },
        Err(e) => {
            println!("  abi: FAIL CLOSED: {e}");
            None
        }
    };
    if let Some(abi) = abi.as_ref().filter(|_| print) {
        let mut direct = Direct::default();
        let info = direct
            .open(nv::CTL)
            .map_err(|e| e.to_string())
            .and_then(|ctl| {
                let root = nv::root_client(&direct, ctl)?;
                let build = nv::rm_build_version(&direct, abi, ctl, root)?;
                let cards = nv::card_info(&direct, ctl)?;
                Ok((build, cards))
            });
        match info {
            Ok((build, cards)) => {
                println!("  RM build version: {build}");
                for ci in cards {
                    println!(
                        "  card minor={} gpu_id={:#x} vendor={:#06x} device={:#06x} fb_size={} MiB",
                        ci.minor_number,
                        ci.gpu_id,
                        ci.pci_info.vendor_id,
                        ci.pci_info.device_id,
                        ci.fb_size >> 20
                    );
                }
            }
            Err(e) => println!("  RM query: error: {e}"),
        }
    }
    abi
}

fn run_q2_spin_compare(opts: &Opts) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut base_args = vec![
        "--only".to_string(),
        "q2".to_string(),
        "--rounds".to_string(),
        opts.rounds.to_string(),
        "--iters".to_string(),
        opts.iters.to_string(),
    ];
    if let Some(v) = opts.abi_profile {
        base_args.push("--abi-profile".to_string());
        base_args.push(v.to_string());
    }
    let cases: Vec<(String, Option<u64>)> =
        std::iter::once(("RVISOR_GPUIO_SPIN=256".to_string(), None))
            .chain(
                opts.spin_ns
                    .iter()
                    .map(|&ns| (format!("RVISOR_GPUIO_SPIN_NS={ns}"), Some(ns))),
            )
            .collect();
    for (label, ns) in cases {
        println!("\n  -- q2 {label}");
        let _ = std::io::stdout().flush();
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(&base_args)
            .env_remove("RVISOR_GPUIO_SPIN")
            .env_remove("RVISOR_GPUIO_SPIN_NS");
        match ns {
            None => cmd.env("RVISOR_GPUIO_SPIN", "256"),
            Some(v) => cmd.env("RVISOR_GPUIO_SPIN_NS", v.to_string()),
        };
        let status = cmd
            .status()
            .map_err(|e| format!("spawn q2 child ({label}): {e}"))?;
        if !status.success() {
            return Err(format!("q2 child ({label}) failed: {status}"));
        }
    }
    Ok(())
}

fn card_identity() -> Result<(), String> {
    let cards = rvisor_warden_gpuio::nv_query::query_nvidia_gpus(Path::new("/dev"))
        .map_err(|e| e.to_string())?;
    let mut complete = !cards.is_empty();
    for gpu in cards {
        println!(
            "    minor={} id={:#x} pci={} uuid={} uuid_bytes={:02x?} mig_mode={:?}",
            gpu.minor_number,
            gpu.gpu_id,
            gpu.bus_location(),
            gpu.uuid_ascii.as_deref().unwrap_or("unavailable"),
            gpu.uuid_binary,
            gpu.mig_mode
        );
        complete &= gpu.uuid_ascii.is_some() && gpu.uuid_binary.is_some() && gpu.mig_mode.is_some();
    }
    if !complete {
        return Err("incomplete card identity or MIG mode".into());
    }
    Ok(())
}

fn probe_nvidia(opts: &Opts) -> i32 {
    println!("== native_gpu_probe (rvisor-warden-gpuio example) ==");
    let want = |p: &str| opts.only.as_deref().is_none_or(|o| o == p);
    let mut failures = 0;
    if opts.only.as_deref() == Some("identity") {
        probe(&mut failures, "card identity and MIG mode", card_identity);
        return i32::from(failures > 0);
    }
    let abi = env_report(opts, want("env"));
    let Some(abi) = abi else {
        if want("q2") {
            section("q2 broker hop (transport baseline only)");
            probe(&mut failures, "pipe hop", || {
                pipe_hop(&spawn_broker()?, opts.rounds, opts.iters)
            });
        }
        println!("\nnative_gpu_probe: RM/UVM probes skipped (ABI fail-closed)");
        return 1;
    };
    if want("q2") {
        section("q2 broker hop: direct vs rvisor-warden-gpuio broker");
        if opts.spin_ns.is_empty() {
            probe(&mut failures, "q2 rm hop", || {
                rm_hop(&abi, opts.rounds, opts.iters)
            });
        } else {
            probe(&mut failures, "q2 rm hop spin compare", || {
                run_q2_spin_compare(opts)
            });
        }
    }
    for (name, vidmem, kind) in [
        (
            "q3-sysmem",
            false,
            "sysmem NV01_MEMORY_SYSTEM via /dev/nvidiactl",
        ),
        (
            "q3-vidmem",
            true,
            "vidmem NV01_MEMORY_LOCAL_USER via /dev/nvidia#",
        ),
    ] {
        if !want(name) {
            continue;
        }
        section(&format!("{name}: device-descriptor mmap across processes"));
        probe(&mut failures, &format!("{name} {kind} direct"), || {
            nv::probe_mapping(&mut Direct::default(), &abi, vidmem)
        });
        probe(&mut failures, &format!("{name} {kind} broker"), || {
            nv::probe_mapping(&mut spawn_broker()?, &abi, vidmem)
        });
    }
    for (name, flags) in [
        ("q4-flags0", 0),
        ("q4-mps", c::UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE),
    ] {
        if !want(name) {
            continue;
        }
        section(&format!(
            "{name}: UVM, issuer initializes, second process maps"
        ));
        probe(
            &mut failures,
            &format!("{name} direct flags={flags:#x}"),
            || nv::probe_uvm(&mut Direct::default(), flags),
        );
        probe(
            &mut failures,
            &format!("{name} broker flags={flags:#x}"),
            || nv::probe_uvm(&mut spawn_broker()?, flags),
        );
    }
    println!("\nnative_gpu_probe: done, {failures} probe(s) reported errors");
    i32::from(failures > 0)
}

/// `SIOCGIFCONF` on a UDP socket: a harmless ioctl with a nested user pointer.
fn ifconf(io: &dyn Issuer, fd: i32) -> Result<usize, String> {
    let mut buf = vec![0u8; 40 * 16];
    let mut arg = vec![0u8; 16];
    arg[0..4].copy_from_slice(&(buf.len() as i32).to_le_bytes());
    let nested = Nested {
        ptr_at: 8,
        buf: &mut buf,
    };
    io.ioctl(fd, SIOCGIFCONF, &mut arg, Some(nested))
        .map_err(|e| format!("{} SIOCGIFCONF: {e}", io.name()))?;
    let len = i32::from_le_bytes(arg[0..4].try_into().unwrap()) as usize;
    if len == 0 || buf[0] == 0 {
        return Err(format!("{} SIOCGIFCONF returned no interfaces", io.name()));
    }
    Ok(len / 40)
}

fn expect(failures: &mut usize, what: &str, ok: bool) {
    println!("  check {what}: {}", if ok { "PASS" } else { "FAIL" });
    if !ok {
        *failures += 1;
    }
}

fn self_test_static(f: &mut usize) {
    section("self-test: arguments, ABI selection, encodings");
    let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    expect(
        f,
        "default args",
        a(&[]).is_ok_and(|o| o.rounds == 3 && o.iters == 2000),
    );
    expect(
        f,
        "--rounds/--iters",
        a(&["--rounds", "5", "--iters", "10"]).is_ok_and(|o| o.rounds == 5 && o.iters == 10),
    );
    expect(f, "rejects --iters 0", a(&["--iters", "0"]).is_err());
    expect(f, "rejects unknown flag", a(&["--bogus"]).is_err());
    expect(
        f,
        "_IOWR('F', NV_ESC_RM_ALLOC, 32) == 0xc020462b",
        nv::nv_iowr(c::NV_ESC_RM_ALLOC, 32) == 0xc020_462b,
    );
    expect(
        f,
        "_IOWR('F', NV_ESC_RM_MAP_MEMORY, 56) == 0xc038464e",
        nv::nv_iowr(c::NV_ESC_RM_MAP_MEMORY, 56) == 0xc038_464e,
    );
    expect(
        f,
        "NVOS54 params@16 status@28",
        nv::NVOS54_PARAMS_AT == 16 && nv::NVOS54_STATUS_AT == 28,
    );
    let line = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  580.105.08  Release Build  (builder@host)  Mon Jan 1 00:00:00 UTC 2026";
    expect(
        f,
        "parse /proc/driver/nvidia/version",
        nv::parse_proc_version(line) == Some(DriverVersion::new(580, 105, 8)),
    );
    let v = |s: &str| nv::resolve_abi(DriverVersion::parse(s).unwrap(), None);
    for (ver, want) in [
        ("580.196.11", Some("Supported")),
        ("570.172.08", Some("Unqualified")),
        ("580.105.08", Some("same-branch fallback to 580.196.11")),
        ("575.51.03", Some("nearest-lower fallback to 570.172.08")),
        ("590.48.01", Some("nearest-lower fallback to 580.196.11")),
        ("610.57.04", Some("nearest-lower fallback to 595.112.13")),
        ("545.29.06", None),
    ] {
        let got = v(ver);
        println!(
            "    resolve_abi({ver}) -> {:?}",
            got.as_ref().map(|(a, h)| (a.profile(), h))
        );
        let ok = match want {
            Some(w) => got.is_ok_and(|(_, h)| h.contains(w)),
            None => got.is_err(),
        };
        expect(f, &format!("ABI policy for {ver}"), ok);
    }
    let forced = nv::resolve_abi(
        DriverVersion::new(545, 29, 6),
        Some(DriverVersion::new(580, 196, 11)),
    );
    expect(
        f,
        "--abi-profile override beats fail-closed",
        forced.is_ok_and(|(a, h)| a.profile() == AbiProfile::R580 && h.contains("override")),
    );
    expect(
        f,
        "--only / --abi-profile / --spin-ns parse",
        a(&[
            "--only",
            "q3-vidmem",
            "--abi-profile",
            "615.78.08",
            "--spin-ns",
            "0,2000,20000",
        ])
        .is_ok_and(|o| {
            o.only.as_deref() == Some("q3-vidmem")
                && o.abi_profile == Some(DriverVersion::new(615, 78, 8))
                && o.spin_ns == vec![0, 2000, 20000]
        }) && a(&["--only", "q9"]).is_err()
            && a(&["--spin-ns", ""]).is_err()
            && a(&["--spin-ns", "abc"]).is_err(),
    );
    let size = |ver: &str, cmd: u32| {
        v(ver)
            .ok()
            .and_then(|(abi, _)| abi.rm_control(cmd))
            .map(|s| s.kind)
    };
    use rvisor_warden_gpu::abi::IoctlKind::Simple;
    expect(
        f,
        "GET_BUILD_VERSION_V2 size 776 (R550) / 1032 (R580)",
        size("550.54.15", c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2)
            == Some(Simple { size: 776 })
            && size("580.196.11", c::NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2)
                == Some(Simple { size: 1032 }),
    );
    expect(
        f,
        "GET_ID_INFO_V2 size 32",
        size("620.70.10", c::NV0000_CTRL_CMD_GPU_GET_ID_INFO_V2) == Some(Simple { size: 32 }),
    );
    expect(
        f,
        "status names",
        nv::status_name(0x10006) == "0x10006(NV_WARN_NOTHING_TO_DO)",
    );
    let refused = share::Shared {
        second: "mmap=err errno=22".into(),
        third: None,
        issuer_mapped: true,
        issuer_sees_second: None,
    };
    expect(
        f,
        "a refused second-process mmap is a failure",
        refused.verdict().is_err(),
    );
    let st = hop::stats((1..=100).map(|v| v * 1000).collect());
    expect(
        f,
        "latency percentiles",
        st.p50 == 51.0 && st.p95 == 96.0 && st.p99 == 100.0 && st.mean == 50.5,
    );
}

fn self_test_live(f: &mut usize, opts: &Opts) -> Result<(), String> {
    section("self-test: issuer ioctl paths (SIOCGIFCONF, nested pointer)");
    let sock = UdpSocket::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let mut direct = Direct::default();
    let mut broker = spawn_broker()?;
    let dfd = direct
        .adopt(sock.try_clone().map_err(|e| e.to_string())?.into())
        .map_err(|e| e.to_string())?;
    let bfd = broker
        .adopt(sock.try_clone().map_err(|e| e.to_string())?.into())
        .map_err(|e| e.to_string())?;
    let d = ifconf(&direct, dfd);
    broker.use_uds = false;
    let b = ifconf(&broker, bfd);
    broker.use_uds = true;
    let u = ifconf(&broker, bfd);
    broker.use_uds = false;
    println!("    interfaces: direct={d:?} broker_shm={b:?} broker_uds={u:?}");
    expect(
        f,
        "nested-pointer ioctl agrees on all paths",
        d.is_ok() && d == b && d == u,
    );

    section("self-test: broker hop vs harmless host fd (q2 machinery)");
    let hop = pipe_hop(&broker, opts.rounds, opts.iters);
    expect(f, "pipe hop measured on all transports", hop.is_ok());

    section("self-test: SCM_RIGHTS + mmap of a memfd (q3 machinery)");
    let len = 64 * 1024;
    let memfd = || sys::memfd("native-probe", len as u64).map_err(|e| e.to_string());
    let fd = direct.adopt(memfd()?).map_err(|e| e.to_string())?;
    let shared = share_mapping(&mut direct, fd, len, true)?;
    expect(
        f,
        "direct: second process maps and sees issuer bytes",
        shared.second.contains("mmap=ok") && shared.second.contains("sees_issuer_write=yes"),
    );
    expect(
        f,
        "direct: issuer sees second-process bytes",
        shared.issuer_sees_second == Some(true) && shared.verdict().is_ok(),
    );
    let fd = broker.adopt(memfd()?).map_err(|e| e.to_string())?;
    let shared = share_mapping(&mut broker, fd, len, false)?;
    expect(
        f,
        "broker: second and third process map the exported fd and see each other's bytes",
        shared.verdict().is_ok(),
    );
    let bad = broker
        .client
        .export_fd(rvisor_warden_gpuio::BrokerFd(u32::MAX));
    expect(
        f,
        "broker: export of an unknown fd fails",
        bad.map_err(broker_err).is_err(),
    );
    Ok(())
}

fn self_test(opts: &Opts) -> i32 {
    println!("== native_gpu_probe --self-test ==");
    let mut failures = 0;
    self_test_static(&mut failures);
    if let Err(e) = self_test_live(&mut failures, opts) {
        println!("  check live self-test: FAIL: {e}");
        failures += 1;
    }
    if failures == 0 {
        println!("\nself-test: PASS");
        0
    } else {
        println!("\nself-test: FAIL ({failures} check(s))");
        1
    }
}
