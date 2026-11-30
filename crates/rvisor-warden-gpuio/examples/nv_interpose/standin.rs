//! Region backing for this process's memory, for driver calls that pin the caller's pages
//! from the broker (OS-descriptor memory).
//!
//! In rvisor, guest memory is backed by shared memory regions from the start, so a range
//! has an extent the broker can map. A native process's anonymous memory has none: the
//! first request for a range replaces it in place by a shared mapping of a memory file
//! holding the same bytes, imported into the broker as a region. That costs what rvisor
//! does not: a write by another thread between the copy and the remap is lost, and after
//! `fork` a private range is shared with the child instead of copied (a shared anonymous
//! range, which libcuda uses, stays shared with this process only). Off the hot path: once
//! per range.

use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use rvisor_kernel_core::{ExtentRun, RegionId};
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::passthrough::{BrokerFdId, BrokerTransport, PassthroughError};

use crate::state::Spin;

const PAGE: u64 = 4096;
/// Region ids of stand-ins, far from anything a warden would number.
const REGION_BASE: u64 = 0x5354_0000_0000_0000;

struct Backed {
    addr: u64,
    len: u64,
    region: RegionId,
    broker_fd: BrokerFdId,
    inode: u64,
}

static BACKED: Spin<Vec<Backed>> = Spin::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(REGION_BASE);

fn invalid(what: String) -> PassthroughError {
    PassthroughError::InvalidArgument(what)
}

pub fn forked_child() {
    BACKED.force_unlock();
    BACKED.lock().clear();
}

/// The extent backing `[addr, addr + len)`, making one on first use.
pub fn backing(
    broker: &GpuioBrokerTransport,
    addr: u64,
    len: u64,
    write: bool,
) -> Result<ExtentRun, PassthroughError> {
    let end = addr
        .checked_add(len)
        .filter(|_| len > 0 && addr.is_multiple_of(PAGE) && len.is_multiple_of(PAGE))
        .ok_or_else(|| invalid(format!("range {addr:#x}+{len:#x} is not whole pages")))?;
    let mut backed = BACKED.lock();
    // Prune any cached entry overlapping `[addr, end)` whose mapping in `/proc/self/maps`
    // no longer points at its memfd inode (for example after `munmap` + remap at the same
    // address), so we never hand out a stale memfd or falsely reject a new range.
    let mut maps_cache: Option<String> = None;
    let mut i = 0;
    while i < backed.len() {
        let b = &backed[i];
        if addr >= b.addr + b.len || b.addr >= end {
            i += 1;
            continue;
        }
        let maps = match &maps_cache {
            Some(m) => m.as_str(),
            None => {
                let m = std::fs::read_to_string("/proc/self/maps")
                    .map_err(|e| invalid(e.to_string()))?;
                maps_cache.insert(m).as_str()
            }
        };
        if addr >= b.addr && end <= b.addr + b.len {
            if maps_matches_inode(maps, addr, end, addr - b.addr, b.inode) {
                return Ok(ExtentRun {
                    region: b.region,
                    offset: addr - b.addr,
                    len,
                });
            }
            let stale = backed.swap_remove(i);
            let _ = broker.close_fd(stale.broker_fd);
            continue;
        }
        if maps_matches_inode(maps, b.addr, b.addr + b.len, 0, b.inode) {
            return Err(invalid(format!(
                "range {addr:#x}+{len:#x} overlaps the stand-in at {:#x}+{:#x}",
                b.addr, b.len
            )));
        }
        let stale = backed.swap_remove(i);
        let _ = broker.close_fd(stale.broker_fd);
    }
    let t0 = std::time::Instant::now();
    let prots = anonymous_prots(addr, end, write)?;
    let (file, inode) = memfd(addr, len)?;
    let broker_fd = broker.import_borrowed_fd(file.as_fd())?;
    let all = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: replaces whole pages of this process's own anonymous memory, which
    // `anonymous_prots` checked, by a shared mapping of a file holding the same bytes.
    let remapped = unsafe {
        libc::mmap(
            addr as *mut libc::c_void,
            len as usize,
            all,
            libc::MAP_SHARED | libc::MAP_FIXED,
            file.as_raw_fd(),
            0,
        )
    };
    if remapped == libc::MAP_FAILED {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let _ = broker.close_fd(broker_fd);
        return Err(PassthroughError::BrokerErrno { op: "mmap", errno });
    }
    for (start, stop, prot) in prots {
        if prot != all {
            // SAFETY: restores the original protection of pages remapped above.
            unsafe { libc::mprotect(start as *mut libc::c_void, (stop - start) as usize, prot) };
        }
    }
    let region = RegionId(NEXT.fetch_add(1, Relaxed));
    broker.register_region_fd(region, broker_fd);
    backed.push(Backed {
        addr,
        len,
        region,
        broker_fd,
        inode,
    });
    crate::stats::note_standin(t0.elapsed());
    crate::state::log(format_args!(
        "stand-in region {:#x} for {addr:#x}+{len:#x}",
        region.0
    ));
    Ok(ExtentRun {
        region,
        offset: 0,
        len,
    })
}

/// Protection of each mapping covering `[addr, end)`; all must be anonymous (private, or
/// shared memory of `/dev/zero`) and readable (writable when `write`), with no hole.
fn anonymous_prots(
    addr: u64,
    end: u64,
    write: bool,
) -> Result<Vec<(u64, u64, i32)>, PassthroughError> {
    let fault = PassthroughError::GuestMemoryFault {
        addr,
        len: (end - addr) as usize,
    };
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|e| invalid(e.to_string()))?;
    let mut at = addr;
    let mut out = Vec::new();
    for line in maps.lines() {
        let mut f = line.split_ascii_whitespace();
        let (Some(range), Some(perms)) = (f.next(), f.next()) else {
            continue;
        };
        let inode = f.nth(2).unwrap_or("0");
        let path = f.next().unwrap_or("");
        let Some((lo, hi)) = range.split_once('-') else {
            continue;
        };
        let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo, 16), u64::from_str_radix(hi, 16)) else {
            continue;
        };
        if hi <= at || lo >= end {
            continue;
        }
        if lo > at {
            return Err(fault);
        }
        let p = perms.as_bytes();
        let private =
            inode == "0" && (path.is_empty() || path.starts_with('[')) && p.get(3) == Some(&b'p');
        let shared = path == "/dev/zero" && p.get(3) == Some(&b's');
        if !(private || shared) || p[0] != b'r' || (write && p[1] != b'w') {
            return Err(invalid(format!(
                "range {addr:#x}+{:#x} is not anonymous memory ({perms} {path})",
                end - addr
            )));
        }
        let prot = libc::PROT_READ
            | if p[1] == b'w' { libc::PROT_WRITE } else { 0 }
            | if p[2] == b'x' { libc::PROT_EXEC } else { 0 };
        let stop = hi.min(end);
        out.push((at, stop, prot));
        at = stop;
        if at == end {
            return Ok(out);
        }
    }
    Err(fault)
}

/// True if `[addr, end)` in `/proc/self/maps` is still contiguously backed by shared
/// mappings of `expected_ino` starting at `expected_off`.
fn maps_matches_inode(
    maps: &str,
    addr: u64,
    end: u64,
    expected_off: u64,
    expected_ino: u64,
) -> bool {
    let mut at = addr;
    for line in maps.lines() {
        let mut f = line.split_ascii_whitespace();
        let (Some(range), Some(perms), Some(off_s), Some(_dev), Some(ino_s)) =
            (f.next(), f.next(), f.next(), f.next(), f.next())
        else {
            continue;
        };
        let Some((lo, hi)) = range.split_once('-') else {
            continue;
        };
        let (Ok(lo), Ok(hi), Ok(vma_off), Ok(ino)) = (
            u64::from_str_radix(lo, 16),
            u64::from_str_radix(hi, 16),
            u64::from_str_radix(off_s, 16),
            ino_s.parse::<u64>(),
        ) else {
            continue;
        };
        if hi <= at || lo >= end {
            continue;
        }
        if lo > at || ino != expected_ino || perms.as_bytes().get(3) != Some(&b's') {
            return false;
        }
        let want_off = expected_off + (at - addr);
        if vma_off + (at - lo) != want_off {
            return false;
        }
        at = hi.min(end);
        if at == end {
            return true;
        }
    }
    false
}

/// A memory file holding a copy of `[addr, addr + len)`, and its inode number.
fn memfd(addr: u64, len: u64) -> Result<(OwnedFd, u64), PassthroughError> {
    let errno = |op| PassthroughError::BrokerErrno {
        op,
        errno: std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
    };
    // SAFETY: the name is NUL-terminated.
    let fd = unsafe { libc::memfd_create(c"rvisor-nv-standin".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(errno("memfd_create"));
    }
    // SAFETY: `fd` was just created and is owned here.
    let file = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: plain system call on an owned descriptor.
    if unsafe { libc::ftruncate(fd, len as libc::off_t) } != 0 {
        return Err(errno("ftruncate"));
    }
    let mut done = 0u64;
    while done < len {
        // SAFETY: the kernel reads this process's own pages; a bad one is EFAULT.
        let n = unsafe {
            libc::pwrite(
                fd,
                (addr + done) as *const libc::c_void,
                (len - done) as usize,
                done as libc::off_t,
            )
        };
        if n <= 0 {
            return Err(errno("pwrite"));
        }
        done += n as u64;
    }
    // SAFETY: `st` is zeroed POD filled by `fstat` on our live owned descriptor.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(errno("fstat"));
    }
    Ok((file, st.st_ino))
}
