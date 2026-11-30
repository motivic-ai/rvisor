#![forbid(unsafe_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_bench::parse_byte_size;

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
