//! musl-static probe guest for `m2_rootfs_boot.rs`: touches the root, `/tmp`,
//! `/proc`, `/sys`, `/sys/fs/cgroup`, `/run/rvisor` and stdio with raw
//! `openat`/`read`/`write`/`close`, printing `key=value` lines on stdout.
//! Exit codes: 0 ok, 10+n for step n failing. Args: `noroot` skips the root-file
//! checks, `overlay` writes into the root, `stdin` echoes fd 0 until EOF, `hold`
//! sleeps 30 s after the `/tmp` write. Before any of that: `redirect` puts
//! `/dev/null` on fd 2 with `dup3`, `chdir` enters `/tmp`, `mapgone` maps a new
//! `/tmp` file and unlinks and closes it, and `idle` sleeps 30 s having touched
//! no other file.

#![no_main]

use std::ffi::{c_char, c_int, c_long};

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const READ: i64 = 0;
    pub const WRITE: i64 = 1;
    pub const CLOSE: i64 = 3;
    pub const OPENAT: i64 = 257;
    pub const NANOSLEEP: i64 = 35;
    pub const CHDIR: i64 = 80;
    pub const DUP3: i64 = 292;
    pub const MMAP: i64 = 9;
    pub const UNLINKAT: i64 = 263;
}
#[cfg(target_arch = "aarch64")]
mod nr {
    pub const READ: i64 = 63;
    pub const WRITE: i64 = 64;
    pub const CLOSE: i64 = 57;
    pub const OPENAT: i64 = 56;
    pub const NANOSLEEP: i64 = 101;
    pub const CHDIR: i64 = 49;
    pub const DUP3: i64 = 24;
    pub const MMAP: i64 = 222;
    pub const UNLINKAT: i64 = 35;
}

const AT_FDCWD: i64 = -100;
const O_RDONLY: i64 = 0;
const O_WRONLY: i64 = 1;
const O_RDWR: i64 = 2;
const O_CREAT: i64 = 0o100;
const O_TRUNC: i64 = 0o1000;

unsafe extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
}

fn sys(n: i64, a: i64, b: i64, c: i64, d: i64) -> i64 {
    unsafe { syscall(n as c_long, a, b, c, d) as i64 }
}

fn write_all(fd: i64, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = sys(nr::WRITE, fd, data.as_ptr() as i64, data.len() as i64, 0);
        if n <= 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

fn open(path: &str, flags: i64) -> i64 {
    let mut c = path.as_bytes().to_vec();
    c.push(0);
    sys(nr::OPENAT, AT_FDCWD, c.as_ptr() as i64, flags, 0o644)
}

fn read_fd(fd: i64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = sys(nr::READ, fd, buf.as_mut_ptr() as i64, buf.len() as i64, 0);
        if n < 0 {
            return None;
        }
        if n == 0 {
            return Some(out);
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
}

fn read_path(path: &str) -> Option<Vec<u8>> {
    let fd = open(path, O_RDONLY);
    if fd < 0 {
        return None;
    }
    let data = read_fd(fd);
    sys(nr::CLOSE, fd, 0, 0, 0);
    data
}

fn report(key: &str, value: &[u8]) -> bool {
    let line = value.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let mut out = key.as_bytes().to_vec();
    out.push(b'=');
    out.extend_from_slice(line);
    out.push(b'\n');
    write_all(1, &out)
}

fn hold() -> bool {
    let ts = [30i64, 0];
    let held = write_all(1, b"held\n");
    sys(nr::NANOSLEEP, ts.as_ptr() as i64, 0, 0, 0);
    held
}

fn run(args: &[&[u8]]) -> c_int {
    if args.contains(&b"redirect".as_slice()) {
        let fd = open("/dev/null", O_WRONLY);
        if fd < 0 || sys(nr::DUP3, fd, 2, 0, 0) != 2 || sys(nr::CLOSE, fd, 0, 0, 0) != 0 {
            return 70;
        }
    }
    if args.contains(&b"chdir".as_slice()) && sys(nr::CHDIR, c"/tmp".as_ptr() as i64, 0, 0, 0) != 0
    {
        return 71;
    }
    if args.contains(&b"mapgone".as_slice()) {
        let fd = open("/tmp/mapped", O_RDWR | O_CREAT);
        let va = unsafe { syscall(nr::MMAP as c_long, 0, 4096, 1, 1, fd, 0) as i64 };
        let path = c"/tmp/mapped".as_ptr() as i64;
        if fd < 0 || va < 0 || sys(nr::UNLINKAT, AT_FDCWD, path, 0, 0) != 0 {
            return 73;
        }
        if sys(nr::CLOSE, fd, 0, 0, 0) != 0 {
            return 74;
        }
    }
    if args.contains(&b"idle".as_slice()) {
        return if hold() { 0 } else { 72 };
    }

    let checks: [(&str, &str); 6] = [
        ("root", "/etc/hello.txt"),
        ("link", "/hello-link"),
        ("stat", "/proc/self/stat"),
        ("cpus", "/sys/devices/system/cpu/online"),
        ("memmax", "/sys/fs/cgroup/memory.max"),
        ("job", "/run/rvisor/meta/job_id"),
    ];
    let skip_root = args.contains(&b"noroot".as_slice());
    for (i, (key, path)) in checks.iter().enumerate() {
        if skip_root && i < 2 {
            continue;
        }
        match read_path(path) {
            Some(v) if report(key, &v) => {}
            _ => return 10 + i as c_int,
        }
    }

    let fd = open("/tmp/probe.txt", O_WRONLY | O_CREAT | O_TRUNC);
    if fd < 0 || !write_all(fd, b"tmp-ok\n") || sys(nr::CLOSE, fd, 0, 0, 0) != 0 {
        return 20;
    }
    match read_path("/tmp/probe.txt") {
        Some(v) if report("tmp", &v) => {}
        _ => return 21,
    }

    if args.contains(&b"hold".as_slice()) && !hold() {
        return 60;
    }

    if args.contains(&b"overlay".as_slice()) {
        let fd = open("/etc/created.txt", O_WRONLY | O_CREAT | O_TRUNC);
        if fd < 0 || !write_all(fd, b"overlay-ok\n") || sys(nr::CLOSE, fd, 0, 0, 0) != 0 {
            return 30;
        }
        match read_path("/etc/created.txt") {
            Some(v) if report("overlay", &v) => {}
            _ => return 31,
        }
    }

    if args.contains(&b"net".as_slice()) {
        match read_path("/proc/net/dev") {
            Some(v) if v.windows(3).any(|w| w == b"lo:") && report("net", b"lo") => {}
            _ => return 70,
        }
    }

    if args.contains(&b"stdin".as_slice()) {
        match read_fd(0) {
            Some(v) if report("stdin", &v) => {}
            _ => return 40,
        }
    }

    if !write_all(2, b"stderr-ok\n") {
        return 50;
    }
    if !write_all(1, b"done\n") {
        return 51;
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let args: Vec<&[u8]> = (0..argc as usize)
        .map(|i| unsafe { std::ffi::CStr::from_ptr(*argv.add(i)).to_bytes() })
        .collect();
    run(&args)
}
