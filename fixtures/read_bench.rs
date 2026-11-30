//! Read-path benchmark fixture: `read-bench <file> <tmpdir> <rand_ops>` times, inside the
//! guest, two sequential 64 KiB-chunk passes over `<file>`, then `rand_ops` random 4 KiB
//! `pread`s over it, the same page `pread` `rand_ops` times, and the same patterns over a
//! copy of `<file>` written into `<tmpdir>`; plus 4 KiB reads of `/dev/zero` and `getppid`.
//! Prints `key=value` lines (times in microseconds) and a checksum of each pass.
//!
//! Exit codes: `0` ok, `2` usage, `3` open failed, `4` read failed, `5` write failed.

#![no_main]

use std::ffi::{CStr, c_char, c_int, c_long, c_void};

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: c_long,
}

unsafe extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn pread(fd: c_int, buf: *mut c_void, count: usize, off: i64) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn unlink(path: *const c_char) -> c_int;
    fn getppid() -> c_int;
    fn clock_gettime(clock: c_int, ts: *mut Timespec) -> c_int;
}

const O_WRONLY: c_int = 1;
const O_CREAT: c_int = 0o100;
const O_TRUNC: c_int = 0o1000;
const CHUNK: usize = 64 * 1024;
const PAGE: usize = 4096;

fn now_us() -> f64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    unsafe { clock_gettime(1, &mut ts) };
    ts.sec as f64 * 1e6 + ts.nsec as f64 / 1e3
}

/// Word-wise rotate-xor: cheap next to the read itself, and position-sensitive.
fn mix(acc: u64, bytes: &[u8]) -> u64 {
    let words = bytes.chunks_exact(8);
    let tail = words.remainder().iter().fold(0, |h, &b| h << 8 | u64::from(b));
    words.fold(acc, |h, w| {
        h.rotate_left(5) ^ u64::from_le_bytes(w.try_into().unwrap())
    }) ^ tail
}

struct Bench {
    out: String,
    buf: Vec<u8>,
    rand_ops: usize,
}

impl Bench {
    fn emit(&mut self, key: &str, val: impl std::fmt::Display) {
        self.out.push_str(&format!("{key}={val}\n"));
    }

    fn open(path: &CStr) -> Result<c_int, c_int> {
        let fd = unsafe { open(path.as_ptr(), 0) };
        if fd < 0 { Err(3) } else { Ok(fd) }
    }

    /// One sequential pass: returns (bytes, checksum, elapsed us).
    fn seq(&mut self, path: &CStr) -> Result<(usize, u64, f64), c_int> {
        let t = now_us();
        let fd = Self::open(path)?;
        let (mut total, mut sum) = (0usize, 0xcbf2_9ce4_8422_2325u64);
        loop {
            let n = unsafe { read(fd, self.buf.as_mut_ptr().cast(), CHUNK) };
            if n < 0 {
                return Err(4);
            }
            if n == 0 {
                break;
            }
            sum = mix(sum, &self.buf[..n as usize]);
            total += n as usize;
        }
        unsafe { close(fd) };
        Ok((total, sum, now_us() - t))
    }

    /// `rand_ops` 4 KiB preads at pseudo-random page offsets (or page 0 when `one_page`).
    fn preads(&mut self, path: &CStr, pages: usize, one_page: bool) -> Result<(u64, f64), c_int> {
        let fd = Self::open(path)?;
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut sum = 0xcbf2_9ce4_8422_2325u64;
        let t = now_us();
        for _ in 0..self.rand_ops {
            rng = rng
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let page = if one_page { 0 } else { (rng >> 33) as usize % pages };
            let n = unsafe { pread(fd, self.buf.as_mut_ptr().cast(), PAGE, (page * PAGE) as i64) };
            if n != PAGE as isize {
                return Err(4);
            }
            sum = mix(sum, &self.buf[..8]);
        }
        let dt = now_us() - t;
        unsafe { close(fd) };
        Ok((sum, dt / self.rand_ops as f64))
    }

    fn file(&mut self, tag: &str, path: &CStr) -> Result<usize, c_int> {
        let mut bytes = 0;
        for pass in ["seq1", "seq2"] {
            let (n, sum, us) = self.seq(path)?;
            self.emit(&format!("{tag}_{pass}_us"), format!("{us:.1}"));
            self.emit(&format!("{tag}_{pass}_sum"), format!("{sum:016x}"));
            bytes = n;
        }
        self.emit(&format!("{tag}_bytes"), bytes);
        let pages = bytes / PAGE;
        let (sum, us) = self.preads(path, pages, false)?;
        self.emit(&format!("{tag}_rand4k_us"), format!("{us:.3}"));
        self.emit(&format!("{tag}_rand4k_sum"), format!("{sum:016x}"));
        let (_, us) = self.preads(path, pages, true)?;
        self.emit(&format!("{tag}_page0_us"), format!("{us:.3}"));
        Ok(bytes)
    }

    fn copy(&mut self, src: &CStr, dst: &CStr) -> Result<(), c_int> {
        let in_fd = Self::open(src)?;
        let out_fd = unsafe { open(dst.as_ptr(), O_WRONLY | O_CREAT | O_TRUNC, 0o644) };
        if out_fd < 0 {
            return Err(3);
        }
        loop {
            let n = unsafe { read(in_fd, self.buf.as_mut_ptr().cast(), CHUNK) };
            if n < 0 {
                return Err(4);
            }
            if n == 0 {
                break;
            }
            if unsafe { write(out_fd, self.buf.as_ptr().cast(), n as usize) } != n {
                return Err(5);
            }
        }
        unsafe { close(in_fd) };
        unsafe { close(out_fd) };
        Ok(())
    }

    fn run(&mut self, file: &CStr, tmpdir: &CStr) -> Result<(), c_int> {
        self.file("image", file)?;
        let mut copy = tmpdir.to_bytes().to_vec();
        copy.extend_from_slice(b"/read-bench-copy\0");
        let copy = CStr::from_bytes_with_nul(&copy).map_err(|_| 2)?;
        self.copy(file, copy)?;
        self.file("tmp", copy)?;
        unsafe { unlink(copy.as_ptr()) };

        let fd = Self::open(c"/dev/zero")?;
        let t = now_us();
        for _ in 0..self.rand_ops {
            if unsafe { read(fd, self.buf.as_mut_ptr().cast(), PAGE) } != PAGE as isize {
                return Err(4);
            }
        }
        let us = (now_us() - t) / self.rand_ops as f64;
        unsafe { close(fd) };
        self.emit("devzero_read4k_us", format!("{us:.3}"));

        let t = now_us();
        for _ in 0..self.rand_ops {
            unsafe { getppid() };
        }
        let us = (now_us() - t) / self.rand_ops as f64;
        self.emit("getppid_us", format!("{us:.3}"));
        Ok(())
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    if argc != 4 {
        return 2;
    }
    let arg = |i: usize| unsafe { CStr::from_ptr(*argv.add(i)) };
    let Some(rand_ops) = arg(3).to_str().ok().and_then(|s| s.parse().ok()) else {
        return 2;
    };
    let mut bench = Bench {
        out: String::new(),
        buf: vec![0u8; CHUNK],
        rand_ops,
    };
    if let Err(code) = bench.run(arg(1), arg(2)) {
        return code;
    }
    let out = bench.out.as_bytes();
    if unsafe { write(1, out.as_ptr().cast(), out.len()) } != out.len() as isize {
        return 5;
    }
    0
}
