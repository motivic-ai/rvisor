//! musl-static guest for `rootfs_extentfs_seam.rs`: init shares its descriptor table
//! with a child (`CLONE_FILES`, not a thread) and runs `execve`, which copies the table.
//! The second image prints `closed <fd>` for a close-on-exec descriptor from before the
//! exec and `opened <fd>` for one opened after it, then spins.

use std::ffi::{c_int, c_long};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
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
const O_NONBLOCK: c_int = 0o4000;
const CLONE_FILES: c_long = 0x400;
const SIGCHLD: c_long = 17;
const SIGKILL: c_int = 9;

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_else(|| "snapshot".into());
    let Some(child) = args.next() else {
        let _lower = File::open("/etc/doomed").unwrap();
        let closed = File::open("/etc/doomed").unwrap();
        println!("closed {}", closed.as_raw_fd());
        let _extra = (mode == "proc").then(|| File::open("/etc/doomed").unwrap());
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
            let _pipe = (mode == "pipe").then(|| {
                let pair = io::pipe().unwrap();
                fs::write("/tmp/reader.tmp", pair.0.as_raw_fd().to_string()).unwrap();
                fs::rename("/tmp/reader.tmp", "/tmp/reader").unwrap();
                pair
            });
            loop {
                unsafe { pause() };
            }
        }
        let mut exec = Command::new("/bin/probe");
        exec.args([&mode, &pid.to_string()]);
        if mode == "pipe" {
            let fd = loop {
                match fs::read_to_string("/tmp/reader") {
                    Ok(fd) => break fd,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => std::thread::yield_now(),
                    Err(e) => panic!("{e}"),
                }
            };
            let reader = OpenOptions::new()
                .read(true)
                .custom_flags(O_NONBLOCK)
                .open(format!("/proc/1/fd/{fd}"))
                .unwrap();
            exec.stdin(reader);
        }
        panic!("exec: {}", exec.exec());
    };
    let child = child.parse::<c_int>().unwrap();
    assert_eq!(unsafe { kill(child, SIGKILL) }, 0);
    let mut status = 0;
    assert_eq!(unsafe { waitpid(child, &mut status, 0) }, child);
    assert_eq!(status, SIGKILL);

    if mode == "pipe" {
        println!("pipe read {:?}", io::stdin().read(&mut [0]));
        return;
    }
    let file = File::open("/etc/meta").unwrap();
    if mode == "proc" {
        let mut fds: Vec<i32> = fs::read_dir("/proc/1/fd")
            .unwrap()
            .map(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        fds.sort_unstable();
        println!(
            "fds {fds:?} target {:?}",
            fs::read_link(format!("/proc/1/fd/{}", file.as_raw_fd())).unwrap()
        );
        return;
    }
    println!("opened {}", file.as_raw_fd());
    loop {
        std::hint::spin_loop();
    }
}
