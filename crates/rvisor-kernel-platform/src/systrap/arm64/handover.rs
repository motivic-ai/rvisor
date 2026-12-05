//! Live stub handover (Blue -> Green): wire format, deterministic ABI digest
//! (backed by `sha2::Sha256`), `/proc/<pid>/maps` verification, and
//! [`SeccompTrapPlatform`] export/import/activation methods.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_SHARED, PROT_READ, PROT_WRITE};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::{PlatformError, SpaceId, VcpuId};

use super::super::common::{
    AbiHasher, CMD_CLOSE, CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MMAP_FD, CMD_MMAP_INSTALL,
    CMD_MPROTECT, CMD_MPROTECT_BATCH, CMD_MUNMAP, CMD_RESUME, CMD_SET_FP, EXIT_FAULT, EXIT_KICKED,
    EXIT_SIGNAL, EXIT_SYSCALL, LIVE_STUB_ARCH_ARM64, LIVE_STUB_EXPORT_MAGIC,
    LIVE_STUB_EXPORT_VERSION, LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubSlotV1, STATE_BOOTING,
    STATE_STUB_DEAD, STATE_STUB_EXIT, STATE_STUB_READY, STATE_STUB_RUNNING, STATE_WARDEN_CMD,
    SharedMapping, SockFilter, SpinBackoff, dup_cloexec_std, errno_to_platform_error,
    ns_to_timespec, parse_pidfd_pid, pidfd_exited, raw_atomic, raw_atomic_u64, stat_regular_fd,
    verify_adopted_vcpu_process, verify_socket_fd,
};
use super::abi::{
    ALTSTACK_STRIDE, ALTSTACKS_OFFSET, EXIT_NOTIF_SYSCALL, FD_CACHE_BASE, FD_CACHE_SLOTS,
    HANDOVER_ABORTING, HANDOVER_COMMITTED, HANDOVER_DESTROYING, HANDOVER_EXPORTING,
    HANDOVER_FENCED, HANDOVER_IDLE, HANDOVER_STAGED, KICK_SIG, MAX_VCPU_SLOTS, MM_REPLY_SIZE,
    MM_REQ_OFFSET, MM_REQ_SIZE, MmReqPage, NOTIF_TOKEN_NONE, PROTECT_BATCH_MAX, RO_SIZE,
    SHM_GLOBAL_SIZE, SHM_OFFSET, SHM_SIZE, SLOT_RO_OFFSET, SLOT_RO_STRIDE, SLOT_SHM_OFFSET,
    SLOT_SHM_STRIDE, SLOT0_SPAWN_SEQ, STUB_BASE_STEP, STUB_CODE_OFFSET, STUB_CODE_SIZE,
    STUB_REGION_SIZE, STUB_REPLY_FD, STUB_RESERVED_START, STUB_SOCK_FD, ShmControl, SlotRo,
    TRAP_DATA_NEG_514, TRAP_DATA_NEG_516, TRAP_DATA_NORMAL, TRAP_DATA_ZERO_514, TRAP_DATA_ZERO_516,
};
use super::bpf::{
    build_mm_bpf, build_noclone_bpf, build_vcpu_bpf, spin_ns_to_ticks, stub_section_offsets,
};
use super::platform::SeccompTrapPlatform;
use super::stub::{MmInner, Slot, SlotRun, SlotTable, StubProcess};
use super::stub_asm::{__rvisor_arm64_stub_code_end, __rvisor_arm64_stub_code_start};
use crate::host::OwnedFd;
use crate::sys;

/// Exact number of file descriptors transferred per live arm64 stub space.
pub const LIVE_STUB_FD_COUNT: usize = 6;

pub(super) const LIVE_STUB_EXPORT_HEADER_LEN: usize = 96;

/// Platform-owned wire metadata describing one live arm64 `SeccompTrapPlatform`
/// address space exported for Blue -> Green warden handover.
///
/// Accompanied by exactly [`LIVE_STUB_FD_COUNT`] (`6`) file descriptors sent over
/// `SCM_RIGHTS`, indexed by `*_idx` (`pidfd`, `parent_sock`, `ro_fd`, `shm_fd`,
/// `reply_fd`, `notif_fd`). Slot `pidfd`s are reopened and verified by Green.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveStubExportV1 {
    pub version: u16,
    pub arch: u8,
    pub stub_abi_digest: [u8; 32],
    pub old_space_id: u64,
    pub stub_pid: i32,
    pub stub_base: u64,
    pub mm_seq: u32,
    pub spawn_seq: u32,
    pub lifeline_mode: u8,
    pub pidfd_idx: u32,
    pub parent_sock_idx: u32,
    pub ro_fd_idx: u32,
    pub shm_fd_idx: u32,
    pub reply_fd_idx: u32,
    pub notif_fd_idx: u32,
    pub slots: Vec<LiveStubSlotV1>,
}

impl LiveStubExportV1 {
    /// Deterministically serialize this descriptor into a little-endian byte buffer.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(LIVE_STUB_EXPORT_HEADER_LEN + self.slots.len() * 8);
        out.extend_from_slice(&LIVE_STUB_EXPORT_MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.push(self.arch);
        out.push(self.lifeline_mode);
        out.extend_from_slice(&self.stub_abi_digest);
        out.extend_from_slice(&self.old_space_id.to_le_bytes());
        out.extend_from_slice(&self.stub_pid.to_le_bytes());
        out.extend_from_slice(&self.mm_seq.to_le_bytes());
        out.extend_from_slice(&self.stub_base.to_le_bytes());
        out.extend_from_slice(&self.spawn_seq.to_le_bytes());
        out.extend_from_slice(&self.pidfd_idx.to_le_bytes());
        out.extend_from_slice(&self.parent_sock_idx.to_le_bytes());
        out.extend_from_slice(&self.ro_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.shm_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.reply_fd_idx.to_le_bytes());
        out.extend_from_slice(&self.notif_fd_idx.to_le_bytes());
        out.extend_from_slice(&(self.slots.len() as u32).to_le_bytes());
        debug_assert_eq!(out.len(), LIVE_STUB_EXPORT_HEADER_LEN);
        for slot in &self.slots {
            out.extend_from_slice(&slot.index.to_le_bytes());
            out.extend_from_slice(&slot.tid.to_le_bytes());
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
        let lifeline_mode = bytes[7];
        let mut stub_abi_digest = [0u8; 32];
        stub_abi_digest.copy_from_slice(&bytes[8..40]);
        let old_space_id = read_u64(40);
        let stub_pid = read_i32(48);
        let mm_seq = read_u32(52);
        let stub_base = read_u64(56);
        let spawn_seq = read_u32(64);
        let pidfd_idx = read_u32(68);
        let parent_sock_idx = read_u32(72);
        let ro_fd_idx = read_u32(76);
        let shm_fd_idx = read_u32(80);
        let reply_fd_idx = read_u32(84);
        let notif_fd_idx = read_u32(88);
        let slot_count = read_u32(92) as usize;
        if slot_count == 0 || slot_count as u64 > MAX_VCPU_SLOTS || spawn_seq == 0 {
            return Err(PlatformError::InvalidArgument);
        }
        let expected_len = LIVE_STUB_EXPORT_HEADER_LEN
            .checked_add(
                slot_count
                    .checked_mul(8)
                    .ok_or(PlatformError::InvalidArgument)?,
            )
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
        Ok(Self {
            version,
            arch,
            stub_abi_digest,
            old_space_id,
            stub_pid,
            stub_base,
            mm_seq,
            spawn_seq,
            lifeline_mode,
            pidfd_idx,
            parent_sock_idx,
            ro_fd_idx,
            shm_fd_idx,
            reply_fd_idx,
            notif_fd_idx,
            slots,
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
    /// Activate this staged space on `platform` after `Commit`, registering `notif_fd`,
    /// draining any stale `KICK_SIG`, confirming MM-thread liveness, and returning its
    /// freshly allocated [`SpaceId`].
    pub fn activate(self, platform: &SeccompTrapPlatform) -> Result<SpaceId, PlatformError> {
        platform.activate_live_space(self)
    }

    /// Return the OS PID of the staged stub process.
    pub fn stub_pid(&self) -> i32 {
        self.stub.pid
    }
}

/// Deterministic SHA-256 digest of the sealed arm64 stub code bytes, layout constants,
/// command/state/exit opcodes, and BPF templates.
pub fn stub_abi_digest() -> [u8; 32] {
    static DIGEST: OnceLock<[u8; 32]> = OnceLock::new();
    *DIGEST.get_or_init(|| {
        let mut h = AbiHasher::new();
        h.update(b"rvisor-arm64-systrap-abi-v1");
        let start = (&raw const __rvisor_arm64_stub_code_start) as usize;
        let end = (&raw const __rvisor_arm64_stub_code_end) as usize;
        let len = end - start;
        // SAFETY: `start..end` is immutable `.text` embedded in this binary.
        let code_slice = unsafe { core::slice::from_raw_parts(start as *const u8, len) };
        h.update_u64(len as u64);
        h.update(code_slice);

        let (entry_off, mm_off, vcpu_off, end_off) = stub_section_offsets();
        for v in [
            entry_off,
            mm_off,
            vcpu_off,
            end_off,
            STUB_CODE_OFFSET,
            STUB_CODE_SIZE,
            MM_REQ_OFFSET,
            MM_REQ_SIZE as u64,
            SLOT_RO_OFFSET,
            SLOT_RO_STRIDE,
            RO_SIZE as u64,
            SHM_OFFSET,
            SHM_GLOBAL_SIZE as u64,
            SLOT_SHM_OFFSET,
            SLOT_SHM_STRIDE,
            SHM_SIZE as u64,
            ALTSTACKS_OFFSET,
            ALTSTACK_STRIDE,
            MAX_VCPU_SLOTS,
            STUB_REGION_SIZE,
            MM_REPLY_SIZE as u64,
            STUB_SOCK_FD as u64,
            STUB_REPLY_FD as u64,
            FD_CACHE_BASE,
            FD_CACHE_SLOTS as u64,
            core::mem::offset_of!(MmReqPage, protect_batch) as u64,
            PROTECT_BATCH_MAX as u64,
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
            CMD_MMAP_INSTALL,
            CMD_MMAP_FD,
            CMD_CLOSE,
            CMD_MPROTECT_BATCH,
            EXIT_SYSCALL,
            EXIT_FAULT,
            EXIT_SIGNAL,
            EXIT_KICKED,
            EXIT_NOTIF_SYSCALL,
            TRAP_DATA_NORMAL,
            TRAP_DATA_NEG_514,
            TRAP_DATA_ZERO_514,
            TRAP_DATA_NEG_516,
            TRAP_DATA_ZERO_516,
            KICK_SIG as u32,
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
        let (vf, vlen) = build_vcpu_bpf(0, vcpu_off as u32, end_off as u32);
        let (mf, mlen) = build_mm_bpf(0, mm_off as u32, vcpu_off as u32);
        let (nf, nlen) = build_noclone_bpf(0, vcpu_off as u32, end_off as u32);
        hash_filters(&mut h, &vf, vlen);
        hash_filters(&mut h, &mf, mlen);
        hash_filters(&mut h, &nf, nlen);
        h.finalize()
    })
}

pub(super) fn verify_stub_proc_maps(
    pid: i32,
    stub_base: u64,
    ro_ino: u64,
    shm_ino: u64,
) -> Result<(), PlatformError> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps"))
        .map_err(|_| PlatformError::InvalidArgument)?;
    let code_start = stub_base + STUB_CODE_OFFSET;
    let code_end = code_start + STUB_CODE_SIZE;
    let ro_start = stub_base + MM_REQ_OFFSET;
    let ro_end = ro_start + RO_SIZE as u64;
    let shm_start = stub_base + SHM_OFFSET;
    let shm_end = shm_start + SHM_SIZE as u64;

    let mut found_code = false;
    let mut found_ro = false;
    let mut found_shm = false;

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
        } else if start == ro_start && end == ro_end && perms == "r--s" && off == 0 && ino == ro_ino
        {
            found_ro = true;
        } else if start == shm_start
            && end == shm_end
            && perms == "rw-s"
            && off == 0
            && ino == shm_ino
        {
            found_shm = true;
        }
    }

    if found_code && found_ro && found_shm {
        Ok(())
    } else {
        Err(PlatformError::InvalidArgument)
    }
}

impl SeccompTrapPlatform {
    /// Export a live address space from Blue for Blue -> Green warden handover.
    ///
    /// Fences the space (`map`/`protect`/`unmap`/`run`/`bind_slot`/`get_fp_state`/
    /// `destroy_address_space` and cross-space FP pulls from this space return `EBUSY`),
    /// unregisters `notif_fd` from Blue's `NotifWatcher`, adopts any pending slot 0,
    /// evicts the stub backing-fd cache via `CMD_CLOSE`, verifies every live slot is
    /// parked with even `run_gen`, and duplicates the 6 stub descriptors (`pidfd`,
    /// `parent_sock`, `ro_fd`, `shm_fd`, `reply_fd`, `notif_fd`) while keeping Blue's
    /// originals alive so [`Self::abort_space_handoff`] can roll back cleanly.
    ///
    /// If export fails after `notif_fd` has been unregistered and rollback fails to
    /// re-register `notif_fd`, the space stays fenced (`EBUSY`) so Blue cannot resume
    /// with broken `USER_NOTIF`; the caller should retry [`Self::abort_space_handoff`]
    /// (not [`Self::commit_space_handoff`]).
    pub fn export_space_live(
        &self,
        space: SpaceId,
    ) -> Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.lifeline_ns == 0 || stub.pidfd.is_none() || stub.notif_fd.is_none() {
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

        let mut notif_unregistered = false;

        let res: Result<(LiveStubExportV1, Vec<std::os::fd::OwnedFd>), PlatformError> = (|| {
            let mut mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Adopt pending slot 0 so Green always sees `slot0_pending == false`.
            if mm.slot0_pending {
                mm.slot0_pending = false;
                stub.adopt_kicked_locked(SLOT0_SPAWN_SEQ, 0, false)?;
                let mut table = stub
                    .slots
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                debug_assert!(table.slots.len() == 1);
                table.free.push(0);
            }

            // Verify every live slot is parked (`try_lock`, even `run_gen`, alive) BEFORE
            // unregistering `notif_fd` or evicting `fd_cache`. Because `handover_state` is
            // already `Exporting` (`!= Idle`), no concurrent `run()`, `bind_slot()`, or
            // `CMD_GET_FP` can enter any slot after these checks pass.
            let slots_snapshot = stub.all_slots();
            let mut exported_slots = Vec::with_capacity(slots_snapshot.len());
            for slot in &slots_snapshot {
                let _run_guard = match slot.run.try_lock() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                    }
                };
                let run_gen = stub.slot_run_gen(slot.index).load(Ordering::Acquire);
                if (run_gen & 1) != 0 {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                if slot.exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                exported_slots.push(LiveStubSlotV1 {
                    index: slot.index,
                    tid: slot.tid,
                });
            }

            if stub.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Unregister notif_fd from Blue's watcher only after slot/liveness checks pass.
            stub.unregister_notif();
            notif_unregistered = true;

            // Evict every occupied entry in the stub fd cache so Green starts clean.
            for i in 0..FD_CACHE_SLOTS {
                if mm.fd_cache[i].take().is_some() {
                    stub.rpc_mm_prepare_locked(
                        &mm,
                        CMD_CLOSE,
                        [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                    );
                    stub.rpc_mm_submit_locked(&mut mm)?;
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
            let notif_raw = stub
                .notif_fd
                .as_ref()
                .ok_or(PlatformError::Unsupported)?
                .as_raw_fd();

            let fds = vec![
                dup_cloexec_std(pidfd_raw)?,
                dup_cloexec_std(stub.parent_sock.as_raw_fd())?,
                dup_cloexec_std(stub._ro_fd.as_raw_fd())?,
                dup_cloexec_std(stub._shm_fd.as_raw_fd())?,
                dup_cloexec_std(stub._reply_fd.as_raw_fd())?,
                dup_cloexec_std(notif_raw)?,
            ];

            let export = LiveStubExportV1 {
                version: LIVE_STUB_EXPORT_VERSION,
                arch: LIVE_STUB_ARCH_ARM64,
                stub_abi_digest: stub_abi_digest(),
                old_space_id: space.0,
                stub_pid: stub.pid,
                stub_base: stub.stub_base,
                mm_seq: mm.mm_seq,
                spawn_seq: mm.spawn_seq,
                lifeline_mode: LIVE_STUB_LIFELINE_SOCKET_PEEK,
                pidfd_idx: 0,
                parent_sock_idx: 1,
                ro_fd_idx: 2,
                shm_fd_idx: 3,
                reply_fd_idx: 4,
                notif_fd_idx: 5,
                slots: exported_slots,
            };
            Ok((export, fds))
        })(
        );

        if res.is_ok() {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
        } else if !notif_unregistered {
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        } else if let Some(ref notif_fd) = stub.notif_fd
            && let Ok(token) = stub
                .notif_watcher
                .register(Arc::clone(notif_fd), Arc::downgrade(&stub))
        {
            stub.notif_token.store(token, Ordering::Release);
            stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
        } else {
            // Rollback failed to re-register `notif_fd`: keep the space Fenced rather than
            // returning to `Idle` with `NOTIF_TOKEN_NONE`.
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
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
        // Always clear any vCPU bindings/live-FP pointers referring to `space`, even if
        // a concurrent `destroy_address_space` removed the map entry after `HANDOVER_COMMITTED`.
        let bound: Vec<VcpuId> = stub
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_vcpu
            .keys()
            .copied()
            .collect();
        for vcpu in bound {
            let Ok(state) = self.get_vcpu(vcpu) else {
                continue;
            };
            {
                let mut vi = state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if vi.live.is_some_and(|(s, _)| s == space) {
                    vi.live = None;
                    state.live_space.store(0, Ordering::Release);
                }
            }
            let mut binding = state
                .binding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            binding.spaces.retain(|&s| s != space);
            if binding.last.as_ref().is_some_and(|(s, _)| *s == space) {
                binding.last = None;
            }
        }
        drop(removed);
        Ok(())
    }

    /// Roll back a fenced live handover on Blue before `Commit`: re-register `notif_fd`
    /// with Blue's `NotifWatcher` and clear the fence so Blue can resume running `space`.
    pub fn abort_space_handoff(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub
            .handover_state
            .compare_exchange(
                HANDOVER_FENCED,
                HANDOVER_ABORTING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PlatformError::InvalidArgument);
        }
        let Some(ref notif_fd) = stub.notif_fd else {
            stub.handover_state
                .store(HANDOVER_FENCED, Ordering::Release);
            return Err(PlatformError::InvalidArgument);
        };
        match stub
            .notif_watcher
            .register(Arc::clone(notif_fd), Arc::downgrade(&stub))
        {
            Ok(token) => {
                stub.notif_token.store(token, Ordering::Release);
                stub.handover_state.store(HANDOVER_IDLE, Ordering::Release);
                Ok(())
            }
            Err(e) => {
                stub.handover_state
                    .store(HANDOVER_FENCED, Ordering::Release);
                Err(e)
            }
        }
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
            || export.arch != LIVE_STUB_ARCH_ARM64
            || export.lifeline_mode != LIVE_STUB_LIFELINE_SOCKET_PEEK
            || export.stub_abi_digest != stub_abi_digest()
            || export.stub_pid <= 0
            || export.spawn_seq == 0
            || export.slots.is_empty()
            || export.slots.len() as u64 > MAX_VCPU_SLOTS
        {
            return Err(PlatformError::InvalidArgument);
        }
        if !ARM64_LAYOUT
            .stub_reserved
            .contains_range(export.stub_base, STUB_REGION_SIZE)
            || !(export.stub_base - STUB_RESERVED_START).is_multiple_of(STUB_BASE_STEP)
        {
            return Err(PlatformError::InvalidAddress);
        }
        if fds.len() != LIVE_STUB_FD_COUNT {
            return Err(PlatformError::InvalidArgument);
        }

        let indices = [
            export.pidfd_idx,
            export.parent_sock_idx,
            export.ro_fd_idx,
            export.shm_fd_idx,
            export.reply_fd_idx,
            export.notif_fd_idx,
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
        let ro_fd = slots_fd[export.ro_fd_idx as usize].take().unwrap();
        let shm_fd = slots_fd[export.shm_fd_idx as usize].take().unwrap();
        let reply_fd = slots_fd[export.reply_fd_idx as usize].take().unwrap();
        let notif_fd = slots_fd[export.notif_fd_idx as usize].take().unwrap();

        // 1. Validate pidfd identity and liveness.
        if parse_pidfd_pid(pidfd.as_raw_fd())? != export.stub_pid {
            return Err(PlatformError::InvalidArgument);
        }
        if pidfd_exited(&pidfd) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        // 2. Validate socket and seccomp user-notif fd types.
        verify_socket_fd(parent_sock.as_raw_fd())?;
        let notif_link = std::fs::read_link(format!("/proc/self/fd/{}", notif_fd.as_raw_fd()))
            .map_err(|_| PlatformError::InvalidArgument)?;
        if notif_link.to_string_lossy() != "anon_inode:seccomp notify" {
            return Err(PlatformError::InvalidArgument);
        }

        // 3. Validate memfd sizes, types, and exact `/proc/<stub_pid>/maps` inodes/offsets.
        let ro_ino = stat_regular_fd(ro_fd.as_raw_fd(), RO_SIZE)?;
        let shm_ino = stat_regular_fd(shm_fd.as_raw_fd(), SHM_SIZE)?;
        let _reply_ino = stat_regular_fd(reply_fd.as_raw_fd(), MM_REPLY_SIZE)?;
        verify_stub_proc_maps(export.stub_pid, export.stub_base, ro_ino, shm_ino)?;

        // 4. Map reply, RO, and SHM memfds RW (`MAP_SHARED`).
        let mm_reply = SharedMapping::new(&reply_fd, MM_REPLY_SIZE)?;
        // SAFETY: `ro_fd` was verified to be a regular file of exact size `RO_SIZE`.
        let ro_raw = unsafe {
            sys::mmap(
                0,
                RO_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                ro_fd.as_raw_fd(),
                0,
            )
        }
        .map_err(errno_to_platform_error)?;

        // SAFETY: `shm_fd` was verified to be a regular file of exact size `SHM_SIZE`.
        let shm_raw = match unsafe {
            sys::mmap(
                0,
                SHM_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
                MAP_SHARED as usize,
                shm_fd.as_raw_fd(),
                0,
            )
        } {
            Ok(ptr) => ptr,
            Err(e) => {
                // SAFETY: Clean up `ro_raw` on partial failure.
                unsafe {
                    let _ = sys::munmap(ro_raw, RO_SIZE);
                }
                return Err(errno_to_platform_error(e));
            }
        };

        let unmap_both = || {
            // SAFETY: Both mappings were created above and are not yet owned by `StubProcess`.
            unsafe {
                let _ = sys::munmap(shm_raw, SHM_SIZE);
                let _ = sys::munmap(ro_raw, RO_SIZE);
            }
        };

        // 5. Cross-check shared-memory and stub-RO headers using raw volatile/atomic reads.
        let mm_req_ptr = ro_raw as *const MmReqPage;
        let shm_ptr = shm_raw as *const ShmControl;
        // SAFETY: Both pointers are page-aligned live mappings of `RO_SIZE`/`SHM_SIZE`.
        let (shm_stub_base, ro_mm_seq, ro_spawn_seq, ro_stub_pid, ro_life_sec, ro_life_nsec) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*shm_ptr).hdr.stub_base),
                raw_atomic(&raw const (*mm_req_ptr).mm_seq).load(Ordering::Acquire),
                raw_atomic(&raw const (*mm_req_ptr).spawn_seq).load(Ordering::Acquire),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).stub_pid),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_sec),
                core::ptr::read_volatile(&raw const (*mm_req_ptr).lifeline_tv_nsec),
            )
        };
        if shm_stub_base != export.stub_base
            || ro_mm_seq != export.mm_seq
            || ro_spawn_seq != export.spawn_seq
            || ro_stub_pid != export.stub_pid as u32
            || ro_life_sec < 0
            || !(0..1_000_000_000).contains(&ro_life_nsec)
            || (ro_life_sec == 0 && ro_life_nsec == 0)
        {
            unmap_both();
            return Err(PlatformError::InvalidArgument);
        }

        // 6. Reopen and verify every slot's `pidfd` and check even `SlotRo.run_gen`.
        let mut adopted_slots = Vec::with_capacity(export.slots.len());
        let mut seen_tids = Vec::with_capacity(export.slots.len());
        for (expected_idx, slot_desc) in export.slots.iter().enumerate() {
            if slot_desc.index != expected_idx as u32
                || slot_desc.tid <= 0
                || seen_tids.contains(&slot_desc.tid)
            {
                unmap_both();
                return Err(PlatformError::InvalidArgument);
            }
            seen_tids.push(slot_desc.tid);
            let Some(slot_pidfd) = verify_adopted_vcpu_process(export.stub_pid, slot_desc.tid)
            else {
                unmap_both();
                return Err(PlatformError::InvalidArgument);
            };
            let slot_ro_ptr = (ro_raw as *const u8)
                .wrapping_add(MM_REQ_SIZE + (slot_desc.index as usize) * SLOT_RO_STRIDE as usize)
                .cast::<SlotRo>();
            // SAFETY: `slot_desc.index < MAX_VCPU_SLOTS` lies within `ro_raw..+RO_SIZE`.
            let run_gen = unsafe { raw_atomic_u64(&raw const (*slot_ro_ptr).run_gen) }
                .load(Ordering::Acquire);
            if (run_gen & 1) != 0 {
                unmap_both();
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            adopted_slots.push(Arc::new(Slot {
                index: slot_desc.index,
                tid: slot_desc.tid,
                pidfd: slot_pidfd,
                kicked_at: AtomicU64::new(0),
                run: Mutex::new(SlotRun {
                    fp_owner: None,
                    fp_is_zero: false,
                    fp_dirty_from_guest: true,
                    run_gen,
                }),
                notif_mu: Mutex::new(()),
                backoff: SpinBackoff::default(),
            }));
        }

        // 7. Re-check stub liveness AFTER reopening all slot pidfds (prevents PID-recycling race).
        if pidfd_exited(&pidfd) {
            unmap_both();
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let imported_lifeline_ns = (ro_life_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ro_life_nsec as u64);
        let free_slots: Vec<u32> = (0..adopted_slots.len() as u32).collect();

        let stub = StubProcess {
            pid: export.stub_pid,
            stub_base: export.stub_base,
            is_child: false,
            // Staged: dropping before `activate` MUST NOT kill Blue's live stub.
            handover_state: AtomicU8::new(HANDOVER_STAGED),
            lifeline_ns: imported_lifeline_ns,
            pidfd: Some(pidfd),
            reap_lock: Mutex::new(false),
            slot0_unadopted: AtomicBool::new(false),
            notif_watcher: self.notif_watcher.shared(),
            notif_token: AtomicU64::new(NOTIF_TOKEN_NONE),
            notif_fd: Some(Arc::new(notif_fd)),
            spin_ticks: spin_ns_to_ticks(self.config.spin_ns),
            spin_adaptive: self.config.adaptive,
            mm_backoff: SpinBackoff::default(),
            parent_sock,
            _ro_fd: ro_fd,
            ro_ptr: ro_raw as *mut u8,
            _shm_fd: shm_fd,
            shm_ptr: shm_raw as *mut u8,
            mm_reply,
            _reply_fd: reply_fd,
            mm_lock: Mutex::new(MmInner {
                mm_seq: export.mm_seq,
                spawn_seq: export.spawn_seq,
                slot0_pending: false,
                fd_cache: (0..FD_CACHE_SLOTS).map(|_| None).collect(),
                next_victim: 0,
            }),
            slots: Mutex::new(SlotTable {
                slots: adopted_slots,
                by_vcpu: HashMap::new(),
                free: free_slots,
            }),
        };

        Ok(StagedLiveSpace { stub })
    }

    /// Activate a [`StagedLiveSpace`] on Green after `Commit`.
    ///
    /// Takes teardown ownership, updates stub-RO spin/lifeline config from Green,
    /// registers `notif_fd` with Green's `NotifWatcher`, drains any stale `KICK_SIG`
    /// on every slot, issues a lightweight no-op MM RPC (`mprotect(0, 0, 0)`) to verify
    /// lock-step MM-thread liveness, and publishes a fresh [`SpaceId`].
    pub fn activate_live_space(
        &self,
        mut staged: StagedLiveSpace,
    ) -> Result<SpaceId, PlatformError> {
        drop(self.dying.sweep(None));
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

        // Apply Green's spin/lifeline settings to stub-RO `MmReqPage`.
        // Order the two volatile stores with a Release fence so the non-zero field lands first.
        // Because `OFF_MM_LIFELINE_TS` (0x48) is 8-byte rather than 16-byte aligned, the stub's
        // `ldp` is not single-copy atomic across both words; the `CMD_MPROTECT(0, 0, 0)` liveness
        // RPC issued right below immediately wakes the MM thread so its next sleep always reads
        // the settled pair.
        let req = stub.mm_req();
        let (life_sec, life_nsec) = ns_to_timespec(stub.lifeline_ns);
        // SAFETY: Green is now the sole writer of `MmReqPage` after `Commit`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).spin_ticks, stub.spin_ticks);
            if life_sec > 0 {
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_sec, life_sec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_nsec, life_nsec);
            } else {
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_nsec, life_nsec);
                core::sync::atomic::fence(Ordering::Release);
                core::ptr::write_volatile(&raw mut (*req).lifeline_tv_sec, life_sec);
            }
            raw_atomic(&raw const (*req).mm_spin_hint)
                .store(u32::from(!stub.spin_adaptive), Ordering::Relaxed);
        }

        let notif_fd = stub
            .notif_fd
            .as_ref()
            .ok_or(PlatformError::InvalidArgument)?;
        let token = self
            .notif_watcher
            .shared()
            .register(Arc::clone(notif_fd), Arc::downgrade(&stub))?;
        stub.notif_token.store(token, Ordering::Release);

        // Drain any stale `KICK_SIG (64)` left over from Blue on every slot.
        for slot in stub.all_slots() {
            let mut run = slot
                .run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_drain_kick_locked(slot.index, &mut run)?;
        }

        // Confirm MM thread is live and in lock-step with `mm_seq` via a zero-length mprotect.
        {
            let mut mm = stub
                .mm_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            stub.rpc_mprotect_locked(&mut mm, 0, 0, 0)?;
        }

        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces.insert(id, id.0 as usize, stub);
        Ok(id)
    }
}
