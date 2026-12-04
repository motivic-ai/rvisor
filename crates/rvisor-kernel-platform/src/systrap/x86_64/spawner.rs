//! Dedicated process-lifetime raw-cloned spawner thread (M4) for Linux x86-64
//! `systrap` stubs.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::SIG_SETMASK;
use rvisor_kernel_core::PlatformError;

use super::super::common::{FALLBACK_MAX_FD_CAP, errno_to_platform_error, raw_atomic};
use super::abi::{
    CLONE_THREAD_FLAGS, SPAWNER_STACK_SIZE, SpawnRequest, fallback_max_close_fd,
    random_probe_start_slot, stub_section_offsets,
};
use super::stub_asm::__rvisor_systrap_spawner_loop;
use crate::sys;

/// Parameters passed to [`StubSpawner::spawn_stub`].
pub(super) struct SpawnParams {
    pub(super) code_fd: i32,
    pub(super) mm_req_fd: i32,
    pub(super) rw_shm_fd: i32,
    pub(super) reply_fd: i32,
    pub(super) parent_sock_fd: i32,
    pub(super) child_sock_fd: i32,
    pub(super) skip_pdeathsig: bool,
}

pub(super) struct StubSpawner {
    lock: Mutex<()>,
    req: UnsafeCell<SpawnRequest>,
}

// SAFETY: Access to `req` is serialized on the caller side by `lock` and synchronized
// with the raw-cloned spawner thread via `req.state` futex Acquire/Release ordering.
unsafe impl Sync for StubSpawner {}

static STUB_SPAWNER: OnceLock<Result<&'static StubSpawner, PlatformError>> = OnceLock::new();

pub(super) fn global_spawner() -> Result<&'static StubSpawner, PlatformError> {
    *STUB_SPAWNER.get_or_init(init_stub_spawner)
}

fn init_stub_spawner() -> Result<&'static StubSpawner, PlatformError> {
    // SAFETY: Private anonymous stack mapping owned for the lifetime of the warden process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }
    .map_err(errno_to_platform_error)?;
    let stack_top = (stack_base + SPAWNER_STACK_SIZE) & !0xf;

    let spawner: &'static StubSpawner = Box::leak(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: UnsafeCell::new(SpawnRequest {
            state: AtomicU32::new(0),
            warden_pid: 0,
            code_fd: -1,
            mm_req_fd: -1,
            rw_shm_fd: -1,
            parent_sock_fd: -1,
            child_sock_fd: -1,
            reply_fd: -1,
            max_fd_fallback: FALLBACK_MAX_FD_CAP as u32,
            skip_pdeathsig: 0,
            probe_start_slot: 0,
            entry_off: 0,
            result: 0,
        }),
    }));

    // Temporarily mask ALL maskable signals across raw `SYS_CLONE` so the spawner thread
    // (and every stub child it forks) starts with all maskable signals blocked from instruction 0.
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    let masked = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)).is_ok();

    let req_ptr = spawner.req.get() as usize;
    let entry_ptr = __rvisor_systrap_spawner_loop as *const () as usize;
    let mut tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `r8 (tls) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq == NULL`, `robust_list == NULL`, `fs_base == 0`, and all signals masked.
    // - In the child thread (`rax == 0`), `rsp` is already `stack_top` and execution
    //   jumps straight to pure-asm `__rvisor_systrap_spawner_loop` with `r15 = req_ptr`.
    // - In the parent (`rax != 0`), control jumps to `2:` without clobbering registers.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "jmp r14",
            "2:",
            inlateout("rax") sys::SYS_CLONE as isize => tid,
            in("rdi") CLONE_THREAD_FLAGS,
            in("rsi") stack_top,
            in("rdx") 0usize,
            in("r10") 0usize,
            in("r8") 0usize,
            in("r14") entry_ptr,
            in("r15") req_ptr,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }

    if masked {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);
    }

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` was mapped above and no spawner thread started.
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_STACK_SIZE) };
        return Err(errno_to_platform_error(err));
    }

    Ok(spawner)
}

impl StubSpawner {
    pub(super) fn spawn_stub(&self, params: SpawnParams) -> Result<i32, PlatformError> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req_ptr = self.req.get();
        let (entry_off, _, _, _) = stub_section_offsets();

        // SAFETY: Caller holds `self.lock` and spawner thread is parked waiting for `state == 1`.
        // Raw pointer projection `&*(&raw const (*req_ptr).state)` never forms `&SpawnRequest`.
        let state_word = unsafe {
            core::ptr::write_volatile(&raw mut (*req_ptr).warden_pid, sys::getpid());
            core::ptr::write_volatile(&raw mut (*req_ptr).code_fd, params.code_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).mm_req_fd, params.mm_req_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).rw_shm_fd, params.rw_shm_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).reply_fd, params.reply_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).parent_sock_fd, params.parent_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).child_sock_fd, params.child_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).max_fd_fallback, fallback_max_close_fd());
            core::ptr::write_volatile(
                &raw mut (*req_ptr).skip_pdeathsig,
                u32::from(params.skip_pdeathsig),
            );
            core::ptr::write_volatile(
                &raw mut (*req_ptr).probe_start_slot,
                random_probe_start_slot(),
            );
            core::ptr::write_volatile(&raw mut (*req_ptr).entry_off, entry_off);
            core::ptr::write_volatile(&raw mut (*req_ptr).result, 0);
            raw_atomic(&raw const (*req_ptr).state)
        };

        state_word.store(1, Ordering::Release);
        sys::futex_wake_private(state_word, 1);

        while state_word.load(Ordering::Acquire) != 0 {
            sys::futex_wait_private(state_word, 1);
        }

        // SAFETY: Spawner published `state = 0` with full-barrier `xchg` after writing `result`.
        let raw_pid = unsafe { core::ptr::read_volatile(&raw const (*req_ptr).result) };
        sys::decode_ret(raw_pid)
            .map(|pid| pid as i32)
            .map_err(errno_to_platform_error)
    }
}
