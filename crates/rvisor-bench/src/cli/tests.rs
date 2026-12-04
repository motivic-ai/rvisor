use std::path::PathBuf;
use std::time::Duration;

use rvisor_bench::gpu_parity::RestoreFault;
use rvisor_bench::{
    ChatterBody, GpuParityConfig, GpuSnapshotConfig, GpuWorkload, run_gpu_snapshot_scoreboard,
};

use super::commands::{ChatterCliAction, parse_chatter_args};
use super::gpu::{
    GpuCliAction, GpuSnapshotCliAction, evaluate_gpu_snapshot_exit_code, parse_gpu_args,
    parse_gpu_parity_args, parse_gpu_snapshot_args,
};

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|v| (*v).to_owned()).collect()
}

#[test]
fn gpu_cli_defaults_and_flags() {
    let act = parse_gpu_args(&s(&["gpu"]), None).unwrap();
    let GpuCliAction::Run {
        config,
        json,
        save,
        compare,
    } = act
    else {
        panic!("expected Run");
    };
    assert_eq!(config.iters, 3);
    assert_eq!(config.warmup, 1);
    assert_eq!(
        config.guest_uuid.as_deref(),
        Some(rvisor_bench::gpu::DEFAULT_GUEST_UUID)
    );
    assert_eq!(
        config.guest_pci.as_deref(),
        Some(rvisor_bench::gpu::DEFAULT_GUEST_PCI)
    );
    assert!(!config.self_test);
    assert!(!json);
    assert!(save.is_none());
    assert!(compare.is_none());

    let act = parse_gpu_args(
        &s(&[
            "gpu",
            "--iters",
            "5",
            "--warmup",
            "2",
            "--workloads",
            "nvidia-smi,cuda_uvm",
            "--runsc-platform",
            "kvm",
            "--skip-runsc",
            "--rvisor-platform",
            "ptrace",
            "--image",
            "abc123",
            "--blob-dir",
            "/tmp/blobs",
            "--driver-layer",
            "/tmp/layer",
            "--guest-uuid",
            "GPU-00000000-1111-2222-3333-444444444444",
            "--guest-pci",
            "none",
            "--cold",
            "--require-gpu",
            "--self-test",
            "--json",
            "--save",
            "/tmp/out.json",
            "--compare",
            "/tmp/base.json",
        ]),
        Some(PathBuf::from("/env/python")),
    )
    .unwrap();
    let GpuCliAction::Run {
        config,
        json,
        save,
        compare,
    } = act
    else {
        panic!("expected Run");
    };
    assert_eq!(config.iters, 5);
    assert_eq!(config.warmup, 2);
    assert_eq!(
        config.workloads,
        vec![GpuWorkload::NvidiaSmi, GpuWorkload::CudaUvm]
    );
    assert_eq!(config.runsc_platform, "kvm");
    assert!(config.skip_runsc);
    assert_eq!(config.rvisor_platform, "ptrace");
    assert_eq!(config.image.as_deref(), Some("abc123"));
    assert_eq!(config.blob_dir, Some(PathBuf::from("/tmp/blobs")));
    assert_eq!(config.driver_layer, Some(PathBuf::from("/tmp/layer")));
    assert_eq!(
        config.guest_uuid.as_deref(),
        Some("GPU-00000000-1111-2222-3333-444444444444")
    );
    assert!(config.guest_pci.is_none());
    assert_eq!(config.torch_python, Some(PathBuf::from("/env/python")));
    assert!(config.cold);
    assert!(config.require_gpu);
    assert!(config.self_test);
    assert!(json);
    assert_eq!(save, Some(PathBuf::from("/tmp/out.json")));
    assert_eq!(compare, Some(PathBuf::from("/tmp/base.json")));
}

#[test]
fn gpu_cli_rejects_invalid_args() {
    assert!(parse_gpu_args(&s(&["gpu", "--iters", "0"]), None).is_err());
    assert!(parse_gpu_args(&s(&["gpu", "--workloads", "nope"]), None).is_err());
    assert!(parse_gpu_args(&s(&["gpu", "--image", "deadbeef"]), None).is_err());
    assert!(parse_gpu_args(&s(&["gpu", "--unknown-flag"]), None).is_err());
    assert!(parse_gpu_args(&s(&["gpu", "--self-test=1"]), None).is_err());
    assert!(parse_gpu_args(&s(&["gpu", "--skip-runsc=true"]), None).is_err());
    assert_eq!(
        parse_gpu_args(&s(&["gpu", "--help"]), None).unwrap(),
        GpuCliAction::Help
    );
}

#[test]
fn gpu_cli_accepts_equals_spelling() {
    let both = |sub: &str, pairs: &[(&str, &str)]| {
        let mut eq = vec![sub.to_owned()];
        let mut sp = vec![sub.to_owned()];
        for &(k, v) in pairs {
            eq.push(format!("{k}={v}"));
            sp.push(k.to_owned());
            sp.push(v.to_owned());
        }
        (eq, sp)
    };
    let (eq, sp) = both(
        "gpu",
        &[
            ("--iters", "5"),
            ("--warmup", "2"),
            ("--workloads", "nvidia-smi,ckpt_cycle"),
            ("--runsc-bin", "/opt/runsc"),
            ("--runsc-platform", "kvm"),
            ("--warden-bin", "/opt/warden"),
            ("--broker-bin", "/opt/broker"),
            ("--rvisor-platform", "ptrace"),
            ("--image", "abc123"),
            ("--blob-dir", "/tmp/blobs"),
            ("--driver-layer", "/tmp/layer"),
            ("--guest-uuid", "none"),
            ("--guest-pci", "none"),
            ("--save", "/tmp/out.json"),
            ("--compare", "/tmp/base.json"),
        ],
    );
    assert_eq!(
        parse_gpu_args(&eq, None).unwrap(),
        parse_gpu_args(&sp, None).unwrap()
    );

    let (eq, sp) = both(
        "gpu-snapshot",
        &[
            ("--vram-sizes", "64MiB,512MiB"),
            ("--runs", "4"),
            ("--warden", "/opt/w"),
            ("--gpuio-broker", "/opt/b"),
            ("--json", "/tmp/s.json"),
        ],
    );
    assert_eq!(
        parse_gpu_snapshot_args(&eq).unwrap(),
        parse_gpu_snapshot_args(&sp).unwrap()
    );
    assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--self-test=1"])).is_err());
}

#[test]
fn gpu_snapshot_cli_defaults_flags_and_errors() {
    let act = parse_gpu_snapshot_args(&s(&["gpu-snapshot"])).unwrap();
    let GpuSnapshotCliAction::Run {
        config,
        json_stdout,
        json_path,
        compare,
    } = act
    else {
        panic!("expected Run");
    };
    assert_eq!(config.runs, 3);
    assert_eq!(config.vram_sizes.len(), 3);
    assert!(!config.allow_unavailable);
    assert!(!config.self_test);
    assert!(!json_stdout);
    assert!(json_path.is_none());
    assert!(compare.is_none());

    let act = parse_gpu_snapshot_args(&s(&[
        "gpu-snapshot",
        "--vram-sizes",
        "64MiB,512MiB",
        "--runs",
        "5",
        "--warden",
        "/opt/rvisor-warden",
        "--gpuio-broker",
        "/opt/rvisor-warden-gpuio",
        "--cuda-probe",
        "/opt/cuda_probe",
        "--uvm-probe",
        "/opt/uvm_probe",
        "--gpu-uuids",
        "GPU-1,GPU-2",
        "--json",
        "/tmp/snap.json",
        "--compare",
        "/tmp/base.json",
        "--allow-unavailable",
        "--self-test",
    ]))
    .unwrap();
    let GpuSnapshotCliAction::Run {
        config,
        json_stdout,
        json_path,
        compare,
    } = act
    else {
        panic!("expected Run");
    };
    assert_eq!(config.vram_sizes, vec![64 * 1024 * 1024, 512 * 1024 * 1024]);
    assert_eq!(config.runs, 5);
    assert_eq!(config.warden, Some(PathBuf::from("/opt/rvisor-warden")));
    assert_eq!(
        config.gpuio_broker,
        Some(PathBuf::from("/opt/rvisor-warden-gpuio"))
    );
    assert_eq!(config.cuda_probe, Some(PathBuf::from("/opt/cuda_probe")));
    assert_eq!(config.uvm_probe, Some(PathBuf::from("/opt/uvm_probe")));
    assert_eq!(config.gpu_uuids, vec!["GPU-1", "GPU-2"]);
    assert!(config.allow_unavailable);
    assert!(config.self_test);
    assert!(!json_stdout);
    assert_eq!(json_path, Some(PathBuf::from("/tmp/snap.json")));
    assert_eq!(compare, Some(PathBuf::from("/tmp/base.json")));

    // `--json` with no following path prints JSON to stdout.
    let act = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--self-test", "--json"])).unwrap();
    let GpuSnapshotCliAction::Run {
        json_stdout,
        json_path,
        ..
    } = act
    else {
        panic!("expected Run");
    };
    assert!(json_stdout);
    assert!(json_path.is_none());

    // Invalid flags and values rejected.
    assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--runs", "0"])).is_err());
    assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--vram-sizes", "0MiB"])).is_err());
    assert!(parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--bogus"])).is_err());
    assert_eq!(
        parse_gpu_snapshot_args(&s(&["gpu-snapshot", "-h"])).unwrap(),
        GpuSnapshotCliAction::Help
    );
}

#[test]
fn gpu_snapshot_cli_rejects_empty_json_path_in_both_spellings() {
    let eq_err = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--json="])).unwrap_err();
    let sp_err = parse_gpu_snapshot_args(&s(&["gpu-snapshot", "--json", ""])).unwrap_err();
    assert_eq!(eq_err, "--json requires a non-empty path");
    assert_eq!(sp_err, eq_err);
}

#[test]
fn gpu_parity_cli_parses_both_spellings_and_rejects_bad_input() {
    let (cfg, json) = parse_gpu_parity_args(&s(&[
        "gpu-parity",
        "--vram-sizes=64MiB,1GiB",
        "--runs",
        "2",
        "--columns",
        "native,warden",
        "--keep-cache",
        "--json=/tmp/out.json",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(cfg.vram_sizes, [64 << 20, 1 << 30]);
    assert_eq!(cfg.runs, 2);
    assert_eq!(cfg.columns, ["native", "warden"]);
    assert!(!cfg.drop_cache);
    assert_eq!(json, Some(PathBuf::from("/tmp/out.json")));

    let (defaults, json) = parse_gpu_parity_args(&s(&["gpu-parity"])).unwrap().unwrap();
    assert_eq!(defaults, GpuParityConfig::default());
    assert_eq!(json, None);
    assert_eq!(parse_gpu_parity_args(&s(&["gpu-parity", "-h"])), Ok(None));

    let (clone, _) = parse_gpu_parity_args(&s(&["gpu-parity", "--columns", "warden", "--clone"]))
        .unwrap()
        .unwrap();
    assert!(clone.clone_live);

    let (stall, _) = parse_gpu_parity_args(&s(&[
        "gpu-parity",
        "--columns=warden",
        "--restore-fault",
        "stall-broker",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(stall.restore_fault, Some(RestoreFault::StallBroker));
    assert_eq!(stall.restore_fault_after, Duration::from_secs(30));
    assert_eq!(stall.restore_fault_reply_within, None);
    let (terminate, _) = parse_gpu_parity_args(&s(&[
        "gpu-parity",
        "--restore-fault-after",
        "7",
        "--restore-fault-reply-within",
        "12",
        "--restore-fault=terminate",
        "--columns=warden",
    ]))
    .unwrap()
    .unwrap();
    assert_eq!(terminate.restore_fault, Some(RestoreFault::Terminate));
    assert_eq!(terminate.restore_fault_after, Duration::from_secs(7));
    assert_eq!(
        terminate.restore_fault_reply_within,
        Some(Duration::from_secs(12))
    );

    for bad in [
        &["gpu-parity", "--columns", "kvm"][..],
        &["gpu-parity", "--runs", "0"],
        &["gpu-parity", "--json"],
        &["gpu-parity", "--json="],
        &["gpu-parity", "--keep-cache=1"],
        &["gpu-parity", "--columns=warden", "--clone=true"],
        &["gpu-parity", "--columns=warden", "--restore-fault=other"],
        &[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault=terminate",
            "--restore-fault-after",
            "0",
        ],
        &["gpu-parity", "--columns=warden", "--restore-fault-after=30"],
        &[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault-reply-within=1",
        ],
        &[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault=terminate",
            "--restore-fault-reply-within=0",
        ],
        &[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault=terminate",
            "--restore-fault-reply-within=1.5",
        ],
        &["gpu-parity", "--bogus"],
    ] {
        assert!(parse_gpu_parity_args(&s(bad)).is_err(), "{bad:?}");
    }
    for delay in ["--restore-fault-after=600", "--restore-fault-after=601"] {
        let err = parse_gpu_parity_args(&s(&[
            "gpu-parity",
            "--columns=warden",
            "--restore-fault=terminate",
            delay,
        ]))
        .unwrap_err();
        assert!(err.contains("less than 600 seconds"), "{err}");
    }
    for bad in [
        &["gpu-parity", "--restore-fault=terminate"][..],
        &[
            "gpu-parity",
            "--restore-fault=stall-broker",
            "--columns=native,warden",
        ],
    ] {
        assert_eq!(
            parse_gpu_parity_args(&s(bad)).unwrap_err(),
            "--restore-fault requires --columns to be exactly warden"
        );
    }
}

#[test]
fn gpu_snapshot_runtime_error_exits_nonzero_even_with_allow_unavailable() {
    let mut cfg = GpuSnapshotConfig {
        self_test: true,
        vram_sizes: vec![64 * 1024 * 1024],
        runs: 1,
        allow_unavailable: true,
        ..GpuSnapshotConfig::default()
    };
    let mut report = run_gpu_snapshot_scoreboard(&cfg).expect("self-test report");
    cfg.self_test = false;

    // Pure unavailable (no runtime error) is excused by `--allow-unavailable`.
    report.live_snapshot_resume[0].unavailable_reason = Some("no NVIDIA GPU detected".to_owned());
    let (code_unavail, _) = evaluate_gpu_snapshot_exit_code(&report, &cfg, true);
    assert_eq!(code_unavail, 0);

    // A runtime error MUST fail invariants and exit non-zero even under `--allow-unavailable`.
    report.uvm_pre_lock_refusal.error = Some("broker exited early with status 1".to_owned());
    let (code_err, msgs) = evaluate_gpu_snapshot_exit_code(&report, &cfg, true);
    assert_eq!(code_err, 1);
    assert!(msgs.iter().any(|m| m.contains("invariant check failed")));
}

#[test]
fn chatter_cli_parses_and_rejects_invalid_args() {
    let act = parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "1000"])).unwrap();
    let ChatterCliAction::Run(cfg) = act else {
        panic!("expected Run");
    };
    assert_eq!(cfg.bytes_per_sec, 1000);
    assert_eq!(cfg.seconds, None);
    assert_eq!(cfg.bytes, None);
    assert_eq!(cfg.body, ChatterBody::Mixed);
    assert_eq!(cfg.seed, 1);

    let act = parse_chatter_args(&s(&[
        "chatter",
        "--bytes-per-sec",
        "50000",
        "--seconds",
        "2.5",
        "--bytes",
        "4096",
        "--body",
        "traceback",
        "--seed",
        "99",
    ]))
    .unwrap();
    let ChatterCliAction::Run(cfg) = act else {
        panic!("expected Run");
    };
    assert_eq!(cfg.bytes_per_sec, 50_000);
    assert_eq!(cfg.seconds, Some(2.5));
    assert_eq!(cfg.bytes, Some(4096));
    assert_eq!(cfg.body, ChatterBody::Traceback);
    assert_eq!(cfg.seed, 99);

    assert_eq!(
        parse_chatter_args(&s(&["chatter", "--help"])).unwrap(),
        ChatterCliAction::Help
    );
    assert!(parse_chatter_args(&s(&["chatter"])).is_err());
    assert!(parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "0"])).is_err());
    assert!(
        parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--seconds", "0"])).is_err()
    );
    assert!(
        parse_chatter_args(&s(&[
            "chatter",
            "--bytes-per-sec",
            "100",
            "--seconds",
            "1e20"
        ]))
        .is_err()
    );
    assert!(
        parse_chatter_args(&s(&[
            "chatter",
            "--bytes-per-sec",
            "100",
            "--seconds",
            "inf"
        ]))
        .is_err()
    );
    assert!(
        parse_chatter_args(&s(&[
            "chatter",
            "--bytes-per-sec",
            "100",
            "--seconds",
            "NaN"
        ]))
        .is_err()
    );
    assert!(
        parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--bytes", "0"])).is_err()
    );
    assert!(
        parse_chatter_args(&s(&["chatter", "--bytes-per-sec", "100", "--body", "nope"])).is_err()
    );
}
