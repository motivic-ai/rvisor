#![forbid(unsafe_code)]

//! Hermetic live-warden integration tests executing a real static musl `rvisor-guest`
//! binary inside `rvisor-warden --run`.
//!
//! By default (under `cargo test --workspace`), if either the `rvisor-warden` binary or
//! the static musl `rvisor-guest` binary is not already built on disk, the tests print a
//! skip notice and return early so workspace tests stay fast without forcing cross-target
//! musl builds.
//!
//! To enforce that the live tests actually execute (failing if either binary is missing),
//! build both binaries and set `RVISOR_REQUIRE_LIVE_WARDEN=1`:
//!
//! ```text
//! cargo build --bin rvisor-warden
//! cargo build --target x86_64-unknown-linux-musl --bin rvisor-guest
//! RVISOR_REQUIRE_LIVE_WARDEN=1 cargo test -p rvisor-guest --test live_warden -- --nocapture
//! ```

#[cfg(target_os = "linux")]
mod linux_live {
    use std::env;
    use std::fs;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(15);
    const POLL_SLICE: Duration = Duration::from_millis(10);

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    /// RAII temporary working directory cleaned up on drop.
    struct TempWorkDir(PathBuf);

    impl TempWorkDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "rvisor-guest-live-warden-{}-{}-{id}",
                std::process::id(),
                label
            ));
            fs::create_dir_all(&path).expect("create temp work dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempWorkDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// RAII child guard ensuring no `rvisor-warden` process leaks on panic or timeout.
    struct ChildGuard(Option<Child>);

    impl ChildGuard {
        fn new(child: Child) -> Self {
            Self(Some(child))
        }

        fn wait_with_timeout(mut self, timeout: Duration) -> RunOutput {
            let (mut stdout_pipe, mut stderr_pipe) = {
                let child = self.0.as_mut().expect("child present");
                (
                    child.stdout.take().expect("piped stdout"),
                    child.stderr.take().expect("piped stderr"),
                )
            };

            let stdout_handle = thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout_pipe.read_to_end(&mut buf);
                buf
            });
            let stderr_handle = thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr_pipe.read_to_end(&mut buf);
                buf
            });

            let deadline = Instant::now() + timeout;
            let status = loop {
                let wait_res = self.0.as_mut().expect("child present").try_wait();
                match wait_res {
                    Ok(Some(status)) => {
                        self.0 = None;
                        break status;
                    }
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            if let Some(mut child) = self.0.take() {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                            let out = stdout_handle.join().unwrap_or_default();
                            let err = stderr_handle.join().unwrap_or_default();
                            panic!(
                                "rvisor-warden timed out after {timeout:?}\nstdout:\n{}\nstderr:\n{}",
                                String::from_utf8_lossy(&out),
                                String::from_utf8_lossy(&err),
                            );
                        }
                        thread::sleep(POLL_SLICE);
                    }
                    Err(err) => {
                        panic!("failed polling rvisor-warden child: {err}");
                    }
                }
            };

            let stdout =
                String::from_utf8_lossy(&stdout_handle.join().unwrap_or_default()).into_owned();
            let stderr =
                String::from_utf8_lossy(&stderr_handle.join().unwrap_or_default()).into_owned();
            RunOutput {
                code: status.code(),
                stdout,
                stderr,
            }
        }
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(mut child) = self.0.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    struct RunOutput {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    }

    struct LiveBinaries {
        warden: PathBuf,
        guest_musl: PathBuf,
    }

    fn musl_triple() -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "aarch64-unknown-linux-musl"
        } else {
            "x86_64-unknown-linux-musl"
        }
    }

    fn require_live_warden() -> bool {
        env::var("RVISOR_REQUIRE_LIVE_WARDEN")
            .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
            .unwrap_or(false)
    }

    /// Locate the Cargo `target/` directory by checking `CARGO_TARGET_DIR` first, then
    /// walking ancestors of the current test executable.
    fn find_target_dir() -> Option<PathBuf> {
        if let Some(dir) = env::var_os("CARGO_TARGET_DIR")
            && !dir.is_empty()
        {
            return Some(PathBuf::from(dir));
        }

        let exe = env::current_exe().ok()?;
        // Typical layout: <target>/<profile>/deps/<test-bin>
        // or <target>/<profile>/build/<crate>/<hash>/out/<test-bin>
        for ancestor in exe.ancestors() {
            if ancestor.file_name().and_then(|n| n.to_str()) == Some("target") {
                return Some(ancestor.to_path_buf());
            }
        }
        // Fallback: walk up from CARGO_MANIFEST_DIR (crates/rvisor-guest -> workspace root)
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        manifest_dir
            .parent()
            .and_then(Path::parent)
            .map(|ws| ws.join("target"))
    }

    fn locate_binary(env_var: &str, candidates: &[PathBuf]) -> Option<PathBuf> {
        if let Some(raw) = env::var_os(env_var)
            && !raw.is_empty()
        {
            let path = PathBuf::from(raw);
            return path.is_file().then_some(path);
        }
        candidates.iter().find(|p| p.is_file()).cloned()
    }

    fn discover_binaries() -> Option<LiveBinaries> {
        let target_dir = find_target_dir();
        let triple = musl_triple();

        let mut warden_candidates = Vec::new();
        let mut guest_candidates = Vec::new();
        if let Some(ref target) = target_dir {
            warden_candidates.push(target.join("debug/rvisor-warden"));
            warden_candidates.push(target.join("release/rvisor-warden"));
            guest_candidates.push(target.join(triple).join("debug/rvisor-guest"));
            guest_candidates.push(target.join(triple).join("release/rvisor-guest"));
        }

        let warden = locate_binary("RVISOR_WARDEN_BIN", &warden_candidates);
        let guest_musl = locate_binary("RVISOR_GUEST_MUSL_BIN", &guest_candidates);

        match (warden, guest_musl) {
            (Some(warden), Some(guest_musl)) => Some(LiveBinaries { warden, guest_musl }),
            (w, g) => {
                let mut missing = Vec::new();
                if w.is_none() {
                    missing.push("rvisor-warden (set RVISOR_WARDEN_BIN or run `cargo build --bin rvisor-warden`)");
                }
                if g.is_none() {
                    missing.push("static musl rvisor-guest (set RVISOR_GUEST_MUSL_BIN or run `cargo build --target <arch>-unknown-linux-musl --bin rvisor-guest`)");
                }
                let msg = format!(
                    "live_warden test missing required binaries: {}; build with:\n  cargo build --bin rvisor-warden && cargo build --target {triple} --bin rvisor-guest",
                    missing.join("; ")
                );
                if require_live_warden() {
                    panic!("{msg}");
                } else {
                    eprintln!("SKIPPED: {msg}");
                    None
                }
            }
        }
    }

    fn run_in_warden(bins: &LiveBinaries, work_dir: &Path, guest_args: &[&str]) -> RunOutput {
        let mut cmd = Command::new(&bins.warden);
        cmd.arg("--run")
            .arg(&bins.guest_musl)
            .arg("--")
            .args(guest_args)
            .current_dir(work_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd.spawn().unwrap_or_else(|err| {
            panic!(
                "failed to spawn `{}` with `{}`: {err}",
                bins.warden.display(),
                bins.guest_musl.display()
            )
        });
        ChildGuard::new(child).wait_with_timeout(SUBPROCESS_TIMEOUT)
    }

    #[test]
    fn live_warden_events_meta_maintenance_and_info() {
        let Some(bins) = discover_binaries() else {
            return;
        };
        let work = TempWorkDir::new("read-knobs");

        // 1. events --json
        let ev = run_in_warden(&bins, work.path(), &["events", "--json"]);
        assert_eq!(ev.code, Some(0), "events stderr: {}", ev.stderr);
        assert!(ev.stdout.contains("\"cloned\": 0"), "stdout: {}", ev.stdout);
        assert!(
            ev.stdout.contains("\"resumed\": 0"),
            "stdout: {}",
            ev.stdout
        );
        assert!(
            ev.stdout.contains("\"maintenance\": 0"),
            "stdout: {}",
            ev.stdout
        );

        // 2. meta --json and single-key reads
        let meta = run_in_warden(&bins, work.path(), &["meta", "--json"]);
        assert_eq!(meta.code, Some(0), "meta stderr: {}", meta.stderr);
        assert!(
            meta.stdout.contains("\"job_id\": \"job-0000000000000000\""),
            "stdout: {}",
            meta.stdout
        );
        assert!(
            meta.stdout.contains("\"tier\": \"on-demand\""),
            "stdout: {}",
            meta.stdout
        );
        assert!(
            meta.stdout.contains("\"region\": \"\""),
            "stdout: {}",
            meta.stdout
        );
        assert!(
            meta.stdout.contains("\"template\": \"\""),
            "stdout: {}",
            meta.stdout
        );

        let job_id = run_in_warden(&bins, work.path(), &["meta", "job_id"]);
        assert_eq!(
            job_id.code,
            Some(0),
            "meta job_id stderr: {}",
            job_id.stderr
        );
        assert_eq!(job_id.stdout.trim(), "job-0000000000000000");

        let tier = run_in_warden(&bins, work.path(), &["meta", "tier"]);
        assert_eq!(tier.code, Some(0), "meta tier stderr: {}", tier.stderr);
        assert_eq!(tier.stdout.trim(), "on-demand");

        // 3. maintenance --json (empty array when no notices are active)
        let maint = run_in_warden(&bins, work.path(), &["maintenance", "--json"]);
        assert_eq!(maint.code, Some(0), "maintenance stderr: {}", maint.stderr);
        assert_eq!(maint.stdout.trim(), "[]");

        // 4. info --json (combined snapshot of meta/*, events, maintenance)
        let info = run_in_warden(&bins, work.path(), &["info", "--json"]);
        assert_eq!(info.code, Some(0), "info stderr: {}", info.stderr);
        assert!(
            info.stdout.contains("\"job_id\": \"job-0000000000000000\""),
            "stdout: {}",
            info.stdout
        );
        assert!(
            info.stdout.contains("\"tier\": \"on-demand\""),
            "stdout: {}",
            info.stdout
        );
        assert!(
            info.stdout.contains("\"events\": {"),
            "stdout: {}",
            info.stdout
        );
        assert!(
            info.stdout.contains("\"maintenance\": []"),
            "stdout: {}",
            info.stdout
        );

        // 5. events --watch with short timeout cleanly observes no change and exits 1
        let watch = run_in_warden(
            &bins,
            work.path(),
            &[
                "events",
                "--watch",
                "--timeout-ms",
                "40",
                "--interval-ms",
                "10",
            ],
        );
        assert_eq!(watch.code, Some(1), "watch stdout: {}", watch.stdout);
        assert!(
            watch.stderr.contains("timed out after"),
            "watch stderr: {}",
            watch.stderr
        );
    }

    #[test]
    fn live_warden_lifetime_hold_and_cgroup_limits() {
        let Some(bins) = discover_binaries() else {
            return;
        };
        let work = TempWorkDir::new("write-knobs");

        // 1. lifetime read (default is "max")
        let lt_read = run_in_warden(&bins, work.path(), &["lifetime", "--json"]);
        assert_eq!(lt_read.code, Some(0), "lifetime stderr: {}", lt_read.stderr);
        assert!(
            lt_read.stdout.contains("\"lifetime\": \"max\""),
            "stdout: {}",
            lt_read.stdout
        );

        // 2. lifetime write valid seconds
        let lt_set = run_in_warden(&bins, work.path(), &["lifetime", "3600", "--json"]);
        assert_eq!(
            lt_set.code,
            Some(0),
            "lifetime set stderr: {}",
            lt_set.stderr
        );
        assert!(
            lt_set.stdout.contains("\"lifetime\": \"3600\""),
            "stdout: {}",
            lt_set.stdout
        );
        assert!(
            lt_set.stdout.contains("\"updated\": true"),
            "stdout: {}",
            lt_set.stdout
        );

        // 3. lifetime write invalid payload -> GuestFs rejects with EINVAL
        let lt_bad = run_in_warden(&bins, work.path(), &["lifetime", "not-a-number"]);
        assert_eq!(lt_bad.code, Some(1), "expected failure on invalid lifetime");
        assert!(
            lt_bad.stderr.contains("/run/rvisor/lifetime"),
            "stderr: {}",
            lt_bad.stderr
        );

        // 4. hold for every MaintenanceKind accepted by rvisor-warden-guestfs
        //    (migrate, pause, terminate, renumber), including --ack.
        for kind in ["migrate", "pause", "terminate", "renumber"] {
            let hold = run_in_warden(
                &bins,
                work.path(),
                &[
                    "hold",
                    kind,
                    "500",
                    "--wait-ms",
                    "10",
                    "--ack",
                    "evt-1",
                    "--json",
                ],
            );
            assert_eq!(hold.code, Some(0), "hold {kind} stderr: {}", hold.stderr);
            assert!(
                hold.stdout.contains(&format!("\"event_kind\": \"{kind}\"")),
                "stdout: {}",
                hold.stdout
            );
            assert!(
                hold.stdout.contains("\"ack\": \"evt-1\""),
                "stdout: {}",
                hold.stdout
            );
            assert!(
                hold.stdout.contains("\"released\": true"),
                "stdout: {}",
                hold.stdout
            );
        }

        // 5. hold with an unsupported kind -> GuestFs rejects with EINVAL
        let bad_hold = run_in_warden(&bins, work.path(), &["hold", "unsupported", "500"]);
        assert_eq!(
            bad_hold.code,
            Some(1),
            "expected failure on unsupported hold kind"
        );
        assert!(
            bad_hold.stderr.contains("/run/rvisor/hold"),
            "stderr: {}",
            bad_hold.stderr
        );

        // 6. cgroup v2 limits (/sys/fs/cgroup is mounted by rvisor-warden)
        let limits = run_in_warden(&bins, work.path(), &["limits", "--json"]);
        assert_eq!(limits.code, Some(0), "limits stderr: {}", limits.stderr);
        assert!(
            limits.stdout.contains("\"memory_max\": \"max\""),
            "stdout: {}",
            limits.stdout
        );
        assert!(
            limits.stdout.contains("\"cpu_max\":"),
            "stdout: {}",
            limits.stdout
        );
        assert!(
            limits.stdout.contains("\"pids_current\": 1"),
            "stdout: {}",
            limits.stdout
        );
    }

    #[test]
    fn live_warden_signal_registration_clear_and_rejections() {
        let Some(bins) = discover_binaries() else {
            return;
        };
        let work = TempWorkDir::new("signal-knobs");

        // 1. Fresh process has no signal registrations (`signal get --json` -> `{}`)
        let get_empty = run_in_warden(&bins, work.path(), &["signal", "get", "--json"]);
        assert_eq!(
            get_empty.code,
            Some(0),
            "signal get stderr: {}",
            get_empty.stderr
        );
        assert_eq!(
            get_empty.stdout.trim(),
            "{}",
            "stdout: {}",
            get_empty.stdout
        );

        // 2. Register catchable signal `SIGUSR1` for `maintenance` against live `/run/rvisor/signal`
        let set_usr1 = run_in_warden(
            &bins,
            work.path(),
            &["signal", "set", "maintenance", "SIGUSR1", "--json"],
        );
        assert_eq!(
            set_usr1.code,
            Some(0),
            "signal set stderr: {}",
            set_usr1.stderr
        );
        assert!(
            set_usr1.stdout.contains("\"event\": \"maintenance\""),
            "stdout: {}",
            set_usr1.stdout
        );
        assert!(
            set_usr1.stdout.contains("\"signo\": 10"),
            "stdout: {}",
            set_usr1.stdout
        );
        assert!(
            set_usr1.stdout.contains("\"updated\": true"),
            "stdout: {}",
            set_usr1.stdout
        );

        // 3. Register real-time signal `RTMIN+2` for `cloned`
        let set_rt = run_in_warden(
            &bins,
            work.path(),
            &["signal", "set", "cloned", "RTMIN+2", "--json"],
        );
        assert_eq!(
            set_rt.code,
            Some(0),
            "signal set RT stderr: {}",
            set_rt.stderr
        );
        assert!(
            set_rt.stdout.contains("\"event\": \"cloned\""),
            "stdout: {}",
            set_rt.stdout
        );
        assert!(
            set_rt.stdout.contains("\"signo\": 34"),
            "stdout: {}",
            set_rt.stdout
        );

        // 4. Clear `maintenance` registration against live `/run/rvisor/signal`
        let clear_maint = run_in_warden(
            &bins,
            work.path(),
            &["signal", "clear", "maintenance", "--json"],
        );
        assert_eq!(
            clear_maint.code,
            Some(0),
            "signal clear stderr: {}",
            clear_maint.stderr
        );
        assert!(
            clear_maint.stdout.contains("\"event\": \"maintenance\""),
            "stdout: {}",
            clear_maint.stdout
        );
        assert!(
            clear_maint.stdout.contains("\"cleared\": true"),
            "stdout: {}",
            clear_maint.stdout
        );

        // 5. Uncatchable signals (`SIGKILL`, `SIGSTOP`) and invalid numbers are rejected
        for bad_sig in ["SIGKILL", "9", "SIGSTOP", "19", "99"] {
            let rejected = run_in_warden(
                &bins,
                work.path(),
                &["signal", "set", "maintenance", bad_sig],
            );
            assert_eq!(
                rejected.code,
                Some(1),
                "expected failure for `{bad_sig}`; stdout: {}, stderr: {}",
                rejected.stdout,
                rejected.stderr
            );
            assert!(
                rejected.stderr.contains("invalid input"),
                "expected invalid input error for `{bad_sig}`, stderr: {}",
                rejected.stderr
            );
        }
    }

    #[test]
    fn live_warden_standalone_mode_limitations() {
        let Some(bins) = discover_binaries() else {
            return;
        };
        let work = TempWorkDir::new("standalone-limits");

        // In standalone `rvisor-warden --run` mode:
        // - `/run/rvisor/load` is not yet registered in `rvisor-warden-guestfs`
        //   (returns `NotFound` / `ENOENT`), or once wired in a future kernel change
        //   exits 0 with valid JSON containing `"load_score":`.
        //   Crashes, timeouts, and `ParseError` always fail.
        let load = run_in_warden(&bins, work.path(), &["load", "--json"]);
        match load.code {
            Some(0) => {
                assert!(
                    load.stdout.contains("\"load_score\":"),
                    "load exited 0 without valid JSON load_score; stdout: {}\nstderr: {}",
                    load.stdout,
                    load.stderr
                );
            }
            Some(1) => {
                assert!(
                    !load.stderr.contains("failed to parse"),
                    "load must not fail with ParseError; stderr: {}",
                    load.stderr
                );
                assert!(
                    load.stderr
                        .contains("guest path not found: `/run/rvisor/load`"),
                    "load expected NotFound in standalone --run mode, got stderr: {}",
                    load.stderr
                );
            }
            other => panic!(
                "load exited with unexpected status {other:?}\nstdout: {}\nstderr: {}",
                load.stdout, load.stderr
            ),
        }

        // - `/run/rvisor/fork` and `/run/rvisor/snapshot` in standalone `--run` mode
        //   either return `EAGAIN` (under `PendingTxBackend`), a structured
        //   `TransactionError` (e.g. kernel PR #652 rejecting without control plane),
        //   or exit 0 with valid JSON containing `"role":` if standalone transactions
        //   are supported. Crashes, timeouts, and `ParseError` always fail.
        for (subcmd, expected_path) in [
            ("fork", "/run/rvisor/fork"),
            ("snapshot", "/run/rvisor/snapshot"),
        ] {
            let out = run_in_warden(&bins, work.path(), &[subcmd, "--json"]);
            match out.code {
                Some(0) => {
                    assert!(
                        out.stdout.contains("\"role\":"),
                        "{subcmd} exited 0 without valid JSON role; stdout: {}\nstderr: {}",
                        out.stdout,
                        out.stderr
                    );
                }
                Some(1) => {
                    assert!(
                        out.stderr.contains(expected_path),
                        "{subcmd} stderr missing expected path `{expected_path}`: {}",
                        out.stderr
                    );
                    assert!(
                        !out.stderr.contains("failed to parse"),
                        "{subcmd} must not fail with ParseError; stderr: {}",
                        out.stderr
                    );
                    let is_eagain = out.stderr.contains("os error 11")
                        || out.stderr.contains("Resource temporarily unavailable");
                    let is_tx_err = out.stderr.contains("transaction error");
                    assert!(
                        is_eagain || is_tx_err,
                        "{subcmd} expected EAGAIN or structured TransactionError in standalone --run mode, got stderr: {}",
                        out.stderr
                    );
                }
                other => panic!(
                    "{subcmd} exited with unexpected status {other:?}\nstdout: {}\nstderr: {}",
                    out.stdout, out.stderr
                ),
            }
        }
    }
}
