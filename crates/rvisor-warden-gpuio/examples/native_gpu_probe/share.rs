//! Cross-process `mmap` of a descriptor passed over `SCM_RIGHTS`.
//!
//! The second process is this executable re-run with `--map-child`, its stdin being
//! one end of a `SOCK_SEQPACKET` pair. It maps the received descriptor, reads what
//! the issuer wrote, writes its own pattern, replies with one line, and exits on "bye".

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::issuer::{ChildGuard, Direct, Issuer};
use crate::nv;
use crate::sys::{self, Mapping};

pub const PATTERN_A: [u8; 16] = *b"rvisor-probe-A!!";
pub const PATTERN_B: [u8; 16] = *b"rvisor-probe-B!!";
const B_AT: usize = 16;

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub struct MapReq {
    pub len: usize,
    pub addr: u64,
    pub expect_a: bool,
    /// Check, before writing, that an earlier mapper's bytes are already there.
    pub expect_b: bool,
    pub uvm: bool,
}

pub struct MapChild {
    guard: ChildGuard,
    sock: OwnedFd,
}

impl MapChild {
    pub fn spawn() -> io::Result<Self> {
        let (ours, theirs) = sys::seqpacket_pair()?;
        sys::set_recv_timeout(ours.as_raw_fd(), 60)?;
        let child = Command::new(std::env::current_exe()?)
            .arg("--map-child")
            .stdin(Stdio::from(theirs))
            .spawn()?;
        Ok(Self {
            guard: ChildGuard(Some(child)),
            sock: ours,
        })
    }

    /// Sends `fd` with `req` and returns the second process's one-line report.
    pub fn request(&self, fd: &OwnedFd, req: &MapReq) -> io::Result<String> {
        let msg = format!(
            "len={} addr={:#x} expect_a={} expect_b={} uvm={}",
            req.len, req.addr, req.expect_a as u8, req.expect_b as u8, req.uvm as u8
        );
        sys::send_msg(self.sock.as_raw_fd(), msg.as_bytes(), Some(fd.as_raw_fd()))?;
        match sys::recv_msg(self.sock.as_raw_fd())? {
            Some((reply, _)) => Ok(reply),
            None => Err(io::Error::other("second process exited without replying")),
        }
    }

    /// Lets the second process unmap and exit, then reaps it.
    pub fn finish(mut self) -> String {
        let _ = sys::send_msg(self.sock.as_raw_fd(), b"bye", None);
        let Some(mut child) = self.guard.0.take() else {
            return "not running".into();
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.to_string(),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return "killed after 10s".into();
                }
            }
        }
    }
}

/// `--map-child`: serve one request from stdin, then wait for "bye".
pub fn map_child_main() -> i32 {
    const SOCK: i32 = 0;
    let (reply, _map) = match sys::recv_msg(SOCK) {
        Ok(Some((msg, Some(fd)))) => serve(&msg, &fd),
        Ok(Some((_, None))) => ("error: request carried no descriptor".into(), None),
        Ok(None) => return 1,
        Err(e) => (format!("error: recvmsg: {e}"), None),
    };
    if sys::send_msg(SOCK, reply.as_bytes(), None).is_err() {
        return 1;
    }
    let _ = sys::recv_msg(SOCK);
    0
}

/// Returns the reply and the mapping, which must outlive the reply.
fn serve(msg: &str, fd: &OwnedFd) -> (String, Option<Mapping>) {
    let kv: HashMap<&str, &str> = msg
        .split_whitespace()
        .filter_map(|t| t.split_once('='))
        .collect();
    let num = |k: &str| {
        let v = kv.get(k).copied().unwrap_or("0");
        match v.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).unwrap_or(0),
            None => v.parse().unwrap_or(0),
        }
    };
    let (len, addr) = (num("len") as usize, num("addr"));
    let map = match Mapping::shared(fd.as_raw_fd(), len, addr, addr) {
        Ok(m) => m,
        Err(e) => {
            let errno = e.raw_os_error().unwrap_or(0);
            return (format!("mmap=err errno={errno} ({e})"), None);
        }
    };
    let mut out = format!("mmap=ok addr={:#x}", map.addr());
    let mut first = [0u8; 16];
    map.read(0, &mut first);
    out += &format!(" read@0={}", hex(&first));
    if num("expect_a") == 1 {
        out += &format!(" sees_issuer_write={}", yes(first == PATTERN_A));
    }
    let mut back = [0u8; 16];
    if num("expect_b") == 1 {
        map.read(B_AT, &mut back);
        out += &format!(" sees_first_mapper_write={}", yes(back == PATTERN_B));
    }
    map.write(B_AT, &PATTERN_B);
    map.read(B_AT, &mut back);
    out += &format!(" own_write_readback={}", yes(back == PATTERN_B));
    if num("uvm") == 1 {
        let direct = Direct::default();
        out += &format!(
            " uvm_validate_from_mapper={}",
            nv::uvm_validate(&direct, fd.as_raw_fd(), addr, len as u64)
        );
        out += &format!(
            " uvm_mm_initialize_from_mapper={}",
            nv::uvm_mm_initialize_fresh(fd.as_raw_fd())
        );
    }
    (out, Some(map))
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

/// What `share_mapping` observed.
pub struct Shared {
    pub second: String,
    pub third: Option<String>,
    pub issuer_mapped: bool,
    pub issuer_sees_second: Option<bool>,
}

impl Shared {
    /// `Err` unless every mapping succeeded and bytes crossed between processes.
    pub fn verdict(&self) -> Result<(), String> {
        if !self.second.contains("mmap=ok") {
            return Err(format!("second-process mmap failed: {}", self.second));
        }
        if !self.issuer_mapped {
            return Err("issuer mmap failed".into());
        }
        match (self.issuer_sees_second, &self.third) {
            (Some(true), _) if self.second.contains("sees_issuer_write=yes") => Ok(()),
            (Some(_), _) => Err("bytes did not cross between issuer and second process".into()),
            (None, Some(t)) if t.contains("sees_first_mapper_write=yes") => Ok(()),
            (None, _) => Err("bytes did not cross between the two mapper processes".into()),
        }
    }
}

/// Maps `fd` (held by `io`) in the issuer and in a second process, and checks that bytes
/// written on one side are visible on the other. When the issuer's own mapping cannot be
/// read from here (the broker), a third process maps the fd and reads the second's bytes.
pub fn share_mapping(
    io: &mut dyn Issuer,
    fd: i32,
    len: usize,
    issuer_first: bool,
) -> Result<Shared, String> {
    let mut issuer_mapped = false;
    let mut issuer_map = None;
    if issuer_first {
        (issuer_mapped, issuer_map) = map_in_issuer(io, fd, len);
        if let Some(m) = &issuer_map {
            m.write(0, &PATTERN_A);
        }
    }
    let exported = export(io, fd)?;
    let child = MapChild::spawn().map_err(|e| format!("spawn second process: {e}"))?;
    let req = MapReq {
        len,
        addr: 0,
        expect_a: issuer_map.is_some(),
        expect_b: false,
        uvm: false,
    };
    let second = child
        .request(&exported, &req)
        .unwrap_or_else(|e| format!("error: {e}"));
    println!("    second process (got fd via SCM_RIGHTS): {second}");
    if !issuer_first {
        (issuer_mapped, issuer_map) = map_in_issuer(io, fd, len);
    }
    let mut issuer_sees_second = None;
    let mut third = None;
    if let Some(m) = &issuer_map {
        let mut b = [0u8; 16];
        m.read(B_AT, &mut b);
        issuer_sees_second = Some(b == PATTERN_B);
        println!(
            "    issuer sees second-process write: {} (read@{B_AT}={})",
            yes(b == PATTERN_B),
            hex(&b)
        );
    } else if second.contains("mmap=ok") {
        let exported = export(io, fd)?;
        let other = MapChild::spawn().map_err(|e| format!("spawn third process: {e}"))?;
        let req = MapReq {
            expect_b: true,
            ..req
        };
        let reply = other
            .request(&exported, &req)
            .unwrap_or_else(|e| format!("error: {e}"));
        println!("    third process (same fd, second still mapped): {reply}");
        println!("    third process exit: {}", other.finish());
        third = Some(reply);
    }
    println!("    second process exit: {}", child.finish());
    Ok(Shared {
        second,
        third,
        issuer_mapped,
        issuer_sees_second,
    })
}

fn export(io: &dyn Issuer, fd: i32) -> Result<OwnedFd, String> {
    io.export(fd)
        .map_err(|e| format!("export descriptor for SCM_RIGHTS: {e}"))
}

fn map_in_issuer(io: &mut dyn Issuer, fd: i32, len: usize) -> (bool, Option<Mapping>) {
    match io.map_in_issuer(fd, len) {
        Ok(m) => {
            println!("    {} issuer mmap: ok", io.name());
            (true, m)
        }
        Err(e) => {
            println!(
                "    {} issuer mmap: err errno={} ({e})",
                io.name(),
                e.raw_os_error().unwrap_or(0)
            );
            (false, None)
        }
    }
}
