#[cfg(unix)]
use std::fs;

use rvisor_conformance::catalog::{Category, Tier};
use rvisor_conformance::cli::run_cli;
use rvisor_conformance::gtest::SubtestStatus;
#[cfg(unix)]
use rvisor_conformance::json::{self, JsonValue};
use rvisor_conformance::matrix::{
    ComparisonDiff, ComparisonMatrix, HostMetadata, LoadedMatrix, PassMatrix, RunnerColumn,
    RvisorPlatformColumn,
};
use rvisor_conformance::runner::{BinaryRunResult, BinaryStatus, TempDir, parse_rvisor_platforms};

#[cfg(unix)]
use super::write_exec_script;

#[test]
fn rvisor_platforms_cli_parsing_dedup_and_validation() {
    if cfg!(target_arch = "x86_64") {
        assert_eq!(
            parse_rvisor_platforms("systrap,kvm,ptrace").unwrap(),
            vec!["systrap", "kvm", "ptrace"]
        );
    }
    assert_eq!(
        parse_rvisor_platforms("systrap,ptrace,systrap").unwrap(),
        vec!["systrap", "ptrace"]
    );
    assert_eq!(
        parse_rvisor_platforms(" PTRACE , auto , ptrace ").unwrap(),
        vec!["ptrace", "auto"]
    );

    assert!(parse_rvisor_platforms("").is_err());
    assert!(parse_rvisor_platforms("   ").is_err());
    assert!(parse_rvisor_platforms("systrap,").is_err());
    assert!(parse_rvisor_platforms(",ptrace").is_err());
    assert!(parse_rvisor_platforms("systrap,,ptrace").is_err());
    let bad = parse_rvisor_platforms("systrap,bogus").unwrap_err();
    assert!(bad.contains("bogus"), "unexpected error: {bad}");

    // CLI rejects conflict between --rvisor-platform and --rvisor-platforms.
    let conflict = run_cli(&[
        "run".into(),
        "--runner".into(),
        "rvisor".into(),
        "--rvisor-platform".into(),
        "systrap".into(),
        "--rvisor-platforms".into(),
        "systrap,ptrace".into(),
    ])
    .unwrap_err();
    assert!(
        conflict.contains("cannot specify both"),
        "unexpected conflict error: {conflict}"
    );

    // CLI rejects --rvisor-platforms when rvisor runner is not selected.
    let wrong_runner = run_cli(&[
        "run".into(),
        "--runner".into(),
        "native".into(),
        "--rvisor-platforms".into(),
        "systrap,ptrace".into(),
    ])
    .unwrap_err();
    assert!(
        wrong_runner.contains("only applies to the rvisor runner"),
        "unexpected error: {wrong_runner}"
    );
}

#[cfg(unix)]
#[test]
fn multi_platform_fake_warden_produces_distinct_per_platform_markdown_and_json() {
    let tmp = TempDir::new("rvisor-multi-plat").unwrap();
    let bins = tmp.path().join("bins");
    fs::create_dir_all(&bins).unwrap();
    let busybox = tmp.path().join("busybox");
    fs::write(&busybox, b"busybox").unwrap();
    let seen_platforms = tmp.path().join("seen_platforms.log");

    // Two synthetic test binaries.
    write_exec_script(
        &bins.join("brk_test"),
        r#"#!/bin/sh
if [ "$1" = "--gtest_list_tests" ]; then
  printf 'BrkTest.\n  Basic\n'
  exit 0
fi
echo "[ RUN      ] BrkTest.Basic"
echo "[       OK ] BrkTest.Basic (1 ms)"
exit 0
"#,
    );
    write_exec_script(
        &bins.join("mmap_test"),
        r#"#!/bin/sh
if [ "$1" = "--gtest_list_tests" ]; then
  printf 'MMapTest.\n  OkCase\n  PtraceFlake\n'
  exit 0
fi
echo "[ RUN      ] MMapTest.OkCase"
echo "[       OK ] MMapTest.OkCase (1 ms)"
echo "[ RUN      ] MMapTest.PtraceFlake"
if [ "${FAKE_WARDEN_PLAT:-}" = "ptrace" ]; then
  echo "[  FAILED  ] MMapTest.PtraceFlake (2 ms)"
  exit 1
fi
echo "[       OK ] MMapTest.PtraceFlake (1 ms)"
exit 0
"#,
    );

    // Fake warden records RVISOR_PLATFORM and forwards it to the guest script.
    let fake_warden = tmp.path().join("fake-warden");
    write_exec_script(
        &fake_warden,
        &format!(
            r#"#!/bin/sh
set -e
if [ "$1" = "--version" ]; then
  echo "fake-warden 0.1.0"
  exit 0
fi
printf '%s\n' "${{RVISOR_PLATFORM:-}}" >> "{}"
ROOT="$2"
BIN="$4"
shift 4
if [ "${{1:-}}" = "--" ]; then
  shift
fi
FAKE_WARDEN_PLAT="${{RVISOR_PLATFORM:-}}" exec "$ROOT$BIN" "$@"
"#,
            seen_platforms.display()
        ),
    );

    // 1. `--compare-runners rvisor --rvisor-platforms systrap,ptrace`
    let out_md = tmp.path().join("multi.md");
    let out_json = tmp.path().join("multi.json");
    run_cli(&[
        "run".into(),
        "--bins-dir".into(),
        bins.display().to_string(),
        "--compare-runners".into(),
        "rvisor".into(),
        "--warden-bin".into(),
        fake_warden.display().to_string(),
        "--busybox".into(),
        busybox.display().to_string(),
        "--rvisor-platforms".into(),
        "systrap,ptrace".into(),
        "--no-verify-static".into(),
        "--jobs".into(),
        "2".into(),
        "--matrix-md".into(),
        out_md.display().to_string(),
        "--matrix-json".into(),
        out_json.display().to_string(),
    ])
    .expect("run multi-platform rvisor");

    let recorded = fs::read_to_string(&seen_platforms).unwrap();
    assert!(recorded.lines().any(|l| l == "systrap"));
    assert!(recorded.lines().any(|l| l == "ptrace"));

    let md = fs::read_to_string(&out_md).unwrap();
    assert!(
        md.contains("| Metric | native | runsc | rvisor (systrap) | rvisor (ptrace) |"),
        "unexpected multi-platform markdown header:\n{md}"
    );
    assert!(md.contains("| Binary | Tier | native | runsc | rvisor (systrap) | rvisor (ptrace) |"));
    assert!(md.contains("2 / 2 (100.0%)")); // systrap passed both binaries
    assert!(md.contains("1 / 2 (50.0%)")); // ptrace passed 1/2 binaries
    assert!(md.contains("`failed` (1/2, 1 fail)"));

    // JSON preserves backward-compatible `runners.rvisor` (first platform) and `rvisor_platforms`.
    let parsed_json = json::parse(&fs::read_to_string(&out_json).unwrap()).unwrap();
    let rvisor_plats = parsed_json
        .get("rvisor_platforms")
        .and_then(JsonValue::as_array)
        .expect("rvisor_platforms array");
    assert_eq!(rvisor_plats.len(), 2);
    assert_eq!(
        rvisor_plats[0].get("platform").and_then(JsonValue::as_str),
        Some("systrap")
    );
    assert_eq!(
        rvisor_plats[1].get("platform").and_then(JsonValue::as_str),
        Some("ptrace")
    );
    let loaded = ComparisonMatrix::load_json(&out_json).expect("round-trip ComparisonMatrix");
    assert!(loaded.is_multi_platform());
    assert_eq!(loaded.rvisor_platforms.len(), 2);
    assert_eq!(loaded.rvisor.matrix().unwrap().summary.binaries_passed, 2);
    assert_eq!(
        loaded.rvisor_platforms[0]
            .column
            .matrix()
            .unwrap()
            .summary
            .binaries_passed,
        2
    );
    assert_eq!(
        loaded.rvisor_platforms[1]
            .column
            .matrix()
            .unwrap()
            .summary
            .binaries_passed,
        1
    );

    // 2. `--compare-runners native,rvisor --rvisor-platforms systrap,ptrace`
    let native_multi_md = tmp.path().join("native_multi.md");
    run_cli(&[
        "run".into(),
        "--bins-dir".into(),
        bins.display().to_string(),
        "--compare-runners".into(),
        "native,rvisor".into(),
        "--warden-bin".into(),
        fake_warden.display().to_string(),
        "--busybox".into(),
        busybox.display().to_string(),
        "--rvisor-platforms".into(),
        "systrap,ptrace".into(),
        "--no-verify-static".into(),
        "--matrix-md".into(),
        native_multi_md.display().to_string(),
    ])
    .expect("run native + multi-platform rvisor");
    let native_md = fs::read_to_string(&native_multi_md).unwrap();
    assert!(native_md.contains(
        "| Of the subtests passing natively | 3 / 3 (100.0%) |  | 3 / 3 (100.0%) | 2 / 3 (66.7%) |"
    ));

    // 3. Single platform `--rvisor-platforms systrap` stays 100% 3-column backward-compatible.
    let single_md = tmp.path().join("single.md");
    let single_json = tmp.path().join("single.json");
    run_cli(&[
        "run".into(),
        "--bins-dir".into(),
        bins.display().to_string(),
        "--compare-runners".into(),
        "native,rvisor".into(),
        "--warden-bin".into(),
        fake_warden.display().to_string(),
        "--busybox".into(),
        busybox.display().to_string(),
        "--rvisor-platforms".into(),
        "systrap".into(),
        "--no-verify-static".into(),
        "--matrix-md".into(),
        single_md.display().to_string(),
        "--matrix-json".into(),
        single_json.display().to_string(),
    ])
    .expect("run single --rvisor-platforms");
    let s_md = fs::read_to_string(&single_md).unwrap();
    assert!(s_md.contains("| Metric | native | runsc | rvisor |"));
    let s_json = json::parse(&fs::read_to_string(&single_json).unwrap()).unwrap();
    assert!(s_json.get("rvisor_platforms").is_none());
}

#[test]
fn multi_platform_matrix_renders_unavailable_column_and_detects_per_platform_regression() {
    let make_res =
        |name: &str, status: BinaryStatus, passed: usize, failed: usize| BinaryRunResult {
            name: name.into(),
            tier: Some(Tier::G1Adjacent),
            categories: vec![Category::Mm],
            status,
            exit_code: Some(if status == BinaryStatus::Passed { 0 } else { 1 }),
            signal: None,
            timed_out: false,
            duration_ms: 10,
            passed,
            failed,
            skipped: 0,
            crashed: 0,
            not_run: 0,
            subtests: (0..passed + failed)
                .map(|i| rvisor_conformance::gtest::SubtestResult {
                    full_name: format!("{name}.Case{i}"),
                    status: if i < passed {
                        SubtestStatus::Passed
                    } else {
                        SubtestStatus::Failed
                    },
                    duration_ms: 1,
                    message: None,
                })
                .collect(),
            parser_source: "gtest_stdout".into(),
            diagnostics: None,
        };

    let systrap_ok = PassMatrix::new(
        HostMetadata::detect_with_details(
            "rvisor",
            Some("0.1.0".into()),
            Some("systrap, warden-mode=direct".into()),
        ),
        50,
        vec![make_res("brk_test", BinaryStatus::Passed, 2, 0)],
    );
    let ptrace_ok = PassMatrix::new(
        HostMetadata::detect_with_details(
            "rvisor",
            Some("0.1.0".into()),
            Some("ptrace, warden-mode=direct".into()),
        ),
        60,
        vec![make_res("brk_test", BinaryStatus::Passed, 2, 0)],
    );
    let ptrace_regressed = PassMatrix::new(
        HostMetadata::detect_with_details(
            "rvisor",
            Some("0.1.0".into()),
            Some("ptrace, warden-mode=direct".into()),
        ),
        65,
        vec![make_res("brk_test", BinaryStatus::Failed, 1, 1)],
    );

    let baseline_cmp = ComparisonMatrix::new_multi_platform(
        RunnerColumn::unavailable("not requested"),
        RunnerColumn::unavailable("not requested"),
        vec![
            RvisorPlatformColumn {
                platform: "systrap".into(),
                column: RunnerColumn::Measured(Box::new(systrap_ok.clone())),
            },
            RvisorPlatformColumn {
                platform: "kvm".into(),
                column: RunnerColumn::unavailable(
                    "rvisor kvm platform unavailable: /dev/kvm does not exist",
                ),
            },
            RvisorPlatformColumn {
                platform: "ptrace".into(),
                column: RunnerColumn::Measured(Box::new(ptrace_ok)),
            },
        ],
    );

    // Unavailable column renders cleanly alongside available columns.
    let md = baseline_cmp.to_markdown();
    assert!(
        md.contains(
            "| Metric | native | runsc | rvisor (systrap) | rvisor (kvm) | rvisor (ptrace) |"
        ),
        "unexpected header:\n{md}"
    );
    assert!(md.contains("rvisor kvm platform unavailable: /dev/kvm does not exist"));
    let summary_txt = baseline_cmp.format_text_summary();
    assert!(summary_txt.contains("rvisor (kvm)"));
    assert!(summary_txt.contains("/dev/kvm does not exist"));

    let regressed_cmp = ComparisonMatrix::new_multi_platform(
        RunnerColumn::unavailable("not requested"),
        RunnerColumn::unavailable("not requested"),
        vec![
            RvisorPlatformColumn {
                platform: "systrap".into(),
                column: RunnerColumn::Measured(Box::new(systrap_ok)),
            },
            RvisorPlatformColumn {
                platform: "kvm".into(),
                column: RunnerColumn::unavailable(
                    "rvisor kvm platform unavailable: /dev/kvm does not exist",
                ),
            },
            RvisorPlatformColumn {
                platform: "ptrace".into(),
                column: RunnerColumn::Measured(Box::new(ptrace_regressed)),
            },
        ],
    );

    // Save both to JSON and verify `ComparisonDiff` + CLI `diff --fail-on-regression`.
    let tmp = TempDir::new("rvisor-multi-diff").unwrap();
    let base_json = tmp.path().join("base.json");
    let curr_json = tmp.path().join("curr.json");
    baseline_cmp.save_json(&base_json).unwrap();
    regressed_cmp.save_json(&curr_json).unwrap();

    let diff = ComparisonDiff::compare(
        &LoadedMatrix::load_json(&base_json).unwrap(),
        &LoadedMatrix::load_json(&curr_json).unwrap(),
    )
    .expect("diff multi-platform JSON");
    assert_eq!(diff.entries.len(), 2);
    assert_eq!(diff.entries[0].0, "rvisor (systrap)");
    assert!(!diff.entries[0].1.has_regressions());
    assert_eq!(diff.entries[1].0, "rvisor (ptrace)");
    assert!(diff.entries[1].1.has_regressions());
    assert!(diff.has_regressions());

    let err = run_cli(&[
        "diff".into(),
        base_json.display().to_string(),
        curr_json.display().to_string(),
        "--fail-on-regression".into(),
    ])
    .unwrap_err();
    assert!(err.contains("regression detected"), "unexpected err: {err}");

    // Comparing baseline against itself reports no regressions.
    run_cli(&[
        "diff".into(),
        base_json.display().to_string(),
        base_json.display().to_string(),
        "--fail-on-regression".into(),
    ])
    .expect("identical multi-platform diff should pass");
}
