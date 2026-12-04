#![forbid(unsafe_code)]

//! Repository automation tool (`cargo xtask <command>`).
//!
//! Commands:
//! - `check`: policy checks, rustfmt, workspace check, and clippy `-D warnings`
//! - `test <crate> [filter...]`: runs unit tests and acceptance tests (`--include-ignored`)
//! - `linux-test <crate> [filter...] [--unconfined] [--rebuild]`: runs `<crate>`'s tests on Linux
//!   (natively on Linux; inside the arm64 Linux dev container on macOS)
//! - `conform [args...]`: runs the conformance harness (`rvisor-conformance`, release build)
//! - `bench <name> [args...]`: runs benchmarks and scoreboards (`rvisor-bench`, release build);
//!   `bench des [args...]` runs `cargo bench -p rvisor-infra-autoscaler --bench des_backtest`;
//!   `bench hooks [args...]` runs `cargo bench -p rvisor-infra-scheduler --bench hook_chain`;
//!   `bench net` runs `cargo bench -p rvisor-infra-edge --bench guest_tcp_3col`;
//!   `bench storage [suite...]` runs the storage swath's `storage_runsc_bench` (rootfs/volume),
//!   `snapshot_runsc_bench` (snapshot), and `volume_workload_bench` (shared-volume) harnesses
//! - `local-stack [args...]`: runs the one-command local stack (`rvisor local up`)
//! - `e2e [args...]`: runs the Python SDK and bench workload unit tests and `e2e/run_e2e.py`
//! - `dashboard-test [--python-only] [--js-only]`: runs the dashboard Python unit tests and
//!   Vitest suite (`npm test` when `npm` and `dashboard/node_modules` are present)
//! - `fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd] [--vivid-desktop]`: builds the
//!   musl-static gate test binaries under `target/fixtures/` and fetches a pinned static musl
//!   `busybox`; `--ubuntu` also fetches and unpacks a pinned Ubuntu 24.04 root filesystem;
//!   `--vivid` builds the x86-64 and/or arm64 Vivid guest kernel (`vmlinux`/`bzImage` on x86-64,
//!   `Image` on arm64, plus `kernel.config`), 64 MiB ext4 root filesystem (`rootfs.ext4`, with
//!   optional static agent from a path or built for the selected musl target), and `MANIFEST` under `target/fixtures/x86_64-vivid/` and
//!   `target/fixtures/arm64-vivid/` (choices and costs in `BENCHMARKS.md`)
//! - `gpu-checkpoint [--arch x86_64|arm64] [--out <path>] [--check-only <binary>] [--no-self-test]`:
//!   builds `rvisor-gpu-checkpoint` inside the pinned `GLIBC_2.28` container and audits its
//!   `DT_NEEDED` allow-list and `GLIBC_*` symbol-version floor (or audits an existing binary with
//!   `--check-only`)
//! - `-V`, `--version`, `version`: prints the `vN` binary version tag (`xtask v1`)

mod bench;
mod check;
mod codegen_check;
mod dashboard;
mod e2e;
mod fixtures;
mod gpu_checkpoint;
mod local_stack;
mod newc;
mod policy;
mod test_runner;
mod untar;
mod util;
mod vivid_desktop;
mod vivid_fixture;

#[cfg(test)]
mod policy_tests;
#[cfg(test)]
mod tests;

use std::env;
use std::path::{Path, PathBuf};

// Re-exports consumed by `gpu_checkpoint` and `vivid_fixture`.
pub(crate) use fixtures::{FixtureArch, download_pinned};
pub(crate) use util::{
    BINARY_VERSION_TAG, run_checked, sha256_bytes, sha256_file, unique_tmp_path,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        std::process::exit(2);
    };

    let root = workspace_root();
    let result = match cmd {
        "check" => check::cmd_check(&root),
        "test" => test_runner::cmd_test(&root, &args[1..]),
        "linux-test" => test_runner::cmd_linux_test(&root, &args[1..]),
        "conform" => test_runner::cmd_conform(&root, &args[1..]),
        "bench" => bench::cmd_bench(&root, &args[1..]),
        "local-stack" => local_stack::cmd_local_stack(&root, &args[1..]),
        "e2e" => e2e::cmd_e2e(&root, &args[1..]),
        "dashboard-test" => dashboard::cmd_dashboard_test(&root, &args[1..]),
        "fixtures" => fixtures::cmd_fixtures(&root, &args[1..]),
        "gpu-checkpoint" => gpu_checkpoint::cmd_gpu_checkpoint(&root, &args[1..]),
        "-V" | "--version" | "version" => {
            println!("xtask {BINARY_VERSION_TAG}");
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => Err(format!(
            "unknown xtask command `{other}` (run `cargo xtask --help`)"
        )),
    };

    if let Err(err) = result {
        eprintln!("xtask error: {err}");
        std::process::exit(1);
    }
}

fn print_usage() {
    eprintln!(
        "Usage: cargo xtask <command> [args...]\n\n\
         Commands:\n\
         \x20 check                                  Run repo policy checks, rustfmt, check, and clippy\n\
         \x20 test <crate> [filter...]               Run <crate>'s tests including acceptance tests\n\
         \x20 linux-test <crate> [filter...] [--unconfined] [--rebuild]\n\
         \x20                                        Run <crate>'s tests on Linux (native or arm64 dev container)\n\
         \x20 conform [args...]                      Run conformance suite in release mode (rvisor-conformance)\n\
         \x20 bench <name> [args...]                 Run benchmark or scoreboard in release mode (e.g. `bench join`)\n\
         \x20 bench des [args...]                    Run the autoscaler DES backtester bench (`des_backtest`)\n\
         \x20 bench hooks [args...]                  Run the scheduler hook chain scaling bench (`hook_chain`)\n\
         \x20 bench net [args...]                    Run the network swath's guest TCP bench (`guest_tcp_3col`)\n\
         \x20 bench storage [suite...]               Run the storage swath's benches (rootfs/volume, snapshot, shared-volume V7)\n\
         \x20 local-stack [up|smoke] [--no-build] [--release] [args...]\n\
         \x20                                        Build fresh binaries and run `rvisor local <up|smoke>`\n\
         \x20 e2e [--no-build] [args...]             Run Python SDK + bench unit tests and `e2e/run_e2e.py`\n\
         \x20 dashboard-test [--python-only] [--js-only]\n\
         \x20                                        Run dashboard Python unit tests and Vitest suite\n\
         \x20 fixtures [--arch arm64|x86_64|all] [--ubuntu] [--vivid] [--vivid-agent <path|built>] [--vivid-initrd] [--vivid-desktop]\n\
         \x20                                        Build musl-static gate test fixtures; with --ubuntu, also\n\
         \x20                                        fetch and unpack the pinned Ubuntu 24.04 root filesystem;\n\
         \x20                                        with --vivid, build the x86-64 and/or arm64 Vivid guest kernel\n\
         \x20                                        and rootfs (`target/fixtures/{{x86_64,arm64}}-vivid/`)\n\
         \x20 gpu-checkpoint [--arch x86_64|arm64] [--out <path>] [--check-only <binary>] [--no-self-test]\n\
         \x20                                        Build `rvisor-gpu-checkpoint` against GLIBC 2.28 and audit ELF symbols\n\
         \x20 -V, --version, version                 Print the `vN` binary version tag"
    );
}

pub(crate) fn workspace_root() -> PathBuf {
    workspace_root_from(
        env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
}

/// `cargo run` names the checkout it runs in (`running`); `built` is the checkout this binary
/// was compiled in, which is another one when two checkouts share a target directory.
pub(crate) fn workspace_root_from(running: Option<PathBuf>, built: &Path) -> PathBuf {
    running
        .filter(|dir| dir.ends_with("crates/xtask"))
        .as_deref()
        .unwrap_or(built)
        .parent()
        .and_then(Path::parent)
        .expect("xtask lives under <workspace>/crates/xtask")
        .to_path_buf()
}
