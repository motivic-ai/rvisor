//! Linux arm64 (`aarch64`) `SECCOMP_RET_TRAP` (`SeccompTrapPlatform`) execution backend.
//!
//! Architecture overview (strict peer of `systrap/x86_64.rs`):
//! - Each guest [`SpaceId`] owns an isolated stub child process: an MM thread,
//!   a register-only spawner thread, and one vCPU thread per bound vCPU slot
//!   (up to `MAX_VCPU_SLOTS`), each vCPU thread its own thread group sharing the
//!   stub's mm (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SETTLS | SIGCHLD`,
//!   without `CLONE_THREAD | CLONE_SIGHAND`, so traps on different vCPUs never
//!   share a `siglock`). Each slot is a child of the stub, so the kernel kills
//!   it when its stub dies (`PR_SET_PDEATHSIG(SIGKILL)`, in both normal and
//!   lifeline modes), and the stub ignores `SIGCHLD`, so the kernel reaps a
//!   slot that exits while its stub lives (`do_notify_parent`) without the
//!   stub waiting. On teardown the warden kills every slot and waits, bounded,
//!   for every slot's `pidfd` to report exit before it kills the stub
//!   (`terminate_and_reap`, `revoke_guest_memory_and_kill`): a slot still
//!   exiting when its stub dies is reparented instead. Not covered: a stub that
//!   dies before its slots without the warden having killed it (its slots that
//!   exit after its last thread are reparented to PID 1 or the nearest
//!   subreaper), and whatever a warden that itself dies leaves behind. Because
//!   exited slots are reaped at once, a slot's tid can be reused while its stub
//!   lives: a tid read from `spawn_ret` names a candidate only. vCPUs in one
//!   space run truly
//!   concurrently; MM RPCs serialize only against each other. The entire runtime
//!   footprint (sealed RX PIC assembly text, read-only MM request page and
//!   per-slot user-notif handoff, RW shared-memory control pages, `PROT_NONE`
//!   guard pages, per-slot 64 KiB `sigaltstack`s, MM and spawner stacks) lives
//!   strictly inside [`ARM64_LAYOUT.stub_reserved`]
//!   (`[0x0000_7f00_0000_0000, 0x0001_0000_0000_0000)`, probing 4096 slots at
//!   256 MiB stride in `[0x7f00_0000_0000, 0x8000_0000_0000)`). All mappings
//!   outside the stub window are unmapped before seccomp installation and guest
//!   entry.
//! - Stub processes are forked by a process-lifetime raw-cloned spawner thread
//!   (`CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS(0)`)
//!   with a `PROT_NONE` stack guard page, all maskable signals blocked, and
//!   `rseq == NULL`. Zero compiled Rust code executes in the post-clone child
//!   before pivoting to the PIC stub entry inside `stub_reserved`. The child
//!   does NOT share `CLONE_FILES` with the warden, places its Unix socket at
//!   `STUB_SOCK_FD (3)`, closes fds `0, 1, 2`, and runs `close_range(4, ~0, 0)`
//!   (with bounded `RLIMIT_NOFILE` fallback). After boot the warden installs the MM
//!   reply memfd as `STUB_REPLY_FD (4)`; backing fds the MM thread keeps for later maps
//!   live at `FD_CACHE_BASE..+FD_CACHE_SLOTS` (16..80), at warden-chosen numbers.
//!   A device descriptor (`MapSource::Device`) never enters that cache: it comes with its
//!   `CMD_MMAP`, is mapped at exactly `DeviceRange::offset` and is closed again.
//! - The shared PIC stub code `memfd` is populated via `sys::write_all` (never
//!   mapped `MAP_SHARED | PROT_WRITE`, so `i_mmap_writable == 0` permanently
//!   even under concurrent `fork`/`clone`) and sealed with
//!   `F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL` and re-opened
//!   `O_RDONLY | O_CLOEXEC` via `/proc/self/fd/<fd>` before any stub maps it
//!   `MAP_SHARED | PROT_READ | PROT_EXEC` (`VM_MAYWRITE` cleared without
//!   hitting pre-6.13 `shmem_mmap` `F_SEAL_WRITE` `-EPERM`).
//!   The per-space [`MmReqPage`] (`mm_seq`, `mm_cmd`, `spin_ticks`, `mm_spin_hint`,
//!   `mm_arg0..5`, spawn request, stub pid, no-clone filter) and the per-slot [`SlotRo`]
//!   (`USER_NOTIF` handoff `run_gen`/`notif_gen`/`notif_x0`/`notif_pc`, `spin_hint`)
//!   are likewise mapped `PROT_READ` only in the stub via an `O_RDONLY`
//!   `/proc/self/fd/<fd>` (`VM_MAYWRITE` cleared) and RW in the warden.
//! - Trust: every vCPU of a space can run guest code while the warden waits on any other
//!   stub thread, and all RW stub memory is guest-writable. So nothing that reaches outside
//!   the space comes from RW memory: an MM RPC completes on one byte the MM thread
//!   `pwrite64`s from a sealed-code table into the reply memfd, which the stub never
//!   maps and only the MM filter lets anyone write (only on that fd), the MM thread
//!   reads its inputs only from stub-RO memory and its received fd number is fixed, and
//!   vCPU process identities come from `pidfd_open` plus `/proc/<tid>/status` (`PPid`,
//!   `Tgid`). RW exit reports (`state`, `regs`, `sig_*`) remain guest-forgeable: a
//!   `run()` return does not prove that guest code of the space has stopped, and the
//!   handler's slot (derived from `sp`) can be steered onto a sibling slot. Both only
//!   affect the guest's own vCPUs in that space; confirming either from the kernel costs a
//!   syscall or more per trap. Likewise the MM wake hints (`mm_ack_seq`,
//!   `mm_warden_sleeping`) are RW: a guest that rewrites them can make its own space's MM
//!   RPCs wait out the 50 ms futex poll whenever the warden skips or finishes its spin
//!   (every RPC with `spin_ns = 0`, and up to 1,023 skipped RPCs in a row after timed-out
//!   spins under `adaptive`), never complete one early.
//! - With `SeccompTrapConfig::adaptive` the warden decides every spin from warden memory
//!   ([`SpinBackoff`]) and tells each stub thread per request, in stub-RO memory
//!   (`spin_hint` / `mm_spin_hint`), whether to spin on its next wait, so a guest can
//!   neither change the hint nor make any wait spin past `spin_ticks`.
//! - The PIC stub text is partitioned into three strictly ordered regions, each
//!   terminated with `udf #0` (`0x0000_0000`):
//!   1. Bootstrap-only (`[__rvisor_arm64_stub_code_start .. __rvisor_arm64_stub_mm_start)`):
//!      never included in any runtime seccomp IP allowlist.
//!   2. MM-thread runtime (`[__rvisor_arm64_stub_mm_start .. __rvisor_arm64_stub_vcpu_start)`):
//!      executed exclusively by Thread 0 (all signals permanently blocked, never
//!      runs guest code). Its dedicated seccomp filter requires
//!      `AUDIT_ARCH_AARCH64` and exact `ip_hi == stub_hi && (mm_start + 4) <= ip_lo < vcpu_start`,
//!      allowing ONLY `{futex, mmap, mprotect, munmap, recvmsg, close, dup3, exit_group}`
//!      and `pwrite64` on `STUB_REPLY_FD`,
//!      and killing the process (`SECCOMP_RET_KILL_PROCESS`) otherwise.
//!   3. vCPU-thread runtime (`[__rvisor_arm64_stub_vcpu_start .. __rvisor_arm64_stub_code_end)`):
//!      executed by the spawner and every vCPU thread (runs guest code). Its dedicated seccomp filter is
//!      installed via `SYS_seccomp(SECCOMP_SET_MODE_FILTER, SECCOMP_FILTER_FLAG_NEW_LISTENER, ...)`:
//!      - Requires `AUDIT_ARCH_AARCH64` (else `SECCOMP_RET_KILL_PROCESS`).
//!      - Inside `ip_hi == stub_hi && (vcpu_start + 4) <= ip_lo < code_end`:
//!        allows ONLY `{rt_sigreturn, futex, rt_sigtimedwait, exit_group, getppid}` plus
//!        exact-argument `clone`, `prctl(PR_SET_PDEATHSIG, SIGKILL)` and `seccomp`
//!        (which each vCPU thread revokes for itself with a stacked no-clone filter),
//!        else `SECCOMP_RET_KILL_PROCESS`.
//!      - Outside that exact window (including guest code, TBI0 tagged PCs such as
//!        `0x0100_0000_0040_0000`, bootstrap code, and MM code):
//!        - Normal guest `svc #0` takes the fast `SECCOMP_RET_TRAP` path.
//!        - Sign-extended and zero-extended `-514` (`-ERESTARTNOHAND`) and `-516`
//!          (`-ERESTART_RESTARTBLOCK`), i.e. `args[0]_hi in {0, 0xFFFF_FFFF}`, stay
//!          on the fast `SECCOMP_RET_TRAP | tag` path (decoded from `siginfo.si_errno`
//!          so warden restores exact `x0` after Linux arm64 `do_signal()` clobbers
//!          it to `-EINTR`). Because `seccomp_run_filters()` picks the minimum action
//!          across stacked filters (`TRAP 0x0003_0000 < ERRNO 0x0005_0000 < USER_NOTIF
//!          0x7FC0_0000`), `SECCOMP_RET_TRAP | tag` also beats outer container
//!          `SECCOMP_RET_ERRNO` filters (Docker default / Kubernetes `RuntimeDefault`).
//!        - ONLY non-trivial upper 32 bits (`args[0]_hi != 0 && args[0]_hi != 0xFFFF_FFFF`,
//!          such as `0x0000_7EFD_FFFF_FDFC`) route to `SECCOMP_RET_USER_NOTIF`, where
//!          the single background `NotifWatcher` thread recovers the exact arbitrary
//!          64-bit `x0` and `svc_pc + 4`. Under an outer container `SECCOMP_RET_ERRNO`
//!          profile, the outer filter can preempt `USER_NOTIF` only if a guest invokes
//!          a container-blocked syscall number with both `args[0]_lo in {-514, -516}`
//!          and a non-trivial `args[0]_hi`.
//! - Asynchronous kicks use `KICK_SIG = 64` (`SIGRTMAX`), strictly above every
//!   synchronous trap signal (`SIGILL=4 .. SIGSYS=31`), with `SA_RESTART` on
//!   both `SIGSYS` and `KICK_SIG`. `.Lst_arm64_cmd_drain_kick_loop` drains all
//!   queued `KICK_SIG (64)` instances until `-EAGAIN`.
//! - Warden and stub exchange registers, fault/signal metadata (`ESR_MAGIC`),
//!   lazy FP/SIMD state (on demand & vCPU switch ONLY — zero 528-byte copy on
//!   hot `run()`), and MM RPCs over raw-pointer-accessed shared memory with zero
//!   `&ShmControl` / `&MmReqPage` aliasing UB.

mod abi;
mod bpf;
mod handover;
mod platform;
mod pool;
mod quiesce;
mod spawner;
mod stub;
mod stub_asm;
mod stub_rpc;

#[cfg(test)]
mod tests;

pub use super::common::{
    LIVE_STUB_ARCH_ARM64, LIVE_STUB_EXPORT_MAGIC, LIVE_STUB_EXPORT_VERSION,
    LIVE_STUB_LIFELINE_SOCKET_PEEK, LiveStubSlotV1,
};
pub use handover::{LIVE_STUB_FD_COUNT, LiveStubExportV1, StagedLiveSpace, stub_abi_digest};
pub use platform::{SeccompTrapPlatform, StubLayout, VcpuSlotLayout};
