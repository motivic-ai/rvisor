#![forbid(unsafe_code)]

//! Fast, CI-safe unit and integration tests for `rvisor-conformance`.
//!
//! Zero dependence on a local gVisor checkout or external network access.

use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use rvisor_conformance::build_parser::LinuxSyscallBuild;
use rvisor_conformance::catalog::{Catalog, Category, Preset, Tier};
use rvisor_conformance::cli::run_cli;
use rvisor_conformance::elf::{
    Arch, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_EXEC, PT_DYNAMIC, PT_INTERP, PT_LOAD,
    inspect_elf_bytes, verify_static_elf,
};
use rvisor_conformance::gtest::{SubtestStatus, parse_gtest_list, parse_gtest_stdout};
use rvisor_conformance::json::{self, JsonValue};
use rvisor_conformance::matrix::{
    ComparisonDiff, ComparisonMatrix, HostMetadata, LoadedMatrix, MatrixDiff, PassMatrix,
    RunnerColumn, RvisorPlatformColumn,
};
use rvisor_conformance::runner::{
    BinaryRunResult, BinaryStatus, RunConfig, RunnerKind, TempDir, WardenMode, discover_binaries,
    parse_rvisor_platforms, resolve_rvisor_platform, run_suite, validate_runner,
};

/// Construct a minimal synthetic ELF64 binary in memory with given machine and
/// program header types (`PT_LOAD`, `PT_INTERP`, `PT_DYNAMIC`, etc.).
fn make_synthetic_elf64(machine: u16, ph_types: &[u32]) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phent_size = 56usize;
    let interp_str = b"/lib64/ld-linux-x86-64.so.2\0";
    let ph_table_size = ph_types.len() * phent_size;
    let interp_off = ehdr_size + ph_table_size;
    let total = interp_off + interp_str.len();
    let mut buf = vec![0u8; total];

    // ELF header
    buf[0..4].copy_from_slice(b"\x7fELF");
    buf[4] = ELFCLASS64;
    buf[5] = ELFDATA2LSB;
    buf[6] = 1; // EV_CURRENT
    buf[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
    buf[18..20].copy_from_slice(&machine.to_le_bytes());
    buf[32..40].copy_from_slice(&(ehdr_size as u64).to_le_bytes()); // e_phoff
    buf[54..56].copy_from_slice(&(phent_size as u16).to_le_bytes()); // e_phentsize
    buf[56..58].copy_from_slice(&(ph_types.len() as u16).to_le_bytes()); // e_phnum

    for (i, &p_type) in ph_types.iter().enumerate() {
        let off = ehdr_size + i * phent_size;
        buf[off..off + 4].copy_from_slice(&p_type.to_le_bytes());
        if p_type == PT_INTERP {
            buf[off + 8..off + 16].copy_from_slice(&(interp_off as u64).to_le_bytes());
            buf[off + 32..off + 40].copy_from_slice(&(interp_str.len() as u64).to_le_bytes());
        }
    }
    buf[interp_off..interp_off + interp_str.len()].copy_from_slice(interp_str);
    buf
}

#[test]
fn elf_inspector_distinguishes_static_and_dynamic_binaries() {
    let static_x86 = make_synthetic_elf64(EM_X86_64, &[PT_LOAD, PT_LOAD]);
    let info = inspect_elf_bytes(&static_x86).expect("parse static ELF");
    assert!(info.is_64bit);
    assert!(info.is_little_endian);
    assert_eq!(info.arch(), Some(Arch::X86_64));
    assert_eq!(info.load_segments, 2);
    assert!(!info.has_pt_interp);
    assert!(!info.has_pt_dynamic);
    assert!(info.is_fully_static());

    let tmp = TempDir::new("rvisor-elf-test").unwrap();
    let static_path = tmp.path().join("static_bin");
    fs::write(&static_path, &static_x86).unwrap();
    assert!(verify_static_elf(&static_path, Some(Arch::X86_64)).is_ok());
    assert!(verify_static_elf(&static_path, Some(Arch::Aarch64)).is_err());

    let dyn_elf = make_synthetic_elf64(EM_X86_64, &[PT_LOAD, PT_INTERP, PT_DYNAMIC]);
    let dyn_info = inspect_elf_bytes(&dyn_elf).expect("parse dynamic ELF");
    assert!(dyn_info.has_pt_interp);
    assert_eq!(
        dyn_info.interp.as_deref(),
        Some("/lib64/ld-linux-x86-64.so.2")
    );
    assert!(dyn_info.has_pt_dynamic);
    assert!(!dyn_info.is_fully_static());

    let dyn_path = tmp.path().join("dyn_bin");
    fs::write(&dyn_path, &dyn_elf).unwrap();
    let err = verify_static_elf(&dyn_path, Some(Arch::X86_64)).unwrap_err();
    assert!(err.contains("PT_INTERP"), "unexpected err: {err}");

    let arm_static = make_synthetic_elf64(EM_AARCH64, &[PT_LOAD]);
    let arm_info = inspect_elf_bytes(&arm_static).expect("parse arm64 static");
    assert_eq!(arm_info.arch(), Some(Arch::Aarch64));
    assert!(arm_info.is_fully_static());

    assert!(inspect_elf_bytes(b"#!/bin/sh\necho hi\n").is_err());
}

#[test]
fn json_roundtrip_and_escapes() {
    let raw = r#"{"a": 1, "b": -42, "c": 3.5, "d": true, "e": null, "s": "hi\n\"world\"\t\\u0041", "u": "\u0041", "arr": [1, {"k": "v"}]}"#;
    let parsed = json::parse(raw).expect("parse JSON");
    assert_eq!(parsed.get("a").and_then(JsonValue::as_i64), Some(1));
    assert_eq!(parsed.get("b").and_then(JsonValue::as_i64), Some(-42));
    assert_eq!(parsed.get("d").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(parsed.get("u").and_then(JsonValue::as_str), Some("A"));

    let reserialized = parsed.to_json_pretty();
    let reparsed = json::parse(&reserialized).expect("reparse pretty JSON");
    assert_eq!(parsed, reparsed);
}

#[test]
fn build_parser_and_catalog_classify_tiers_and_categories() {
    let sample_linux_build = r#"
load("//tools:arch.bzl", "select_arch")
load("//tools:defs.bzl", "cc_binary", "cc_library", "select_gtest", "select_system")

cc_binary(
    name = "exec_basic_workload",
    testonly = 1,
    srcs = ["exec_basic_workload.cc"],
)

cc_library(
    name = "base_poll_test",
    testonly = 1,
    srcs = ["base_poll_test.cc"],
    deps = select_gtest() + [
        "//test/util:thread_util",
        "@com_google_absl//absl/synchronization",
    ],
)

cc_binary(
    name = "brk_test",
    testonly = 1,
    srcs = ["brk.cc"],
    linkstatic = 1,
    malloc = "//test/util:errno_safe_allocator",
    deps = select_gtest() + [
        "//test/util:test_main",
        "//test/util:test_util",
    ],
)

cc_binary(
    name = "ppoll_test",
    testonly = 1,
    srcs = ["ppoll.cc"],
    linkstatic = 1,
    malloc = "//test/util:errno_safe_allocator",
    deps = select_gtest() + [
        ":base_poll_test",
        "//test/util:test_main",
    ],
)

cc_binary(
    name = "access_test",
    testonly = 1,
    srcs = ["access.cc"],
    linkstatic = 1,
    deps = select_gtest() + [
        "//test/util:capability_util",
        "//test/util:fs_util",
        "//test/util:temp_path",
        "//test/util:test_main",
    ],
)

cc_binary(
    name = "socket_tcp_test",
    testonly = 1,
    srcs = ["socket_tcp.cc"],
    linkstatic = 1,
    deps = select_gtest() + [
        "//test/util:socket_util",
        "//test/util:test_main",
    ],
)

cc_binary(
    name = "cgroup2_test",
    testonly = 1,
    srcs = ["cgroup2.cc"],
    linkstatic = 1,
    deps = select_gtest() + [
        "//test/util:cgroup_util",
        "//test/util:test_main",
    ],
)

cc_binary(
    name = "pointer_auth_test",
    testonly = 1,
    srcs = select_arch(
        arm64 = ["pointer_auth.cc"],
        default = [],
    ),
    linkstatic = 1,
    deps = select_gtest() + [
        "//test/util:test_main",
    ],
)

cc_binary(
    name = "sync_test",
    testonly = 1,
    srcs = select_system(linux = ["sync.cc"]),
    linkstatic = 1,
    deps = select_gtest() + [
        "//test/util:test_main",
    ],
)
"#;

    let build_x86 = LinuxSyscallBuild::parse_linux_build(sample_linux_build, Arch::X86_64)
        .expect("parse BUILD for x86_64");
    let catalog = Catalog::from_build(&build_x86, None, Arch::X86_64);

    assert_eq!(catalog.helper_binaries, vec!["exec_basic_workload"]);
    assert_eq!(catalog.tests.len(), 7);

    let find = |name: &str| catalog.tests.iter().find(|t| t.name == name).unwrap();

    let brk = find("brk_test");
    assert_eq!(brk.tier, Tier::G1Adjacent);
    assert!(brk.has_category(Category::Mm));
    assert!(brk.uses_test_main);
    assert!(brk.uses_errno_safe_allocator);

    // Transitive dependency on `:base_poll_test` pulls in `thread_util` -> `threaded`!
    let ppoll = find("ppoll_test");
    assert_eq!(ppoll.tier, Tier::Threaded);
    assert!(ppoll.uses_threads);
    assert_eq!(ppoll.local_libs, vec!["base_poll_test"]);

    let access = find("access_test");
    assert_eq!(access.tier, Tier::SingleThread);
    assert!(access.has_category(Category::Fs));
    assert!(access.has_category(Category::Privileged));

    let sock = find("socket_tcp_test");
    assert_eq!(sock.tier, Tier::SingleThread);
    assert!(sock.has_category(Category::Net));

    let cg = find("cgroup2_test");
    assert_eq!(cg.tier, Tier::SingleThread);
    assert!(cg.has_category(Category::Cgroup));
    assert!(cg.has_category(Category::Privileged));

    let pauth = find("pointer_auth_test");
    assert!(pauth.arch_specific);
    assert!(pauth.srcs.is_empty()); // x86_64 select_arch default=[]
    assert_eq!(pauth.supported_arches, vec![Arch::Aarch64]);
    assert!(!pauth.supports_arch(Arch::X86_64));
    assert!(pauth.supports_arch(Arch::Aarch64));

    // `select_system(linux = [...])` is the linux list, not a placeholder.
    assert_eq!(find("sync_test").srcs, vec!["sync.cc"]);

    // Verify arm64 select_arch picks up pointer_auth.cc.
    let build_arm = LinuxSyscallBuild::parse_linux_build(sample_linux_build, Arch::Aarch64)
        .expect("parse BUILD for aarch64");
    let pauth_arm = build_arm
        .binaries
        .iter()
        .find(|b| b.name == "pointer_auth_test")
        .unwrap();
    assert_eq!(pauth_arm.srcs, vec!["pointer_auth.cc"]);
}

#[test]
fn gtest_stdout_parser_handles_pass_fail_skip_crash_and_timeout() {
    // Crash mid-test.
    let crashed_stdout = "\
[==========] Running 3 tests from 1 test suite.
[ RUN      ] SigTest.Basic
[       OK ] SigTest.Basic (2 ms)
[ RUN      ] SigTest.Skipped
[  SKIPPED ] SigTest.Skipped (0 ms)
[ RUN      ] SigTest.Fault
";
    let fallback = parse_gtest_stdout(&[], crashed_stdout, false, Some(11));
    assert_eq!(fallback.source, "gtest_stdout");
    assert_eq!(fallback.passed, 1);
    assert_eq!(fallback.skipped, 1);
    assert_eq!(fallback.crashed, 1);
    assert_eq!(fallback.subtests[2].full_name, "SigTest.Fault");
    assert_eq!(fallback.subtests[2].status, SubtestStatus::Crashed);
    assert!(
        fallback.subtests[2]
            .message
            .as_deref()
            .unwrap()
            .contains("signal 11")
    );

    // Timeout attribution.
    let timed_out = parse_gtest_stdout(&[], "[ RUN      ] HangTest.Forever\n", true, Some(9));
    assert_eq!(timed_out.timed_out, 1);
    assert_eq!(timed_out.subtests[0].status, SubtestStatus::TimedOut);

    // GoogleTest 1.18 end-of-run `[  SKIPPED ] N tests, listed below:` summary must not double-count.
    let skipped_summary_stdout = "\
[==========] Running 2 tests from 1 test suite.
[ RUN      ] CapTest.One
[  SKIPPED ] CapTest.One (0 ms)
[ RUN      ] CapTest.Two
[  SKIPPED ] CapTest.Two (0 ms)
[==========] 2 tests from 1 test suite ran. (0 ms total)
[  PASSED  ] 0 tests.
[  SKIPPED ] 2 tests, listed below:
[  SKIPPED ] CapTest.One
[  SKIPPED ] CapTest.Two
";
    let skipped_parsed = parse_gtest_stdout(&[], skipped_summary_stdout, false, None);
    assert_eq!(skipped_parsed.total(), 2);
    assert_eq!(skipped_parsed.skipped, 2);
    assert_eq!(skipped_parsed.passed, 0);
}

#[test]
fn cases_are_counted_once_by_name_from_the_top_level_process() {
    let list = "\
Running main() from gtest_main.cc
ForkTest.
  Parent
  Forks
  AfterFork
  DISABLED_Slow
  Last
Sockets/StreamTest.
  Echo/0  # GetParam() = 16-byte object <01-00>
  Echo/1  # GetParam() = 16-byte object <02-00>
Typed/0.  # TypeParam = int
  Works
DISABLED_Whole.
  Thing
";
    let cases = parse_gtest_list(list);
    assert_eq!(
        cases,
        [
            "ForkTest.Parent",
            "ForkTest.Forks",
            "ForkTest.AfterFork",
            "ForkTest.Last",
            "Sockets/StreamTest.Echo/0",
            "Sockets/StreamTest.Echo/1",
            "Typed/0.Works",
        ]
    );
    assert!(
        parse_gtest_list("[ RUN      ] Suite.Case\n[       OK ] Suite.Case (1 ms)\n").is_empty()
    );

    // Pid 7 is the test process. Pid 9 is a child forked in `Forks` that ran on into
    // the GoogleTest loop: it fails `Forks`, passes `AfterFork` and `Last`, and exits
    // before the parent reports. The parent then crashes in `AfterFork`.
    let stdout = "\
[==========] Running 7 tests from 3 test suites.
[ RUN      ] ForkTest.Parent
[rvisor-case] 7 run ForkTest.Parent 0
[rvisor-case] 7 ok ForkTest.Parent 2
[       OK ] ForkTest.Parent (2 ms)
[ RUN      ] ForkTest.Forks
[rvisor-case] 7 run ForkTest.Forks 0
child: execve failed
[rvisor-case] 9 failed ForkTest.Forks 1
[  FAILED  ] ForkTest.Forks (1 ms)
[ RUN      ] ForkTest.AfterFork
[rvisor-case] 9 run ForkTest.AfterFork 0
[rvisor-case] 9 ok ForkTest.AfterFork 1
[       OK ] ForkTest.AfterFork (1 ms)
[ RUN      ] ForkTest.Last
[rvisor-case] 9 run ForkTest.Last 0
[rvisor-case] 9 ok ForkTest.Last 1
[       OK ] ForkTest.Last (1 ms)
partial line[rvisor-case] 7 ok ForkTest.Forks 40
[       OK ] ForkTest.Forks (40 ms)
[ RUN      ] ForkTest.AfterFork
[rvisor-case] 7 run ForkTest.AfterFork 0
";
    let marked = parse_gtest_stdout(&cases, stdout, false, Some(11));
    assert_eq!(marked.source, "case_markers");
    let got: Vec<(&str, SubtestStatus)> = marked
        .subtests
        .iter()
        .map(|s| (s.full_name.as_str(), s.status))
        .collect();
    assert_eq!(
        got,
        [
            ("ForkTest.Parent", SubtestStatus::Passed),
            ("ForkTest.Forks", SubtestStatus::Passed),
            ("ForkTest.AfterFork", SubtestStatus::Crashed),
            ("ForkTest.Last", SubtestStatus::NotRun),
            ("Sockets/StreamTest.Echo/0", SubtestStatus::NotRun),
            ("Sockets/StreamTest.Echo/1", SubtestStatus::NotRun),
            ("Typed/0.Works", SubtestStatus::NotRun),
        ]
    );
    assert_eq!(marked.subtests[1].duration_ms, 40);
    assert_eq!((marked.passed, marked.crashed, marked.not_run), (2, 1, 4));
    assert_eq!(marked.total(), cases.len());

    // A binary that dies before GoogleTest starts still has every case in its total.
    let dead = parse_gtest_stdout(&cases, "", false, Some(6));
    assert_eq!((dead.total(), dead.not_run), (7, 7));

    // Without markers the last result for a name wins and names stay unique; a
    // reported case missing from the list is kept after the listed ones.
    let plain = "\
[ RUN      ] ForkTest.Parent
[  FAILED  ] ForkTest.Parent (1 ms)
[ RUN      ] ForkTest.Unlisted
[       OK ] ForkTest.Unlisted (1 ms)
[ RUN      ] ForkTest.Parent
[       OK ] ForkTest.Parent (1 ms)
";
    let deduped = parse_gtest_stdout(&cases, plain, false, None);
    assert_eq!(deduped.source, "gtest_stdout");
    assert_eq!(deduped.total(), 8);
    assert_eq!((deduped.passed, deduped.failed, deduped.not_run), (2, 0, 6));
    assert_eq!(deduped.subtests[0].status, SubtestStatus::Passed);
    assert_eq!(deduped.subtests[7].full_name, "ForkTest.Unlisted");
}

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
fn rvisor_blob_local_dir_store_cold_boot_spec_roundtrip() {
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};

    let tmp = TempDir::new("rvisor-blob-roundtrip").unwrap();
    let store = LocalDirStore::open(tmp.path()).expect("open LocalDirStore");
    let elf = make_synthetic_elf64(EM_X86_64, &[PT_LOAD]);
    let (image_id, _) = store.put_data(&elf).expect("put image blob");
    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["brk_test".into(), "--gtest_filter=BrkTest.*".into()],
        env: vec!["TEST_TMPDIR=/tmp/x".into()],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store
        .put_cold_boot_spec(&spec)
        .expect("put cold-boot Spec blob");

    let decoded = store
        .get_cold_boot_spec(&spec_id)
        .expect("decode cold-boot Spec blob");
    assert_eq!(decoded, spec);
    assert_eq!(store.get_verified(&image_id).expect("verify image"), elf);
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
}

#[cfg(unix)]
#[test]
fn native_runner_executes_synthetic_tests_in_parallel_and_enforces_timeouts() {
    let tmp = TempDir::new("rvisor-runner-test").unwrap();
    let bins = tmp.path().join("bins");
    fs::create_dir_all(&bins).unwrap();

    // 1. Passing mock gtest binary that lists three cases and prints case markers,
    //    one of them from a forked child (another pid), asserting isolated TEST_TMPDIR.
    write_exec_script(
        &bins.join("mock_pass_test"),
        r#"#!/bin/sh
set -e
if [ "$1" = "--gtest_list_tests" ]; then
  printf 'MockSuite.\n  OkCase\n  SkipCase\n'
  exit 0
fi
test -d "$TEST_TMPDIR"
touch "$TEST_TMPDIR/isolated_marker"
echo "[rvisor-case] 100 run MockSuite.OkCase 0"
echo "[rvisor-case] 101 failed MockSuite.OkCase 1"
echo "[rvisor-case] 100 ok MockSuite.OkCase 2"
echo "[rvisor-case] 100 run MockSuite.SkipCase 0"
echo "[rvisor-case] 100 skipped MockSuite.SkipCase 0"
exit 0
"#,
    );

    // 2. Exits 0 but never reports one listed case.
    write_exec_script(
        &bins.join("mock_partial_test"),
        r#"#!/bin/sh
if [ "$1" = "--gtest_list_tests" ]; then
  printf 'PartialSuite.\n  OkCase\n  NeverRun\n'
  exit 0
fi
echo "[rvisor-case] 100 run PartialSuite.OkCase 0"
echo "[rvisor-case] 100 ok PartialSuite.OkCase 1"
exit 0
"#,
    );

    // 3. Linked with no test cases, as four binaries were before `select_system(linux = ...)`.
    write_exec_script(
        &bins.join("mock_empty_test"),
        r#"#!/bin/sh
if [ "$1" = "--gtest_list_tests" ]; then
  exit 0
fi
echo "This test program does NOT link in any test case."
echo "[==========] 0 tests from 0 test suites ran. (0 ms total)"
echo "[  PASSED  ] 0 tests."
exit 0
"#,
    );

    // 4. Failing mock gtest binary emitting stdout only.
    write_exec_script(
        &bins.join("mock_fail_test"),
        r#"#!/bin/sh
echo "[ RUN      ] FailSuite.Good"
echo "[       OK ] FailSuite.Good (1 ms)"
echo "[ RUN      ] FailSuite.Bad"
echo "expected 1 == 2"
echo "[  FAILED  ] FailSuite.Bad (3 ms)"
exit 1
"#,
    );

    // 5. Hanging mock binary to test timeout + descendant cleanup.
    write_exec_script(
        &bins.join("mock_hang_test"),
        r#"#!/bin/sh
echo "[ RUN      ] HangSuite.SleepsForever"
sleep 30 &
wait
"#,
    );

    let cfg = RunConfig {
        bins_dir: bins.clone(),
        runner: RunnerKind::Native,
        jobs: 3,
        timeout: Duration::from_secs(1),
        filter: None,
        tier: None,
        preset: None,
        category: None,
        gtest_filter: None,
        verify_static: false, // shell scripts are not static ELFs
        extra_args: Vec::new(),
    };

    let (results, _wall_ms) = run_suite(&cfg).expect("run synthetic suite");
    assert_eq!(results.len(), 5);

    let pass = results.iter().find(|r| r.name == "mock_pass_test").unwrap();
    assert_eq!(pass.status, BinaryStatus::Passed);
    assert_eq!(pass.passed, 1);
    assert_eq!(pass.skipped, 1);
    assert_eq!(pass.failed, 0);
    assert_eq!(pass.not_run, 0);
    assert_eq!(pass.total_subtests(), 2);
    assert_eq!(pass.parser_source, "case_markers");

    let partial = results
        .iter()
        .find(|r| r.name == "mock_partial_test")
        .unwrap();
    assert_eq!(partial.status, BinaryStatus::Failed);
    assert_eq!(partial.passed, 1);
    assert_eq!(partial.not_run, 1);

    let empty = results
        .iter()
        .find(|r| r.name == "mock_empty_test")
        .unwrap();
    assert_ne!(empty.status, BinaryStatus::Passed);
    assert_eq!(empty.status, BinaryStatus::Skipped);
    assert_eq!(empty.total_subtests(), 0);

    let fail = results.iter().find(|r| r.name == "mock_fail_test").unwrap();
    assert_eq!(fail.status, BinaryStatus::Failed);
    assert_eq!(fail.passed, 1);
    assert_eq!(fail.failed, 1);
    assert_eq!(fail.not_run, 0);
    assert_eq!(fail.parser_source, "gtest_stdout_unlisted");

    let hang = results.iter().find(|r| r.name == "mock_hang_test").unwrap();
    assert_eq!(hang.status, BinaryStatus::TimedOut);
    assert!(hang.timed_out);
    assert_eq!(hang.subtests.len(), 1);
    assert_eq!(hang.subtests[0].status, SubtestStatus::TimedOut);
}

#[cfg(unix)]
#[test]
fn rvisor_direct_runner_invokes_run_flag_and_decodes_signal_exit_codes() {
    let tmp = TempDir::new("rvisor-direct-test").unwrap();
    let bins = tmp.path().join("bins");
    fs::create_dir_all(&bins).unwrap();

    // Mock `rvisor-warden --rootfs <root> --run <guest-path> -- <guest-args...>`: checks the
    // staged guest root and the guest environment, then runs the binary from the root.
    // Rejects `--gtest_output=json:`, which no runner passes.
    let mock_warden = tmp.path().join("mock-warden");
    write_exec_script(
        &mock_warden,
        r#"#!/bin/sh
set -e
if [ "$1" != "--rootfs" ] || [ "$3" != "--run" ]; then
  echo "expected --rootfs <root> --run <guest-path>, got: $*" >&2
  exit 2
fi
if [ "${RVISOR_PLATFORM:-}" != "ptrace" ]; then
  echo "expected RVISOR_PLATFORM=ptrace, got: ${RVISOR_PLATFORM:-}" >&2
  exit 4
fi
ROOT="$2"
BIN="$4"
shift 4
case "$BIN" in
  /conformance/*) ;;
  *) echo "unexpected guest path $BIN" >&2; exit 5 ;;
esac
test -x "$ROOT$BIN"
if [ "$BIN" = /conformance/brk_test ]; then
  test -f "$ROOT/conformance/helpers/exec_basic_workload"
else
  test ! -e "$ROOT/conformance/helpers/exec_basic_workload"
fi
test -f "$ROOT/bin/busybox"
test -s "$ROOT/etc/passwd"
test "$(readlink "$ROOT/bin/sh")" = busybox
test "$(readlink "$ROOT/bin/true")" = busybox
test "$TEST_TMPDIR" = /tmp
test "$TMPDIR" = /tmp
test "$TEST_SRCDIR" = /conformance
test "$RVISOR_RUNFILES_DIR" = /conformance
if [ "${1:-}" = "--" ]; then
  shift
fi
for arg in "$@"; do
  case "$arg" in
    --gtest_output=json:*)
      echo "unexpected --gtest_output=json passed to rvisor-warden: $arg" >&2
      exit 3
      ;;
  esac
done
exec "$ROOT$BIN" "$@"
"#,
    );
    fs::create_dir_all(bins.join("helpers")).unwrap();
    fs::write(bins.join("helpers/exec_basic_workload"), b"helper").unwrap();
    fs::write(
        bins.join("manifest.json"),
        r#"{"targets": [{"name": "brk_test", "categories": ["needs-helpers"]}]}"#,
    )
    .unwrap();
    let busybox = tmp.path().join("busybox");
    fs::write(&busybox, b"busybox").unwrap();

    // Passing guest printing stdout gtest lines (no gtest JSON file written).
    write_exec_script(
        &bins.join("brk_test"),
        r#"#!/bin/sh
echo "[ RUN      ] BrkTest.DirectPass"
echo "[       OK ] BrkTest.DirectPass (2 ms)"
exit 0
"#,
    );

    // Guest killed by SIGSEGV -> warden exits with 128 + 11 = 139 per Issue #6 contract.
    write_exec_script(
        &bins.join("mmap_test"),
        r#"#!/bin/sh
echo "[ RUN      ] MMapTest.SegfaultCase"
exit 139
"#,
    );

    let cfg = RunConfig {
        bins_dir: bins.clone(),
        runner: RunnerKind::Rvisor {
            warden_bin: mock_warden.clone(),
            mode: WardenMode::Direct,
            platform: Some("ptrace".into()),
            busybox: Some(busybox.clone()),
        },
        jobs: 2,
        timeout: Duration::from_secs(5),
        filter: None,
        tier: None,
        preset: Some(Preset::G1Adjacent),
        category: None,
        gtest_filter: None,
        verify_static: false,
        extra_args: Vec::new(),
    };

    assert_eq!(
        cfg.runner.platform_label().as_deref(),
        Some("ptrace, warden-mode=direct")
    );
    assert_eq!(
        resolve_rvisor_platform(Some(" Seccomp-Trap ")),
        Ok("systrap")
    );
    assert_eq!(resolve_rvisor_platform(Some("auto")), Ok("systrap"));
    assert!(resolve_rvisor_platform(Some("bogus")).is_err());
    assert_eq!(
        resolve_rvisor_platform(Some("kvm")).is_ok(),
        cfg!(target_arch = "x86_64")
    );
    let bogus = RunnerKind::Rvisor {
        warden_bin: mock_warden.clone(),
        mode: WardenMode::Direct,
        platform: Some("bogus".into()),
        busybox: None,
    };
    assert!(validate_runner(&bogus).is_err());
    let no_busybox = RunnerKind::Rvisor {
        warden_bin: mock_warden.clone(),
        mode: WardenMode::Direct,
        platform: None,
        busybox: Some(tmp.path().join("no-busybox")),
    };
    let err = validate_runner(&no_busybox).unwrap_err();
    assert!(err.contains("busybox"), "{err}");
    let cli = |extra: &[&str]| {
        let mut args: Vec<String> = ["run", "--bins-dir"].map(String::from).to_vec();
        args.push(bins.display().to_string());
        args.extend(extra.iter().map(|s| s.to_string()));
        run_cli(&args)
    };
    let err = cli(&["--rvisor-platform", "ptrace"]).unwrap_err();
    assert!(err.contains("only applies to the rvisor runner"), "{err}");
    let err = cli(&[
        "--runner",
        "rvisor",
        "--warden-bin",
        "/x",
        "--rvisor-platform",
        "bogus",
    ])
    .unwrap_err();
    assert!(err.contains("unsupported rvisor platform"), "{err}");
    let err = cli(&["--busybox", &busybox.display().to_string()]).unwrap_err();
    assert!(err.contains("only applies to the rvisor runner"), "{err}");
    let err = cli(&[
        "--runner",
        "rvisor",
        "--warden-bin",
        "/x",
        "--busybox",
        "/nonexistent/busybox",
    ])
    .unwrap_err();
    assert!(err.contains("no file at"), "{err}");
    let (results, _wall_ms) = run_suite(&cfg).expect("run direct warden suite");
    assert_eq!(results.len(), 2);

    let brk = results.iter().find(|r| r.name == "brk_test").unwrap();
    assert_eq!(brk.status, BinaryStatus::Passed);
    assert_eq!(brk.passed, 1);
    assert_eq!(brk.parser_source, "gtest_stdout");

    let mmap = results.iter().find(|r| r.name == "mmap_test").unwrap();
    assert_eq!(mmap.status, BinaryStatus::Crashed);
    assert_eq!(mmap.signal, Some(11));
    assert_eq!(mmap.crashed, 1);
    assert_eq!(mmap.subtests[0].status, SubtestStatus::Crashed);
    assert!(
        mmap.diagnostics
            .as_deref()
            .unwrap_or("")
            .contains("signal 11")
    );
}

#[cfg(unix)]
#[test]
fn cli_compare_runners_records_unavailable_columns_truthfully() {
    let tmp = TempDir::new("rvisor-compare-runners").unwrap();
    let bins = tmp.path().join("bins");
    fs::create_dir_all(&bins).unwrap();
    write_exec_script(
        &bins.join("brk_test"),
        r#"#!/bin/sh
echo "[ RUN      ] BrkTest.Basic"
echo "[       OK ] BrkTest.Basic (1 ms)"
exit 0
"#,
    );

    let out_md = tmp.path().join("compare.md");
    let out_json = tmp.path().join("compare.json");
    run_cli(&[
        "run".into(),
        "--bins-dir".into(),
        bins.display().to_string(),
        "--compare-runners".into(),
        "all".into(),
        "--runsc-bin".into(),
        "/nonexistent/runsc-missing".into(),
        "--preset".into(),
        "tier0".into(),
        "--no-verify-static".into(),
        "--matrix-md".into(),
        out_md.display().to_string(),
        "--matrix-json".into(),
        out_json.display().to_string(),
    ])
    .expect("run --compare-runners all");

    let md = fs::read_to_string(&out_md).unwrap();
    assert!(md.contains("| Metric | native | runsc | rvisor |"));
    assert!(md.contains("1 / 1 (100.0%)"));
    assert!(md.contains("not installed") || md.contains("not executable"));
    assert!(md.contains("--warden-bin"));

    let parsed = json::parse(&fs::read_to_string(&out_json).unwrap()).unwrap();
    assert_eq!(
        parsed
            .get("runners")
            .and_then(|r| r.get("native"))
            .and_then(|c| c.get("available"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        parsed
            .get("runners")
            .and_then(|r| r.get("runsc"))
            .and_then(|c| c.get("available"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        parsed
            .get("runners")
            .and_then(|r| r.get("rvisor"))
            .and_then(|c| c.get("available"))
            .and_then(JsonValue::as_bool),
        Some(false)
    );
}

#[cfg(unix)]
#[test]
fn runsc_runner_reports_truthful_error_when_not_installed() {
    let err = validate_runner(&RunnerKind::Runsc {
        runsc_bin: "/nonexistent/path/to/runsc-does-not-exist".into(),
        platform: Some("systrap".into()),
    })
    .unwrap_err();
    assert!(
        err.contains("not installed") || err.contains("not executable"),
        "unexpected error: {err}"
    );
}

#[cfg(unix)]
#[test]
fn rvisor_runner_speaks_warden_control_protocol_against_mock_warden() {
    use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
    use rvisor_protocol::{
        Attempt, ExitReason, ExitRecord, FrameHeader, JobId, MIN_SUPPORTED_PROTOCOL_VERSION,
        PROTOCOL_VERSION, PlacementEpoch, RECORD_VERSION, WardenControlMessage,
        WardenStartColdBoot, negotiate_protocol_version,
    };
    use std::os::unix::net::{UnixListener, UnixStream};

    let err = validate_runner(&RunnerKind::Rvisor {
        warden_bin: "/nonexistent/rvisor-warden".into(),
        mode: WardenMode::ControlSocket,
        platform: None,
        busybox: None,
    })
    .unwrap_err();
    assert!(err.contains("warden binary not found"), "unexpected: {err}");

    let tmp = TempDir::new("rvisor-warden-proto").unwrap();
    let blob_dir = tmp.path().join("blobs");
    let store = LocalDirStore::open(&blob_dir).expect("open LocalDirStore");
    let (image_blob, _) = store.put_data(b"fake-elf").expect("put image");
    let (spec_blob, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: image_blob,
            argv: vec!["brk_test".into()],
            env: Vec::new(),
            tty: false,
            options: Default::default(),
        })
        .expect("put spec");

    let sock = tmp.path().join("mock-warden.sock");
    let listener = UnixListener::bind(&sock).expect("bind mock warden socket");

    fn read_warden_frame(stream: &mut UnixStream) -> (FrameHeader, WardenControlMessage) {
        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
        stream.read_exact(&mut hdr_buf).expect("read hdr");
        let hdr = FrameHeader::decode(&hdr_buf).expect("decode hdr");
        let mut full = hdr_buf.to_vec();
        let mut payload = vec![0u8; hdr.payload_len as usize];
        stream.read_exact(&mut payload).expect("read payload");
        full.extend_from_slice(&payload);
        WardenControlMessage::decode_frame(&full).expect("decode msg")
    }

    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");

        // 1. Handshake (Hello -> HelloAck)
        let (hello_hdr, hello_msg) = read_warden_frame(&mut conn);
        let negotiated = match hello_msg {
            WardenControlMessage::Hello {
                min_protocol_version,
                max_protocol_version,
            } => negotiate_protocol_version(min_protocol_version, max_protocol_version)
                .expect("negotiate protocol version"),
            other => panic!("expected Hello, got {other:?}"),
        };
        conn.write_all(
            &WardenControlMessage::HelloAck {
                negotiated_protocol_version: negotiated,
            }
            .encode_frame_with_version(negotiated, hello_hdr.correlation_id)
            .unwrap(),
        )
        .expect("send HelloAck");

        // 2. Spec-only StartColdBoot -> Ready -> Exited
        let (start_hdr, start_msg) = read_warden_frame(&mut conn);
        let start = match start_msg {
            WardenControlMessage::StartColdBoot(s) => s,
            other => panic!("expected StartColdBoot, got {other:?}"),
        };
        assert_eq!(start.spec_blob, spec_blob);
        conn.write_all(
            &WardenControlMessage::Ready
                .encode_frame_with_version(negotiated, start_hdr.correlation_id)
                .unwrap(),
        )
        .expect("send Ready");
        let exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: start.job_id,
            reason: ExitReason::Exited,
            worker_id: start.worker_id,
            epoch: start.epoch,
            attempt: start.attempt,
            exit_code: 0,
            exited_at_unix_ms: 1234,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        conn.write_all(
            &WardenControlMessage::Exited(exit)
                .encode_frame_with_version(negotiated, start_hdr.correlation_id)
                .unwrap(),
        )
        .expect("send Exited");
    });

    let mut client = UnixStream::connect(&sock).expect("connect");
    client
        .write_all(
            &WardenControlMessage::Hello {
                min_protocol_version: MIN_SUPPORTED_PROTOCOL_VERSION,
                max_protocol_version: PROTOCOL_VERSION,
            }
            .encode_frame(1)
            .unwrap(),
        )
        .expect("send Hello");

    let negotiated = match read_warden_frame(&mut client).1 {
        WardenControlMessage::HelloAck {
            negotiated_protocol_version,
        } => negotiated_protocol_version,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    assert_eq!(negotiated, PROTOCOL_VERSION);

    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(1, 7),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 5_000,
    });
    client
        .write_all(&start.encode_frame_with_version(negotiated, 2).unwrap())
        .expect("send StartColdBoot");

    assert_eq!(
        read_warden_frame(&mut client).1,
        WardenControlMessage::Ready
    );
    match read_warden_frame(&mut client).1 {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0);
            assert_eq!(rec.job_id, JobId::new(1, 7));
        }
        other => panic!("expected Exited, got {other:?}"),
    }
    server.join().unwrap();
}

#[test]
fn parsers_handle_crafted_elf_overflow_json_edge_cases_starlark_utf8_and_param_gtest() {
    use rvisor_conformance::build_parser::LinuxSyscallBuild;
    use rvisor_conformance::elf::{Arch, inspect_elf_bytes};

    // 1. Crafted ELF64 with e_phoff = u64::MAX - 10 must return Err, not panic on overflow.
    let mut bad_elf = vec![0u8; 64];
    bad_elf[0..4].copy_from_slice(b"\x7fELF");
    bad_elf[4] = 2; // ELFCLASS64
    bad_elf[5] = 1; // ELFDATA2LSB
    bad_elf[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    bad_elf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    bad_elf[32..40].copy_from_slice(&(u64::MAX - 10).to_le_bytes()); // e_phoff
    bad_elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    bad_elf[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
    let elf_err = inspect_elf_bytes(&bad_elf).unwrap_err();
    assert!(
        elf_err.contains("overflow") || elf_err.contains("truncated"),
        "unexpected elf err: {elf_err}"
    );

    // 2. JSON rejects leading `+` in \uXXXX and non-finite float overflow.
    assert!(json::parse(r#""\u+041""#).is_err());
    assert!(json::parse("1e500").is_err());

    // 3. Starlark tokenizer handles `\` followed by multi-byte UTF-8 without panicking.
    let parsed_build = LinuxSyscallBuild::parse_linux_build(
        "cc_binary(name = \"utf8_test\", srcs = [\"\\é.cc\"])\n",
        Arch::X86_64,
    )
    .expect("parse utf8 escape in BUILD");
    assert_eq!(parsed_build.binaries[0].srcs, vec!["é.cc"]);

    // 4. GoogleTest stdout parser strips `, where GetParam() = ...` even when `(X ms)` is present.
    let stdout = "\
[ RUN      ] Suite/ParamTest.Case/0
[  FAILED  ] Suite/ParamTest.Case/0, where GetParam() = 42 (5 ms)
[ RUN      ] Suite/ParamTest.Case/1
[       OK ] Suite/ParamTest.Case/1, where GetParam() = 99 (3 ms)
";
    let res = parse_gtest_stdout(&[], stdout, false, None);
    assert_eq!(res.passed, 1);
    assert_eq!(res.failed, 1);
    assert_eq!(res.subtests[0].full_name, "Suite/ParamTest.Case/0");
    assert_eq!(res.subtests[0].duration_ms, 5);
    assert_eq!(res.subtests[1].full_name, "Suite/ParamTest.Case/1");
    assert_eq!(res.subtests[1].duration_ms, 3);
}

#[test]
fn triage_parses_strace_summary_and_ranks_missing_syscalls() {
    use rvisor_conformance::triage::{
        RankRow, parse_strace_summary, rank_missing, registered_syscalls,
    };
    use std::collections::BTreeSet;

    let summary = "\
% time     seconds  usecs/call     calls    errors syscall
------ ----------- ----------- --------- --------- ----------------
 60.00    0.000006           1         5           futex
 40.00    0.000004           1         4         1 write
  0.00    0.000000           0         1           execve
  0.00    0.000000           0         2         1 wait4
------ ----------- ----------- --------- --------- ----------------
100.00    0.000010           1         9         1 total
";
    let used = parse_strace_summary(summary);
    assert_eq!(
        used,
        BTreeSet::from([
            "futex".to_string(),
            "wait4".to_string(),
            "write".to_string()
        ])
    );

    let registered = registered_syscalls();
    assert!(registered.contains("write"));
    assert!(!registered.contains("placeholder"));

    let set = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
    let missing = vec![
        set(&["futex"]),
        set(&["futex", "rseq"]),
        set(&["prctl"]),
        set(&[]),
    ];
    let row = |s: &str, b, c| RankRow {
        syscall: s.into(),
        binaries: b,
        cumulative_covered: c,
    };
    assert_eq!(
        rank_missing(&missing),
        vec![row("futex", 2, 1), row("prctl", 1, 2), row("rseq", 1, 3)]
    );
}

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
