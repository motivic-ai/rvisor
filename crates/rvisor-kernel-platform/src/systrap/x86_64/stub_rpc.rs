//! Warden <-> x86-64 stub shared-memory RPC protocol (spin-then-futex waits,
//! guest resume/exit register marshaling, MM RPCs, and FP/kick commands).

use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::x86_64::{USER_CS, USER_DS, UserRegs, eflags};
use rvisor_kernel_core::{PlatformError, RegionId};

use super::super::common::{
    CMD_DRAIN_KICK, CMD_GET_FP, CMD_MMAP, CMD_MPROTECT, CMD_MUNMAP, CMD_RESUME, CMD_SET_FP,
    FUTEX_POLL_NS, INTERNAL_RPC_TIMEOUT_NS, STATE_STUB_DEAD, STATE_STUB_EXIT, STATE_STUB_READY,
    STATE_WARDEN_CMD, SpinBackoff, decode_rpc_i64, decode_stub_dead_error, errno_to_platform_error,
    futex_wait_timeout, futex_wake_shared, monotonic_nanos, raw_atomic, send_fd_over_socket,
};
use super::abi::{
    CMD_CLOSE, CMD_MMAP_FD, CMD_MMAP_INSTALL, FD_CACHE_BASE, FD_CACHE_SLOTS, FP_BUF_MAX,
    MAX_MPROTECT_BATCH, MM_CMD_MPROTECT_BATCH, MprotectBatchOp, host_xsave, mm_range_pieces, rdtsc,
};
use super::stub::{CachedFd, MmInner, StubMmapArgs, StubProcess, StubThread};
use crate::host::OwnedFd;

impl StubProcess {
    pub(super) fn mm_req_seq(&self) -> &AtomicU32 {
        // SAFETY: `mm_req_ptr` stays mapped and page-aligned for the lifetime of `StubProcess`;
        // raw place projection forms only `&AtomicU32`, never `&MmReqPage`.
        unsafe { raw_atomic(&raw const (*self.mm_req_ptr).mm_seq) }
    }

    #[inline]
    pub(super) fn proc_state(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).proc_state) }
    }

    #[inline]
    fn shm_mm_warden_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_warden_sleeping) }
    }

    /// First word of the warden's mapping of the reply memfd (byte 0 = reply).
    #[inline]
    fn mm_reply(&self) -> &AtomicU32 {
        // SAFETY: `_mm_reply` maps at least 4 page-aligned bytes for `self`'s lifetime.
        unsafe { raw_atomic(self._mm_reply.addr as *const AtomicU32) }
    }

    #[inline]
    pub(super) fn shm_mm_ack_seq(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_ack_seq) }
    }

    #[inline]
    fn shm_mm_sleeping(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_sleeping) }
    }

    fn shm_mm_spin_hint(&self) -> &AtomicU32 {
        // SAFETY: As in `mm_req_seq`, for `proc_shm_ptr`.
        unsafe { raw_atomic(&raw const (*self.proc_shm_ptr).mm_spin_hint) }
    }

    pub(super) fn proc_dead(&self) -> bool {
        self.proc_state().load(Ordering::Acquire) == STATE_STUB_DEAD
    }

    /// Publish `STATE_WARDEN_CMD` (SeqCst) and wake the vCPU thread only if sleeping.
    #[inline]
    pub(super) fn signal_cmd(&self, t: &StubThread) {
        let state = t.state();
        t.spin_hint()
            .store(self.peer_spins(&t.backoff), Ordering::Relaxed);
        state.store(STATE_WARDEN_CMD, Ordering::SeqCst);
        if t.stub_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(state, 1);
        }
    }

    /// Publish `next_seq` in RO `MmReqPage::mm_seq` (SeqCst) and wake MM thread only if sleeping.
    #[inline]
    fn signal_mm_to_stub(&self, next_seq: u32) {
        let seq = self.mm_req_seq();
        self.shm_mm_spin_hint()
            .store(self.peer_spins(&self.mm_backoff), Ordering::Relaxed);
        seq.store(next_seq, Ordering::SeqCst);
        if self.shm_mm_sleeping().load(Ordering::SeqCst) != 0 {
            futex_wake_shared(seq, 1);
        }
    }

    /// `spin_hint` value for the stub wait that mirrors the warden waiter `backoff`.
    fn peer_spins(&self, backoff: &SpinBackoff) -> u32 {
        u32::from(!self.spin_adaptive || backoff.peer_spins(rdtsc(), self.spin_tsc))
    }

    /// Spin for up to `spin_tsc` until `done()`, unless `backoff` skips this wait.
    /// Only warden memory decides whether and how long the warden spins.
    fn spin_until(&self, backoff: &SpinBackoff, mut done: impl FnMut() -> bool) {
        if self.spin_tsc == 0 || !backoff.try_spin() {
            return;
        }
        let deadline = rdtsc().wrapping_add(self.spin_tsc);
        loop {
            for _ in 0..16 {
                core::hint::spin_loop();
                if done() {
                    backoff.hit();
                    return;
                }
            }
            if rdtsc().wrapping_sub(deadline) < (1u64 << 63) {
                break;
            }
        }
        if self.spin_adaptive {
            backoff.miss();
        }
    }

    /// Wait (unbounded, until guest traps/kicks or stub dies) for `t` to publish `STATE_STUB_EXIT`.
    pub(super) fn wait_for_guest_exit(&self, t: &StubThread) -> Result<(), PlatformError> {
        let r = self.wait_for_thread_state(t, STATE_STUB_EXIT, None);
        if self.spin_adaptive {
            t.backoff.done(rdtsc());
        }
        r
    }

    /// Bounded internal RPC wait for `t` to publish `STATE_STUB_READY`.
    pub(super) fn wait_for_stub_ready(&self, t: &StubThread) -> Result<(), PlatformError> {
        let r = self.wait_for_thread_state(t, STATE_STUB_READY, Some(INTERNAL_RPC_TIMEOUT_NS));
        if self.spin_adaptive {
            t.backoff.done(rdtsc());
        }
        r
    }

    /// Wait for vCPU thread `t` to set its `state` to `expected` (spin-before-futex).
    ///
    /// - On `STATE_STUB_DEAD` (including a forged one), kills and reaps the stub.
    /// - On each 50 ms `ETIMEDOUT`, re-issues `FUTEX_WAKE` if `state == STATE_WARDEN_CMD`,
    ///   defeating hostile guest clearing of `stub_sleeping`, and polls for stub exit.
    /// - Enforces `max_wait_ns` when given; on expiry kills and reaps fail-closed (`EIO`).
    pub(super) fn wait_for_thread_state(
        &self,
        t: &StubThread,
        expected: u32,
        max_wait_ns: Option<u64>,
    ) -> Result<(), PlatformError> {
        let state = t.state();
        let warden_sleeping = t.warden_sleeping();

        let cur = state.load(Ordering::Acquire);
        if cur == expected {
            return Ok(());
        }
        if cur == STATE_STUB_DEAD {
            return Err(self.fail_dead(t));
        }

        self.spin_until(&t.backoff, || {
            let s = state.load(Ordering::Acquire);
            s == expected || s == STATE_STUB_DEAD
        });

        let wait_start_ns = max_wait_ns.map(|_| monotonic_nanos());
        loop {
            let s = state.load(Ordering::Acquire);
            if s == expected {
                return Ok(());
            }
            if s == STATE_STUB_DEAD {
                return Err(self.fail_dead(t));
            }

            warden_sleeping.store(1, Ordering::SeqCst);
            let s2 = state.load(Ordering::SeqCst);
            if s2 == expected {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(());
            }
            if s2 == STATE_STUB_DEAD {
                warden_sleeping.store(0, Ordering::Release);
                return Err(self.fail_dead(t));
            }

            let err = futex_wait_timeout(state, s2, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);

            let s3 = state.load(Ordering::Acquire);
            if s3 == expected {
                return Ok(());
            }
            if s3 == STATE_STUB_DEAD || self.proc_dead() {
                return Err(self.fail_dead(t));
            }

            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                if s3 == STATE_WARDEN_CMD {
                    futex_wake_shared(state, 1);
                }
            }

            if let (Some(limit_ns), Some(start_ns)) = (max_wait_ns, wait_start_ns)
                && monotonic_nanos().saturating_sub(start_ns) >= limit_ns
            {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Wait for Thread 0's reply byte for request `expected_seq` and return its status.
    ///
    /// Only Thread 0 can write the reply memfd (the stub never maps it, and `pwrite64` is
    /// allowed only from the MM window, which vCPU threads cannot use), and the byte comes
    /// from sealed code, so a guest can neither complete an RPC early nor forge its result.
    /// The RW `mm_ack_seq` / `mm_warden_sleeping` only drive spinning and futex wakeups.
    /// - On every 50 ms `ETIMEDOUT` or `EINTR`, re-issues `FUTEX_WAKE` on `mm_req.mm_seq`,
    ///   defeating hostile clearing of `mm_sleeping` (B1), and checks for stub exit.
    /// - Enforces [`INTERNAL_RPC_TIMEOUT_NS`]; on expiry kills and reaps fail-closed (B2).
    pub(super) fn wait_mm_reply(&self) -> Result<u8, PlatformError> {
        let reply = self.mm_reply();
        let done = || match reply.load(Ordering::Acquire) & 0xff {
            0 => None,
            b => Some((b - 1) as u8),
        };
        if let Some(status) = done() {
            return Ok(status);
        }
        if self.proc_dead() {
            return Err(self.fail_proc_dead());
        }

        self.spin_until(&self.mm_backoff, || done().is_some());

        let ack = self.shm_mm_ack_seq();
        let warden_sleeping = self.shm_mm_warden_sleeping();
        let wait_start_ns = monotonic_nanos();
        loop {
            if let Some(status) = done() {
                return Ok(status);
            }
            if self.proc_dead() {
                return Err(self.fail_proc_dead());
            }
            warden_sleeping.store(1, Ordering::SeqCst);
            let hint = ack.load(Ordering::SeqCst);
            if let Some(status) = done() {
                warden_sleeping.store(0, Ordering::Release);
                return Ok(status);
            }
            let err = futex_wait_timeout(ack, hint, FUTEX_POLL_NS);
            warden_sleeping.store(0, Ordering::Release);
            if let Some(status) = done() {
                return Ok(status);
            }
            if err == Errno::ETIMEDOUT.raw() || err == Errno::EINTR.raw() {
                if self.poll_stub_exited() {
                    return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                }
                futex_wake_shared(self.mm_req_seq(), 1);
            }
            if monotonic_nanos().saturating_sub(wait_start_ns) >= INTERNAL_RPC_TIMEOUT_NS {
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }
        }
    }

    /// Kill and reap after `t` (or a hostile guest) published `STATE_STUB_DEAD`.
    pub(super) fn fail_dead(&self, t: &StubThread) -> PlatformError {
        // SAFETY: Raw volatile read of an untrusted `i64` from our mapping.
        let code = unsafe { core::ptr::read_volatile(&raw const (*t.shm).stub_err) };
        self.terminate_and_reap();
        decode_stub_dead_error(code)
    }

    pub(super) fn fail_proc_dead(&self) -> PlatformError {
        // SAFETY: Raw volatile read of an untrusted `i64` from our mapping.
        let code = unsafe { core::ptr::read_volatile(&raw const (*self.proc_shm_ptr).stub_err) };
        self.terminate_and_reap();
        decode_stub_dead_error(code)
    }

    #[inline]
    pub(super) fn write_resume_cmd(&self, t: &StubThread, regs: &UserRegs) {
        let eflags = eflags::sanitize_for_sigreturn(eflags::DEFAULT_USER_EFLAGS, regs.eflags);
        // SAFETY: Caller holds the lease on `t`, which is parked waiting for a command.
        // Writing each field directly avoids copying 216 bytes of `UserRegs` onto the stack.
        unsafe {
            let dst = &raw mut (*t.shm).regs;
            core::ptr::write_volatile(&raw mut (*dst).r15, regs.r15);
            core::ptr::write_volatile(&raw mut (*dst).r14, regs.r14);
            core::ptr::write_volatile(&raw mut (*dst).r13, regs.r13);
            core::ptr::write_volatile(&raw mut (*dst).r12, regs.r12);
            core::ptr::write_volatile(&raw mut (*dst).rbp, regs.rbp);
            core::ptr::write_volatile(&raw mut (*dst).rbx, regs.rbx);
            core::ptr::write_volatile(&raw mut (*dst).r11, regs.r11);
            core::ptr::write_volatile(&raw mut (*dst).r10, regs.r10);
            core::ptr::write_volatile(&raw mut (*dst).r9, regs.r9);
            core::ptr::write_volatile(&raw mut (*dst).r8, regs.r8);
            core::ptr::write_volatile(&raw mut (*dst).rax, regs.rax);
            core::ptr::write_volatile(&raw mut (*dst).rcx, regs.rcx);
            core::ptr::write_volatile(&raw mut (*dst).rdx, regs.rdx);
            core::ptr::write_volatile(&raw mut (*dst).rsi, regs.rsi);
            core::ptr::write_volatile(&raw mut (*dst).rdi, regs.rdi);
            core::ptr::write_volatile(&raw mut (*dst).orig_rax, regs.orig_rax);
            core::ptr::write_volatile(&raw mut (*dst).rip, regs.rip);
            core::ptr::write_volatile(&raw mut (*dst).cs, USER_CS);
            core::ptr::write_volatile(&raw mut (*dst).eflags, eflags);
            core::ptr::write_volatile(&raw mut (*dst).rsp, regs.rsp);
            core::ptr::write_volatile(&raw mut (*dst).ss, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).fs_base, regs.fs_base);
            core::ptr::write_volatile(&raw mut (*dst).gs_base, regs.gs_base);
            core::ptr::write_volatile(&raw mut (*dst).ds, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).es, USER_DS);
            core::ptr::write_volatile(&raw mut (*dst).fs, regs.fs);
            core::ptr::write_volatile(&raw mut (*dst).gs, regs.gs);
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_RESUME);
        }
    }

    pub(super) fn read_exit_state(
        &self,
        t: &StubThread,
        regs: &mut UserRegs,
    ) -> (u32, i32, i32, u64, u64, u64) {
        // SAFETY: `t` published `STATE_STUB_EXIT` after writing `regs` and `sig_*`; raw
        // volatile reads directly into `regs` avoid forming shared references over IPC memory
        // and eliminate a 216-byte stack copy.
        unsafe {
            let src = &raw const (*t.shm).regs;
            regs.r15 = core::ptr::read_volatile(&raw const (*src).r15);
            regs.r14 = core::ptr::read_volatile(&raw const (*src).r14);
            regs.r13 = core::ptr::read_volatile(&raw const (*src).r13);
            regs.r12 = core::ptr::read_volatile(&raw const (*src).r12);
            regs.rbp = core::ptr::read_volatile(&raw const (*src).rbp);
            regs.rbx = core::ptr::read_volatile(&raw const (*src).rbx);
            regs.r11 = core::ptr::read_volatile(&raw const (*src).r11);
            regs.r10 = core::ptr::read_volatile(&raw const (*src).r10);
            regs.r9 = core::ptr::read_volatile(&raw const (*src).r9);
            regs.r8 = core::ptr::read_volatile(&raw const (*src).r8);
            regs.rax = core::ptr::read_volatile(&raw const (*src).rax);
            regs.rcx = core::ptr::read_volatile(&raw const (*src).rcx);
            regs.rdx = core::ptr::read_volatile(&raw const (*src).rdx);
            regs.rsi = core::ptr::read_volatile(&raw const (*src).rsi);
            regs.rdi = core::ptr::read_volatile(&raw const (*src).rdi);
            regs.orig_rax = core::ptr::read_volatile(&raw const (*src).orig_rax);
            regs.rip = core::ptr::read_volatile(&raw const (*src).rip);
            regs.cs = core::ptr::read_volatile(&raw const (*src).cs);
            regs.eflags = core::ptr::read_volatile(&raw const (*src).eflags);
            regs.rsp = core::ptr::read_volatile(&raw const (*src).rsp);
            regs.ss = core::ptr::read_volatile(&raw const (*src).ss);
            regs.fs_base = core::ptr::read_volatile(&raw const (*src).fs_base);
            regs.gs_base = core::ptr::read_volatile(&raw const (*src).gs_base);
            regs.ds = core::ptr::read_volatile(&raw const (*src).ds);
            regs.es = core::ptr::read_volatile(&raw const (*src).es);
            regs.fs = core::ptr::read_volatile(&raw const (*src).fs);
            regs.gs = core::ptr::read_volatile(&raw const (*src).gs);
            (
                core::ptr::read_volatile(&raw const (*t.shm).sig_exit_kind),
                core::ptr::read_volatile(&raw const (*t.shm).sig_signo),
                core::ptr::read_volatile(&raw const (*t.shm).sig_code),
                core::ptr::read_volatile(&raw const (*t.shm).sig_addr),
                core::ptr::read_volatile(&raw const (*t.shm).sig_err),
                core::ptr::read_volatile(&raw const (*t.shm).sig_trapno),
            )
        }
    }

    /// Submit one MM RPC to Thread 0 and wait for its reply byte.
    pub(super) fn mm_rpc_locked(
        &self,
        guard: &mut MmInner,
        cmd: u32,
        args: [u64; 6],
        fd: Option<i32>,
    ) -> Result<(), PlatformError> {
        if guard.stub_gone {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }
        let prev_seq = guard.mm_seq;
        let next_seq = prev_seq.wrapping_add(1);
        // `mm_ack_seq` is only a spin hint (a guest can forge it); reset it anyway so an
        // honest stub's previous ack never shortens this spin.
        self.shm_mm_ack_seq().store(prev_seq, Ordering::Relaxed);
        // SAFETY: Caller holds `mm_lock`, and Thread 0 replied to the previous request, so
        // it is parked waiting on `mm_req.mm_seq != prev_seq`.
        unsafe {
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_cmd, cmd);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg0, args[0]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg1, args[1]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg2, args[2]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg3, args[3]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg4, args[4]);
            core::ptr::write_volatile(&raw mut (*self.mm_req_ptr).mm_arg5, args[5]);
        }
        if let Some(fd) = fd {
            send_fd_over_socket(self.parent_sock.as_raw_fd(), fd)?;
        }
        guard.mm_seq = next_seq;
        self.mm_reply().store(0, Ordering::SeqCst);
        self.signal_mm_to_stub(next_seq);
        let reply = self.wait_mm_reply();
        if self.spin_adaptive {
            self.mm_backoff.done(rdtsc());
        }
        let status = match reply {
            Ok(status) => status,
            Err(err) => {
                // A wait that fails has found the stub gone or ended it, unless the stub is
                // not this warden's to end (handed over or staged).
                guard.stub_gone = self.reaped();
                return Err(err);
            }
        };
        match status {
            0 => Ok(()),
            254 if matches!(cmd, CMD_MMAP | CMD_MMAP_INSTALL | CMD_MMAP_FD) => {
                Err(PlatformError::InvalidAddress)
            }
            254 => Err(PlatformError::Backend(Errno::EIO.raw())),
            errno => Err(errno_to_platform_error(i32::from(errno))),
        }
    }

    pub(super) fn lock_mm(&self) -> std::sync::MutexGuard<'_, MmInner> {
        self.mm_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Map `req`. When the backing has a registry fd guard, its fd is sent to the stub once
    /// and kept at a warden-chosen fd number; later maps of that backing skip
    /// `sendmsg`/`recvmsg`/`close` entirely.
    pub(super) fn rpc_mmap(
        &self,
        req: StubMmapArgs,
        cache_key: Option<(RegionId, &Arc<OwnedFd>)>,
    ) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        let args = |cache_fd: u64| [req.addr, req.len, req.prot, req.flags, req.offset, cache_fd];
        match cache_key {
            None => self.mm_rpc_locked(&mut mm, CMD_MMAP, args(0), Some(req.fd)),
            Some((region, guard)) => {
                let hit = mm.fd_cache.iter().position(|e| {
                    e.as_ref().is_some_and(|c| {
                        c.region == region && c.fd.upgrade().is_some_and(|a| Arc::ptr_eq(&a, guard))
                    })
                });
                match hit {
                    Some(i) => self.mm_rpc_locked(
                        &mut mm,
                        CMD_MMAP_FD,
                        args(FD_CACHE_BASE + i as u64),
                        None,
                    ),
                    None => {
                        let i = self.evict_fd_cache_locked(&mut mm)?;
                        self.mm_rpc_locked(
                            &mut mm,
                            CMD_MMAP_INSTALL,
                            args(FD_CACHE_BASE + i as u64),
                            Some(req.fd),
                        )?;
                        mm.fd_cache[i] = Some(CachedFd {
                            region,
                            fd: Arc::downgrade(guard),
                        });
                        Ok(())
                    }
                }
            }
        }
    }

    /// Close cached fds whose backing is gone (so the stub stops pinning it) and return
    /// a free slot, evicting round-robin when all are live. `CMD_MMAP_INSTALL`'s `dup3`
    /// replaces an evicted live fd atomically.
    fn evict_fd_cache_locked(&self, mm: &mut MmInner) -> Result<usize, PlatformError> {
        self.close_dead_fds_locked(mm)?;
        let slot = match mm.fd_cache.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                let i = mm.next_victim;
                mm.next_victim = (i + 1) % FD_CACHE_SLOTS;
                i
            }
        };
        mm.fd_cache[slot] = None;
        Ok(slot)
    }

    /// Close cached fds whose registry backing has been released.
    fn close_dead_fds_locked(&self, mm: &mut MmInner) -> Result<(), PlatformError> {
        for i in 0..FD_CACHE_SLOTS {
            if mm.fd_cache[i]
                .as_ref()
                .is_some_and(|c| c.fd.strong_count() == 0)
            {
                mm.fd_cache[i] = None;
                self.mm_rpc_locked(
                    mm,
                    CMD_CLOSE,
                    [0, 0, 0, 0, 0, FD_CACHE_BASE + i as u64],
                    None,
                )?;
            }
        }
        Ok(())
    }

    /// Sends `cmd` over `[addr, addr + len)` piece by piece ([`mm_range_pieces`]), so that each
    /// reply stays inside [`INTERNAL_RPC_TIMEOUT_NS`] however much the range holds.
    ///
    /// An error the stub answers the first piece with is returned with the stub alive, as one
    /// RPC leaves it. An error on a later piece ends the stub: the range is then applied in
    /// part, which no caller accounts for.
    pub(super) fn mm_range_rpc_locked(
        &self,
        mm: &mut MmInner,
        cmd: u32,
        addr: u64,
        len: u64,
        arg: u64,
    ) -> Result<(), PlatformError> {
        for (at, piece) in mm_range_pieces(addr, len) {
            if let Err(err) = self.mm_rpc_locked(mm, cmd, [at, piece, arg, 0, 0, 0], None) {
                if at != addr {
                    self.terminate_and_reap();
                    mm.stub_gone = self.reaped();
                }
                return Err(err);
            }
        }
        Ok(())
    }

    pub(super) fn rpc_mprotect(&self, addr: u64, len: u64, prot: u64) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        self.mm_range_rpc_locked(&mut mm, CMD_MPROTECT, addr, len, prot)
    }

    /// Apply `ops` in chunks of up to [`MAX_MPROTECT_BATCH`] using one
    /// [`MM_CMD_MPROTECT_BATCH`] RPC per chunk.
    pub(super) fn rpc_mprotect_batch(&self, ops: &[MprotectBatchOp]) -> Result<(), PlatformError> {
        if ops.is_empty() {
            return Ok(());
        }
        let mut mm = self.lock_mm();
        for chunk in ops.chunks(MAX_MPROTECT_BATCH) {
            if mm.stub_gone {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            // SAFETY: Caller holds `mm_lock`, and Thread 0 replied to the previous request,
            // so it is parked waiting on `mm_req.mm_seq` and not reading `mprotect_batch`.
            unsafe {
                let dst = &raw mut (*self.mm_req_ptr).mprotect_batch as *mut MprotectBatchOp;
                for (i, &op) in chunk.iter().enumerate() {
                    core::ptr::write_volatile(dst.add(i), op);
                }
            }
            self.mm_rpc_locked(
                &mut mm,
                MM_CMD_MPROTECT_BATCH,
                [chunk.len() as u64, 0, 0, 0, 0, 0],
                None,
            )?;
        }
        Ok(())
    }

    pub(super) fn rpc_munmap(&self, addr: u64, len: u64) -> Result<(), PlatformError> {
        let mut mm = self.lock_mm();
        self.mm_range_rpc_locked(&mut mm, CMD_MUNMAP, addr, len, 0)?;
        // Backings are released after their last unmap: stop pinning them in the stub. The
        // unmap already took effect, so a failed close (stub already killed) is not its error.
        let _ = self.close_dead_fds_locked(&mut mm);
        Ok(())
    }

    pub(super) fn rpc_get_fp(&self, t: &StubThread) -> Result<Vec<u8>, PlatformError> {
        #[cfg(test)]
        self.fp_get_rpc_count.fetch_add(1, Ordering::Relaxed);
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_GET_FP);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)?;
        // SAFETY: `t` published `STATE_STUB_READY` after writing `fp_buf`.
        let (ret, raw) = unsafe {
            (
                core::ptr::read_volatile(&raw const (*t.shm).rpc_ret),
                core::ptr::read_volatile(&raw const (*t.shm).fp_buf),
            )
        };
        decode_rpc_i64(ret)?;
        let xs = host_xsave();
        let mut image = vec![0u8; xs.size];
        xs.filter(&raw, xs.user_mask, &mut image);
        Ok(image)
    }

    pub(super) fn rpc_set_fp(&self, t: &StubThread, image: &[u8]) -> Result<(), PlatformError> {
        #[cfg(test)]
        self.fp_set_rpc_count.fetch_add(1, Ordering::Relaxed);
        let xs = host_xsave();
        let mut buf = [0u8; FP_BUF_MAX];
        xs.filter(image, xs.guest_mask, &mut buf);
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).fp_buf, buf);
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_SET_FP);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)?;
        // SAFETY: `t` published `STATE_STUB_READY` after writing `rpc_ret`.
        let ret = unsafe { core::ptr::read_volatile(&raw const (*t.shm).rpc_ret) };
        decode_rpc_i64(ret)?;
        Ok(())
    }

    pub(super) fn rpc_drain_kick(&self, t: &StubThread) -> Result<(), PlatformError> {
        // SAFETY: Caller holds the lease on `t`, which is parked in its command loop.
        unsafe {
            core::ptr::write_volatile(&raw mut (*t.shm).cmd, CMD_DRAIN_KICK);
            core::ptr::write_volatile(&raw mut (*t.shm).rpc_ret, 0);
        }
        self.signal_cmd(t);
        self.wait_for_stub_ready(t)
    }
}
