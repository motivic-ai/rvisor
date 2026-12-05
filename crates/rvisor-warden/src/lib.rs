#![forbid(unsafe_code)]

//! Per-sandbox `rvisor-warden` runtime, CLI, cold-boot spec/image resolver,
//! control-socket lifecycle manager, and direct `--run` execution mode (Package R8).

pub mod bucket;
pub mod cgroup;
pub mod cli;
pub mod control;
mod control_wave3;
pub mod cpu_snapshot;
pub mod direct;
pub mod direct_fs;
pub mod error;
pub mod exec;
pub mod fs_diff;
pub mod fs_mount;
pub mod gpu_handover;
pub mod gpu_migration;
pub mod gpu_snapshot;
pub mod guestfs_bridge;
pub mod handover_transport;
pub mod image;
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub mod live_stub_handover;
pub mod net_handover;
pub mod pager_session;
pub mod pass_driver;
pub mod rollback;
pub mod rootfs;
pub mod runtime;
mod services;
pub use services::{NicSource, PreservedNic};
pub mod snapshot;
mod tasks;
pub mod tty;
mod vdso;
mod volume;

use crate::cli::{WardenCommand, parse_args, usage_text, version_text, wire_version_text};

/// Exit code for warden-side failures in direct modes (`--run`, `--rootfs`, `--image`).
pub const DIRECT_WARDEN_FAILURE_EXIT_CODE: i32 = 125;

/// Entry point invoked by `src/main.rs`. Returns the process exit status code.
pub fn main_entry() -> i32 {
    raise_nofile_soft_limit_to_hard();
    let code = run();
    tty::restore_host_terminal();
    code
}

/// Guest memory is backed by one host descriptor per extent slab, so the soft
/// `RLIMIT_NOFILE` a shell hands down (1024) would cap a sandbox near 2 GiB.
#[cfg(target_os = "linux")]
fn raise_nofile_soft_limit_to_hard() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let current = getrlimit(Resource::Nofile);
    if current.current == current.maximum {
        return;
    }
    let desired = Rlimit {
        current: current.maximum,
        maximum: current.maximum,
    };
    if let Err(err) = setrlimit(Resource::Nofile, desired) {
        eprintln!(
            "rvisor-warden: warning: failed to raise RLIMIT_NOFILE soft limit from {:?} to {:?}: {err}",
            current.current, current.maximum
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn raise_nofile_soft_limit_to_hard() {}

fn run() -> i32 {
    let cmd = match parse_args(std::env::args_os().skip(1)) {
        Ok(cmd) => cmd,
        Err(msg) => {
            eprintln!("rvisor-warden: {msg}\n\n{}", usage_text());
            return 2;
        }
    };

    match cmd {
        WardenCommand::Help => {
            print!("{}", usage_text());
            0
        }
        WardenCommand::Version => {
            println!("{}", version_text());
            0
        }
        WardenCommand::WireVersion => {
            println!("{}", wire_version_text());
            0
        }
        WardenCommand::ControlSocket(args) => match control::run_control_socket(&args) {
            Ok(_) => 0,
            Err(err) => {
                eprintln!("rvisor-warden: {err}");
                1
            }
        },
        WardenCommand::DirectRun(args) => match direct::run_direct(&args) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("rvisor-warden: {err}");
                DIRECT_WARDEN_FAILURE_EXIT_CODE
            }
        },
        WardenCommand::DirectImage(args) => match direct::run_direct_image(&args) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("rvisor-warden: {err}");
                DIRECT_WARDEN_FAILURE_EXIT_CODE
            }
        },
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::raise_nofile_soft_limit_to_hard;
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    #[test]
    fn raise_nofile_soft_limit_restores_lowered_soft_to_hard() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::raise_nofile_soft_limit_child",
                "--nocapture",
            ])
            .env("RVISOR_TEST_NOFILE_CHILD", "1")
            .output()
            .expect("spawn child test");
        assert!(
            output.status.success(),
            "child failed ({}):\nstdout: {}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "child test did not run"
        );
    }

    #[test]
    fn raise_nofile_soft_limit_child() {
        if std::env::var_os("RVISOR_TEST_NOFILE_CHILD").is_none() {
            return;
        }
        let initial = getrlimit(Resource::Nofile);
        let lowered = match initial.maximum {
            Some(hard) if hard <= 64 => {
                raise_nofile_soft_limit_to_hard();
                assert_eq!(getrlimit(Resource::Nofile).current, initial.maximum);
                return;
            }
            Some(hard) => (hard - 1).max(64),
            None => 4096,
        };
        setrlimit(
            Resource::Nofile,
            Rlimit {
                current: Some(lowered),
                maximum: initial.maximum,
            },
        )
        .expect("lower soft RLIMIT_NOFILE in child");
        assert_eq!(getrlimit(Resource::Nofile).current, Some(lowered));

        raise_nofile_soft_limit_to_hard();
        assert_eq!(
            getrlimit(Resource::Nofile),
            initial_with_soft_at_hard(initial)
        );
    }

    fn initial_with_soft_at_hard(initial: Rlimit) -> Rlimit {
        Rlimit {
            current: initial.maximum,
            maximum: initial.maximum,
        }
    }
}
