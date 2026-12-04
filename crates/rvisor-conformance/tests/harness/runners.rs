#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rvisor_conformance::catalog::Preset;
#[cfg(unix)]
use rvisor_conformance::cli::run_cli;
use rvisor_conformance::elf::{EM_X86_64, PT_LOAD};
#[cfg(unix)]
use rvisor_conformance::gtest::SubtestStatus;
#[cfg(unix)]
use rvisor_conformance::json::{self, JsonValue};
use rvisor_conformance::runner::TempDir;
#[cfg(unix)]
use rvisor_conformance::runner::{
    BinaryStatus, RunConfig, RunnerKind, WardenMode, resolve_rvisor_platform, run_suite,
    validate_runner,
};

use super::make_synthetic_elf64;
#[cfg(unix)]
use super::write_exec_script;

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
