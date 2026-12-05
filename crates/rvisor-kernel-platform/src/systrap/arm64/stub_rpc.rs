//! Warden-to-stub shared-memory spin/futex waiting, MM RPCs, and per-slot
//! command RPCs for arm64 [`StubProcess`].

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::Regs;
use rvisor_kernel_arch::arm64::FpState;
use rvisor_kernel_core::{GuestRange, PlatformError, Prot, RegionId};

use super::super::common::{
    CMD_CLOSE, CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MMAP_FD, CMD_MMAP_INSTALL, CMD_MPROTECT,
    CMD_MPROTECT_BATCH, CMD_MUNMAP, CMD_RESUME, CMD_SET_FP, FUTEX_POLL_NS, INTERNAL_RPC_TIMEOUT_NS,
    KICK_DEADLINE_NS, MAX_MM_RANGE_RPC_LEN, STATE_STUB_DEAD, STATE_STUB_READY, STATE_WARDEN_CMD,
    SpinBackoff, decode_rpc_i64, decode_stub_dead_error, errno_to_platform_error,
    futex_wait_timeout, futex_wake_shared, monotonic_nanos, pidfd_exited, raw_atomic,
    send_fd_over_socket,
};
use super::abi::{FD_CACHE_BASE, FD_CACHE_SLOTS, PROTECT_BATCH_MAX, ProtectBatchEntry, ShmHeader};
use super::bpf::read_cntvct;
use super::stub::{
    CachedFd, MmInner, REGS_U64_LEN, Slot, SlotRun, StubExitMeta, StubMmapArgs, StubProcess,
};
use crate::host::OwnedFd;
use crate::ptrace::prot_to_linux;
use crate::sys;

impl StubProcess {
    pub(super) fn signal_cmd_to_stub(&self, index: u32, slot: Option<&Slot>) {
        self.slot_spin_hint(index)
            .store(self.peer_spins(slot.map(|s| &s.backoff)), Ordering::Relaxed);
        let hdr = self.slot_hdr(index);
        // SAFETY: `hdr` is a header page inside `shm_ptr`, mapped for the lifetime of `self`.
        let (state, stub_sleeping) = unsafe {
            (
                raw_atomic(&raw const (*hdr).state),
                raw_atomic(&raw const (*hdr).stub_sleeping),
            )
        };
        state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
        if stub_sleeping.load(Ordering::SeqCst) != 0 {
            futex_wake_shared(state, 1);
        }
    }

    /// Publish `next_seq` in RO `MmReqPage::mm_seq` (SeqCst) and wake MM thread only if sleeping.
    #[inline]
    pub(super) fn signal_mm_to_stub(&self, next_seq: u32) {
        // SAFETY: `ro_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        unsafe { raw_atomic(&raw const (*self.mm_req()).mm_spin_hint) }
            .store(self.peer_spins(Some(&self.mm_backoff)), Ordering::Relaxed);
        let seq = self.mm_req_seq();
        seq.store(next_seq, Ordering::SeqCst);
        if self.shm_mm_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(seq, 1);
        }
    }

    /// Stub-RO spin hint for the stub wait that mirrors the warden waiter `backoff`.
    pub(super) fn peer_spins(&self, backoff: Option<&SpinBackoff>) -> u32 {
        u32::from(
            !self.spin_adaptive
                || backoff.is_some_and(|b| b.peer_spins(read_cntvct(), self.spin_ticks)),
        )
    }

    /// Spin for up to `spin_ticks` until `done()`, unless `backoff` skips this wait.
    /// Only warden memory decides whether and how long the warden spins.
    pub(super) fn spin_until(&self, backoff: Option<&SpinBackoff>, mut done: impl FnMut() -> bool) {
        if self.spin_ticks == 0 || backoff.is_some_and(|b| !b.try_spin()) {
            return;
        }
        let t0 = read_cntvct();
        loop {
            for _ in 0..16 {
                core::hint::spin_loop();
                if done() {
                    if let Some(b) = backoff {
                        b.hit();
                    }
                    return;
                }
            }
            if read_cntvct().wrapping_sub(t0) >= self.spin_ticks {
                break;
            }
        }
        if let (true, Some(b)) = (self.spin_adaptive, backoff) {
            b.miss();
        }
    }

    /// Wait for the thread behind `hdr` to transition `state` to `expected` (spin-before-futex).
    /// `max_wait_ns = None` waits until the guest traps/kicks or the stub dies.
    pub(super) fn wait_for_state_inner(
        &self,
        hdr: *mut ShmHeader,
        expected: u32,
        max_wait_ns: Option<u64>,
        slot: Option<&Slot>,
    ) -> Result<(), PlatformError> {
        // SAFETY: `hdr` is a header page inside `shm_ptr`, mapped for the lifetime of `self`.
        let (state, warden_sleeping) = unsafe {
            (
                raw_atomic(&raw const (*hdr).state),
                raw_atomic(&raw const (*hdr).warden_sleeping),
            )
        };

        let cur = state.load(Ordering::Acquire);
        if cur == expected {
            return Ok(());
        }
        if cur == STATE_STUB_DEAD {
            let err = self.stub_dead_error(hdr);
            self.terminate_and_reap();
            return Err(err);
        }

        self.spin_until(slot.map(|s| &s.backoff), || {
            let s = state.load(Ordering::Acquire);
            s == expected || s == STATE_STUB_DEAD
        });

        // Futex sleep phase (Dekker-ordered against stub's stlr + dmb ish + ldr).
        let wait_start_ns = max_wait_ns.map(|_| monotonic_nanos());
        loop {
            let s = state.load(Ordering::Acquire);
            if s == expected {
                return Ok(());
            }
            if s == STATE_STUB_DEAD {
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let s2 = state.load(Ordering::SeqCst);
            if s2 == expected {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if s2 == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(state, s2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            let s3 = state.load(Ordering::Acquire);
            if s3 == expected {
                return Ok(());
            }
            if s3 == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(dead_err);
            }

            // Poll stub exit on BOTH `ETIMEDOUT` and `EINTR`, and unconditionally
            // wake the thread if our command is still unconsumed (`stub_sleeping = 0` defense).
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if let Some(slot) = slot {
                    // A dead vCPU process, or one that ignores a kick (a guest can block
                    // `KICK_SIG` with a hand-built `rt_sigreturn` frame), kills the space.
                    let kicked = slot.kicked_at.load(Ordering::Acquire);
                    if slot.exited()
                        || (max_wait_ns.is_none()
                            && kicked != 0
                            && monotonic_nanos().saturating_sub(kicked) >= KICK_DEADLINE_NS)
                    {
                        self.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                    }
                }
                if s3 == STATE_WARDEN_CMD {
                    futex_wake_shared(state, 1);
                }
            }

            // Unconditional deadline check regardless of `err` (`ETIMEDOUT`, `EINTR`,
            // `EAGAIN` from hostile SHM state toggling, or `0` from `FUTEX_WAKE` spam).
            if let (Some(limit_ns), Some(start_ns)) = (max_wait_ns, wait_start_ns)
                && monotonic_nanos().saturating_sub(start_ns) >= limit_ns
            {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Bounded internal RPC wait for Thread 0 (MM) to publish `shm.mm_ack_seq == expected_seq`.
    pub(super) fn wait_for_mm_ack(&self, expected_seq: u32) -> Result<(), PlatformError> {
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let sleeping = unsafe { raw_atomic(&raw const (*self.shm()).mm_warden_sleeping) };
        self.wait_for_ack(
            self.shm_mm_ack_seq(),
            sleeping,
            self.mm_req_seq(),
            expected_seq,
        )
    }

    /// Bounded internal RPC wait for a stub boot thread to publish `ack == expected_seq`,
    /// re-waking `request` on every poll even if a hostile guest cleared its sleeping flag.
    pub(super) fn wait_for_ack(
        &self,
        ack: &AtomicU32,
        warden_sleeping: &AtomicU32,
        request: &AtomicU32,
        expected_seq: u32,
    ) -> Result<(), PlatformError> {
        let state = self.global_state();
        let hdr = self.global_hdr();

        if ack.load(Ordering::Acquire) == expected_seq {
            return Ok(());
        }
        if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
            let err = self.stub_dead_error(hdr);
            self.terminate_and_reap();
            return Err(err);
        }

        self.spin_until(None, || {
            ack.load(Ordering::Acquire) == expected_seq
                || state.load(Ordering::Acquire) == STATE_STUB_DEAD
        });

        let wait_start_ns = monotonic_nanos();
        loop {
            let cur = ack.load(Ordering::Acquire);
            if cur == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let cur2 = ack.load(Ordering::SeqCst);
            if cur2 == expected_seq {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if state.load(Ordering::SeqCst) == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                let err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(err);
            }

            let err = futex_wait_timeout(ack, cur2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            if ack.load(Ordering::Acquire) == expected_seq {
                return Ok(());
            }
            if state.load(Ordering::Acquire) == STATE_STUB_DEAD {
                let dead_err = self.stub_dead_error(hdr);
                self.terminate_and_reap();
                return Err(dead_err);
            }

            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                futex_wake_shared(request, 1);
            }

            if monotonic_nanos().saturating_sub(wait_start_ns) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    pub(super) fn stub_dead_error(&self, hdr: *mut ShmHeader) -> PlatformError {
        // SAFETY: Stub wrote `stub_err` before publishing `STATE_STUB_DEAD`.
        let code = unsafe { core::ptr::read_volatile(&raw const (*hdr).stub_err) };
        decode_stub_dead_error(code)
    }

    /// Non-blocking check whether the stub has exited; reaps under `reap_lock` when `is_child`,
    /// or polls `pidfd` (`POLLIN`) when adopted (`!is_child`, where `wait4` would return `ECHILD`).
    pub(super) fn poll_stub_exited(&self) -> bool {
        let mut reaped = self
            .reap_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *reaped {
            return true;
        }
        if !self.is_child {
            let exited = self.pidfd.as_ref().is_none_or(pidfd_exited);
            if exited {
                *reaped = true;
            }
            return exited;
        }
        match sys::wait4(self.pid, sys::WNOHANG) {
            Ok((rc, _)) if rc == self.pid => {
                *reaped = true;
                true
            }
            Err(e) if e == Errno::ECHILD.raw() => {
                *reaped = true;
                true
            }
            _ => false,
        }
    }

    pub(super) fn write_resume_cmd(&self, slot: u32, guest_regs: &Regs) {
        let shm = self.slot_shm(slot);
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked waiting for a command.
        // `Regs` is `#[repr(C)]`, 288 bytes (36 × u64) with 8-byte alignment and zero padding;
        // word-wise volatile stores avoid copying `Regs` through a stack temporary and never
        // form a Rust reference to shared IPC memory.
        unsafe {
            let src = core::ptr::from_ref(guest_regs).cast::<u64>();
            let dst = (&raw mut (*shm).regs).cast::<u64>();
            for i in 0..REGS_U64_LEN {
                core::ptr::write_volatile(dst.add(i), *src.add(i));
            }
            core::ptr::write_volatile(&raw mut (*shm).hdr.cmd, CMD_RESUME);
        }
    }

    pub(super) fn read_exit_meta(&self, slot: u32) -> StubExitMeta {
        let shm = self.slot_shm(slot);
        // SAFETY: The vCPU thread published `STATE_STUB_EXIT` with Release semantics after
        // writing `regs` and `sig_*`; raw volatile reads avoid forming references over IPC memory.
        unsafe {
            StubExitMeta {
                exit_kind: core::ptr::read_volatile(&raw const (*shm).sig_exit_kind),
                signo: core::ptr::read_volatile(&raw const (*shm).sig_signo),
                code: core::ptr::read_volatile(&raw const (*shm).sig_code),
                arch: core::ptr::read_volatile(&raw const (*shm).sig_arch),
                addr: core::ptr::read_volatile(&raw const (*shm).sig_addr),
                esr: core::ptr::read_volatile(&raw const (*shm).sig_esr),
                errno: core::ptr::read_volatile(&raw const (*shm).sig_errno),
            }
        }
    }

    pub(super) fn read_exit_regs_into(&self, slot: u32, out: &mut Regs) {
        let shm = self.slot_shm(slot);
        // SAFETY: The vCPU thread published `STATE_STUB_EXIT` with Release semantics after
        // writing `regs`; `Regs` is `#[repr(C)]`, 36 × u64 with 8-byte alignment and zero
        // padding, so word-wise volatile loads copy straight into `out` without references
        // over IPC memory or intermediate stack buffers.
        unsafe {
            let src = (&raw const (*shm).regs).cast::<u64>();
            let dst = core::ptr::from_mut(out).cast::<u64>();
            for i in 0..REGS_U64_LEN {
                *dst.add(i) = core::ptr::read_volatile(src.add(i));
            }
        }
    }

    /// Submit one MM RPC (`mm_cmd` + args already written) and wait for its reply.
    pub(super) fn rpc_mm_submit_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        let next_seq = mm.mm_seq.wrapping_add(1);
        mm.mm_seq = next_seq;
        self.mm_reply().store(0, Ordering::SeqCst);
        self.signal_mm_to_stub(next_seq);
        let reply = self.wait_for_mm_reply();
        if self.spin_adaptive {
            self.mm_backoff.done(read_cntvct());
        }
        match reply? {
            0 => Ok(()),
            errno => Err(errno_to_platform_error(i32::from(errno))),
        }
    }

    /// Byte 0 of the reply memfd, which only the MM thread can write (`pwrite64`).
    pub(super) fn mm_reply(&self) -> &AtomicU32 {
        // SAFETY: `mm_reply` is a live, page-aligned shared mapping owned by `self`.
        unsafe { &*(self.mm_reply.addr as *const AtomicU32) }
    }

    /// Wait for the MM thread's reply byte (1 + errno), the only completion the warden
    /// trusts: guest vCPUs run concurrently and can forge everything in RW shm. The RW
    /// `mm_ack_seq` only wakes the warden. One RPC is in flight at a time under `mm_lock`,
    /// and a timeout kills the stub, so a late reply never lands on the next RPC.
    pub(super) fn wait_for_mm_reply(&self) -> Result<u8, PlatformError> {
        let reply = self.mm_reply();
        let done = || match reply.load(Ordering::Acquire) & 0xff {
            0 => None,
            b => Some((b - 1) as u8),
        };
        self.spin_until(Some(&self.mm_backoff), || done().is_some());
        if let Some(status) = done() {
            return Ok(status);
        }
        let ack = self.shm_mm_ack_seq();
        // SAFETY: `shm_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`.
        let sleeping = unsafe { raw_atomic(&raw const (*self.shm()).mm_warden_sleeping) };
        let start = monotonic_nanos();
        let mut woke = false;
        loop {
            sleeping.store(1, Ordering::SeqCst);
            let hint = ack.load(Ordering::SeqCst);
            if let Some(status) = done() {
                sleeping.store(0, Ordering::Release);
                return Ok(status);
            }
            if !woke {
                // A hostile guest may have cleared `mm_sleeping`.
                futex_wake_shared(self.mm_req_seq(), 1);
                woke = true;
            }
            let _ = futex_wait_timeout(ack, hint, FUTEX_POLL_NS);
            sleeping.store(0, Ordering::Release);
            if let Some(status) = done() {
                return Ok(status);
            }
            if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD {
                let err = self.stub_dead_error(self.global_hdr());
                self.terminate_and_reap();
                return Err(err);
            }
            if self.poll_stub_exited() {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if monotonic_nanos().saturating_sub(start) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Reset `mm_ack_seq` and write `cmd` + args into stub-RO `MmReqPage`.
    pub(super) fn rpc_mm_prepare_locked(&self, mm: &MmInner, cmd: u32, args: [u64; 6]) {
        self.shm_mm_ack_seq().store(mm.mm_seq, Ordering::Relaxed);
        let req = self.mm_req();
        // SAFETY: Caller holds `mm_lock`; Thread 0 is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*req).mm_cmd, cmd);
            core::ptr::write_volatile(&raw mut (*req).mm_arg0, args[0]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg1, args[1]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg2, args[2]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg3, args[3]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg4, args[4]);
            core::ptr::write_volatile(&raw mut (*req).mm_arg5, args[5]);
        }
    }

    /// Map `req`. A backing with a registry fd guard is sent to the stub once and kept at
    /// a warden-chosen cache fd; later maps of it skip `sendmsg`/`recvmsg`/`close`.
    pub(super) fn rpc_mmap_locked(
        &self,
        mm: &mut MmInner,
        req: StubMmapArgs,
        cache_key: Option<(RegionId, &Arc<OwnedFd>)>,
    ) -> Result<(), PlatformError> {
        let args = |fd: u64| [req.addr, req.len, req.prot, req.flags, req.offset, fd];
        let Some((region, guard)) = cache_key else {
            self.rpc_mm_prepare_locked(mm, CMD_MMAP, args(0));
            send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
            return self.rpc_mm_submit_locked(mm);
        };
        let hit = mm.fd_cache.iter().position(|e| {
            e.as_ref().is_some_and(|c| {
                c.region == region && c.fd.upgrade().is_some_and(|a| Arc::ptr_eq(&a, guard))
            })
        });
        if let Some(i) = hit {
            self.rpc_mm_prepare_locked(mm, CMD_MMAP_FD, args(FD_CACHE_BASE + i as u64));
            return self.rpc_mm_submit_locked(mm);
        }
        let i = self.evict_fd_cache_locked(mm)?;
        self.rpc_mm_prepare_locked(mm, CMD_MMAP_INSTALL, args(FD_CACHE_BASE + i as u64));
        send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
        match self.rpc_mm_submit_locked(mm) {
            Ok(()) => {
                mm.fd_cache[i] = Some(CachedFd {
                    region,
                    fd: Arc::downgrade(guard),
                });
                Ok(())
            }
            // `dup3` failed (the cache fd is above the stub's `RLIMIT_NOFILE`): map uncached.
            Err(PlatformError::Backend(e)) if e == Errno::EBADF.raw() => {
                self.rpc_mm_prepare_locked(mm, CMD_MMAP, args(0));
                send_fd_over_socket(self.parent_sock.as_raw_fd(), req.fd)?;
                self.rpc_mm_submit_locked(mm)
            }
            // `mmap` failed after `dup3`: close the fd so no untracked one pins the backing.
            Err(e) => {
                if !self.poll_stub_exited() {
                    let fd = FD_CACHE_BASE + i as u64;
                    self.rpc_mm_prepare_locked(mm, CMD_CLOSE, [0, 0, 0, 0, 0, fd]);
                    let _ = self.rpc_mm_submit_locked(mm);
                }
                Err(e)
            }
        }
    }

    /// Close dead cache entries and return a free slot, evicting round-robin when every
    /// entry is live (`dup3` replaces the evicted fd atomically).
    pub(super) fn evict_fd_cache_locked(&self, mm: &mut MmInner) -> Result<usize, PlatformError> {
        self.close_dead_fds_locked(mm)?;
        let i = match mm.fd_cache.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = mm.next_victim;
                mm.next_victim = (i + 1) % FD_CACHE_SLOTS;
                i
            }
        };
        mm.fd_cache[i] = None;
        Ok(i)
    }

    /// Close cache fds whose registry backing has been released, so the stub stops pinning it.
    pub(super) fn close_dead_fds_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        for i in 0..FD_CACHE_SLOTS {
            if mm.fd_cache[i]
                .as_ref()
                .is_some_and(|c| c.fd.strong_count() == 0)
            {
                mm.fd_cache[i] = None;
                self.rpc_mm_prepare_locked(
                    mm,
                    CMD_CLOSE,
                    [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                );
                self.rpc_mm_submit_locked(mm)?;
            }
        }
        Ok(())
    }

    pub(super) fn rpc_mm_range_locked(
        &self,
        mm: &mut MmInner,
        cmd: u32,
        mut addr: u64,
        mut rem: u64,
        prot: u64,
    ) -> Result<(), PlatformError> {
        // Always send at least one RPC: `activate_live_space` probes with `mprotect(0, 0, 0)`.
        let start = addr;
        loop {
            let chunk = rem.min(MAX_MM_RANGE_RPC_LEN);
            self.rpc_mm_prepare_locked(mm, cmd, [addr, chunk, prot, 0, 0, 0]);
            if let Err(err) = self.rpc_mm_submit_locked(mm) {
                // Earlier pieces succeeded: no caller may see that with the stub alive.
                if addr != start {
                    self.terminate_and_reap();
                }
                return Err(err);
            }
            rem -= chunk;
            if rem == 0 {
                return Ok(());
            }
            addr += chunk;
        }
    }

    pub(super) fn rpc_mprotect_locked(
        &self,
        mm: &mut MmInner,
        addr: u64,
        len: u64,
        prot: u64,
    ) -> Result<(), PlatformError> {
        self.rpc_mm_range_locked(mm, CMD_MPROTECT, addr, len, prot)
    }

    /// Apply a batch of validated `(GuestRange, Prot)` updates over as few MM RPCs
    /// as possible, capping each RPC at [`PROTECT_BATCH_MAX`] entries and
    /// [`MAX_MM_RANGE_RPC_LEN`] cumulative bytes so no single RPC risks tripping
    /// [`INTERNAL_RPC_TIMEOUT_NS`].
    pub(super) fn rpc_mprotect_batch_locked(
        &self,
        mm: &mut MmInner,
        ops: &[(GuestRange, Prot)],
    ) -> Result<(), PlatformError> {
        if ops.is_empty() {
            return Ok(());
        }
        if ops.len() == 1 {
            let (at, prot) = ops[0];
            return self.rpc_mprotect_locked(mm, at.start, at.len, prot_to_linux(prot) as u64);
        }

        let flush =
            |mm: &mut MmInner, count: usize, split_started: bool| -> Result<(), PlatformError> {
                if count == 0 {
                    return Ok(());
                }
                self.rpc_mm_prepare_locked(mm, CMD_MPROTECT_BATCH, [count as u64, 0, 0, 0, 0, 0]);
                if let Err(err) = self.rpc_mm_submit_locked(mm) {
                    if split_started {
                        self.terminate_and_reap();
                    }
                    return Err(err);
                }
                Ok(())
            };

        let req = self.mm_req();
        let mut batch_len = 0usize;
        let mut batch_bytes = 0u64;
        let mut split_in_progress = false;

        for &(at, prot) in ops {
            let linux_prot = prot_to_linux(prot) as u64;
            let mut addr = at.start;
            let mut rem = at.len;
            let is_split = at.len > MAX_MM_RANGE_RPC_LEN;
            loop {
                let chunk = rem.min(MAX_MM_RANGE_RPC_LEN);
                if batch_len == PROTECT_BATCH_MAX
                    || (batch_len > 0 && batch_bytes.saturating_add(chunk) > MAX_MM_RANGE_RPC_LEN)
                {
                    flush(mm, batch_len, split_in_progress)?;
                    batch_len = 0;
                    batch_bytes = 0;
                    split_in_progress = is_split && addr != at.start;
                }
                // SAFETY: Caller holds `mm_lock`; Thread 0 is parked waiting on `mm_req.mm_seq`,
                // and `batch_len < PROTECT_BATCH_MAX`.
                unsafe {
                    let dst = (&raw mut (*req).protect_batch)
                        .cast::<ProtectBatchEntry>()
                        .add(batch_len);
                    core::ptr::write_volatile(&raw mut (*dst).addr, addr);
                    core::ptr::write_volatile(&raw mut (*dst).len, chunk);
                    core::ptr::write_volatile(&raw mut (*dst).prot, linux_prot);
                }
                batch_len += 1;
                batch_bytes = batch_bytes.saturating_add(chunk);
                if is_split && addr != at.start {
                    split_in_progress = true;
                }
                rem -= chunk;
                if rem == 0 {
                    break;
                }
                addr += chunk;
            }
        }
        flush(mm, batch_len, split_in_progress)
    }

    pub(super) fn rpc_munmap_locked(
        &self,
        mm: &mut MmInner,
        addr: u64,
        len: u64,
    ) -> Result<(), PlatformError> {
        self.rpc_mm_range_locked(mm, CMD_MUNMAP, addr, len, 0)?;
        // Backings are released after their last unmap. The unmap already took effect, so a
        // failed close (stub already killed) is not its error.
        let _ = self.close_dead_fds_locked(mm);
        Ok(())
    }

    /// Issue one vCPU-thread command on `slot` and wait (bounded) for `STATE_STUB_READY`.
    pub(super) fn rpc_slot_cmd(&self, slot: u32, cmd: u32) -> Result<i64, PlatformError> {
        let hdr = self.slot_hdr(slot);
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*hdr).cmd, cmd);
            core::ptr::write_volatile(&raw mut (*hdr).rpc_ret, 0);
        }
        let s = self.slot_at(slot);
        self.signal_cmd_to_stub(slot, s.as_deref());
        let r = self.wait_for_state_inner(
            hdr,
            STATE_STUB_READY,
            Some(INTERNAL_RPC_TIMEOUT_NS),
            s.as_deref(),
        );
        if self.spin_adaptive
            && let Some(s) = &s
        {
            s.backoff.done(read_cntvct());
        }
        r?;
        // SAFETY: The vCPU thread published `STATE_STUB_READY` after writing `rpc_ret`.
        Ok(unsafe { core::ptr::read_volatile(&raw const (*hdr).rpc_ret) })
    }

    pub(super) fn rpc_get_fp_locked(
        &self,
        slot: u32,
        _run: &mut SlotRun,
    ) -> Result<FpState, PlatformError> {
        decode_rpc_i64(self.rpc_slot_cmd(slot, CMD_GET_FP)?)?;
        // SAFETY: The vCPU thread published `STATE_STUB_READY` after writing `fp_buf`.
        let fp_bytes =
            unsafe { core::ptr::read_volatile(&raw const (*self.slot_shm(slot)).fp_buf) };
        Ok(FpState::from_le_bytes(&fp_bytes))
    }

    pub(super) fn rpc_set_fp_locked(
        &self,
        slot: u32,
        _run: &mut SlotRun,
        fp: &FpState,
    ) -> Result<(), PlatformError> {
        let mut sanitized = *fp;
        sanitized._reserved = [0; 2];
        // SAFETY: Caller holds `slot.run` and the vCPU thread is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(
                &raw mut (*self.slot_shm(slot)).fp_buf,
                sanitized.to_le_bytes(),
            );
        }
        decode_rpc_i64(self.rpc_slot_cmd(slot, CMD_SET_FP)?)?;
        Ok(())
    }

    pub(super) fn rpc_drain_kick_locked(
        &self,
        slot: u32,
        _run: &mut SlotRun,
    ) -> Result<(), PlatformError> {
        self.rpc_slot_cmd(slot, CMD_DRAIN_KICK).map(|_| ())
    }
}
