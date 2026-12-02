//! musl-static guest for `rootfs_extentfs_seam.rs`: init shares its descriptor table
//! with a child (`CLONE_FILES`, not a thread) and runs `execve`, which copies the table.
//! The second image prints `closed <fd>` for a close-on-exec descriptor from before the
//! exec and `opened <fd>` for one opened after it, or `FAIL ...`, then spins.

use std::ffi::{c_int, c_long};
use std::fs::{File, read_link};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

unsafe extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn pause() -> c_int;
}

#[cfg(target_arch = "x86_64")]
const SYS_CLONE: c_long = 56;
#[cfg(target_arch = "aarch64")]
const SYS_CLONE: c_long = 220;
const CLONE_FILES: c_long = 0x400;
const SIGCHLD: c_long = 17;
const SIGKILL: c_int = 9;

fn main() {
    let Some(child) = std::env::args().nth(1) else {
        // File::open uses O_CLOEXEC. Leave a lower slot for the open after exec.
        let _lower = File::open("/etc/doomed").unwrap();
        let closed = File::open("/etc/doomed").unwrap();
        println!("closed {}", closed.as_raw_fd());
        let pid = unsafe {
            syscall(
                SYS_CLONE,
                CLONE_FILES | SIGCHLD,
                0usize,
                0usize,
                0usize,
                0usize,
            )
        };
        assert!(pid >= 0);
        if pid == 0 {
            loop {
                unsafe { pause() };
            }
        }
        panic!(
            "exec: {}",
            Command::new("/bin/probe").arg(pid.to_string()).exec()
        );
    };
    let child = child.parse::<c_int>().unwrap();
    assert_eq!(unsafe { kill(child, SIGKILL) }, 0);
    let mut status = 0;
    assert_eq!(unsafe { waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, SIGKILL);

    let file = File::open("/etc/meta").unwrap();
    let fd = file.as_raw_fd();
    let target = read_link(format!("/proc/self/fd/{fd}"));
    if target.as_deref().ok() != Some(Path::new("/etc/meta")) {
        println!("FAIL readlink fd {fd}: {target:?}");
        std::process::exit(1);
    }
    println!("opened {fd}");
    loop {
        std::hint::spin_loop();
    }
}
