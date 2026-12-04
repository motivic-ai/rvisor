//! Unit tests for xtask commands, fixture helpers, bench routing, and utilities.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use crate::bench::{
    STORAGE_BENCHES, build_bench_cargo_args, build_storage_bench_cargo_args, gpu_bench_packages,
    select_storage_benches,
};
use crate::check::lockfile_behind_manifests;
use crate::dashboard::{DashboardTestArgs, parse_dashboard_test_args};
use crate::e2e::discover_bench_python_test_dirs;
use crate::fixtures::{
    EM_AARCH64, EM_X86_64, FixtureArch, FixtureArgs, MuslArch, check_static_elf,
    discover_musl_fixtures, download_lock_path, download_pinned_from, lock_download,
    parse_fixture_args,
};
use crate::test_runner::build_cargo_test_args;
use crate::util::{sha256_bytes, stderr_tail_indicates_oom};
use crate::{workspace_root, workspace_root_from};

fn scratch_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("xtask-{tag}-"))
        .tempdir()
        .unwrap()
}

#[test]
fn oom_detection_catches_rustc_sigkill_and_killed_lines() {
    assert!(stderr_tail_indicates_oom(
        "error: could not compile `foo`\nCaused by: process didn't exit successfully: `rustc ...` (signal: 9, SIGKILL: kill)"
    ));
    assert!(stderr_tail_indicates_oom("Killed\n"));
    assert!(stderr_tail_indicates_oom(
        "fatal runtime error: Cannot allocate memory"
    ));
    assert!(!stderr_tail_indicates_oom(
        "error[E0425]: cannot find value `x`"
    ));
}

#[test]
fn lockfile_is_behind_only_when_it_alone_has_an_uncommitted_change() {
    let scratch = scratch_dir("lockfile");
    let dir = scratch.path().join("repo");
    fs::create_dir_all(dir.join("crates/a")).unwrap();
    fs::write(dir.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(dir.join("crates/a/Cargo.toml"), "[package]\n").unwrap();
    assert_eq!(lockfile_behind_manifests(&dir), None, "not a checkout");

    // The user's git configuration (hooks, templates, signing) must not reach these commands.
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(&dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .args([
                "-c",
                "user.name=xtask",
                "-c",
                "user.email=xtask@example.invalid",
            ])
            .args(args)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    let commit = |message: &str| {
        git(&["add", "."]);
        git(&["commit", "-q", "-m", message]);
    };
    git(&["init", "-q"]);
    // The user's configuration may hide untracked files; the check must still see them.
    git(&["config", "status.showUntrackedFiles", "no"]);
    assert_eq!(
        lockfile_behind_manifests(&dir),
        Some(false),
        "all of it is new"
    );
    let below = dir.join("crates");
    assert_eq!(lockfile_behind_manifests(&below), None, "not the top");
    commit("base");
    assert_eq!(lockfile_behind_manifests(&dir), Some(false));

    let stale = "version = 4\n# an edge cargo added\n";
    fs::write(dir.join("Cargo.lock"), stale).unwrap();
    assert_eq!(lockfile_behind_manifests(&dir), Some(true));
    git(&["add", "Cargo.lock"]);
    assert_eq!(
        lockfile_behind_manifests(&dir),
        Some(true),
        "staged is not committed"
    );

    let pending = "work in progress";
    fs::write(
        dir.join("crates/a/Cargo.toml"),
        "[package]\n[dependencies]\n",
    )
    .unwrap();
    assert_eq!(
        lockfile_behind_manifests(&dir),
        Some(false),
        "{pending}: a crate"
    );
    git(&["checkout", "-q", "--", "crates/a/Cargo.toml"]);
    assert_eq!(lockfile_behind_manifests(&dir), Some(true));

    fs::write(dir.join("Cargo.toml"), "[workspace]\nresolver = \"3\"\n").unwrap();
    assert_eq!(
        lockfile_behind_manifests(&dir),
        Some(false),
        "{pending}: the root"
    );
    git(&["checkout", "-q", "--", "Cargo.toml"]);

    fs::create_dir_all(dir.join("crates/b")).unwrap();
    fs::write(dir.join("crates/b/Cargo.toml"), "[package]\n").unwrap();
    assert_eq!(
        lockfile_behind_manifests(&dir),
        Some(false),
        "{pending}: a new crate"
    );

    commit("dependency");
    assert_eq!(lockfile_behind_manifests(&dir), Some(false));
}

#[test]
fn parse_fixture_args_handles_flags() {
    let parse = |args: &[&str]| {
        parse_fixture_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    };
    assert_eq!(
        parse(&[]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Auto,
            ubuntu: false,
            vivid: false,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--arch", "arm64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Arm64,
            ubuntu: false,
            vivid: false,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--arch", "x86_64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::X86_64,
            ubuntu: false,
            vivid: false,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--ubuntu", "--arch", "all"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::All,
            ubuntu: true,
            vivid: false,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--ubuntu"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Auto,
            ubuntu: true,
            vivid: false,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--vivid", "--arch", "x86_64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::X86_64,
            ubuntu: false,
            vivid: true,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--vivid", "--arch", "arm64"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Arm64,
            ubuntu: false,
            vivid: true,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&["--vivid", "--arch", "all"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::All,
            ubuntu: false,
            vivid: true,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: None,
        }
    );
    assert_eq!(
        parse(&[
            "--vivid",
            "--ubuntu",
            "--arch",
            "x86_64",
            "--vivid-agent",
            "/tmp/agent",
        ])
        .unwrap(),
        FixtureArgs {
            arch: FixtureArch::X86_64,
            ubuntu: true,
            vivid: true,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: Some(PathBuf::from("/tmp/agent")),
        }
    );
    assert_eq!(
        parse(&["--vivid", "--vivid-agent=/tmp/agent2"]).unwrap(),
        FixtureArgs {
            arch: FixtureArch::Auto,
            ubuntu: false,
            vivid: true,
            vivid_initrd: false,
            vivid_desktop: false,
            vivid_agent: Some(PathBuf::from("/tmp/agent2")),
        }
    );
    assert!(parse(&["--vivid", "--arch", "all", "--vivid-agent", "built"]).is_ok());
    assert!(parse(&["--vivid", "--vivid-initrd"]).unwrap().vivid_initrd);
    assert!(parse(&["--vivid-initrd"]).is_err());
    assert!(parse(&["--vivid-agent", "/tmp/agent"]).is_err());
    assert!(parse(&["--vivid", "--vivid-agent"]).is_err());
    assert!(parse(&["--vivid", "--vivid-agent="]).is_err());
    let err_all_agent =
        parse(&["--vivid", "--arch", "all", "--vivid-agent", "/tmp/agent"]).unwrap_err();
    assert!(
        err_all_agent.contains("--vivid-agent") && err_all_agent.contains("--arch all"),
        "unexpected error: {err_all_agent}"
    );
    assert!(parse(&["--arch", "riscv64"]).is_err());
}

#[test]
fn discover_musl_fixtures_covers_all_workspace_fixtures() {
    let root = workspace_root();
    let arm64 = discover_musl_fixtures(&root, MuslArch::Arm64).unwrap();
    let x86_64 = discover_musl_fixtures(&root, MuslArch::X86_64).unwrap();

    for expected in [
        ("fixtures/spinloop.rs", "spinloop"),
        (
            "fixtures/spinloop_raw_sigaction.rs",
            "spinloop-raw-sigaction",
        ),
        ("fixtures/vdso_clock.rs", "vdso-clock"),
        ("fixtures/proc_model.rs", "proc-model"),
        ("fixtures/volume_io.rs", "volume-io"),
        ("fixtures/cat_file.rs", "cat-file"),
        ("fixtures/root_export.rs", "root-export"),
    ] {
        let pair = (expected.0.to_owned(), expected.1.to_owned());
        assert!(arm64.contains(&pair), "missing {pair:?} in arm64");
        assert!(x86_64.contains(&pair), "missing {pair:?} in x86_64");
    }

    let xsave = (
        "fixtures/xsave_signals.rs".to_owned(),
        "xsave-signals".to_owned(),
    );
    assert!(!arm64.contains(&xsave));
    assert!(x86_64.contains(&xsave));
}

#[test]
fn discover_bench_python_test_dirs_finds_all_bench_suites() {
    let root = workspace_root();
    let dirs = discover_bench_python_test_dirs(&root).unwrap();
    let names: Vec<String> = dirs
        .iter()
        .filter_map(|p| p.file_name().and_then(|s| s.to_str()).map(str::to_owned))
        .collect();
    for expected in [
        "context_upload",
        "dashboard_load",
        "parity",
        "root_lifecycle",
        "sdk_lifecycle",
        "serial_create",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "expected bench Python test subdir `{expected}` in {names:?}"
        );
    }
}

#[test]
fn parse_dashboard_test_args_handles_flags() {
    let parse = |args: &[&str]| {
        parse_dashboard_test_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    };
    assert_eq!(parse(&[]).unwrap(), DashboardTestArgs::default());
    assert!(parse(&["--python-only"]).unwrap().python_only);
    assert!(parse(&["--js-only"]).unwrap().js_only);
    assert!(parse(&["--help"]).unwrap().help);
    assert!(parse(&["--python-only", "--js-only"]).is_err());
    assert!(parse(&["--unknown"]).is_err());
}

#[test]
fn download_pinned_from_takes_the_first_source_with_the_pinned_bytes() {
    let scratch = scratch_dir("sources");
    let dir = scratch.path();
    let url = |name: &str| format!("file://{}", dir.join(name).display());
    fs::write(dir.join("other"), b"other\n").unwrap();
    fs::write(dir.join("pinned"), b"hello\n").unwrap();
    let sha256 = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03";

    let dst = dir.join("dst");
    download_pinned_from(
        &[&url("missing"), &url("other"), &url("pinned")],
        sha256,
        &dst,
    )
    .unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"hello\n");
    download_pinned_from(&[&url("missing")], sha256, &dst).unwrap();

    use std::os::unix::fs::PermissionsExt;
    struct Writable<'a>(&'a Path);
    impl Drop for Writable<'_> {
        fn drop(&mut self) {
            let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(0o755));
        }
    }
    let seeded = dir.join("seeded");
    fs::create_dir(&seeded).unwrap();
    let cached = seeded.join("cached");
    fs::write(&cached, b"hello\n").unwrap();
    let reused = {
        let _writable_again = Writable(&seeded);
        fs::set_permissions(&seeded, fs::Permissions::from_mode(0o555)).unwrap();
        download_pinned_from(&[&url("missing")], sha256, &cached)
    };
    reused.unwrap();
    assert!(!download_lock_path(&cached).exists());

    let none = dir.join("none");
    fs::write(&none, b"stale\n").unwrap();
    let err = download_pinned_from(&[&url("missing"), &url("other")], sha256, &none).unwrap_err();
    assert!(
        err.contains("missing") && err.contains("; then sha256 mismatch"),
        "{err}"
    );
    assert!(!none.exists());
    let left: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".tmp-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_stale_download_is_not_removed_while_another_run_holds_its_lock() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    let scratch = scratch_dir("repair");
    let dir = scratch.path();
    let sha256 = "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03";
    let dst = &dir.join("dst");
    fs::write(dst, b"stale\n").unwrap();
    let missing = format!("file://{}", dir.join("missing").display());
    let missing = missing.as_str();

    // The lock is taken inside the scope, so a failed assertion lets go of it before the
    // scope joins the download.
    thread::scope(|scope| {
        let held = lock_download(dst).unwrap();
        let (done, waiter) = mpsc::channel();
        scope.spawn(move || {
            let _ = done.send(download_pinned_from(&[missing], sha256, dst));
        });
        assert_eq!(
            waiter.recv_timeout(std::time::Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout)
        );

        let repaired = dir.join("repaired");
        fs::write(&repaired, b"hello\n").unwrap();
        fs::rename(&repaired, dst).unwrap();
        drop(held);

        waiter.recv().unwrap().unwrap();
    });
    assert_eq!(fs::read(dst).unwrap(), b"hello\n");
}

#[test]
fn sha256_bytes_hashes_known_inputs() {
    assert_eq!(
        sha256_bytes(b"").unwrap(),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_bytes(b"hello\n").unwrap(),
        "5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03"
    );
}

#[test]
fn check_static_elf_rejects_interp_dynamic_and_wrong_machine() {
    let elf = |machine: u16, p_type: u32| {
        let mut b = vec![0u8; 64 + 56];
        b[..6].copy_from_slice(b"\x7fELF\x02\x01");
        b[18..20].copy_from_slice(&machine.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&1u16.to_le_bytes());
        b[64..68].copy_from_slice(&p_type.to_le_bytes());
        b
    };
    assert!(check_static_elf(&elf(EM_X86_64, 1), EM_X86_64).is_ok());
    assert!(check_static_elf(&elf(EM_X86_64, 1), EM_AARCH64).is_err());
    assert!(check_static_elf(&elf(EM_AARCH64, 2), EM_AARCH64).is_err());
    assert!(check_static_elf(&elf(EM_AARCH64, 3), EM_AARCH64).is_err());
    assert!(check_static_elf(&elf(EM_AARCH64, 1)[..66], EM_AARCH64).is_err());
}

#[test]
fn workspace_is_the_checkout_xtask_runs_in_not_the_one_it_was_built_in() {
    let built = Path::new("/built/crates/xtask");
    let from = |running: Option<&str>| workspace_root_from(running.map(PathBuf::from), built);
    assert_eq!(from(Some("/running/crates/xtask")), Path::new("/running"));
    assert_eq!(from(None), Path::new("/built"));
    // Run by another crate's test, the variable names that crate.
    assert_eq!(
        from(Some("/running/crates/rvisor-bench")),
        Path::new("/built")
    );
}

#[test]
fn test_args_route_integration_test_files_to_double_dash_test() {
    let root = workspace_root();
    let args = build_cargo_test_args(
        &root,
        "rvisor-kernel-arch",
        &["acceptance_a1".to_owned(), "a1_signal".to_owned()],
    );
    assert_eq!(
        args,
        vec![
            "test",
            "-p",
            "rvisor-kernel-arch",
            "--test",
            "acceptance_a1",
            "--",
            "--include-ignored",
            "a1_signal",
        ]
    );
}

#[test]
fn select_storage_benches_defaults_filters_dedups_and_rejects_unknown() {
    let select = |args: &[&str]| {
        select_storage_benches(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    };

    assert_eq!(
        select(&[]).unwrap(),
        vec![
            ("rvisor-image", "storage_runsc_bench"),
            ("rvisor-warden", "snapshot_runsc_bench"),
            ("rvisor-infra-volume", "volume_workload_bench"),
        ]
    );
    assert_eq!(
        select(&["volume_workload_bench"]).unwrap(),
        vec![("rvisor-infra-volume", "volume_workload_bench")]
    );
    assert_eq!(
        select(&[
            "volume_workload_bench",
            "storage_runsc_bench",
            "volume_workload_bench",
        ])
        .unwrap(),
        vec![
            ("rvisor-infra-volume", "volume_workload_bench"),
            ("rvisor-image", "storage_runsc_bench"),
        ]
    );

    let err = select(&["--no-such-bench"]).unwrap_err();
    assert!(err.contains("--no-such-bench"), "unexpected error: {err}");
    for (_, name) in STORAGE_BENCHES {
        assert!(
            err.contains(name),
            "expected error to list `{name}`, got: {err}"
        );
    }
}

#[test]
fn build_storage_bench_cargo_args_uses_cargo_bench_without_ignored() {
    for (pkg, bench) in STORAGE_BENCHES {
        let prebuild = build_storage_bench_cargo_args(pkg, bench, true);
        assert_eq!(
            prebuild,
            vec!["bench", "-p", pkg, "--bench", bench, "--no-run"]
        );

        let run = build_storage_bench_cargo_args(pkg, bench, false);
        assert_eq!(run, vec!["bench", "-p", pkg, "--bench", bench]);
        assert!(!run.iter().any(|a| a == "--ignored" || a == "--test"));
    }
}

#[test]
fn build_bench_cargo_args_routes_des_hooks_net_and_rvisor_bench() {
    let build = |args: &[&str]| {
        build_bench_cargo_args(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    };

    assert_eq!(
        build(&["des"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-autoscaler",
            "--bench",
            "des_backtest",
        ]
    );
    assert_eq!(
        build(&["des", "--foo"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-autoscaler",
            "--bench",
            "des_backtest",
            "--",
            "--foo",
        ]
    );
    assert_eq!(
        build(&["des", "--", "--foo"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-autoscaler",
            "--bench",
            "des_backtest",
            "--",
            "--foo",
        ]
    );
    assert_eq!(
        build(&["des", "--"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-autoscaler",
            "--bench",
            "des_backtest",
        ]
    );

    assert_eq!(
        build(&["hooks"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-scheduler",
            "--bench",
            "hook_chain",
        ]
    );
    assert_eq!(
        build(&["hooks", "--nocapture", "--exact"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-scheduler",
            "--bench",
            "hook_chain",
            "--",
            "--nocapture",
            "--exact",
        ]
    );
    assert_eq!(
        build(&["hooks", "--", "--nocapture"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-scheduler",
            "--bench",
            "hook_chain",
            "--",
            "--nocapture",
        ]
    );
    assert_eq!(
        build(&["hooks", "--"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-scheduler",
            "--bench",
            "hook_chain",
        ]
    );

    assert_eq!(
        build(&["net"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-edge",
            "--bench",
            "guest_tcp_3col",
        ]
    );
    assert_eq!(
        build(&["net", "--iters", "5"]),
        vec![
            "bench",
            "-p",
            "rvisor-infra-edge",
            "--bench",
            "guest_tcp_3col",
            "--",
            "--iters",
            "5",
        ]
    );

    assert_eq!(
        build(&["join", "--live"]),
        vec![
            "run",
            "--release",
            "-p",
            "rvisor-bench",
            "--",
            "join",
            "--live"
        ]
    );
}

#[test]
fn gpu_bench_packages_builds_only_needed_binaries() {
    let pkgs = |subcmd: &str, args: &[&str], has_gpu: bool| {
        gpu_bench_packages(
            subcmd,
            &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
            has_gpu,
        )
    };
    assert!(pkgs("gpu", &[], false).is_empty());
    assert!(pkgs("gpu", &["--require-gpu"], false).is_empty());
    assert!(pkgs("gpu", &["--workloads=ckpt_cycle"], false).is_empty());

    assert_eq!(
        pkgs("gpu", &[], true),
        vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
    );
    assert_eq!(
        pkgs("gpu", &["--require-gpu"], true),
        vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
    );
    assert!(pkgs("gpu", &["--self-test"], true).is_empty());
    assert!(pkgs("gpu", &["--help"], true).is_empty());
    assert_eq!(
        pkgs("gpu", &["--rootfs", "/r"], true),
        vec!["rvisor-warden", "rvisor-warden-gpuio"]
    );
    assert_eq!(
        pkgs("gpu", &["--rootfs=/r"], true),
        vec!["rvisor-warden", "rvisor-warden-gpuio"]
    );
    assert!(
        pkgs(
            "gpu",
            &["--warden-bin", "/w", "--broker-bin", "/b", "--image", "abc"],
            true,
        )
        .is_empty()
    );
    assert!(
        pkgs(
            "gpu",
            &["--warden-bin=/w", "--broker-bin=/b", "--image=abc"],
            true,
        )
        .is_empty()
    );
    assert_eq!(
        pkgs("gpu", &["--warden-bin=/w", "--broker-bin=/b"], true),
        vec!["rvisor-image"]
    );
    assert_eq!(
        pkgs(
            "gpu",
            &[
                "--warden-bin",
                "/w",
                "--broker-bin",
                "/b",
                "--image",
                "abc",
                "--workloads",
                "ckpt_cycle",
            ],
            true,
        ),
        vec!["rvisor-warden-gpuio"]
    );
    assert_eq!(
        pkgs(
            "gpu",
            &[
                "--warden-bin=/w",
                "--broker-bin=/b",
                "--image=abc",
                "--workloads=ckpt_cycle",
            ],
            true,
        ),
        vec!["rvisor-warden-gpuio"]
    );
    assert_eq!(
        pkgs("gpu-snapshot", &[], true),
        vec!["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
    );
    assert!(pkgs("gpu-snapshot", &["--self-test"], true).is_empty());
    for args in [
        &[
            "--warden",
            "/w",
            "--gpuio-broker",
            "/b",
            "--cuda-probe",
            "/c",
            "--uvm-probe",
            "/u",
        ][..],
        &[
            "--warden=/w",
            "--gpuio-broker=/b",
            "--cuda-probe=/c",
            "--uvm-probe=/u",
        ],
        &[
            "--warden-bin=/w",
            "--broker-bin=/b",
            "--cuda-probe=/c",
            "--uvm-probe=/u",
        ],
    ] {
        assert_eq!(pkgs("gpu-snapshot", args, true), vec!["rvisor-image"]);
    }
}

#[test]
fn gpu_snapshot_packages_gated_on_nvidia_gpu() {
    let pkgs = |args: &[&str], has_gpu: bool| {
        gpu_bench_packages(
            "gpu-snapshot",
            &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
            has_gpu,
        )
    };
    assert!(pkgs(&[], false).is_empty());
    assert!(pkgs(&["--allow-unavailable"], false).is_empty());
    assert!(pkgs(&["--warden", "/w", "--gpuio-broker", "/b"], false).is_empty());
    assert!(!pkgs(&[], true).is_empty());
}

#[test]
fn gpu_parity_packages_are_built_only_on_a_host_with_a_card() {
    assert!(gpu_bench_packages("gpu-parity", &[], false).is_empty());
    assert_eq!(
        gpu_bench_packages("gpu-parity", &[], true),
        ["rvisor-warden", "rvisor-warden-gpuio", "rvisor-image"]
    );
    assert!(gpu_bench_packages("gpu-parity", &["--help".to_owned()], true).is_empty());
}

#[test]
fn gpu_snapshot_packages_builds_gpuio_for_builtin_control_even_with_broker_flag() {
    let pkgs = |args: &[&str]| {
        gpu_bench_packages(
            "gpu-snapshot",
            &args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(),
            true,
        )
    };
    for args in [
        &["--warden", "/w", "--gpuio-broker", "/b"][..],
        &["--warden=/w", "--gpuio-broker=/b"],
        &["--warden-bin=/w", "--broker-bin=/b"],
        &["--warden=/w", "--gpuio-broker=/b", "--cuda-probe=/c"],
        &["--warden=/w", "--gpuio-broker=/b", "--uvm-probe=/u"],
    ] {
        assert_eq!(
            pkgs(args),
            vec!["rvisor-warden-gpuio", "rvisor-image"],
            "args={args:?}"
        );
    }
}
