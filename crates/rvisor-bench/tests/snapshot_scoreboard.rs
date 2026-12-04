#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_bench::parse_byte_size;
use rvisor_bench::snapshot::{
    CacheResidencySample, DensityColumnSample, DensityRow, RunscScalingSample, RvisorScalingSample,
    ScalingRow, SnapshotBenchReport, parse_mountinfo_fs,
};

fn bench_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor-bench")
}

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).expect("create test temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn parse_byte_size_unit_cases() {
    assert_eq!(parse_byte_size("4m").unwrap(), 4 * 1024 * 1024);
    assert_eq!(parse_byte_size("64M").unwrap(), 64 * 1024 * 1024);
    assert_eq!(parse_byte_size("256MiB").unwrap(), 256 * 1024 * 1024);
    assert_eq!(parse_byte_size("1g").unwrap(), 1024 * 1024 * 1024);
    assert_eq!(parse_byte_size("4096").unwrap(), 4096);
    assert_eq!(parse_byte_size("4k").unwrap(), 4096);
    assert_eq!(parse_byte_size("8KB").unwrap(), 8192);
    assert_eq!(parse_byte_size("16KiB").unwrap(), 16384);
    assert_eq!(parse_byte_size("1GB").unwrap(), 1024 * 1024 * 1024);
    assert_eq!(parse_byte_size("1GiB").unwrap(), 1024 * 1024 * 1024);

    assert!(parse_byte_size("0").is_err());
    assert!(parse_byte_size("0m").is_err());
    assert!(parse_byte_size("123").is_err());
    assert!(parse_byte_size("999999999999999999999g").is_err());
    assert!(parse_byte_size("garbage").is_err());
    assert!(parse_byte_size("").is_err());
}

#[test]
fn snapshot_cli_rejects_bad_args_and_list_includes_snapshot() {
    let list = Command::new(bench_bin())
        .arg("list")
        .output()
        .expect("run rvisor-bench list");
    assert!(list.status.success());
    let list_stdout = String::from_utf8_lossy(&list.stdout);
    assert!(
        list_stdout.contains("snapshot"),
        "expected `list` to mention snapshot, got:\n{list_stdout}"
    );

    for bad_args in [
        &["snapshot", "--sizes", "0"][..],
        &["snapshot", "--sizes", "123"][..],
        &["snapshot", "--sizes", "garbage"][..],
        &["snapshot", "--clones", "0"][..],
        &["snapshot", "--clones", "abc"][..],
        &["snapshot", "--density-size", "123"][..],
        &["snapshot", "--unknown-flag"][..],
    ] {
        let out = Command::new(bench_bin())
            .args(bad_args)
            .output()
            .expect("run rvisor-bench snapshot with bad args");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {bad_args:?}, got status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn snapshot_hermetic_mock_warden_json_markdown_and_save_compare() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = TestTempDir::new("rvisor-snap-mock");
    let mock_warden = tmp.path().join("mock-warden.sh");
    fs::write(
        &mock_warden,
        "#!/bin/sh\necho 'snapshot_ms=12.345 stw_ms=0.456 restore_ms=2.100 data_bytes=4194304 manifest=deadbeef'\n",
    )
    .expect("write mock warden");
    fs::set_permissions(&mock_warden, fs::Permissions::from_mode(0o755))
        .expect("chmod mock warden");

    let saved_json = tmp.path().join("baseline.json");

    // 1. JSON + --save
    let out_json = Command::new(bench_bin())
        .args([
            "snapshot",
            "--skip-runsc",
            "--skip-density",
            "--sizes",
            "4m",
            "--warden-bin",
        ])
        .arg(&mock_warden)
        .args(["--json", "--save"])
        .arg(&saved_json)
        .output()
        .expect("run snapshot --json --save");
    assert!(
        out_json.status.success(),
        "snapshot --json failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let stdout = String::from_utf8_lossy(&out_json.stdout);
    assert!(
        stdout.contains("\"scoreboard\":\"snapshot\""),
        "stdout={stdout}"
    );
    assert!(stdout.contains("\"size_4194304\""), "stdout={stdout}");
    assert!(stdout.contains("\"snapshot_ms\":12.345"), "stdout={stdout}");
    assert!(stdout.contains("\"stw_ms\":0.456"), "stdout={stdout}");
    assert!(stdout.contains("\"restore_ms\":2.100"), "stdout={stdout}");
    assert!(stdout.contains("\"data_kib\":4096"), "stdout={stdout}");
    assert!(saved_json.is_file(), "baseline JSON not saved");

    // 2. Markdown + --compare against saved baseline
    let out_md = Command::new(bench_bin())
        .args([
            "snapshot",
            "--skip-runsc",
            "--skip-density",
            "--sizes",
            "4m",
            "--warden-bin",
        ])
        .arg(&mock_warden)
        .arg("--compare")
        .arg(&saved_json)
        .output()
        .expect("run snapshot markdown --compare");
    assert!(
        out_md.status.success(),
        "snapshot --compare failed: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md = String::from_utf8_lossy(&out_md.stdout);
    assert!(md.contains("Part A: Snapshot & Restore Scaling"), "md={md}");
    assert!(md.contains("4 MiB (1024 pages)"), "md={md}");
    assert!(md.contains("snap 12.35 ms (stw 0.46 ms)"), "md={md}");
    assert!(md.contains("Snapshot Comparison vs Baseline"), "md={md}");
    assert!(md.contains("scaling[4 MiB].rvisor.snapshot_ms"), "md={md}");
}

#[cfg(target_os = "linux")]
#[test]
fn snapshot_hermetic_native_density_measures_pss_and_reaps_children() {
    let out = Command::new(bench_bin())
        .args([
            "snapshot",
            "--skip-runsc",
            "--skip-rvisor",
            "--sizes",
            "4m",
            "--clones",
            "1,2",
            "--density-size",
            "4m",
            "--json",
        ])
        .output()
        .expect("run native density snapshot scoreboard");
    assert!(
        out.status.success(),
        "native density failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"scoreboard\":\"snapshot\""),
        "stdout={stdout}"
    );
    assert!(stdout.contains("\"clones_1\""), "stdout={stdout}");
    assert!(stdout.contains("\"clones_2\""), "stdout={stdout}");

    // Extract total_pss_kib for clones_1 and clones_2 and verify > 0 (and clones_2 > clones_1).
    let extract_u64 = |section: &str, key: &str| -> u64 {
        let start = stdout
            .find(section)
            .unwrap_or_else(|| panic!("missing {section} in {stdout}"));
        let slice = &stdout[start..];
        let kpos = slice
            .find(key)
            .unwrap_or_else(|| panic!("missing {key} after {section}"));
        let rest = &slice[kpos + key.len()..];
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse::<u64>().expect("parse u64")
    };
    let pss_1 = extract_u64("\"clones_1\":", "\"total_pss_kib\":");
    let pss_2 = extract_u64("\"clones_2\":", "\"total_pss_kib\":");
    assert!(
        pss_1 >= 3000,
        "expected >= 3000 KiB PSS for 4 MiB native clone, got {pss_1}"
    );
    assert!(
        pss_2 > pss_1,
        "expected 2 native clones ({pss_2} KiB) to use more host PSS than 1 ({pss_1} KiB)"
    );
}

#[test]
fn snapshot_compare_matches_density_only_when_size_bytes_matches() {
    let make_sample = |avg_pss: f64, p50_ms: f64| DensityColumnSample {
        total_pss_kib: (avg_pss * 4.0) as u64,
        avg_pss_per_clone_kib: avg_pss,
        private_dirty_kib: 1024,
        latency_p50_ms: p50_ms,
        latency_max_ms: p50_ms + 1.0,
        proc_count: 4,
        used_pss: true,
        worker_pss_kib: None,
        note: None,
    };
    let make_report = |density_size_bytes: u64, avg_pss: f64, p50_ms: f64| SnapshotBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: "linux",
        host_arch: "x86_64",
        host_cpus: 8,
        workload_kind: "test".to_owned(),
        runsc_release: None,
        runsc_platform: "systrap".to_owned(),
        rvisor_platform: "systrap".to_owned(),
        verify_scan: false,
        work_dir_fs: "ext4 (/)".to_owned(),
        density_size_bytes,
        scaling: vec![ScalingRow {
            size_bytes: 4 * 1024 * 1024,
            pages: 1024,
            native_note: "n/a".to_owned(),
            runsc: Err("skipped".to_owned()),
            rvisor: Ok(RvisorScalingSample {
                snapshot_ms: 10.0,
                stw_ms: Some(0.5),
                restore_ms: 2.0,
                restore_verified_ms: None,
                scan_ms: None,
                data_kib: 4096,
                pre_restore_residency: None,
                restore_read_bytes: None,
            }),
        }],
        density: vec![DensityRow {
            clones: 4,
            size_bytes: density_size_bytes,
            pages: (density_size_bytes / 4096) as usize,
            native: Ok(make_sample(avg_pss, p50_ms)),
            runsc: Err("skipped".to_owned()),
            rvisor: Ok(DensityColumnSample {
                worker_pss_kib: Some(2048),
                ..make_sample(avg_pss / 2.0, p50_ms + 2.0)
            }),
        }],
    };

    let tmp = TestTempDir::new("rvisor-snap-compare-size");
    let baseline_path = tmp.path().join("baseline-16m.json");
    let baseline = make_report(16 * 1024 * 1024, 16000.0, 5.0);
    baseline.save_json(&baseline_path).expect("save baseline");

    // Matching density size (16 MiB vs 16 MiB): Part A and Part B both compare cleanly.
    let same_size = make_report(16 * 1024 * 1024, 15000.0, 4.5);
    let cmp_match = same_size
        .compare_baseline_file(&baseline_path)
        .expect("compare matching size");
    assert!(
        cmp_match.contains("scaling[4 MiB].rvisor.snapshot_ms"),
        "expected scaling comparison, got:\n{cmp_match}"
    );
    assert!(
        cmp_match.contains("density[N=4].native.avg_pss_per_clone_kib"),
        "expected native density comparison when size_bytes matches, got:\n{cmp_match}"
    );
    assert!(
        cmp_match.contains("density[N=4].rvisor.avg_pss_per_clone_kib"),
        "expected rvisor density comparison when size_bytes matches, got:\n{cmp_match}"
    );

    // Mismatched density size (4 MiB vs 16 MiB): Part A still compares, Part B is skipped.
    let diff_size = make_report(4 * 1024 * 1024, 4000.0, 2.0);
    let cmp_mismatch = diff_size
        .compare_baseline_file(&baseline_path)
        .expect("compare mismatched size");
    assert!(
        cmp_mismatch.contains("scaling[4 MiB].rvisor.snapshot_ms"),
        "expected scaling comparison to still run, got:\n{cmp_mismatch}"
    );
    assert!(
        !cmp_mismatch.contains("density[N=4]"),
        "expected density comparison to be skipped when size_bytes differs, got:\n{cmp_mismatch}"
    );
    assert!(
        !cmp_mismatch.contains("avg_pss_per_clone_kib"),
        "expected no avg_pss_per_clone_kib diff when size_bytes differs, got:\n{cmp_mismatch}"
    );
}

#[test]
fn parse_mountinfo_fs_selects_longest_prefix_and_handles_tmpfs_vs_disk() {
    let sample = "\
22 1 8:32 / / rw,relatime shared:1 - ext4 /dev/sdd rw,discard,errors=remount-ro
28 22 0:24 / /dev/shm rw,nosuid,nodev shared:7 - tmpfs none rw,size=40960000k
35 22 0:31 / /tmp/my\\040bench rw,relatime - tmpfs tmpfs rw
";
    assert_eq!(
        parse_mountinfo_fs(sample, Path::new("/tmp/rvisor-snapshot-bench-1")).as_deref(),
        Some("ext4 (/)")
    );
    assert_eq!(
        parse_mountinfo_fs(sample, Path::new("/dev/shm/rvisor-snapshot-bench-1")).as_deref(),
        Some("tmpfs (/dev/shm)")
    );
    assert_eq!(
        parse_mountinfo_fs(sample, Path::new("/dev/shm-other")).as_deref(),
        Some("ext4 (/)")
    );
    assert_eq!(
        parse_mountinfo_fs(sample, Path::new("/tmp/my bench/run")).as_deref(),
        Some("tmpfs (/tmp/my bench)")
    );
}

#[test]
fn snapshot_verified_report_formats_residency_and_compares_verified_metrics() {
    let make_report = |runsc_ver_ms: f64, rvisor_ver_ms: f64| SnapshotBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: "linux",
        host_arch: "x86_64",
        host_cpus: 32,
        workload_kind: "freestanding-static-elf (`probe snapshot-verify <pages>`)".to_owned(),
        runsc_release: Some("runsc version release-20261123.2".to_owned()),
        runsc_platform: "systrap".to_owned(),
        rvisor_platform: "systrap".to_owned(),
        verify_scan: true,
        work_dir_fs: "ext4 (/)".to_owned(),
        density_size_bytes: 16 * 1024 * 1024,
        scaling: vec![ScalingRow {
            size_bytes: 1024 * 1024 * 1024,
            pages: 262_144,
            native_note: "n/a".to_owned(),
            runsc: Ok(RunscScalingSample {
                checkpoint_ms: 850.0,
                checkpoint_kib: 1_048_640,
                restore_ms: 42.0,
                restore_verified_ms: Some(runsc_ver_ms),
                scan_ms: Some(runsc_ver_ms - 50.0),
                pre_restore_residency: Some(CacheResidencySample {
                    resident_pages: 262_160,
                    total_pages: 262_160,
                    total_bytes: 1_073_807_360,
                    files: 3,
                    residency_pct: 100.0,
                }),
            }),
            rvisor: Ok(RvisorScalingSample {
                snapshot_ms: 1400.0,
                stw_ms: None,
                restore_ms: 12.0,
                restore_verified_ms: Some(rvisor_ver_ms),
                scan_ms: Some(rvisor_ver_ms - 12.5),
                data_kib: 1_048_600,
                pre_restore_residency: Some(CacheResidencySample {
                    resident_pages: 262_150,
                    total_pages: 262_150,
                    total_bytes: 1_073_766_400,
                    files: 514,
                    residency_pct: 100.0,
                }),
                restore_read_bytes: Some(0),
            }),
        }],
        density: Vec::new(),
    };

    let base = make_report(1200.0, 900.0);
    let md = base.format_table();
    assert!(md.contains("mode: full-scan-verified"), "md={md}");
    assert!(md.contains("storage: ext4 (/)"), "md={md}");
    assert!(
        md.contains("restore-ready 42.00 ms, restore+verify 1200.00 ms"),
        "md={md}"
    );
    assert!(
        md.contains(
            "snap 1400.00 ms (stop), lazy restore-ready 12.00 ms, restore+verify 900.00 ms"
        ),
        "md={md}"
    );
    assert!(md.contains("cache 100.0% (262150/262150p)"), "md={md}");
    assert!(md.contains("io_read 0 KiB"), "md={md}");

    let json = base.format_json();
    assert!(json.contains("\"verify_scan\":true"), "json={json}");
    assert!(json.contains("\"work_dir_fs\":\"ext4 (/)\""), "json={json}");
    assert!(
        json.contains("\"restore_verified_ms\":900.000"),
        "json={json}"
    );
    assert!(json.contains("\"pre_restore_residency\":{"), "json={json}");

    let tmp = TestTempDir::new("rvisor-snap-verified-cmp");
    let baseline_path = tmp.path().join("base.json");
    base.save_json(&baseline_path).expect("save baseline");
    let cur = make_report(1250.0, 800.0);
    let cmp = cur
        .compare_baseline_file(&baseline_path)
        .expect("compare verified baseline");
    assert!(
        cmp.contains("scaling[1 GiB].runsc.restore_verified_ms"),
        "cmp={cmp}"
    );
    assert!(
        cmp.contains("scaling[1 GiB].rvisor.restore_verified_ms"),
        "cmp={cmp}"
    );
    assert!(cmp.contains("scaling[1 GiB].rvisor.scan_ms"), "cmp={cmp}");
}
