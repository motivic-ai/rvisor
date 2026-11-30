#![forbid(unsafe_code)]

//! Hermetic black-box CLI integration tests for offline `rvisor machines` subcommands
//! (`ls`, `show`, `cpu-class`, `check-version`) backed by `rvisor-infra-ami`.

use std::process::{Command, Output};

use rvisor_infra_ami::MachineRegistry;
use rvisor_sdk::{JsonValue, parse_json};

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
    let out = run_rvisor(&["machines", "ls"]);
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
    let out_json = run_rvisor(&["machines", "ls", "--json"]);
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
    let out_global = run_rvisor(&["--json", "machines", "ls"]);
    assert!(out_global.status.success());
    assert_eq!(out_global.stdout, out_json.stdout);
}

#[test]
fn machines_ls_filters_and_rejects_invalid_inputs() {
    // --provider bare-metal
    let out = run_rvisor(&["machines", "ls", "--provider", "bare-metal", "--json"]);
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
    let out = run_rvisor(&["machines", "ls", "--gpu", "nvidia-h100:8", "--json"]);
    assert!(out.status.success());
    let val = parse_json(std::str::from_utf8(&out.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        val.as_object()
            .unwrap()
            .get("count")
            .and_then(JsonValue::as_u64),
        Some(1)
    );

    let out = run_rvisor(&["machines", "ls", "--gpu", "nvidia-l40s", "--json"]);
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
        &["machines", "ls", "--provider", "azure"],
        &["machines", "ls", "--arch", "mips"],
        &["machines", "ls", "--min-cpu-perf", "NaN"],
        &["machines", "ls", "--min-cpu-perf", "inf"],
        &["machines", "ls", "--min-cpu-perf", "-1.0"],
        &["machines", "ls", "--gpu", "nvidia-h100:0"],
        &["machines", "ls", "--gpu", ":4"],
        &["machines", "ls", "--gpu", "nvidia-h100:abc"],
        &["machines", "ls", "--bogus-flag"],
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
    let out = run_rvisor(&["machines", "show", "bm-zen5-32c"]);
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
    let out = run_rvisor(&["machines", "show", "m8a.16xlarge", "--json"]);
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
    let out = run_rvisor(&["machines", "show", "nonexistent.99xlarge"]);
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
    let out = run_rvisor(&["machines", "cpu-class", "zen5"]);
    assert!(out.status.success());
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(human.contains("class_name: zen5"));
    assert!(human.contains("arch: x86_64"));
    assert!(human.contains("avx512f"));
    assert!(human.contains("m8a.16xlarge"));
    assert!(human.contains("bm-zen5-32c"));

    // graviton4 json
    let out = run_rvisor(&["machines", "cpu-class", "graviton4", "--json"]);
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
    let out = run_rvisor(&["machines", "cpu-class", "pentium4"]);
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
        &["machines", "--help"][..],
        &["machines", "-h"][..],
        &["help", "machines"][..],
        &["machines", "ls", "--help"][..],
        &["machines", "show", "--help"][..],
        &["machines", "cpu-class", "--help"][..],
        &["machines", "check-version", "--help"][..],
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
