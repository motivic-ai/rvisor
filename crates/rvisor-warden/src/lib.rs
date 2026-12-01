#![forbid(unsafe_code)]

//! Per-sandbox `rvisor-warden` runtime, CLI, cold-boot spec/image resolver,
//! control-socket lifecycle manager, and direct `--run` execution mode (Package R8).

pub mod cgroup;
pub mod cli;
pub mod control;
pub mod cpu_snapshot;
pub mod direct;
pub mod error;
mod exec;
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
pub mod rootfs;
pub mod runtime;
mod services;
pub use services::NicSource;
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
    let code = run();
    tty::restore_host_terminal();
    code
}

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
