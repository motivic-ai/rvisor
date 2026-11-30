//! `futex(2)` — `WAIT`/`WAKE`/`WAIT_BITSET`/`WAKE_BITSET`/`REQUEUE`/`CMP_REQUEUE`/
//! `WAKE_OP`/`LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI` over `rvisor-kernel-task`'s sharded
//! futex table.
//!
//! - `FUTEX_PRIVATE_FLAG` keys by `(address space, uaddr)`. Non-private futexes
//!   resolve via `GuestMm::resolve_shared_futex_key`: `MAP_SHARED` file-backed
//!   mappings key by `(FileContent, file_offset)`, anonymous `MAP_SHARED`
//!   mappings key by `(ExtentId, byte_offset)`, and `MAP_PRIVATE` mappings key
//!   by `FutexKey::SharedPrivate { address_space, uaddr }` (scoped to the
//!   address space across CoW breaks yet distinct from `FUTEX_PRIVATE_FLAG`).
//! - The value check loads the word through its pre-resolved backing extent
//!   under the bucket lock (no ordered lock below `FutexBucket` is taken), then
//!   re-resolves it before blocking so a remap or CoW break in between retries
//!   instead of losing a wake-up.
//! - `FUTEX_WAIT` timeouts are relative `CLOCK_MONOTONIC` (`FUTEX_CLOCK_REALTIME`
//!   is accepted and ignored, as in gVisor) and restart through
//!   `ERESTART_RESTARTBLOCK` with the absolute deadline kept in the
//!   `RestartRecord`. `FUTEX_WAIT_BITSET` and `FUTEX_LOCK_PI` timeouts are
//!   absolute and, like untimed waits, restart through `ERESTARTSYS`.
//!   Stop-the-world restarts reuse the armed deadline. A wait made from a
//!   signal handler puts the outer syscall's `RestartRecord` back when it
//!   completes; if it is itself interrupted it takes over the single record, as
//!   with Linux's one `restart_block`.
//! - `FUTEX_CMP_REQUEUE` compares the word while the address space's active map
//!   is held shared (it never blocks), so a concurrent CoW break cannot make it
//!   compare a stale copy.
//! - `FUTEX_LOCK_PI`, `FUTEX_TRYLOCK_PI`, and `FUTEX_UNLOCK_PI` perform atomic
//!   CAS under `AddressSpaceActive` shared + `FutexBucket` (strictly ascending
//!   100 < 140) and drop all locks before blocking or waking handed-off waiters.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::syscall::SYS_FUTEX as SYS_FUTEX_ARM64;
use rvisor_kernel_arch::x86_64::syscall::SYS_FUTEX as SYS_FUTEX_X86_64;
use rvisor_kernel_core::Access;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_mm::{FaultError, ResolvedGuestWord};
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{
    ClockId, Deadline, FUTEX_BITSET_MATCH_ANY, FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK,
    FUTEX_CMP_REQUEUE, FUTEX_LOCK_PI, FUTEX_OP_CMP_GE, FUTEX_OP_XOR, FUTEX_PRIVATE_FLAG,
    FUTEX_REQUEUE, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI, FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAKE,
    FUTEX_WAKE_BITSET, FUTEX_WAKE_OP, FutexError, FutexMemError, GuestFutexMemory,
    PiLockBegin, timespec_to_nanos,
};

use crate::ctx::{GuestU32Cas, GuestU32Reader};
use crate::process::resolve_futex_key;
use crate::signal::restart_record_matches;
use crate::sys::_task::self_tid;
use crate::{GuestMm, RestartKind, SyscallArgs, SyscallCtx, SyscallOutcome};

pub const SYSCALL_NAME: &str = "futex";
pub const SYSCALL_NR_ARM64: Option<usize> = Some(SYS_FUTEX_ARM64 as usize);
pub const SYSCALL_NR_X86_64: Option<usize> = Some(SYS_FUTEX_X86_64 as usize);

/// Bound on fault-in / re-resolve rounds before reporting `EAGAIN` (a spurious
/// wake-up the caller re-checks).
const MAX_RESOLVE_ROUNDS: usize = 64;

pub fn handle(ctx: &mut SyscallCtx<'_>, args: &SyscallArgs) -> SyscallOutcome {
    let uaddr = args.args[0];
    let op = args.args[1] as u32;
    let val = args.args[2] as u32;
    let timeout_or_val2 = args.args[3];
    let uaddr2 = args.args[4];
    let val3 = args.args[5] as u32;

    let cmd = op & FUTEX_CMD_MASK;
    if (op & FUTEX_CLOCK_REALTIME) != 0 && !matches!(cmd, FUTEX_WAIT | FUTEX_WAIT_BITSET) {
        return Errno::ENOSYS.into();
    }
    let private = (op & FUTEX_PRIVATE_FLAG) != 0;
    let realtime = (op & FUTEX_CLOCK_REALTIME) != 0;

    match cmd {
        FUTEX_WAIT => wait(
            ctx,
            uaddr,
            private,
            val,
            FUTEX_BITSET_MATCH_ANY,
            timeout_or_val2,
            None,
        ),
        FUTEX_WAIT_BITSET => {
            let clock = if realtime {
                ClockId::Realtime
            } else {
                ClockId::Monotonic
            };
            wait(ctx, uaddr, private, val, val3, timeout_or_val2, Some(clock))
        }
        FUTEX_WAKE => wake(ctx, uaddr, private, val, FUTEX_BITSET_MATCH_ANY),
        FUTEX_WAKE_BITSET => wake(ctx, uaddr, private, val, val3),
        FUTEX_REQUEUE => requeue(ctx, uaddr, uaddr2, private, val, timeout_or_val2 as u32, None),
        FUTEX_CMP_REQUEUE => requeue(
            ctx,
            uaddr,
            uaddr2,
            private,
            val,
            timeout_or_val2 as u32,
            Some(val3),
        ),
        FUTEX_WAKE_OP => wake_op(ctx, uaddr, uaddr2, private, val, timeout_or_val2 as u32, val3),
        FUTEX_LOCK_PI => lock_pi(ctx, uaddr, private, timeout_or_val2),
        FUTEX_UNLOCK_PI => unlock_pi(ctx, uaddr, private),
        FUTEX_TRYLOCK_PI => trylock_pi(ctx, uaddr, private),
        _ => Errno::ENOSYS.into(),
    }
}

/// Guest word pre-resolved outside all locks and read under `FutexBucket`.
struct ResolvedFutexWord<'a> {
    mm: &'a dyn GuestMm,
    address_space: Handle<AddressSpace>,
    uaddr: u64,
    word: ResolvedGuestWord,
}

impl GuestFutexMemory for ResolvedFutexWord<'_> {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        self.mm
            .load_resolved_u32(&self.word)
            .ok_or(FutexMemError::WouldFault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        _uaddr: u64,
        _expected: u32,
        _desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }

    fn still_current(&self) -> bool {
        matches!(
            self.mm.resolve_guest_word(self.address_space, self.uaddr),
            Ok(Some(w)) if w == self.word
        )
    }
}

/// Word read through the active map held shared by `GuestMm::with_resident_u32_reader`.
struct HeldActiveWord<'a> {
    load: &'a dyn Fn(u64) -> Option<u32>,
    uaddr: u64,
}

impl GuestFutexMemory for HeldActiveWord<'_> {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        (self.load)(uaddr).ok_or(FutexMemError::WouldFault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        _uaddr: u64,
        _expected: u32,
        _desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }
}

/// Non-faulting atomic read/CAS view over a pre-resolved writable guest `u32` word.
struct WritableActiveWord<'a> {
    load: &'a GuestU32Reader<'a>,
    cas: &'a GuestU32Cas<'a>,
    uaddr: u64,
}

impl GuestFutexMemory for WritableActiveWord<'_> {
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        (self.load)(uaddr).ok_or(FutexMemError::WouldFault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        uaddr: u64,
        expected: u32,
        desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        if uaddr != self.uaddr {
            return Err(FutexMemError::WouldFault);
        }
        (self.cas)(uaddr, expected, desired).ok_or(FutexMemError::WouldFault)
    }
}

#[inline]
fn fault_err_to_errno(err: FaultError) -> Errno {
    match err {
        FaultError::SigSegv { .. } | FaultError::SigBus { .. } => Errno::EFAULT,
        FaultError::OutOfMemory => Errno::ENOMEM,
        _ => Errno::EINVAL,
    }
}

/// Fault `uaddr` in (outside all locks) and resolve it to its backing word.
fn resolve<'a>(ctx: &SyscallCtx<'a>, uaddr: u64) -> Result<ResolvedFutexWord<'a>, Errno> {
    for _ in 0..MAX_RESOLVE_ROUNDS {
        match ctx.mm.resolve_guest_word(ctx.address_space, uaddr) {
            Ok(Some(word)) => {
                return Ok(ResolvedFutexWord {
                    mm: ctx.mm,
                    address_space: ctx.address_space,
                    uaddr,
                    word,
                });
            }
            Ok(None) => {
                let mut buf = [0u8; 4];
                ctx.copy_in(uaddr, &mut buf)?;
            }
            Err(err) => return Err(err.to_errno()),
        }
    }
    Err(Errno::EAGAIN)
}

fn wait(
    ctx: &mut SyscallCtx<'_>,
    uaddr: u64,
    private: bool,
    val: u32,
    bitset: u32,
    timeout_ptr: u64,
    absolute_clock: Option<ClockId>,
) -> SyscallOutcome {
    if (uaddr & 3) != 0 || bitset == 0 {
        return Errno::EINVAL.into();
    }
    let nr = ctx.syscall_nr;
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let rec = *ctx.tasks.restart_record(ctx.owner);
    let matches = restart_record_matches(&rec, nr, current_pc);
    let outer = (rec.is_active() && !matches).then_some(rec);

    let deadline = match (matches.then(|| rec.deadline()).flatten(), timeout_ptr) {
        (Some(saved), _) => Some(saved),
        (None, 0) => None,
        (None, ptr) => {
            let ts = match ctx.read_timespec(ptr) {
                Ok(ts) => ts,
                Err(err) => return err.into(),
            };
            let res = match absolute_clock {
                Some(clock) => clock.absolute_timespec(ts),
                None => timespec_to_nanos(ts).map(|ns| {
                    ctx.tasks
                        .clock_rebase()
                        .deadline_after(ClockId::Monotonic, ns)
                }),
            };
            match res {
                Ok(dl) => Some(dl),
                Err(err) => return err.into(),
            }
        }
    };

    // Own the restart record for this call site so the futex table persists the
    // deadline here rather than on an interrupted outer syscall's record.
    arm_record(
        ctx,
        current_pc,
        deadline,
        rvisor_kernel_task::RestartKind::RestartBlock,
    );

    let key = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return finish(ctx, outer, err.into()),
    };
    let mut rounds = 0;
    let res = loop {
        let mem = match resolve(ctx, uaddr) {
            Ok(mem) => mem,
            Err(err) => break Err(FutexError::Errno(err)),
        };
        let r = ctx.tasks.futex_table().futex_wait_bitset_at(
            ctx.tasks,
            ctx.owner,
            key,
            uaddr,
            val,
            bitset,
            deadline,
            &mem,
            ctx.thread,
        );
        match r {
            Err(FutexError::WouldFault(_)) if rounds < MAX_RESOLVE_ROUNDS => rounds += 1,
            Err(FutexError::WouldFault(_)) => break Err(FutexError::Errno(Errno::EAGAIN)),
            other => break other,
        }
    };

    match res {
        Ok(()) => finish(ctx, outer, SyscallOutcome::Return(0)),
        Err(FutexError::Errno(Errno::EINTR)) => match (deadline, absolute_clock) {
            (Some(dl), None) => {
                arm_record(
                    ctx,
                    current_pc,
                    Some(dl),
                    rvisor_kernel_task::RestartKind::RestartBlock,
                );
                ctx.tasks
                    .restart_record_mut(ctx.owner)
                    .set_bypass_seccomp(true);
                SyscallOutcome::Restart(RestartKind::RestartBlock)
            }
            _ => {
                ctx.tasks.restart_record_mut(ctx.owner).clear();
                SyscallOutcome::Restart(RestartKind::Sys)
            }
        },
        Err(FutexError::InterruptedForStop) => {
            let rec = ctx.tasks.restart_record_mut(ctx.owner);
            rec.syscall_nr = nr;
            rec.pinned_aux = current_pc;
            if let Some(dl) = deadline {
                rec.set_deadline(dl);
            }
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => finish(ctx, outer, err.to_errno().into()),
    }
}

fn arm_record(
    ctx: &mut SyscallCtx<'_>,
    current_pc: u64,
    deadline: Option<Deadline>,
    kind: rvisor_kernel_task::RestartKind,
) {
    let nr = ctx.syscall_nr;
    let rec = ctx.tasks.restart_record_mut(ctx.owner);
    rec.clear();
    if let Some(dl) = deadline {
        rec.arm(nr, kind, 0);
        rec.pinned_aux = current_pc;
        rec.set_deadline(dl);
    }
}

/// Completed wait: drop this call's record and put back any outer one.
fn finish(
    ctx: &mut SyscallCtx<'_>,
    outer: Option<rvisor_kernel_task::RestartRecord>,
    outcome: SyscallOutcome,
) -> SyscallOutcome {
    let rec = ctx.tasks.restart_record_mut(ctx.owner);
    match outer {
        Some(o) => *rec = o,
        None => rec.clear(),
    }
    outcome
}

fn wake(
    ctx: &mut SyscallCtx<'_>,
    uaddr: u64,
    private: bool,
    val: u32,
    bitset: u32,
) -> SyscallOutcome {
    if (uaddr & 3) != 0 || bitset == 0 {
        return Errno::EINVAL.into();
    }
    let key = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    // Linux wakes one waiter even when `val <= 0`.
    let n = if (val as i32) <= 0 { 1 } else { val };
    match ctx
        .tasks
        .futex_table()
        .futex_wake_bitset(ctx.tasks, key, n, bitset)
    {
        Ok(woken) => SyscallOutcome::Return(u64::from(woken)),
        Err(err) => err.to_errno().into(),
    }
}

/// `FUTEX_REQUEUE` / `FUTEX_CMP_REQUEUE`: both return woken + requeued, as on Linux.
fn requeue(
    ctx: &mut SyscallCtx<'_>,
    uaddr: u64,
    uaddr2: u64,
    private: bool,
    nr_wake: u32,
    nr_requeue: u32,
    expected: Option<u32>,
) -> SyscallOutcome {
    if (nr_wake as i32) < 0 || (nr_requeue as i32) < 0 || (uaddr & 3) != 0 || (uaddr2 & 3) != 0 {
        return Errno::EINVAL.into();
    }
    let key1 = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    let key2 = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr2, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    let futex = ctx.tasks.futex_table();

    let Some(expected) = expected else {
        return match futex.futex_requeue_detailed(
            ctx.tasks,
            key1,
            uaddr,
            key2,
            nr_wake,
            nr_requeue,
            None,
            None::<&ResolvedFutexWord<'_>>,
        ) {
            Ok(r) => SyscallOutcome::Return(u64::from(r.total())),
            Err(err) => err.to_errno().into(),
        };
    };

    for _ in 0..MAX_RESOLVE_ROUNDS {
        let mut res = None;
        let held = ctx
            .mm
            .with_resident_u32_reader(ctx.address_space, &mut |load| {
                let mem = HeldActiveWord { load, uaddr };
                res = Some(futex.futex_requeue_detailed(
                    ctx.tasks,
                    key1,
                    uaddr,
                    key2,
                    nr_wake,
                    nr_requeue,
                    Some(expected),
                    Some(&mem),
                ));
            });
        if let Err(err) = held {
            return err.to_errno().into();
        }
        match res.expect("reader ran") {
            Ok(r) => return SyscallOutcome::Return(u64::from(r.total())),
            Err(FutexError::WouldFault(_)) => {
                let mut buf = [0u8; 4];
                if let Err(err) = ctx.copy_in(uaddr, &mut buf) {
                    return err.into();
                }
            }
            Err(err) => return err.to_errno().into(),
        }
    }
    Errno::EAGAIN.into()
}

/// `FUTEX_WAKE_OP`: atomically apply `val3`'s op to `*uaddr2`, wake up to `val`
/// waiters on `uaddr`, and if `cmp(oldval, cmparg)` holds also wake up to `val2`
/// waiters on `uaddr2`.
fn wake_op(
    ctx: &mut SyscallCtx<'_>,
    uaddr: u64,
    uaddr2: u64,
    private: bool,
    val: u32,
    val2: u32,
    val3: u32,
) -> SyscallOutcome {
    if (uaddr & 3) != 0 || (uaddr2 & 3) != 0 {
        return Errno::EINVAL.into();
    }
    let op = (val3 >> 28) & 0x7;
    let cmp = (val3 >> 24) & 0xf;
    if op > FUTEX_OP_XOR || cmp > FUTEX_OP_CMP_GE {
        return Errno::ENOSYS.into();
    }
    let key1 = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    let key2 = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr2, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    // Linux wakes one waiter even when `val <= 0` or `val2 <= 0`.
    let n1 = if (val as i32) <= 0 { 1 } else { val };
    let n2 = if (val2 as i32) <= 0 { 1 } else { val2 };
    let futex = ctx.tasks.futex_table();

    for _ in 0..MAX_RESOLVE_ROUNDS {
        let mut res = None;
        match ctx
            .mm
            .with_writable_u32_word(ctx.address_space, uaddr2, &mut |load, cas| {
                let mem = WritableActiveWord {
                    load,
                    cas,
                    uaddr: uaddr2,
                };
                res = Some(futex.futex_wake_op_at(
                    ctx.tasks, key1, key2, uaddr2, n1, n2, val3, &mem,
                ));
            }) {
            Ok(true) => match res.expect("callback ran") {
                Ok(woken) => return SyscallOutcome::Return(u64::from(woken)),
                Err(FutexError::WouldFault(_)) => {
                    if let Err(err) = ctx
                        .mm
                        .handle_fault(ctx.address_space, uaddr2, Access::WRITE)
                    {
                        return fault_err_to_errno(err).into();
                    }
                }
                Err(err) => return err.to_errno().into(),
            },
            Ok(false) => {
                if let Err(err) = ctx
                    .mm
                    .handle_fault(ctx.address_space, uaddr2, Access::WRITE)
                {
                    return fault_err_to_errno(err).into();
                }
            }
            Err(err) => return err.to_errno().into(),
        }
    }
    Errno::EAGAIN.into()
}

/// `FUTEX_LOCK_PI`: acquire the PI futex at `uaddr` (with optional absolute
/// `CLOCK_REALTIME` timeout), or block until `FUTEX_UNLOCK_PI` hands off
/// ownership to this thread.
fn lock_pi(
    ctx: &mut SyscallCtx<'_>,
    uaddr: u64,
    private: bool,
    timeout_ptr: u64,
) -> SyscallOutcome {
    if (uaddr & 3) != 0 {
        return Errno::EINVAL.into();
    }
    let nr = ctx.syscall_nr;
    let current_pc = ctx.tasks.general_regs(ctx.owner).pc;
    let rec = *ctx.tasks.restart_record(ctx.owner);
    let matches = restart_record_matches(&rec, nr, current_pc);
    let outer = (rec.is_active() && !matches).then_some(rec);

    let deadline = match (matches.then(|| rec.deadline()).flatten(), timeout_ptr) {
        (Some(saved), _) => Some(saved),
        (None, 0) => None,
        (None, ptr) => {
            let ts = match ctx.read_timespec(ptr) {
                Ok(ts) => ts,
                Err(err) => return err.into(),
            };
            match ClockId::Realtime.absolute_timespec(ts) {
                Ok(dl) => Some(dl),
                Err(err) => return err.into(),
            }
        }
    };

    arm_record(
        ctx,
        current_pc,
        deadline,
        rvisor_kernel_task::RestartKind::Sys,
    );

    let key = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return finish(ctx, outer, err.into()),
    };
    let caller_tid = self_tid(ctx);
    let futex = ctx.tasks.futex_table();

    let mut queued_waiter = None;
    for _ in 0..MAX_RESOLVE_ROUNDS {
        let mut res = None;
        match ctx
            .mm
            .with_writable_u32_word(ctx.address_space, uaddr, &mut |load, cas| {
                let mem = WritableActiveWord { load, cas, uaddr };
                res = Some(futex.futex_lock_pi_begin(
                    ctx.owner,
                    key,
                    uaddr,
                    caller_tid,
                    &mem,
                    ctx.thread,
                ));
            }) {
            Ok(true) => match res.expect("callback ran") {
                Ok(PiLockBegin::Acquired) => {
                    return finish(ctx, outer, SyscallOutcome::Return(0));
                }
                Ok(PiLockBegin::Queued(h)) => {
                    queued_waiter = Some(h);
                    break;
                }
                Err(FutexError::WouldFault(_)) => {
                    if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                        return finish(ctx, outer, fault_err_to_errno(err).into());
                    }
                }
                Err(err) => return finish(ctx, outer, err.to_errno().into()),
            },
            Ok(false) => {
                if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                    return finish(ctx, outer, fault_err_to_errno(err).into());
                }
            }
            Err(err) => return finish(ctx, outer, err.to_errno().into()),
        }
    }

    let Some(waiter_handle) = queued_waiter else {
        return finish(ctx, outer, Errno::EAGAIN.into());
    };

    match futex.futex_lock_pi_wait(
        ctx.tasks,
        ctx.owner,
        waiter_handle,
        key,
        uaddr,
        deadline,
        ctx.thread,
    ) {
        Ok(()) => finish(ctx, outer, SyscallOutcome::Return(0)),
        Err(FutexError::Errno(Errno::EINTR)) => {
            ctx.tasks.restart_record_mut(ctx.owner).clear();
            SyscallOutcome::Restart(RestartKind::Sys)
        }
        Err(FutexError::InterruptedForStop) => {
            let rec = ctx.tasks.restart_record_mut(ctx.owner);
            rec.syscall_nr = nr;
            rec.pinned_aux = current_pc;
            if let Some(dl) = deadline {
                rec.set_deadline(dl);
            }
            SyscallOutcome::Restart(RestartKind::StopTheWorld)
        }
        Err(err) => finish(ctx, outer, err.to_errno().into()),
    }
}

/// `FUTEX_TRYLOCK_PI`: non-blocking PI acquire.
fn trylock_pi(ctx: &mut SyscallCtx<'_>, uaddr: u64, private: bool) -> SyscallOutcome {
    if (uaddr & 3) != 0 {
        return Errno::EINVAL.into();
    }
    let key = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    let caller_tid = self_tid(ctx);
    let futex = ctx.tasks.futex_table();

    for _ in 0..MAX_RESOLVE_ROUNDS {
        let mut res = None;
        match ctx
            .mm
            .with_writable_u32_word(ctx.address_space, uaddr, &mut |load, cas| {
                let mem = WritableActiveWord { load, cas, uaddr };
                res = Some(futex.futex_trylock_pi_at(key, uaddr, caller_tid, &mem));
            }) {
            Ok(true) => match res.expect("callback ran") {
                Ok(()) => return SyscallOutcome::Return(0),
                Err(FutexError::WouldFault(_)) => {
                    if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                        return fault_err_to_errno(err).into();
                    }
                }
                Err(err) => return err.to_errno().into(),
            },
            Ok(false) => {
                if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                    return fault_err_to_errno(err).into();
                }
            }
            Err(err) => return err.to_errno().into(),
        }
    }
    Errno::EAGAIN.into()
}

/// `FUTEX_UNLOCK_PI`: release PI futex owned by caller and wake next PI waiter
/// (outside all locks) if ownership was handed off.
fn unlock_pi(ctx: &mut SyscallCtx<'_>, uaddr: u64, private: bool) -> SyscallOutcome {
    if (uaddr & 3) != 0 {
        return Errno::EINVAL.into();
    }
    let key = match resolve_futex_key(ctx.mm, ctx.address_space, uaddr, private) {
        Ok(k) => k,
        Err(err) => return err.into(),
    };
    let caller_tid = self_tid(ctx);
    let futex = ctx.tasks.futex_table();

    for _ in 0..MAX_RESOLVE_ROUNDS {
        let mut res = None;
        match ctx
            .mm
            .with_writable_u32_word(ctx.address_space, uaddr, &mut |load, cas| {
                let mem = WritableActiveWord { load, cas, uaddr };
                res = Some(futex.futex_unlock_pi_at(key, uaddr, caller_tid, &mem));
            }) {
            Ok(true) => match res.expect("callback ran") {
                Ok(to_wake) => {
                    if let Some(task) = to_wake {
                        let _ = ctx.tasks.wake_task(task);
                    }
                    return SyscallOutcome::Return(0);
                }
                Err(FutexError::WouldFault(_)) => {
                    if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                        return fault_err_to_errno(err).into();
                    }
                }
                Err(err) => return err.to_errno().into(),
            },
            Ok(false) => {
                if let Err(err) = ctx.mm.handle_fault(ctx.address_space, uaddr, Access::WRITE) {
                    return fault_err_to_errno(err).into();
                }
            }
            Err(err) => return err.to_errno().into(),
        }
    }
    Errno::EAGAIN.into()
}
