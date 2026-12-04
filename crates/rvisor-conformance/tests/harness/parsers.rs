use std::collections::BTreeSet;
use std::fs;

use rvisor_conformance::build_parser::LinuxSyscallBuild;
use rvisor_conformance::catalog::{Catalog, Category, Tier};
use rvisor_conformance::elf::{
    Arch, EM_AARCH64, EM_X86_64, PT_DYNAMIC, PT_INTERP, PT_LOAD, inspect_elf_bytes,
    verify_static_elf,
};
use rvisor_conformance::gtest::{SubtestStatus, parse_gtest_list, parse_gtest_stdout};
use rvisor_conformance::json::{self, JsonValue};
use rvisor_conformance::runner::TempDir;
use rvisor_conformance::triage::{
    RankRow, parse_strace_summary, rank_missing, registered_syscalls,
};

use super::make_synthetic_elf64;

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
fn parsers_handle_crafted_elf_overflow_json_edge_cases_starlark_utf8_and_param_gtest() {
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
