use std::fs;

use rvisor_conformance::catalog::{Category, Preset, Tier};
use rvisor_conformance::cli::run_cli;
use rvisor_conformance::gtest::SubtestStatus;
use rvisor_conformance::json::{self, JsonValue};
use rvisor_conformance::matrix::{
    ComparisonMatrix, HostMetadata, MatrixDiff, PassMatrix, RunnerColumn,
};
#[cfg(unix)]
use rvisor_conformance::runner::discover_binaries;
use rvisor_conformance::runner::{BinaryRunResult, BinaryStatus, TempDir};

#[cfg(unix)]
use super::write_exec_script;

#[test]
fn pass_matrix_serialization_markdown_and_baseline_diff() {
    let make_res = |name: &str, status: BinaryStatus, sub_status: SubtestStatus| BinaryRunResult {
        name: name.into(),
        tier: Some(Tier::G1Adjacent),
        categories: vec![Category::Mm],
        status,
        exit_code: Some(if status == BinaryStatus::Passed { 0 } else { 1 }),
        signal: None,
        timed_out: false,
        duration_ms: 12,
        passed: usize::from(sub_status == SubtestStatus::Passed),
        failed: usize::from(sub_status == SubtestStatus::Failed),
        skipped: 0,
        crashed: 0,
        not_run: 0,
        subtests: vec![rvisor_conformance::gtest::SubtestResult {
            full_name: format!("{name}.Case1"),
            status: sub_status,
            duration_ms: 12,
            message: None,
        }],
        parser_source: "gtest_json".into(),
        diagnostics: None,
    };

    let baseline = PassMatrix::new(
        HostMetadata::detect("native"),
        100,
        vec![
            make_res("brk_test", BinaryStatus::Passed, SubtestStatus::Passed),
            make_res("mmap_test", BinaryStatus::Failed, SubtestStatus::Failed),
            make_res("old_test", BinaryStatus::Passed, SubtestStatus::Passed),
        ],
    );
    let current = PassMatrix::new(
        HostMetadata::detect("rvisor"),
        150,
        vec![
            make_res("brk_test", BinaryStatus::Failed, SubtestStatus::Failed),
            make_res("mmap_test", BinaryStatus::Passed, SubtestStatus::Passed),
            make_res("new_test", BinaryStatus::Passed, SubtestStatus::Passed),
        ],
    );

    // JSON round-trip.
    let encoded = baseline.to_json().to_json_pretty();
    let decoded = PassMatrix::from_json_str(&encoded).expect("round-trip PassMatrix");
    assert_eq!(decoded.summary, baseline.summary);
    assert_eq!(decoded.results.len(), 3);

    // Markdown generation.
    let md = current.to_markdown();
    assert!(md.contains("# Conformance Pass Matrix"));
    assert!(md.contains("`brk_test`"));
    assert!(md.contains("`g1-adjacent`"));

    // Diffing detects regression, fix, addition, removal.
    let diff = MatrixDiff::compare(&baseline, &current);
    assert!(diff.has_regressions());
    assert_eq!(diff.binary_regressions.len(), 1);
    assert_eq!(diff.binary_regressions[0].0, "brk_test");
    assert_eq!(diff.binary_fixes.len(), 1);
    assert_eq!(diff.binary_fixes[0].0, "mmap_test");
    assert_eq!(diff.subtest_regressions.len(), 1);
    assert_eq!(diff.subtest_fixes.len(), 1);
    assert_eq!(diff.added_binaries, vec!["new_test"]);
    assert_eq!(diff.removed_binaries, vec!["old_test"]);
}

#[test]
fn curated_issue_6_presets_filter_exact_tiers() {
    assert_eq!(Preset::parse("tier0").unwrap(), Preset::G1Adjacent);
    assert_eq!(Preset::parse("g1-adjacent").unwrap(), Preset::G1Adjacent);
    assert_eq!(Preset::parse("tier1").unwrap(), Preset::VfsProc);
    assert_eq!(Preset::parse("vfs-proc").unwrap(), Preset::VfsProc);
    assert_eq!(Preset::parse("tier2").unwrap(), Preset::ThreadsReadinessPty);
    assert_eq!(
        Preset::parse("threads-readiness-pty").unwrap(),
        Preset::ThreadsReadinessPty
    );
    assert_eq!(Preset::parse("tier3").unwrap(), Preset::NetSockets);
    assert_eq!(Preset::parse("net-sockets").unwrap(), Preset::NetSockets);
    assert_eq!(
        Preset::parse("tier3:net-sockets").unwrap(),
        Preset::NetSockets
    );
    assert!(Preset::parse("nonexistent").is_err());

    // Tier 0 (g1-adjacent)
    for name in [
        "brk_test",
        "mmap_test",
        "mprotect_test",
        "sigaction_test",
        "sigprocmask_test",
        "sigaltstack_test",
        "clock_gettime_test",
        "clock_getres_test",
        "clock_nanosleep_test",
        "getpid_test",
        "write_test",
    ] {
        assert!(
            Preset::G1Adjacent.matches_binary(name),
            "tier0 should match {name}"
        );
        assert_eq!(Preset::for_binary(name), Some(Preset::G1Adjacent));
    }

    // Tier 1 (vfs-proc)
    for name in [
        "pipe_test",
        "dup_test",
        "open_test",
        "read_test",
        "stat_test",
        "mkdir_test",
        "unlink_test",
        "rename_test",
        "fork_test",
        "exec_test",
        "wait_test",
    ] {
        assert!(
            Preset::VfsProc.matches_binary(name),
            "tier1 should match {name}"
        );
        assert_eq!(Preset::for_binary(name), Some(Preset::VfsProc));
    }

    // Tier 2 (threads-readiness-pty)
    for name in [
        "futex_test",
        "tgkill_test",
        "poll_test",
        "ppoll_test",
        "epoll_test",
        "eventfd_test",
        "pty_test",
    ] {
        assert!(
            Preset::ThreadsReadinessPty.matches_binary(name),
            "tier2 should match {name}"
        );
        assert_eq!(Preset::for_binary(name), Some(Preset::ThreadsReadinessPty));
    }

    // Tier 3 (net-sockets)
    for name in [
        "socket_test",
        "tcp_socket_test",
        "udp_socket_test",
        "socket_unix_stream_test",
        "socket_unix_dgram_local_test",
        "socket_unix_seqpacket_local_test",
        "socket_unix_pair_test",
        "socket_ip_tcp_loopback_test",
        "socket_ip_udp_loopback_test",
        "socket_ipv4_udp_unbound_loopback_test",
        "socket_ipv6_udp_unbound_loopback_test",
        "socket_netlink_route_test",
        "socket_netlink_uevent_test",
        "socket_domain_test",
        "socket_capability_test",
        "socket_blocking_local_test",
        "socket_non_stream_blocking_local_test",
    ] {
        assert!(
            Preset::NetSockets.matches_binary(name),
            "tier3 should match {name}"
        );
        assert_eq!(Preset::for_binary(name), Some(Preset::NetSockets));
    }

    assert!(!Preset::G1Adjacent.matches_binary("socket_tcp_test"));
    assert_eq!(Preset::for_binary("socket_tcp_test"), None);

    // Preset filtering works directly on a binary directory even without manifest.json.
    #[cfg(unix)]
    {
        let tmp = TempDir::new("rvisor-preset-dir").unwrap();
        for name in [
            "brk_test",
            "pipe_test",
            "futex_test",
            "tcp_socket_test",
            "socket_tcp_test",
        ] {
            write_exec_script(&tmp.path().join(name), "#!/bin/sh\nexit 0\n");
        }
        let t0 = discover_binaries(tmp.path(), None, Some(Preset::G1Adjacent), None, None).unwrap();
        assert_eq!(
            t0.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            vec!["brk_test"]
        );
        let t1 = discover_binaries(tmp.path(), None, Some(Preset::VfsProc), None, None).unwrap();
        assert_eq!(
            t1.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            vec!["pipe_test"]
        );
        let t2 = discover_binaries(
            tmp.path(),
            None,
            Some(Preset::ThreadsReadinessPty),
            None,
            None,
        )
        .unwrap();
        assert_eq!(
            t2.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            vec!["futex_test"]
        );
        let t3 = discover_binaries(tmp.path(), None, Some(Preset::NetSockets), None, None).unwrap();
        assert_eq!(
            t3.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(),
            vec!["tcp_socket_test"]
        );
    }
}

#[test]
fn three_column_comparison_matrix_and_cli_compare() {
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
            parser_source: "gtest_json".into(),
            diagnostics: None,
        };

    let native = PassMatrix::new(
        HostMetadata::detect_with_details("native", None, Some("host".into())),
        120,
        vec![
            make_res("brk_test", BinaryStatus::Passed, 4, 0),
            make_res("mmap_test", BinaryStatus::Passed, 10, 0),
        ],
    );
    let rvisor = PassMatrix::new(
        HostMetadata::detect_with_details("rvisor", Some("0.1.0".into()), Some("direct".into())),
        180,
        vec![
            make_res("brk_test", BinaryStatus::Passed, 4, 0),
            make_res("mmap_test", BinaryStatus::Failed, 8, 2),
        ],
    );

    let cmp = ComparisonMatrix::new(
        RunnerColumn::Measured(Box::new(native.clone())),
        RunnerColumn::unavailable("runsc not installed on host"),
        RunnerColumn::Measured(Box::new(rvisor.clone())),
    );
    assert!(cmp.host_mismatch_warnings().is_empty());

    let md = cmp.to_markdown();
    assert!(md.contains("| Metric | native | runsc | rvisor |"));
    assert!(md.contains("runsc not installed on host"));
    assert!(md.contains("2 / 2 (100.0%)"));
    assert!(md.contains("1 / 2 (50.0%)"));
    assert!(md.contains("`mmap_test`"));

    // Host mismatch detection warns when merging matrices from different kernels.
    let mut other_host_runsc = native.clone();
    other_host_runsc.host.runner = "runsc".into();
    other_host_runsc.host.kernel = "9.9.9-other-host".into();
    other_host_runsc.host.runner_version = Some("runsc version release-20260101.0".into());
    other_host_runsc.host.runner_platform = Some("systrap".into());
    let mismatch_cmp = ComparisonMatrix::new(
        RunnerColumn::Measured(Box::new(native.clone())),
        RunnerColumn::Measured(Box::new(other_host_runsc)),
        RunnerColumn::unavailable("not measured"),
    );
    assert_eq!(mismatch_cmp.host_mismatch_warnings().len(), 1);
    let mismatch_md = mismatch_cmp.to_markdown();
    assert!(mismatch_md.contains("platform=systrap"));
    assert!(mismatch_md.contains("release-20260101.0"));
    assert!(mismatch_md.contains("host mismatch"));

    // CLI `compare` subcommand merges saved JSON files into Markdown + JSON.
    let tmp = TempDir::new("rvisor-cmp-cli").unwrap();
    let native_json = tmp.path().join("native.json");
    let rvisor_json = tmp.path().join("rvisor.json");
    let out_md = tmp.path().join("cmp.md");
    let out_json = tmp.path().join("cmp.json");
    native.save_json(&native_json).unwrap();
    rvisor.save_json(&rvisor_json).unwrap();

    run_cli(&[
        "compare".into(),
        "--native".into(),
        native_json.display().to_string(),
        "--rvisor".into(),
        rvisor_json.display().to_string(),
        "--runsc-reason".into(),
        "runsc not installed".into(),
        "--out-md".into(),
        out_md.display().to_string(),
        "--out-json".into(),
        out_json.display().to_string(),
    ])
    .expect("cli compare");

    let saved_md = fs::read_to_string(&out_md).unwrap();
    assert!(saved_md.contains("| Metric | native | runsc | rvisor |"));
    assert!(saved_md.contains("runsc not installed"));
    let saved_json = json::parse(&fs::read_to_string(&out_json).unwrap()).unwrap();
    assert_eq!(
        saved_json
            .get("runners")
            .and_then(|r| r.get("runsc"))
            .and_then(|c| c.get("available"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
}

#[test]
fn cli_version_flags_print_monotonic_binary_version() {
    let bin = env!("CARGO_BIN_EXE_rvisor-conformance");
    let expected = format!(
        "rvisor-conformance {}\n",
        rvisor_protocol::BINARY_VERSION_TAG
    );
    for flag in ["-V", "--version"] {
        let out = std::process::Command::new(bin)
            .arg(flag)
            .output()
            .expect("run rvisor-conformance version flag");
        assert!(
            out.status.success(),
            "flag {flag} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "unexpected stdout for {flag}"
        );
    }
}
