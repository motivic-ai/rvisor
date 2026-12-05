//! Live stub handover (Blue -> Green) for Linux x86-64 `systrap`:
//! wire format ([`LiveStubExportV1`], [`LiveStubUtMapV1`]), deterministic
//! [`stub_abi_digest`], passive staging ([`StagedLiveSpace`]), and activation.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_core::{GuestRange, PlatformError, Prot, RegionId, SpaceId};

use super::super::common::{
    AbiHasher, CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MPROTECT, CMD_MUNMAP, CMD_RESUME,
    CMD_SET_FP, EXIT_FAULT, EXIT_KICKED, EXIT_SIGNAL, EXIT_SYSCALL, LIVE_STUB_ARCH_X86_64,
    LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION, LIVE_STUB_LIFELINE_SOCKET_PEEK,
    LiveStubSlotV1, STATE_BOOTING, STATE_STUB_DEAD, STATE_STUB_EXIT, STATE_STUB_READY,
    STATE_STUB_RUNNING, STATE_WARDEN_CMD, SharedMapping, SockFilter, SpinBackoff, dup_cloexec_std,
    ns_to_timespec, parse_pidfd_pid, pidfd_exited, raw_atomic, stat_regular_fd, verify_socket_fd,
};
use super::abi::{
    ALTSTACK_OFFSET, ALTSTACK_STRIDE, BOOT_SIG, CMD_CLONE_VCPU, CMD_CLOSE, CMD_MMAP_FD,
    CMD_MMAP_INSTALL, EXIT_SYSCALL_PATCHED, FD_CACHE_BASE, FD_CACHE_SLOTS, KICK_SIG,
    MAX_MPROTECT_BATCH, MAX_VCPU_THREADS, MM_CMD_MPROTECT_BATCH, MM_REPLY_SIZE, MM_REQ_OFFSET,
    MM_REQ_SIZE, MmReqPage, PROC_SHM_OFFSET, PROC_SHM_SIZE, ProcShm, RW_SHM_SIZE, STUB_BASE_STEP,
    STUB_CODE_OFFSET, STUB_CODE_SIZE, STUB_REGION_SIZE, STUB_REPLY_FD, STUB_SOCK_FD,
    UT_TRAMP_OFFSET, UT_TRAMP_SIZE, VCPU_SHM_OFFSET, VCPU_SHM_STRIDE, VcpuShm, has_kernel_fsgsbase,
    host_mxcsr_mask, host_xsave, ns_to_tsc, stub_section_offsets,
};
use super::bpf::{build_mm_bpf, build_standalone_vcpu_bpf, build_vcpu_bpf};
use super::platform::{SeccompTrapPlatform, sharded_map_values};
use super::stub::{
    HANDOVER_COMMITTED, HANDOVER_DESTROYING, HANDOVER_EXPORTING, HANDOVER_FENCED, HANDOVER_IDLE,
    HANDOVER_STAGED, MmInner, StubProcess, StubThread, ThreadPool,
};
use super::stub_asm::{__rvisor_stub_code_end, __rvisor_stub_code_start};
use super::usertrap::{MapEntry, Usertrap};
use crate::host::OwnedFd;
use crate::ptrace::validate_guest_range;

/// Exact number of file descriptors transferred per live x86-64 stub space:
/// `[pidfd, parent_sock, mm_req_fd, rw_shm_fd, reply_fd]`.
pub const LIVE_STUB_FD_COUNT: usize = 5;

const LIVE_STUB_EXPORT_HEADER_LEN: usize = 92;
const LIVE_STUB_UT_MAP_LEN: usize = 34;
pub(super) const MAX_LIVE_STUB_UT_MAPS: usize = 65_536;

#[inline]
pub(super) fn prot_to_u8(prot: Prot) -> u8 {
    u8::from(prot.read()) | (u8::from(prot.write()) << 1) | (u8::from(prot.exec()) << 2)
}

#[inline]
fn prot_from_u8(bits: u8) -> Option<Prot> {
    if bits & !0x7 != 0 {
        return None;
    }
    let mut p = Prot::NONE;
    if bits & 1 != 0 {
        p = p.union(Prot::READ);
    }
    if bits & 2 != 0 {
        p = p.union(Prot::WRITE);
    }
    if bits & 4 != 0 {
        p = p.union(Prot::EXEC);
    }
    Some(p)
}

/// One guest mapping entry recorded by Blue's `Usertrap` tracker so Green can
/// re-patch hot syscall sites in pre-existing code VMAs without remapping them.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LiveStubUtMapV1 {
    pub start: u64,
    pub end: u64,
    pub prot: u8,
    pub has_src: bool,
    pub region_id: u64,
    pub offset: u64,
}

/// Platform-owned wire metadata describing one live x86-64 `SeccompTrapPlatform`
/// address space exported for Blue -> Green warden handover.
///
/// Accompanied by exactly [`LIVE_STUB_FD_COUNT`] (`5`) file descriptors sent over
/// `SCM_RIGHTS`, indexed by `*_idx` (`pidfd`, `parent_sock`, `mm_req_fd`, `rw_shm_fd`,
/// `reply_fd`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubExportV1 {
    pub version: u16,
    pub arch: u8,
    pub stub_abi_digest: [u8; 32],
    pub old_space_id: u64,
    pub stub_pid: i32,
    pub stub_base: u64,
    pub mm_seq: u32,
    pub lifeline_mode: u8,
    pub pidfd_idx: u32,
    pub parent_sock_idx: u32,
    pub mm_req_fd_idx: u32,
    pub rw_shm_fd_idx: u32,
    pub reply_fd_idx: u32,
    pub slots: Vec<LiveStubSlotV1>,
    pub ut_maps: Vec<LiveStubUtMapV1>,
}

impl LiveStubExportV1 {
    /// Deterministically serialize this descriptor into a little-endian byte buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            LIVE_STUB_EXPORT_HEADER_LEN
                + self.slots.len() * 8
                + self.ut_maps.len() * LIVE_STUB_UT_MAP_LEN,
        );
        out.extend_from_slice(&LIVE_STUB_EXPORT_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.arch);
        out.push(self.lifeline_mode);
        out.extend_from_slice(&self.stub_abi_digest);
        out.extend_from_slice(&self.old_space_id.to_le_bytes());
        out.extend_from_slice(&self.stub_pid.to_le_bytes());
        out.extend_from_slice(&self.mm_seq.to_le_bytes());
        out.extend_from_slice(&self.stub_base.to_le_bytes());
        out.extend_from_slice(&self.pidfd_idx.to_le_bytes());
        out.extend_from_slice(&self.parent_sock_idx.to_le_bytes());
        out.extend_from_slice(&self.mm_req_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.rw_shm_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.reply_fd_idx.to_le_bytes());
        assert!(
            self.ut_maps.len() <= MAX_LIVE_STUB_UT_MAPS,
            "LiveStubExportV1 ut_maps len {} exceeds MAX_LIVE_STUB_UT_MAPS ({MAX_LIVE_STUB_UT_MAPS})",
            self.ut_maps.len()
        );
        let slot_count =
            u32::try_from(self.slots.len()).expect("LiveStubExportV1 slots len exceeds u32::MAX");
        let ut_map_count = u32::try_from(self.ut_maps.len())
            .expect("LiveStubExportV1 ut_maps len exceeds u32::MAX");
        out.extend_from_slice(&slot_count.to_le_bytes());
        out.extend_from_slice(&ut_map_count.to_le_bytes());
        debug_assert_eq!(out.len(), LIVE_STUB_EXPORT_HEADER_LEN);
        for slot in &self.slots {
            out.extend_from_slice(&slot.index.to_le_bytes());
            out.extend_from_slice(&slot.tid.to_le_bytes());
        }
        for m in &self.ut_maps {
            out.extend_from_slice(&m.start.to_le_bytes());
            out.extend_from_slice(&m.end.to_le_bytes());
            out.push(m.prot);
            out.push(u8::from(m.has_src));
            out.extend_from_slice(&m.region_id.to_le_bytes());
            out.extend_from_slice(&m.offset.to_le_bytes());
        }
        out
    }

    /// Deserialize a [`LiveStubExportV1`] from bytes produced by [`Self::to_bytes`].
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, PlatformError> {
        if bytes.len() < LIVE_STUB_EXPORT_HEADER_LEN {
            return Err(PlatformError::InvalidArgument);
        }
        if bytes[0..4] != LIVE_STUB_EXPORT_MAGIC {
            return Err(PlatformError::InvalidArgument);
        }
        let read_u16 = |off: usize| u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap());
        let read_u32 = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let read_i32 = |off: usize| i32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let read_u64 = |off: usize| u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());

        let version = read_u16(4);
        let arch = bytes[6];
        if version != LIVE_STUB_EXPORT_VERSION || arch != LIVE_STUB_ARCH_X86_64 {
            return Err(PlatformError::InvalidArgument);
        }
        let lifeline_mode = bytes[7];
        let mut stub_abi_digest = [0u8; 32];
        stub_abi_digest.copy_from_slice(&bytes[8..40]);
        let old_space_id = read_u64(40);
        let stub_pid = read_i32(48);
        let mm_seq = read_u32(52);
        let stub_base = read_u64(56);
        let pidfd_idx = read_u32(64);
        let parent_sock_idx = read_u32(68);
        let mm_req_fd_idx = read_u32(72);
        let rw_shm_fd_idx = read_u32(76);
        let reply_fd_idx = read_u32(80);
        let slot_count = read_u32(84) as usize;
        let ut_map_count = read_u32(88) as usize;
        if slot_count == 0
            || slot_count as u64 > MAX_VCPU_THREADS
            || ut_map_count > MAX_LIVE_STUB_UT_MAPS
        {
            return Err(PlatformError::InvalidArgument);
        }
        let slots_bytes = slot_count
            .checked_mul(8)
            .ok_or(PlatformError::InvalidArgument)?;
        let maps_bytes = ut_map_count
            .checked_mul(LIVE_STUB_UT_MAP_LEN)
            .ok_or(PlatformError::InvalidArgument)?;
        let expected_len = LIVE_STUB_EXPORT_HEADER_LEN
            .checked_add(slots_bytes)
            .and_then(|v| v.checked_add(maps_bytes))
            .ok_or(PlatformError::InvalidArgument)?;
        if bytes.len() != expected_len {
            return Err(PlatformError::InvalidArgument);
        }
        let mut slots = Vec::with_capacity(slot_count);
        for i in 0..slot_count {
            let off = LIVE_STUB_EXPORT_HEADER_LEN + i * 8;
            slots.push(LiveStubSlotV1 {
                index: read_u32(off),
                tid: read_i32(off + 4),
            });
        }
        let maps_base = LIVE_STUB_EXPORT_HEADER_LEN + slots_bytes;
        let mut ut_maps = Vec::with_capacity(ut_map_count);
        for i in 0..ut_map_count {
            let off = maps_base + i * LIVE_STUB_UT_MAP_LEN;
            let has_src_byte = bytes[off + 17];
            if has_src_byte > 1 {
                return Err(PlatformError::InvalidArgument);
            }
            ut_maps.push(LiveStubUtMapV1 {
                start: read_u64(off),
                end: read_u64(off + 8),
                prot: bytes[off + 16],
                has_src: has_src_byte != 0,
                region_id: read_u64(off + 18),
                offset: read_u64(off + 26),
            });
        }
        Ok(Self {
            version,
            arch,
            stub_abi_digest,
            old_space_id,
            stub_pid,
            stub_base,
            mm_seq,
            lifeline_mode,
            pidfd_idx,
            parent_sock_idx,
            mm_req_fd_idx,
            rw_shm_fd_idx,
            reply_fd_idx,
            slots,
            ut_maps,
        })
    }
}

/// An adopted live stub space that has been passively validated and mapped by Green
/// before `Commit`, with zero stub RPCs issued.
///
/// Dropping a [`StagedLiveSpace`] before activation closes only Green's duplicated
/// descriptors and mappings without killing or signalling the live stub, so Blue can
/// roll back cleanly.
pub struct StagedLiveSpace {
    stub: StubProcess,
}

impl StagedLiveSpace {
    /// Activate this staged space on `platform` after `Commit`, draining any stale
    /// `KICK_SIG`, confirming MM-thread liveness, and returning its freshly allocated
    /// [`SpaceId`].
    pub fn activate(self, platform: &SeccompTrapPlatform) -> Result<SpaceId, PlatformError> {
        platform.activate_live_space(self)
    }

    /// Return the OS PID of the staged stub process.
    pub fn stub_pid(&self) -> i32 {
        self.stub.pid
    }
}

/// Deterministic SHA-256 digest of the sealed x86-64 stub code bytes, layout constants,
/// command/state/exit opcodes, host XSAVE/FSGSBASE ABI, and BPF templates.
pub fn stub_abi_digest() -> [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    *DIGEST.get_or_init(|| {
        let mut h = AbiHasher::new();
        h.update(b"rvisor-x86_64-systrap-abi-v1");
        let start = (&raw const __rvisor_stub_code_start) as usize;
        let end = (&raw const __rvisor_stub_code_end) as usize;
        let len = end - start;
        // SAFETY: `start..end` is immutable `.text` embedded in this binary.
        let code_slice = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
        h.update_u64(len as u64);
        h.update(code_slice);

        let (entry_off, mm_off, vcpu_off, end_off) = stub_section_offsets();
        let has_fsgsbase = has_kernel_fsgsbase();
        let xs = host_xsave();
        for v in [
            entry_off,
            mm_off,
            vcpu_off,
            end_off,
            STUB_CODE_OFFSET,
            STUB_CODE_SIZE,
            MM_REQ_OFFSET,
            MM_REQ_SIZE as u64,
            MM_REPLY_SIZE as u64,
            PROC_SHM_OFFSET,
            PROC_SHM_SIZE as u64,
            VCPU_SHM_OFFSET,
            VCPU_SHM_STRIDE,
            RW_SHM_SIZE as u64,
            ALTSTACK_OFFSET,
            ALTSTACK_STRIDE,
            MAX_VCPU_THREADS,
            UT_TRAMP_OFFSET,
            UT_TRAMP_SIZE,
            STUB_REGION_SIZE,
            STUB_SOCK_FD as u64,
            STUB_REPLY_FD as u64,
            FD_CACHE_BASE,
            FD_CACHE_SLOTS as u64,
            MAX_MPROTECT_BATCH as u64,
            u64::from(has_fsgsbase),
            xs.size as u64,
            xs.user_mask,
            xs.guest_mask,
            u64::from(host_mxcsr_mask()),
        ] {
            h.update_u64(v);
        }
        for v in [
            STATE_BOOTING,
            STATE_STUB_READY,
            STATE_WARDEN_CMD,
            STATE_STUB_RUNNING,
            STATE_STUB_EXIT,
            STATE_STUB_DEAD,
            CMD_RESUME,
            CMD_MMAP,
            CMD_MPROTECT,
            CMD_MUNMAP,
            CMD_GET_FP,
            CMD_SET_FP,
            CMD_DRAIN_KICK,
            CMD_CLONE_VCPU,
            CMD_MMAP_INSTALL,
            CMD_MMAP_FD,
            CMD_CLOSE,
            MM_CMD_MPROTECT_BATCH,
            EXIT_SYSCALL,
            EXIT_FAULT,
            EXIT_SIGNAL,
            EXIT_KICKED,
            EXIT_SYSCALL_PATCHED,
            KICK_SIG as u32,
            BOOT_SIG as u32,
        ] {
            h.update_u32(v);
        }
        let hash_filters = |h: &mut AbiHasher, insns: &[SockFilter], count: u16| {
            h.update_u32(u32::from(count));
            for insn in &insns[..count as usize] {
                h.update(&insn.code.to_le_bytes());
                h.update(&[insn.jt, insn.jf]);
                h.update_u32(insn.k);
            }
        };
        let (mf, mlen) = build_mm_bpf(
            0,
            mm_off as u32,
            vcpu_off as u32,
            end_off as u32,
            has_fsgsbase,
        );
        let (vf, vlen) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        let (sf, slen) =
            build_standalone_vcpu_bpf(0, vcpu_off as u32, end_off as u32, has_fsgsbase);
        hash_filters(&mut h, &mf, mlen);
        hash_filters(&mut h, &vf, vlen);
        hash_filters(&mut h, &sf, slen);
        h.finalize()
    })
}

fn verify_stub_proc_maps(
    pid: i32,
    stub_base: u64,
    mm_req_ino: u64,
    rw_shm_ino: u64,
) -> Result<(), PlatformError> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    let code_start = stub_base + STUB_CODE_OFFSET;
    let code_end = code_start + STUB_CODE_SIZE;
    let mm_req_start = stub_base + MM_REQ_OFFSET;
    let mm_req_end = mm_req_start + MM_REQ_SIZE as u64;
    let rw_shm_start = stub_base + PROC_SHM_OFFSET;
    let rw_shm_end = rw_shm_start + RW_SHM_SIZE as u64;

    let mut found_code = false;
    let mut found_mm_req = false;
    let mut found_rw_shm = false;

    for line in maps.lines() {
        let mut fields = line.split_whitespace();
        let Some(range) = fields.next() else {
            continue;
        };
        let Some(perms) = fields.next() else {
            continue;
        };
        let Some(offset_hex) = fields.next() else {
            continue;
        };
        let Some(_dev) = fields.next() else {
            continue;
        };
        let Some(inode_str) = fields.next() else {
            continue;
        };
        let Some((s_hex, e_hex)) = range.split_once('-') else {
            continue;
        };
        let (Ok(start), Ok(end), Ok(off), Ok(ino)) = (
            u64::from_str_radix(s_hex, 16),
            u64::from_str_radix(e_hex, 16),
            u64::from_str_radix(offset_hex, 16),
            inode_str.parse::<u64>(),
        ) else {
            continue;
        };
        if start == code_start && end == code_end && perms == "r-xs" && off == 0 {
            found_code = true;
        } else if start == mm_req_start
            && end == mm_req_end
            && perms == "r--s"
            && off == 0
            && ino == mm_req_ino
        {
            found_mm_req = true;
        } else if start == rw_shm_start
            && end == rw_shm_end
            && perms == "rw-s"
            && off == 0
            && ino == rw_shm_ino
        {
            found_rw_shm = true;
        }
    }

    if found_code && found_mm_req && found_rw_shm {
        Ok(())
    } else {
        Err(PlatformError::InvalidArgument)
    }
}

fn verify_adopted_vcpu_thread(stub_pid: i32, tid: i32) -> bool {
    let Ok(status) = std::fs::read_to_string(format!("/proc/{stub_pid}/task/{tid}/status")) else {
        return false;
    };
    let field = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .map(str::trim)
            .and_then(|v| v.parse::<i32>().ok())
    };
    field("Tgid:") == Some(stub_pid) && field("Pid:") == Some(tid)
}

impl SeccompTrapPlatform {
    /// Export a live address space from Blue for Blue -> Green warden handover.
    ///
    /// Fences the space (`map`/`protect`/`unmap`/`run`/`get_fp_state`/`destroy_address_space`
    /// and cross-space FP pulls from this space return `EBUSY`), ensures slot 0 is ready,
    /// verifies every vCPU thread is idle and parked in `STATE_STUB_READY`, unpatches any
    /// active `Usertrap` syscall sites (restoring original guest pages while preserving
    /// `u.maps` for rollback and export), evicts the stub backing-fd cache via `CMD_CLOSE`,
    /// and duplicates the 5 stub descriptors (`pidfd`, `parent_sock`, `mm_req_fd`,
    /// `rw_shm_fd`, `reply_fd`) while keeping Blue's originals alive so
    /// [`Self::abort_space_handoff`] can roll back cleanly.
    pub fn export_space_live(
        &self,
        space: SpaceId,
    ) -> Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.lifeline_ns == 0 || stub.pidfd.is_none() {
            return Err(PlatformError::Unsupported);
        }
        if let Err(cur) = stub.handover_state.compare_exchange(
            HANDOVER_IDLE,
            HANDOVER_EXPORTING,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            return Err(match cur {
                HANDOVER_COMMITTED | HANDOVER_STAGED | HANDOVER_DESTROYING => {
                    PlatformError::InvalidArgument
                }
                _ => PlatformError::Backend(Errno::EBUSY.raw()),
            });
        }

        let res: Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> = (|| {
            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            stub.ensure_slot0_ready()?;

            // Verify no thread is being created and lease every created vCPU thread
            // exclusively so no concurrent `run()` or `get_fp_state()` can touch any slot.
            let leases = {
                let pool = stub.lock_pool();
                if pool.creating {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                let mut leases = Vec::new();
                for t in stub.created_threads() {
                    let Some(lease) = stub.try_lease(t) else {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    };
                    leases.push(lease);
                }
                leases
            };
            if leases.is_empty() {
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
            let mut exported_slots = Vec::with_capacity(leases.len());
            for lease in &leases {
                let st = lease.thread.state().load(Ordering::Acquire);
                if st == STATE_STUB_DEAD {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if st != STATE_STUB_READY && st != STATE_STUB_EXIT {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                exported_slots.push(LiveStubSlotV1 {
                    index: lease.thread.slot,
                    tid: lease.thread.tid,
                });
            }

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Restore any usertrap-patched pages back to their original backings and tear
            // down `USERTRAP_TABLE` / `UT_TRAMP_OFFSET` / `UT_FD` so Green needs zero `ut_fd`.
            let ut_maps = stub.ut_unpatch_all_for_export(&self.registry)?;
            if ut_maps.len() > MAX_LIVE_STUB_UT_MAPS {
                return Err(PlatformError::InvalidArgument);
            }

            let mut mm = stub.lock_mm();
            // Evict every occupied entry in the stub fd cache so Green starts clean.
            for i in 0..FD_CACHE_SLOTS {
                if mm.fd_cache[i].take().is_some() {
                    stub.mm_rpc_locked(
                        &mut mm,
                        CMD_CLOSE,
                        [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                        None,
                    )?;
                }
            }
            mm.next_victim = 0;

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            let pidfd_raw = stub
                .pidfd
                .as_ref()
                .ok_or(PlatformError::Unsupported)?
                .as_raw_fd();

            let fds = vec![
                dup_cloexec_std(pidfd_raw)?,
                dup_cloexec_std(stub.parent_sock.as_raw_fd())?,
                dup_cloexec_std(stub._mm_req_fd.as_raw_fd())?,
                dup_cloexec_std(stub._rw_shm_fd.as_raw_fd())?,
                dup_cloexec_std(stub._reply_fd.as_raw_fd())?,
            ];

            let export = LiveStubExportV1 {
                version: LIVE_STUB_EXPORT_VERSION,
                arch: LIVE_STUB_ARCH_X86_64,
                stub_abi_digest: stub_abi_digest(),
                old_space_id: space.0,
                stub_pid: stub.pid,
                stub_base: stub.stub_base,
                mm_seq: mm.mm_seq,
                lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
                pidfd_idx: 0,
                parent_sock_idx: 1,
                mm_req_fd_idx: 2,
                rw_shm_fd_idx: 3,
                reply_fd_idx: 4,
                slots: exported_slots,
                ut_maps,
            };
            Ok((export, fds))
        })(
        );

        if res.is_ok() {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
        } else {
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        }
        res
    }

    /// Finalize live handover on Blue after `Commit`: detach `space` from this platform
    /// and drop Blue's mappings/fds without killing or reaping the live stub.
    pub fn commit_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_COMMITTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let removed = self.spaces.remove(space, space.0 as usize);
        // Clear any vCPU live-FP pointers referring to `space`.
        for state in sharded_map_values(&self.vcpus) {
            let mut vi = state.lock_inner();
            if vi.live.is_some_and(|(s, _)| s == space) {
                vi.live = None;
                state.live_space.store(0, Ordering::Release);
            }
        }
        drop(removed);
        Ok(())
    }

    /// Roll back a fenced live handover on Blue before `Commit`: clear the fence so Blue
    /// can resume running `space` seamlessly.
    pub fn abort_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        Ok(())
    }

    /// Passively validate and stage a live stub space on Green before `Commit`.
    ///
    /// Issues ZERO stub RPCs so Blue's `mm_seq` and slot states remain untouched in case
    /// of rollback. Dropping the returned [`StagedLiveSpace`] closes only Green's
    /// descriptors and mappings without harming Blue's live stub.
    pub fn import_space_live(
        &self,
        export: &LiveStubExportV1,
        fds: Vec<std::os::fd::OwnedFd>,
    ) -> Result<StagedLiveSpace, PlatformError> {
        use std::os::fd::IntoRawFd;

        if export.version != LIVE_STUB_EXPORT_VERSION
            || export.arch != LIVE_STUB_ARCH_X86_64
            || export.lifeline_mode != LIVE_STUB_LIFELINE_SOCKET_PEEK
            || export.stub_abi_digest != stub_abi_digest()
            || export.stub_pid <= 0
            || export.slots.is_empty()
            || export.slots.len() as u64 > MAX_VCPU_THREADS
            || export.ut_maps.len() > MAX_LIVE_STUB_UT_MAPS
        {
            return Err(PlatformError::InvalidArgument);
        }
        if !X86_64_LAYOUT
            .stub_reserved
            .contains_range(export.stub_base, STUB_REGION_SIZE)
            || !export.stub_base.is_multiple_of(STUB_BASE_STEP)
        {
            return Err(PlatformError::InvalidAddress);
        }
        if fds.len() != LIVE_STUB_FD_COUNT {
            return Err(PlatformError::InvalidArgument);
        }

        let indices = [
            export.pidfd_idx,
            export.parent_sock_idx,
            export.mm_req_fd_idx,
            export.rw_shm_fd_idx,
            export.reply_fd_idx,
        ];
        let mut seen = [false; LIVE_STUB_FD_COUNT];
        for &idx in &indices {
            let i = idx as usize;
            if i >= LIVE_STUB_FD_COUNT || seen[i] {
                return Err(PlatformError::InvalidArgument);
            }
            seen[i] = true;
        }
        let mut slots_fd: Vec<Option<OwnedFd>> = fds
            .into_iter()
            .map(|f| Some(OwnedFd::new(f.into_raw_fd())))
            .collect();
        let pidfd = slots_fd[export.pidfd_idx as usize].take().unwrap();
        let parent_sock = slots_fd[export.parent_sock_idx as usize].take().unwrap();
        let mm_req_fd = slots_fd[export.mm_req_fd_idx as usize].take().unwrap();
        let rw_shm_fd = slots_fd[export.rw_shm_fd_idx as usize].take().unwrap();
        let reply_fd = slots_fd[export.reply_fd_idx as usize].take().unwrap();

        // 1. Validate pidfd identity and liveness.
        if parse_pidfd_pid(pidfd.as_raw_fd())? != export.stub_pid {
            return Err(PlatformError::InvalidArgument);
        }
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        // 2. Validate socket fd type.
        verify_socket_fd(parent_sock.as_raw_fd())?;

        // 3. Validate memfd sizes, types, and exact `/proc/<stub_pid>/maps` inodes/offsets.
        let mm_req_ino = stat_regular_fd(mm_req_fd.as_raw_fd(), MM_REQ_SIZE)?;
        let rw_shm_ino = stat_regular_fd(rw_shm_fd.as_raw_fd(), RW_SHM_SIZE)?;
        let _reply_ino = stat_regular_fd(reply_fd.as_raw_fd(), MM_REPLY_SIZE)?;
        verify_stub_proc_maps(export.stub_pid, export.stub_base, mm_req_ino, rw_shm_ino)?;

        // 4. Map mm_req, rw_shm, and reply memfds RW (`MAP_SHARED`).
        let mm_req = SharedMapping::new(&mm_req_fd, MM_REQ_SIZE)?;
        let rw_shm = SharedMapping::new(&rw_shm_fd, RW_SHM_SIZE)?;
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        let mm_req_ptr = mm_req.addr as *mut MmReqPage;
        let proc_shm_ptr = rw_shm.addr as *mut ProcShm;
        let vcpu_shm_ptr = (rw_shm.addr + PROC_SHM_SIZE) as *mut VcpuShm;

        // 5. Cross-check stub-RO `MmReqPage` header using raw volatile/atomic reads.
        // SAFETY: `mm_req_ptr` is a page-aligned live mapping of `MM_REQ_SIZE`.
        let (ro_mm_seq, ro_stub_pid, ro_ut_shm_base, ro_life_sec, ro_life_nsec) = unsafe {
            (
                raw_atomic(&raw const (*mm_req_ptr).mm_seq).load(Ordering::Acquire),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).stub_pid),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).ut_shm_base),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_sec),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_nsec),
            )
        };
        if ro_mm_seq != export.mm_seq
            || ro_stub_pid != export.stub_pid as u32
            || ro_ut_shm_base != export.stub_base + VCPU_SHM_OFFSET
            || ro_life_sec < 0
            || !(0..1_000_000_000).contains(&ro_life_nsec)
            || (ro_life_sec == 0 && ro_life_nsec == 0)
        {
            return Err(PlatformError::InvalidArgument);
        }

        // 6. Validate optional `ut_maps` (must be sorted, page-aligned, valid guest ranges).
        let mut parsed_ut_maps = std::collections::BTreeMap::new();
        let mut prev_end = 0u64;
        for m in &export.ut_maps {
            if m.start >= m.end
                || m.start < prev_end
                || !m.start.is_multiple_of(X86_64_LAYOUT.page_size)
                || !m.end.is_multiple_of(X86_64_LAYOUT.page_size)
            {
                return Err(PlatformError::InvalidArgument);
            }
            validate_guest_range(&X86_64_LAYOUT, GuestRange::new(m.start, m.end - m.start))?;
            let prot = prot_from_u8(m.prot).ok_or(PlatformError::InvalidArgument)?;
            let src = m.has_src.then_some((RegionId(m.region_id), m.offset));
            parsed_ut_maps.insert(
                m.start,
                MapEntry {
                    end: m.end,
                    src,
                    prot,
                },
            );
            prev_end = m.end;
        }

        // 7. Verify every exported vCPU thread slot belongs to `export.stub_pid` and is ready.
        let thread_slots: Box<[OnceLock<StubThread>]> =
            (0..MAX_VCPU_THREADS).map(|_| OnceLock::new()).collect();
        let mut seen_tids = Vec::with_capacity(export.slots.len());
        for (expected_idx, slot_desc) in export.slots.iter().enumerate() {
            if slot_desc.index != expected_idx as u32
                || slot_desc.tid <= 0
                || seen_tids.contains(&slot_desc.tid)
            {
                return Err(PlatformError::InvalidArgument);
            }
            seen_tids.push(slot_desc.tid);
            if !verify_adopted_vcpu_thread(export.stub_pid, slot_desc.tid) {
                return Err(PlatformError::InvalidArgument);
            }
            let shm = vcpu_shm_ptr.wrapping_add(slot_desc.index as usize);
            // SAFETY: `slot_desc.index < MAX_VCPU_THREADS` lies within `rw_shm`.
            let state = unsafe { raw_atomic(&raw const (*shm).state) }.load(Ordering::Acquire);
            if state == STATE_STUB_DEAD {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if state != STATE_STUB_READY && state != STATE_STUB_EXIT {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            let _ = thread_slots[expected_idx].set(StubThread {
                slot: slot_desc.index,
                tid: slot_desc.tid,
                shm,
                busy: AtomicBool::new(false),
                ready: AtomicBool::new(true),
                fp_owner: AtomicU32::new(0),
                // Conservative on live handover: Blue may have left arbitrary FP state in
                // the adopted vCPU threads.
                fp_is_default: AtomicBool::new(false),
                fp_dirty_from_guest: AtomicBool::new(true),
                sigsys_exits: AtomicU64::new(0),
                patched_exits: AtomicU64::new(0),
                ud_exits: AtomicU64::new(0),
                backoff: SpinBackoff::default(),
            });
        }

        // 8. Re-check stub liveness AFTER verifying all slots (prevents PID-recycling race).
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let imported_lifeline_ns = (ro_life_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ro_life_nsec as u64);
        let ut_on = has_kernel_fsgsbase() && self.config.patch_threshold != 0;
        let ut = ut_on.then(|| {
            let mut ut = Usertrap::default();
            ut.maps = parsed_ut_maps;
            Mutex::new(ut)
        });

        let stub = StubProcess {
            pid: export.stub_pid,
            space: SpaceId(0),
            is_child: false,
            // Staged: dropping before `activate` MUST NOT kill Blue's live stub.
            handover_state: AtomicU8::new(HANDOVER_STAGED),
            lifeline_ns: imported_lifeline_ns,
            ut,
            ut_threshold: self.config.patch_threshold,
            ut_index: Arc::clone(&self.ut_index),
            stub_base: export.stub_base,
            pidfd: Some(pidfd),
            reap_lock: Mutex::new(false),
            spin_tsc: ns_to_tsc(self.config.spin_ns),
            spin_adaptive: self.config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            mm_req_ptr,
            proc_shm_ptr,
            vcpu_shm_ptr,
            mm_lock: Mutex::new(MmInner {
                mm_seq: export.mm_seq,
                vcpu_bpf_initialized: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
                stub_gone: false,
            }),
            slot0_init_lock: Mutex::new(()),
            thread_slots,
            threads: AtomicU32::new(export.slots.len() as u32),
            pool: Mutex::new(ThreadPool { creating: false }),
            pool_cv: Condvar::new(),
            waiters: AtomicUsize::new(0),
            _mm_req: mm_req,
            _rw_shm: rw_shm,
            _mm_reply: mm_reply,
            _reply_fd: reply_fd,
            _mm_req_fd: mm_req_fd,
            _rw_shm_fd: rw_shm_fd,
            #[cfg(test)]
            fp_get_rpc_count: AtomicU64::new(0),
            #[cfg(test)]
            fp_set_rpc_count: AtomicU64::new(0),
        };

        Ok(StagedLiveSpace { stub })
    }

    /// Activate a [`StagedLiveSpace`] on Green after `Commit`.
    ///
    /// Takes teardown ownership, updates stub-RO spin/usertrap/lifeline config from Green,
    /// drains any stale `KICK_SIG` on every vCPU thread, issues a lightweight no-op MM RPC
    /// (`mprotect(0, 0, 0)`) to verify lock-step MM-thread liveness, and publishes a fresh
    /// [`SpaceId`].
    pub fn activate_live_space(
        &self,
        mut staged: StagedLiveSpace,
    ) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        staged.stub.space = id;
        if self.config.handover_lifeline_ns > 0 {
            staged.stub.lifeline_ns = self.config.handover_lifeline_ns;
        }
        let stub = Arc::new(staged.stub);
        // Green now owns teardown after `Commit`.
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_STAGED,
                HANDOVER_IDLE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }

        // Apply Green's spin/usertrap/lifeline settings to stub-RO `MmReqPage`.
        // Order the two lifeline volatile stores with a Release fence so the non-zero word
        // lands first; the `CMD_MPROTECT(0, 0, 0)` liveness RPC below immediately wakes
        // Thread 0 so its next sleep always reads the settled pair.
        let (life_sec, life_nsec) = ns_to_timespec(stub.lifeline_ns);
        let ut_on = stub.ut.is_some();
        // SAFETY: Green is now the sole writer of `MmReqPage` after `Commit`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).spin_tsc, stub.spin_tsc);
            core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).ut_on, u32::from(ut_on));
            if life_sec > 0 {
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_sec, life_sec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_nsec, life_nsec);
            } else {
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_nsec, life_nsec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*stub.mm_req_ptr).lifeline_tv_sec, life_sec);
            }
        }

        // Drain any stale `KICK_SIG (64)` left over from Blue on every vCPU thread.
        for t in stub.created_threads() {
            stub.rpc_drain_kick(t)?;
        }

        // Confirm MM thread is live and in lock-step with `mm_seq` via a zero-length mprotect.
        {
            let mut mm = stub.lock_mm();
            stub.mm_rpc_locked(&mut mm, CMD_MPROTECT, [0, 0, 0, 0, 0, 0], None)?;
        }

        self.spaces.insert(id, id.0 as usize, stub);
        Ok(id)
    }
}
