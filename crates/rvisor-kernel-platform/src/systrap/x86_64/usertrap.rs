//! x86-64 syscall-site patching (`usertrap`): per-space patched page pool,
//! platform-wide writable-alias index, `#UD` fixup, and handover unpatching.

use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::Mutex;

use rvisor_kernel_arch::x86_64::{USERTRAP_TABLE, UserRegs, X86_64_LAYOUT, is_canonical_user_addr};
use rvisor_kernel_core::{
    ExtentRun, GuestRange, MapSource, PlatformError, Prot, RegionId, SpaceId,
};

use super::super::common::{
    CMD_MUNMAP, MAP_SHARED_FIXED, PROT_R, PROT_RX, SharedMapping, create_memfd,
    errno_to_platform_error, open_readonly_memfd,
};
use super::abi::{
    CMD_CLOSE, CMD_MMAP_FD, CMD_MMAP_INSTALL, UT_FD, UT_MAX_NR, UT_MEM_POOL_OFF, UT_MEM_SIZE,
    UT_MEM_TRAMP_OFF, UT_POOL_PAGES, UT_RET_MASK, UT_SLOT_BYTES, UT_SLOTS, UT_TRAMP_OFFSET,
    UT_TRAMP_SIZE,
};
use super::handover::{LiveStubUtMapV1, MAX_LIVE_STUB_UT_MAPS, prot_to_u8};
use super::stub::{StubMmapArgs, StubProcess};
use super::stub_asm::{
    __rvisor_stub_code_start, __rvisor_stub_ut_entry, __rvisor_stub_ut_fallback,
};
use crate::host::{BackingRegistry, OwnedFd, RegionKind};
use crate::ptrace::{prot_to_linux, resolve_map_source};
use crate::sys;

/// One guest mapping as last given to `map` / `protect`.
#[derive(Copy, Clone, Debug)]
pub(super) struct MapEntry {
    pub(super) end: u64,
    /// Backing region and the region offset of the entry's first byte.
    pub(super) src: Option<(RegionId, u64)>,
    pub(super) prot: Prot,
}

/// A guest text page the stub executes from the usertrap pool instead of its backing.
pub(super) struct PatchedPage {
    pub(super) pool: u32,
    /// Backing region and region offset of the page the copy was made from.
    pub(super) key: (RegionId, u64),
}

/// The per-space usertrap memfd (jump table, trampolines, patched-page pool): warden RW
/// mapping here, read-only (table) and read+exec (trampolines, pool pages) in the stub.
struct UtMem {
    _fd: OwnedFd,
    map: SharedMapping,
}

/// Platform-wide index of patched pages by backing page, so a writable mapping of a
/// backing page in any space drops every stub-private copy of it.
type UtIndexMap = std::collections::BTreeMap<(RegionId, u64), Vec<(SpaceId, u64)>>;

#[derive(Default)]
pub(super) struct UtIndex {
    pages: Mutex<UtIndexMap>,
    len: AtomicUsize,
}

impl UtIndex {
    fn lock(&self) -> std::sync::MutexGuard<'_, UtIndexMap> {
        self.pages
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn add(&self, key: (RegionId, u64), at: (SpaceId, u64)) {
        self.lock().entry(key).or_default().push(at);
        self.len.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn remove(&self, key: (RegionId, u64), at: (SpaceId, u64)) {
        let mut pages = self.lock();
        if let Some(v) = pages.get_mut(&key)
            && let Some(i) = v.iter().position(|&x| x == at)
        {
            v.swap_remove(i);
            if v.is_empty() {
                pages.remove(&key);
            }
            self.len.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Patched pages whose backing page lies in `region` at `[lo, hi)`.
    pub(super) fn hits(&self, region: RegionId, lo: u64, hi: u64) -> Vec<(SpaceId, u64)> {
        if self.len.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        let lo = lo & !0xfff;
        self.lock()
            .range((region, lo)..(region, hi))
            .flat_map(|(_, v)| v.iter().copied())
            .collect()
    }
}

/// Warden-side syscall-site patching state of one space. Every decision comes from this
/// state and the backing bytes, never from stub memory the guest can write.
#[derive(Default)]
pub(super) struct Usertrap {
    pub(super) maps: std::collections::BTreeMap<u64, MapEntry>,
    /// Traps per unpatched site (`u32::MAX`: not patchable).
    pub(super) hits: HashMap<u64, u32>,
    /// Patched site -> syscall number.
    pub(super) sites: HashMap<u64, u32>,
    pub(super) pages: HashMap<u64, PatchedPage>,
    /// Trampoline slot -> site; slots are never reused.
    slot_sites: Vec<u64>,
    free_pool: Vec<u32>,
    next_pool: u32,
    mem: Option<UtMem>,
}

impl Usertrap {
    fn split(&mut self, at: u64) {
        let Some((&start, &e)) = self.maps.range(..at).next_back() else {
            return;
        };
        if e.end <= at {
            return;
        }
        self.maps.insert(start, MapEntry { end: at, ..e });
        let src = e.src.map(|(r, o)| (r, o + (at - start)));
        self.maps.insert(at, MapEntry { src, ..e });
    }

    /// Split entries at `start` and `end`; return the keys of the entries inside.
    pub(super) fn carve(&mut self, start: u64, end: u64) -> Vec<u64> {
        self.split(start);
        self.split(end);
        self.maps.range(start..end).map(|(&k, _)| k).collect()
    }

    pub(super) fn remove(&mut self, start: u64, end: u64) {
        for k in self.carve(start, end) {
            self.maps.remove(&k);
        }
    }

    pub(super) fn entry(&self, addr: u64) -> Option<(u64, MapEntry)> {
        let (&start, &e) = self.maps.range(..=addr).next_back()?;
        (addr < e.end).then_some((start, e))
    }

    /// The mapping of `[start, end)` changes: its sites start counting afresh.
    pub(super) fn changed(&mut self, start: u64, end: u64) -> Vec<u64> {
        self.hits
            .retain(|&s, _| s.saturating_add(7) <= start || s >= end);
        self.patched_in(start, end)
    }

    fn patched_in(&self, start: u64, end: u64) -> Vec<u64> {
        self.pages
            .keys()
            .copied()
            .filter(|&p| p >= start && p < end)
            .collect()
    }

    /// Whether `[lo, hi)` of `region` is mapped writable anywhere in this space.
    pub(super) fn writable_alias(&self, region: RegionId, lo: u64, hi: u64) -> bool {
        self.maps.iter().any(|(&k, e)| {
            e.prot.write()
                && e.src
                    .is_some_and(|(r, o)| r == region && o < hi && lo < o + (e.end - k))
        })
    }
}

/// White-box syscall-site patching counters of one space.
#[doc(hidden)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct UsertrapStats {
    /// Sites currently patched.
    pub patched_sites: usize,
    /// Syscall exits that arrived as `SIGSYS`.
    pub sigsys_exits: u64,
    /// Syscall exits that arrived through a patched site.
    pub patched_exits: u64,
    /// `#UD` exits turned into syscalls (jump to `site + 5`, or `%gs` not the stub's).
    pub ud_exits: u64,
}

pub(super) fn lock_ut(ut: &Mutex<Usertrap>) -> std::sync::MutexGuard<'_, Usertrap> {
    ut.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn stub_symbol_offset(sym: *const u8) -> u64 {
    (sym as usize - (&raw const __rvisor_stub_code_start) as usize) as u64
}

/// Read one backing page as the stub would map it (zero past end of file).
fn read_backing_page(
    registry: &BackingRegistry,
    page: u64,
    region: RegionId,
    offset: u64,
) -> Result<[u8; 4096], PlatformError> {
    let run = ExtentRun {
        region,
        offset,
        len: 4096,
    };
    let at = GuestRange::new(page, 4096);
    let r = resolve_map_source(registry, &X86_64_LAYOUT, at, MapSource::Extents(run))?;
    let mut text = [0u8; 4096];
    let mut done = 0;
    while done < text.len() {
        match sys::pread64(r.fd, &mut text[done..], r.file_offset + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) => return Err(errno_to_platform_error(e)),
        }
    }
    Ok(text)
}

impl StubProcess {
    /// Forget patched `page` (its stub mapping is already gone or replaced). The pool
    /// slot is reused only if the stub no longer maps it (`free`).
    pub(super) fn ut_forget(&self, u: &mut Usertrap, page: u64, free: bool) {
        if let Some(pp) = u.pages.remove(&page) {
            u.sites.retain(|&s, _| s & !0xfff != page);
            self.ut_index.remove(pp.key, (self.space, page));
            if free {
                u.free_pool.push(pp.pool);
            }
        }
    }

    /// Put `page`'s original backing back in place of its patched copy.
    pub(super) fn ut_restore(
        &self,
        u: &mut Usertrap,
        registry: &BackingRegistry,
        page: u64,
    ) -> Result<(), PlatformError> {
        let remap = match u.entry(page) {
            Some((
                start,
                MapEntry {
                    src: Some((region, off)),
                    prot,
                    ..
                },
            )) => {
                let run = ExtentRun {
                    region,
                    offset: off + (page - start),
                    len: 4096,
                };
                let at = GuestRange::new(page, 4096);
                resolve_map_source(registry, &X86_64_LAYOUT, at, MapSource::Extents(run)).and_then(
                    |r| {
                        self.rpc_mmap(
                            StubMmapArgs {
                                addr: page,
                                len: 4096,
                                prot: prot_to_linux(prot) as u64,
                                flags: r.flags as u64,
                                fd: r.fd,
                                offset: r.file_offset,
                            },
                            Some(region).zip(r._fd_guard.as_ref()),
                        )
                    },
                )
            }
            _ => Err(PlatformError::InvalidArgument),
        };
        // Never leave a stale private copy mapped.
        let res = remap.or_else(|_| self.rpc_munmap(page, 4096));
        self.ut_forget(u, page, res.is_ok());
        if res.is_err() {
            // Both restoring the original backing and unmapping the patched private copy
            // failed, so the stub may still hold an untracked private copy. Fail closed
            // by terminating and reaping the stub so no untracked patched page survives.
            self.terminate_and_reap();
            self.lock_mm().stub_gone = self.reaped();
        }
        res
    }

    /// Map the usertrap memfd into the stub on first use; returns the warden mapping.
    fn ut_mem(&self, u: &mut Usertrap) -> Result<usize, PlatformError> {
        if let Some(m) = &u.mem {
            return Ok(m.map.addr);
        }
        let fd = create_memfd(b"rvisor-usertrap\0", sys::MFD_CLOEXEC, UT_MEM_SIZE as usize)?;
        let map = SharedMapping::new(&fd, UT_MEM_SIZE as usize)?;
        let ro = open_readonly_memfd(fd.as_raw_fd())?;
        let table = USERTRAP_TABLE.start;
        let tramp = self.stub_base + UT_TRAMP_OFFSET;
        let flags = u64::from(MAP_SHARED_FIXED);
        let mut mm = self.lock_mm();
        let args = [table, UT_MEM_TRAMP_OFF, u64::from(PROT_R), flags, 0, UT_FD];
        self.mm_rpc_locked(&mut mm, CMD_MMAP_INSTALL, args, Some(ro.as_raw_fd()))?;
        let args = [
            tramp,
            UT_TRAMP_SIZE,
            u64::from(PROT_RX),
            flags,
            UT_MEM_TRAMP_OFF,
            UT_FD,
        ];
        self.mm_rpc_locked(&mut mm, CMD_MMAP_FD, args, None)?;
        let addr = map.addr;
        u.mem = Some(UtMem { _fd: fd, map });
        Ok(addr)
    }

    /// Patch the `mov $nr, %eax; syscall` at `site` into `jmp *slot`, in a fresh
    /// stub-private copy of its page that replaces the old mapping in one `mmap`.
    ///
    /// A thread that ran the old `mov` and then fetches `site + 5` from the new page hits
    /// `0x06` (`#UD`) with `rax = nr`; no thread ever sees a half-written instruction.
    pub(super) fn ut_patch(
        &self,
        u: &mut Usertrap,
        registry: &BackingRegistry,
        site: u64,
        nr: u32,
    ) -> Result<(), PlatformError> {
        let page = site & !0xfff;
        let off = (site - page) as usize;
        let (start, e) = u.entry(page).ok_or(PlatformError::InvalidArgument)?;
        let (region, region_off) = e.src.ok_or(PlatformError::InvalidArgument)?;
        let page_off = region_off + (page - start);
        // A private-file page may hold the guest's CoW writes, which a copy built from the
        // file would undo: only shared memfd backings are patched.
        let shared = registry
            .get(region)
            .is_some_and(|b| b.kind == RegionKind::SharedMemfd);
        if !shared
            || off > 4096 - 7
            || e.end < page + 4096
            || e.prot != Prot::READ.union(Prot::EXEC)
            || u.writable_alias(region, page_off, page_off + 4096)
            || u.slot_sites.len() as u64 >= UT_SLOTS
            || nr > UT_MAX_NR
        {
            return Err(PlatformError::InvalidArgument);
        }
        let base = self.ut_mem(u)?;
        let pool_addr = |p: u32| base + (UT_MEM_POOL_OFF + u64::from(p) * 4096) as usize;
        let mut text = match u.pages.get(&page) {
            Some(pp) => {
                let mut t = [0u8; 4096];
                // SAFETY: Pool slot `pp.pool` lies inside our live `UT_MEM_SIZE` mapping.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        pool_addr(pp.pool) as *const u8,
                        t.as_mut_ptr(),
                        4096,
                    )
                };
                t
            }
            None => read_backing_page(registry, page, region, page_off)?,
        };
        let n = nr.to_le_bytes();
        if text[off..off + 7] != [0xb8, n[0], n[1], n[2], n[3], 0x0f, 0x05] {
            return Err(PlatformError::InvalidArgument);
        }
        let pool = match u.free_pool.pop() {
            Some(p) => p,
            None if u64::from(u.next_pool) < UT_POOL_PAGES => {
                u.next_pool += 1;
                u.next_pool - 1
            }
            None => return Err(PlatformError::OutOfMemory),
        };

        let slot = u.slot_sites.len() as u64;
        let tramp = self.stub_base + UT_TRAMP_OFFSET + slot * UT_SLOT_BYTES;
        let entry = self.stub_base + stub_symbol_offset(&raw const __rvisor_stub_ut_entry);
        let mut t = [0xccu8; UT_SLOT_BYTES as usize];
        t[..2].copy_from_slice(&[0x48, 0xb9]); // movabs rcx, imm64
        t[2..10].copy_from_slice(&((u64::from(nr) << 48) | (site + 7)).to_le_bytes());
        t[10] = 0xe9; // jmp rel32
        t[11..15].copy_from_slice(&((entry.wrapping_sub(tramp + 15)) as u32).to_le_bytes());
        let disp = (USERTRAP_TABLE.start + slot * 8) as u32;
        text[off..off + 3].copy_from_slice(&[0xff, 0x24, 0x25]); // jmp *disp32
        text[off + 3..off + 7].copy_from_slice(&disp.to_le_bytes());
        // SAFETY: Trampoline slot, table slot and pool slot all lie inside our live
        // `UT_MEM_SIZE` mapping; the stub maps the pool slot only after these writes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                t.as_ptr(),
                (base + (UT_MEM_TRAMP_OFF + slot * UT_SLOT_BYTES) as usize) as *mut u8,
                t.len(),
            );
            core::ptr::write_volatile((base + (slot * 8) as usize) as *mut u64, tramp);
            core::ptr::copy_nonoverlapping(text.as_ptr(), pool_addr(pool) as *mut u8, 4096);
        }
        u.slot_sites.push(site);

        let args = [
            page,
            4096,
            prot_to_linux(e.prot) as u64,
            u64::from(MAP_SHARED_FIXED),
            UT_MEM_POOL_OFF + u64::from(pool) * 4096,
            UT_FD,
        ];
        let mapped = {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(&mut mm, CMD_MMAP_FD, args, None)
        };
        if let Err(err) = mapped {
            u.free_pool.push(pool);
            return Err(err);
        }
        let key = (region, page_off);
        if let Some(old) = u.pages.insert(page, PatchedPage { pool, key }) {
            u.free_pool.push(old.pool);
        }
        u.sites.insert(site, nr);
        Ok(())
    }

    /// Turn a `#UD` that belongs to patching back into the syscall it stands for.
    pub(super) fn ut_fix_sigill(&self, regs: &mut UserRegs) -> bool {
        let Some(ut) = &self.ut else {
            return false;
        };
        let fallback = self.stub_base + stub_symbol_offset(&raw const __rvisor_stub_ut_fallback);
        let (ret, nr) = if regs.rip == fallback {
            // `%gs` was not a VcpuShm page; rcx still holds the trampoline's encoding.
            let ret = regs.rcx & UT_RET_MASK;
            if !is_canonical_user_addr(ret) || X86_64_LAYOUT.stub_reserved.contains(ret) {
                return false;
            }
            (ret, regs.rcx >> 48)
        } else if lock_ut(ut).sites.contains_key(&regs.rip.wrapping_sub(5)) {
            // Jump to the old `syscall` of a patched site: the syscall in `rax`.
            (regs.rip + 2, regs.rax)
        } else {
            return false;
        };
        regs.rip = ret;
        regs.rcx = ret;
        regs.r11 = regs.eflags;
        regs.rax = nr;
        regs.orig_rax = nr;
        true
    }

    /// A synchronous signal at a trampoline entry is reported at its site.
    pub(super) fn ut_rewind(&self, regs: &mut UserRegs) {
        let Some(ut) = &self.ut else {
            return;
        };
        let off = regs.rip.wrapping_sub(self.stub_base + UT_TRAMP_OFFSET);
        if off < UT_TRAMP_SIZE
            && let Some(&site) = lock_ut(ut).slot_sites.get((off / UT_SLOT_BYTES) as usize)
        {
            regs.rip = site;
        }
    }

    pub(super) fn ut_stats(&self) -> UsertrapStats {
        let mut st = UsertrapStats {
            patched_sites: self.ut.as_ref().map_or(0, |ut| lock_ut(ut).sites.len()),
            ..UsertrapStats::default()
        };
        for t in self.created_threads() {
            st.sigsys_exits += t.sigsys_exits.load(Ordering::Relaxed);
            st.patched_exits += t.patched_exits.load(Ordering::Relaxed);
            st.ud_exits += t.ud_exits.load(Ordering::Relaxed);
        }
        st
    }
    /// Restore all patched usertrap pages back to their original backing mappings, unmap
    /// `USERTRAP_TABLE` and `UT_TRAMP_OFFSET`, close `UT_FD`, and snapshot `u.maps` for
    /// export. Leaves `u.maps` intact so Blue can re-patch seamlessly on rollback.
    ///
    /// Guest-transparency invariant: every quiescent vCPU is stopped at either:
    /// - `site + 7` (after `mov $nr, %eax; syscall`, whether exited via `SIGSYS`, patched
    ///   trampoline, or single-step `#UD` fixup in `ut_fix_sigill`), which is still the exact
    ///   next instruction after `syscall` once the original bytes are restored; or
    /// - `site` (rewound by `ut_rewind` on a synchronous fault/signal in the trampoline),
    ///   which re-executes the original `mov $nr, %eax; syscall`.
    pub(super) fn ut_unpatch_all_for_export(
        &self,
        registry: &BackingRegistry,
    ) -> Result<Vec<LiveStubUtMapV1>, PlatformError> {
        let Some(ut) = &self.ut else {
            return Ok(Vec::new());
        };
        let mut u = lock_ut(ut);
        if u.maps.len() > MAX_LIVE_STUB_UT_MAPS {
            return Err(PlatformError::InvalidArgument);
        }
        let pages: Vec<u64> = u.pages.keys().copied().collect();
        for page in pages {
            self.ut_restore(&mut u, registry, page)?;
        }
        if u.mem.take().is_some() {
            let mut mm = self.lock_mm();
            self.mm_rpc_locked(
                &mut mm,
                CMD_MUNMAP,
                [
                    USERTRAP_TABLE.start,
                    USERTRAP_TABLE.end - USERTRAP_TABLE.start,
                    0,
                    0,
                    0,
                    0,
                ],
                None,
            )?;
            self.mm_rpc_locked(
                &mut mm,
                CMD_MUNMAP,
                [self.stub_base + UT_TRAMP_OFFSET, UT_TRAMP_SIZE, 0, 0, 0, 0],
                None,
            )?;
            self.mm_rpc_locked(&mut mm, CMD_CLOSE, [0, 0, 0, 0, 0, UT_FD], None)?;
        }
        u.slot_sites.clear();
        u.free_pool.clear();
        u.next_pool = 0;
        u.hits.clear();

        let mut maps = Vec::with_capacity(u.maps.len());
        for (&start, e) in &u.maps {
            let (has_src, region_id, offset) = match e.src {
                Some((r, o)) => (true, r.0, o),
                None => (false, 0, 0),
            };
            maps.push(LiveStubUtMapV1 {
                start,
                end: e.end,
                prot: prot_to_u8(e.prot),
                has_src,
                region_id,
                offset,
            });
        }
        Ok(maps)
    }
}
