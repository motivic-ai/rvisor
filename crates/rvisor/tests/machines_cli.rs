#![forbid(unsafe_code)]

//! Hermetic black-box CLI integration tests for `rvisor machines` subcommands
//! (`ls`, `show`, `cpu-class`, `check-version`, `probe`, `hillclimb`) backed by `rvisor-infra-ami`.

use rvisor::json::{JsonValue, parse_json};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_infra_ami::{MachineCatalogSnapshot, MachineRegistry};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFixtureDir {
    root: PathBuf,
}

impl TempFixtureDir {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rvisor-machines-cli-{}-{}-{}",
            label,
            std::process::id(),
            id
        ));
        fs::create_dir_all(&root).expect("create temp fixture dir");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }

    fn write(&self, rel: &str, contents: &str) -> PathBuf {
        let full = self.root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&full, contents).expect("write fixture file");
        full
    }
}

impl Drop for TempFixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hex_digest(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_rvisor(args: &[&str]) -> Output {
    Command::new(rvisor_bin())
        .args(args)
        .output()
        .expect("spawn rvisor binary")
}

#[test]
fn machines_ls_table_and_json_deterministic_and_complete() {
    let builtin = MachineRegistry::builtin();

    // Human table mode
    let out = run_rvisor(&["admin", "machines", "ls"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), builtin.len() + 1, "header + all entries");
    for col in [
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
    ] {
        assert!(lines[0].contains(col), "header missing {col}: {}", lines[0]);
    }
    assert!(stdout.contains("m8a.16xlarge"));
    assert!(stdout.contains("bm-zen5-32c"));
    assert!(stdout.contains("8x nvidia-h100"));

    // JSON mode (both local --json and global --json)
    let out_json = run_rvisor(&["admin", "machines", "ls", "--json"]);
    assert!(out_json.status.success());
    let val = parse_json(std::str::from_utf8(&out_json.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("count").and_then(JsonValue::as_u64),
        Some(builtin.len() as u64)
    );
    let machines = obj.get("machines").and_then(JsonValue::as_array).unwrap();
    assert_eq!(machines.len(), builtin.len());

    // Deterministic sorted order by machine_type
    let names: Vec<&str> = machines
        .iter()
        .map(|m| {
            m.as_object()
                .unwrap()
                .get("machine_type")
                .and_then(JsonValue::as_str)
                .unwrap()
        })
        .collect();
    let expected_names: Vec<&str> = builtin.entries().map(|e| e.machine_type()).collect();
    assert_eq!(names, expected_names);

    // Verify full MachineCatalogEntry schema on an entry with GPU + NUMA + sensitive
    let p5 = machines
        .iter()
        .find(|m| {
            m.as_object()
                .unwrap()
                .get("machine_type")
                .and_then(JsonValue::as_str)
                == Some("p5.48xlarge")
        })
        .expect("p5.48xlarge present")
        .as_object()
        .unwrap();
    assert_eq!(p5.get("provider").and_then(JsonValue::as_str), Some("aws"));
    assert_eq!(p5.get("arch").and_then(JsonValue::as_str), Some("x86_64"));
    assert_eq!(
        p5.get("cpu_millis").and_then(JsonValue::as_u64),
        Some(192_000)
    );
    assert_eq!(p5.get("vcpus").and_then(JsonValue::as_u64), Some(192));
    assert_eq!(
        p5.get("ram_mib").and_then(JsonValue::as_u64),
        Some(2_097_152)
    );
    assert_eq!(
        p5.get("disk_mib").and_then(JsonValue::as_u64),
        Some(30_720_000)
    );
    assert!(p5.get("cpu_perf_score").is_some());
    assert_eq!(
        p5.get("cpu_class").and_then(JsonValue::as_str),
        Some("zen3")
    );
    assert!(p5.get("cpu_caps_mask").and_then(JsonValue::as_u64).unwrap() > 0);
    let caps: Vec<&str> = p5
        .get("cpu_caps")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(caps, vec!["sse4.2", "aes_ni", "pclmulqdq", "avx2"]);
    let numa = p5.get("numa").and_then(JsonValue::as_object).unwrap();
    assert_eq!(numa.get("nodes").and_then(JsonValue::as_u64), Some(2));
    assert_eq!(
        numa.get("cores_per_node").and_then(JsonValue::as_u64),
        Some(96)
    );
    assert_eq!(
        numa.get("ram_mib_per_node").and_then(JsonValue::as_u64),
        Some(1_048_576)
    );
    assert_eq!(
        numa.get("chiplets_per_node").and_then(JsonValue::as_u64),
        Some(6)
    );
    assert_eq!(
        numa.get("total_chiplets").and_then(JsonValue::as_u64),
        Some(12)
    );
    assert_eq!(
        p5.get("gpu_kind").and_then(JsonValue::as_str),
        Some("nvidia-h100")
    );
    assert_eq!(p5.get("gpu_count").and_then(JsonValue::as_u64), Some(8));
    assert_eq!(
        p5.get("sensitive_pool_eligible")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        p5.get("hourly_on_demand_millicents")
            .and_then(JsonValue::as_u64),
        Some(9_832_200)
    );
    assert_eq!(
        p5.get("hourly_spot_millicents").and_then(JsonValue::as_u64),
        Some(3_440_000)
    );

    // Global --json produces identical output
    let out_global = run_rvisor(&["--json", "admin", "machines", "ls"]);
    assert!(out_global.status.success());
    assert_eq!(out_global.stdout, out_json.stdout);
}

#[test]
fn machines_ls_filters_and_rejects_invalid_inputs() {
    // --provider bare-metal
    let out = run_rvisor(&[
        "admin",
        "machines",
        "ls",
        "--provider",
        "bare-metal",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let machines = val
        .as_object()
        .unwrap()
        .get("machines")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(!machines.is_empty());
    for m in machines {
        assert_eq!(
            m.as_object()
                .unwrap()
                .get("provider")
                .and_then(JsonValue::as_str),
            Some("bare-metal")
        );
    }

    // --arch aarch64 --min-cpu-perf 1.25
    let out = run_rvisor(&[
        "admin",
        "machines",
        "ls",
        "--arch",
        "aarch64",
        "--min-cpu-perf",
        "1.25",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let machines = val
        .as_object()
        .unwrap()
        .get("machines")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(!machines.is_empty());
    for m in machines {
        let obj = m.as_object().unwrap();
        assert_eq!(obj.get("arch").and_then(JsonValue::as_str), Some("aarch64"));
        let perf = match obj.get("cpu_perf_score") {
            Some(JsonValue::Number(n)) => n.as_f64(),
            other => panic!("expected numeric cpu_perf_score, got {other:?}"),
        };
        assert!(perf >= 1.25, "expected perf >= 1.25, got {perf}");
    }

    // --cpu-class zen5 --sensitive
    let out = run_rvisor(&[
        "admin",
        "machines",
        "ls",
        "--cpu-class",
        "zen5",
        "--sensitive",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let names: Vec<&str> = val
        .as_object()
        .unwrap()
        .get("machines")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|m| {
            m.as_object()
                .unwrap()
                .get("machine_type")
                .and_then(JsonValue::as_str)
                .unwrap()
        })
        .collect();
    assert_eq!(names, vec!["bm-zen5-32c", "m8a.16xlarge"]);

    // --gpu nvidia-h100:8 and --gpu nvidia-l40s
    let out = run_rvisor(&[
        "admin",
        "machines",
        "ls",
        "--gpu",
        "nvidia-h100:8",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("count")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    let out = run_rvisor(&["admin", "machines", "ls", "--gpu", "nvidia-l40s", "--json"]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("count")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    // Invalid filter rejections must fail with exit code 2
    let bad_invocations: &[&[&str]] = &[
        &["admin", "machines", "ls", "--provider", "azure"],
        &["admin", "machines", "ls", "--arch", "mips"],
        &["admin", "machines", "ls", "--min-cpu-perf", "NaN"],
        &["admin", "machines", "ls", "--min-cpu-perf", "inf"],
        &["admin", "machines", "ls", "--min-cpu-perf", "-1.0"],
        &["admin", "machines", "ls", "--gpu", "nvidia-h100:0"],
        &["admin", "machines", "ls", "--gpu", ":4"],
        &["admin", "machines", "ls", "--gpu", "nvidia-h100:abc"],
        &["admin", "machines", "ls", "--bogus-flag"],
    ];
    for args in bad_invocations {
        let out = run_rvisor(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn machines_show_known_and_unknown() {
    // Human output
    let out = run_rvisor(&["admin", "machines", "show", "bm-zen5-32c"]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("machine_type: bm-zen5-32c"));
    assert!(human.contains("provider: bare-metal"));
    assert!(human.contains("avx512f"));
    assert!(human.contains("nodes=2"));
    assert!(human.contains("sensitive_pool_eligible: yes"));
    assert!(human.contains("not offered"));

    // JSON output
    let out = run_rvisor(&["admin", "machines", "show", "m8a.16xlarge", "--json"]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("machine_type").and_then(JsonValue::as_str),
        Some("m8a.16xlarge")
    );
    assert_eq!(
        obj.get("cpu_class").and_then(JsonValue::as_str),
        Some("zen5")
    );
    assert_eq!(obj.get("gpu_kind"), Some(&JsonValue::Null));

    // Unknown machine type
    let out = run_rvisor(&["admin", "machines", "show", "nonexistent.99xlarge"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nonexistent.99xlarge"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn machines_cpu_class_known_and_unknown() {
    // zen5 human
    let out = run_rvisor(&["admin", "machines", "cpu-class", "zen5"]);
    assert!(out.status.success());
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("class_name: zen5"));
    assert!(human.contains("arch: x86_64"));
    assert!(human.contains("avx512f"));
    assert!(human.contains("m8a.16xlarge"));
    assert!(human.contains("bm-zen5-32c"));

    // graviton4 json
    let out = run_rvisor(&["admin", "machines", "cpu-class", "graviton4", "--json"]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("class_name").and_then(JsonValue::as_str),
        Some("graviton4")
    );
    assert_eq!(obj.get("arch").and_then(JsonValue::as_str), Some("aarch64"));
    let caps: Vec<&str> = obj
        .get("required_cpu_caps")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(caps.contains(&"sve2"));
    let machines: Vec<&str> = obj
        .get("machines")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(machines.contains(&"c8g.16xlarge"));
    assert!(machines.contains(&"bm-graviton4-32c"));

    // Unknown class returns non-zero and lists valid classes
    let out = run_rvisor(&["admin", "machines", "cpu-class", "pentium4"]);
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("pentium4"));
    assert!(stderr.contains("zen5"));
    assert!(stderr.contains("graviton4"));
}

#[test]
fn machines_check_version_pass_fail_malformed_and_json() {
    // In-window pass (human)
    let out = run_rvisor(&[
        "admin",
        "machines",
        "check-version",
        "--current",
        "v9",
        "--target",
        "v10",
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK:"));

    // In-window pass (json)
    let out = run_rvisor(&[
        "admin",
        "machines",
        "check-version",
        "--current",
        "v10",
        "--target",
        "v10",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("compatible").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(obj.get("current").and_then(JsonValue::as_str), Some("v10"));
    assert_eq!(obj.get("target").and_then(JsonValue::as_str), Some("v10"));
    assert_eq!(obj.get("max_skew").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(
        obj.get("min_supported").and_then(JsonValue::as_str),
        Some("v9")
    );
    assert_eq!(obj.get("skew").and_then(JsonValue::as_u64), Some(0));
    assert_eq!(obj.get("error"), Some(&JsonValue::Null));

    // Skew violation (human) -> exit 1
    let out = run_rvisor(&[
        "admin",
        "machines",
        "check-version",
        "--current",
        "v8",
        "--target",
        "v10",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("v8"));

    // Skew violation (json) -> valid JSON + exit 1
    let out = run_rvisor(&[
        "admin",
        "machines",
        "check-version",
        "--current",
        "v11",
        "--target",
        "v10",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("compatible").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(obj.get("error").and_then(JsonValue::as_str).is_some());

    // Custom --max-skew allows v8 against v10
    let out = run_rvisor(&[
        "admin",
        "machines",
        "check-version",
        "--current",
        "v8",
        "--target",
        "v10",
        "--max-skew",
        "2",
    ]);
    assert!(out.status.success());

    // Malformed version tags -> exit 2
    for bad in ["v0", "10", "v01", "v", "v-1"] {
        let out = run_rvisor(&[
            "admin",
            "machines",
            "check-version",
            "--current",
            bad,
            "--target",
            "v10",
        ]);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for bad version {bad}"
        );
    }
}

#[test]
fn machines_help_flags_succeed() {
    for args in [
        &["admin", "machines", "--help"][..],
        &["admin", "machines", "-h"][..],
        &["admin", "machines", "--help"][..],
        &["admin", "machines", "ls", "--help"][..],
        &["admin", "machines", "show", "--help"][..],
        &["admin", "machines", "cpu-class", "--help"][..],
        &["admin", "machines", "check-version", "--help"][..],
        &["admin", "machines", "probe", "--help"][..],
        &["admin", "machines", "hillclimb", "--help"][..],
        &["admin", "machines", "help", "probe"][..],
        &["admin", "machines", "help", "hillclimb"][..],
    ] {
        let out = run_rvisor(args);
        assert!(
            out.status.success(),
            "help failed for {args:?}: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("Usage:"),
            "missing Usage in {args:?}"
        );
    }
}

#[test]
fn machines_probe_synthetic_sysfs_verify_and_catalog() {
    let fx = TempFixtureDir::new("probe-g6e");

    // Populate a synthetic g6e.12xlarge host: 48 vCPUs, 393216 MiB RAM, 4x NVIDIA L40S,
    // AVX-512 AI flags (superset of X86_BASELINE), 1 NUMA node, 3623936 MiB ephemeral NVMe.
    fx.write("sys/devices/system/cpu/online", "0-23,24-47\n");
    fx.write("sys/devices/system/node/online", "0\n");
    fx.write(
        "proc/meminfo",
        &format!(
            "MemTotal:       {} kB\nMemFree:        1048576 kB\n",
            393_216u64 * 1024
        ),
    );
    fx.write(
        "proc/cpuinfo",
        "\
processor\t: 0
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16

processor\t: 1
flags\t\t: fpu sse4_2 aes pclmulqdq avx2 avx512f avx512_vnni avx512_bf16
",
    );
    for idx in 0..4 {
        let base = format!("sys/bus/pci/devices/0000:00:1{idx}.0");
        fx.write(&format!("{base}/vendor"), "0x10de\n");
        fx.write(&format!("{base}/device"), "0x26b9\n");
        fx.write(&format!("{base}/class"), "0x030200\n");
    }
    fx.write(
        "sys/block/nvme0n1/size",
        &format!("{}\n", 1_811_968u64 * 2048),
    );
    fx.write("sys/block/nvme0n1/removable", "0\n");
    fx.write(
        "sys/block/nvme1n1/size",
        &format!("{}\n", 1_811_968u64 * 2048),
    );
    fx.write("sys/block/nvme1n1/removable", "0\n");
    fx.write("sys/block/loop0/size", "999999999\n");
    fx.write("sys/block/loop0/removable", "0\n");

    let sys_root = fx.path().join("sys");
    let proc_root = fx.path().join("proc");
    let sys_str = sys_root.to_str().unwrap();
    let proc_str = proc_root.to_str().unwrap();

    // 1. Human probe output
    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("arch: x86_64"));
    assert!(human.contains("vcpus: 48"));
    assert!(human.contains("ram_mib: 393216"));
    assert!(human.contains("disk_mib: 3623936"));
    assert!(human.contains("avx512f"));
    assert!(human.contains("gpu: 4x nvidia-l40s"));

    // 2. JSON probe output
    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj.get("arch").and_then(JsonValue::as_str), Some("x86_64"));
    assert_eq!(obj.get("vcpus").and_then(JsonValue::as_u64), Some(48));
    assert_eq!(
        obj.get("ram_mib").and_then(JsonValue::as_u64),
        Some(393_216)
    );
    assert_eq!(
        obj.get("disk_mib").and_then(JsonValue::as_u64),
        Some(3_623_936)
    );
    assert_eq!(obj.get("numa_nodes").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(
        obj.get("gpu_kind").and_then(JsonValue::as_str),
        Some("nvidia-l40s")
    );
    assert_eq!(obj.get("gpu_count").and_then(JsonValue::as_u64), Some(4));

    // 3. --verify matching profile (human + json) -> exit 0
    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--verify",
        "g6e.12xlarge",
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("verify: PASS"));

    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--verify",
        "g6e.12xlarge",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj.get("verified").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        obj.get("machine_type").and_then(JsonValue::as_str),
        Some("g6e.12xlarge")
    );
    assert_eq!(obj.get("mismatch"), Some(&JsonValue::Null));
    assert!(obj.get("profile").and_then(JsonValue::as_object).is_some());
    assert_eq!(
        obj.get("registry_digest")
            .and_then(JsonValue::as_str)
            .map(str::len),
        Some(64)
    );

    // 4. --verify mismatched profile (human + json) -> exit 1
    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--verify",
        "m8a.16xlarge",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("m8a.16xlarge"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--verify",
        "m8a.16xlarge",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("verified").and_then(JsonValue::as_bool),
        Some(false)
    );
    let mismatch = obj.get("mismatch").and_then(JsonValue::as_object).unwrap();
    assert_eq!(
        mismatch.get("kind").and_then(JsonValue::as_str),
        Some("cpu_count_mismatch")
    );
    assert_eq!(
        mismatch.get("expected_vcpus").and_then(JsonValue::as_u64),
        Some(64)
    );
    assert_eq!(
        mismatch.get("observed_vcpus").and_then(JsonValue::as_u64),
        Some(48)
    );

    // 5. --verify unknown machine type -> exit 3 (matching `machines show`)
    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--verify",
        "unknown.99xlarge",
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown.99xlarge"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 6. --catalog custom JSON snapshot works with `probe --verify` and `ls`
    let snapshot =
        MachineCatalogSnapshot::from_registry(&MachineRegistry::builtin(), 1_700_000_000);
    let catalog_path = fx.write("catalog.json", &snapshot.to_canonical_json());
    let catalog_str = catalog_path.to_str().unwrap();

    let out = run_rvisor(&[
        "admin",
        "machines",
        "probe",
        "--sysfs-root",
        sys_str,
        "--proc-root",
        proc_str,
        "--arch",
        "x86_64",
        "--catalog",
        catalog_str,
        "--verify",
        "g6e.12xlarge",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("verified")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn machines_probe_live_linux_host_smoke() {
    let out = run_rvisor(&["admin", "machines", "probe", "--json"]);
    assert!(
        out.status.success(),
        "live probe failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    let arch = obj.get("arch").and_then(JsonValue::as_str).unwrap();
    assert!(arch == "x86_64" || arch == "aarch64", "arch={arch}");
    assert!(obj.get("vcpus").and_then(JsonValue::as_u64).unwrap() >= 1);
    assert!(obj.get("ram_mib").and_then(JsonValue::as_u64).unwrap() >= 1);
    assert!(obj.get("numa_nodes").and_then(JsonValue::as_u64).unwrap() >= 1);
}

#[test]
fn machines_hillclimb_promote_hold_reject_policy_and_malformed() {
    let fx = TempFixtureDir::new("hillclimb");
    let reg_digest = hex_digest(&MachineRegistry::builtin().registry_digest());
    let rootfs_digest = "11".repeat(32);

    let make_manifest_json = |ami_id: &str, arch: &str, region: &str| {
        format!(
            r#"{{
              "ami_id": "{ami_id}",
              "region": "{region}",
              "arch": "{arch}",
              "kernel_version": "6.12.18-rvisor",
              "worker_version": "v12",
              "warden_version": "v12",
              "rootfs_sha256": "{rootfs_digest}",
              "kernel_cmdline": ["console=ttyS0", "quiet"],
              "sysctl_profile": {{"vm.max_map_count": "1048576"}},
              "registry_digest": "{reg_digest}"
            }}"#
        )
    };

    // Baseline using `summary` (total = 4500 + 1100 + 250 + 120 + 80 + 200 = 6250ms)
    let baseline_json = format!(
        r#"{{
          "manifest": {},
          "summary": {{
            "sample_count": 20,
            "instance_launch": {{"p50_ms": 4500, "p95_ms": 4500, "max_ms": 4500}},
            "kernel_boot":     {{"p50_ms": 1100, "p95_ms": 1100, "max_ms": 1100}},
            "init_to_worker":  {{"p50_ms": 250,  "p95_ms": 250,  "max_ms": 250}},
            "svid_attest":     {{"p50_ms": 120,  "p95_ms": 120,  "max_ms": 120}},
            "hello_join":      {{"p50_ms": 80,   "p95_ms": 80,   "max_ms": 80}},
            "first_job_ready": {{"p50_ms": 200,  "p95_ms": 200,  "max_ms": 200}},
            "total":           {{"p50_ms": 6250, "p95_ms": 6250, "max_ms": 6250}}
          }}
        }}"#,
        make_manifest_json("ami-base-001", "x86_64", "us-west")
    );
    let baseline_path = fx.write("baseline.json", &baseline_json);
    let baseline_str = baseline_path.to_str().unwrap();

    // Candidate 1 (Promote): using `traces` array, total = 5650ms (-600ms)
    let promote_json = format!(
        r#"{{
          "manifest": {},
          "traces": [
            {{
              "instance_launch_ms": 4200,
              "kernel_boot_ms": 850,
              "init_to_worker_ms": 200,
              "svid_attest_ms": 120,
              "hello_join_ms": 80,
              "first_job_ready_ms": 200
            }}
          ]
        }}"#,
        make_manifest_json("ami-cand-promote", "x86_64", "us-west")
    );
    let promote_path = fx.write("cand-promote.json", &promote_json);
    let promote_str = promote_path.to_str().unwrap();

    // Human table mode -> exit 0
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        promote_str,
    ]);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("verdict: PROMOTE"));
    assert!(human.contains("ami-base-001"));
    assert!(human.contains("ami-cand-promote"));
    assert!(human.contains("instance_launch"));
    assert!(human.contains("-600ms"));

    // Markdown mode -> exit 0
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        promote_str,
        "--markdown",
    ]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("### AMI Hillclimb:"));

    // JSON mode -> exit 0
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        promote_str,
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("verdict").and_then(JsonValue::as_str),
        Some("promote")
    );
    assert_eq!(
        obj.get("delta_total_p95_ms").and_then(JsonValue::as_i64),
        Some(-600)
    );
    assert_eq!(
        obj.get("stage_deltas")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(6)
    );

    // Candidate 2 (Hold): -50ms improvement (within 100ms noise band) -> exit 0
    let hold_json = format!(
        r#"{{
          "manifest": {},
          "traces": [
            {{
              "instance_launch_ms": 4500,
              "kernel_boot_ms": 1050,
              "init_to_worker_ms": 250,
              "svid_attest_ms": 120,
              "hello_join_ms": 80,
              "first_job_ready_ms": 200
            }}
          ]
        }}"#,
        make_manifest_json("ami-cand-hold", "x86_64", "us-west")
    );
    let hold_path = fx.write("cand-hold.json", &hold_json);
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        hold_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("verdict")
            .and_then(JsonValue::as_str),
        Some("hold")
    );

    // Candidate 3 (Reject): kernel_boot regressed +300ms (> 250ms default) -> exit 1
    let reject_json = format!(
        r#"{{
          "manifest": {},
          "traces": [
            {{
              "instance_launch_ms": 3500,
              "kernel_boot_ms": 1400,
              "init_to_worker_ms": 250,
              "svid_attest_ms": 120,
              "hello_join_ms": 80,
              "first_job_ready_ms": 200
            }}
          ]
        }}"#,
        make_manifest_json("ami-cand-reject", "x86_64", "us-west")
    );
    let reject_path = fx.write("cand-reject.json", &reject_json);
    let reject_str = reject_path.to_str().unwrap();

    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        reject_str,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.get("verdict").and_then(JsonValue::as_str),
        Some("reject")
    );
    let kb = obj
        .get("stage_deltas")
        .and_then(JsonValue::as_array)
        .unwrap()
        .iter()
        .find(|d| {
            d.as_object()
                .unwrap()
                .get("stage")
                .and_then(JsonValue::as_str)
                == Some("kernel_boot")
        })
        .unwrap()
        .as_object()
        .unwrap();
    assert_eq!(kb.get("regressed").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        kb.get("delta_p95_ms").and_then(JsonValue::as_i64),
        Some(300)
    );

    // Policy override: raise max_stage_p95_regression_ms to 400 -> now promotes (exit 0)
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        reject_str,
        "--max-stage-p95-regression-ms",
        "400",
        "--json",
    ]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("verdict")
            .and_then(JsonValue::as_str),
        Some("promote")
    );

    // Budget override: tighten max_kernel_boot_ms to 500 -> reject (exit 1), unless --allow-budget-violations
    let budget_path = fx.write("budget.json", r#"{"max_kernel_boot_ms": 500}"#);
    let budget_str = budget_path.to_str().unwrap();
    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        promote_str,
        "--budget",
        budget_str,
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(1));
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("budget_violations")
            .and_then(JsonValue::as_array)
            .map(<[_]>::len),
        Some(1)
    );

    let out = run_rvisor(&[
        "admin",
        "machines",
        "hillclimb",
        "--baseline",
        baseline_str,
        "--candidate",
        promote_str,
        "--budget",
        budget_str,
        "--allow-budget-violations",
        "--json",
    ]);
    assert!(out.status.success());

    // Malformed / missing / invalid files -> exit 2
    let bad_path = fx.write("malformed.json", "{ not valid json");
    let bad_str = bad_path.to_str().unwrap();
    let missing_path = fx.path().join("does-not-exist.json");
    let missing_str = missing_path.to_str().unwrap();

    for args in [
        &["admin", "machines", "hillclimb"][..],
        &["admin", "machines", "hillclimb", "--baseline", baseline_str][..],
        &[
            "admin",
            "machines",
            "hillclimb",
            "--baseline",
            missing_str,
            "--candidate",
            promote_str,
        ][..],
        &[
            "admin",
            "machines",
            "hillclimb",
            "--baseline",
            bad_str,
            "--candidate",
            promote_str,
        ][..],
    ] {
        let out = run_rvisor(args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn machines_hillclimb_reads_manifest_host_features() {
    let fx = TempFixtureDir::new("hillclimb-host-features");
    let reg_digest = hex_digest(&MachineRegistry::builtin().registry_digest());
    let rootfs_digest = "11".repeat(32);
    let stage = r#"{"p50_ms": 100, "p95_ms": 100, "max_ms": 100}"#;
    let file = |name: &str, ami_id: &str, host_features: Option<&str>| {
        let host_features_line = match host_features {
            Some(v) => format!(",\n                \"host_features\": {v}"),
            None => String::new(),
        };
        let json = format!(
            r#"{{
              "manifest": {{
                "ami_id": "{ami_id}",
                "region": "us-west",
                "arch": "x86_64",
                "kernel_version": "6.12.18-rvisor",
                "worker_version": "v12",
                "warden_version": "v12",
                "rootfs_sha256": "{rootfs_digest}",
                "sysctl_profile": {{"vm.unprivileged_userfaultfd": "0"}},
                "registry_digest": "{reg_digest}"{host_features_line}
              }},
              "summary": {{
                "sample_count": 20,
                "instance_launch": {stage},
                "kernel_boot": {stage},
                "init_to_worker": {stage},
                "svid_attest": {stage},
                "hello_join": {stage},
                "first_job_ready": {stage},
                "total": {{"p50_ms": 600, "p95_ms": 600, "max_ms": 600}}
              }}
            }}"#
        );
        fx.write(name, &json).to_str().unwrap().to_owned()
    };
    let hillclimb = |baseline: &str, candidate: &str| {
        run_rvisor(&[
            "admin",
            "machines",
            "hillclimb",
            "--baseline",
            baseline,
            "--candidate",
            candidate,
            "--json",
        ])
    };
    let candidate_digest = |baseline: &str, candidate: &str| -> String {
        let out = hillclimb(baseline, candidate);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
        val.as_object()
            .unwrap()
            .get("candidate_digest")
            .and_then(JsonValue::as_str)
            .expect("candidate_digest in hillclimb --json")
            .to_owned()
    };

    let plain = file("plain.json", "ami-same", Some("[]"));
    let null_field = file("null.json", "ami-same", Some("null"));
    let absent = file("absent.json", "ami-same", None);
    let vivid = file("vivid.json", "ami-same", Some(r#"["vivid-userfaultfd"]"#));

    let plain_digest = candidate_digest(&plain, &plain);
    let null_digest = candidate_digest(&plain, &null_field);
    let absent_digest = candidate_digest(&plain, &absent);
    let vivid_digest = candidate_digest(&plain, &vivid);

    assert_eq!(
        null_digest, plain_digest,
        "null host_features must hash the same as []"
    );
    assert_eq!(
        absent_digest, plain_digest,
        "absent host_features must hash the same as []"
    );
    assert_ne!(
        vivid_digest, plain_digest,
        "vivid-userfaultfd must change candidate_digest for an otherwise identical manifest"
    );

    for bad in [r#"["no-such-feature"]"#, r#""vivid-userfaultfd""#, "[1]"] {
        let unknown = file("bad.json", "ami-bad", Some(bad));
        let out = hillclimb(&plain, &unknown);
        assert_eq!(out.status.code(), Some(2), "{bad}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("host_features"),
            "{bad}"
        );
    }
}
