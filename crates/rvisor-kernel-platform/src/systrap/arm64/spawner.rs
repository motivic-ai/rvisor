//! Process-lifetime raw-cloned `StubSpawner` thread (`rseq == NULL`, guard page)
//! and per-platform `NotifWatcher` background thread for `SECCOMP_RET_USER_NOTIF`.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_PRIVATE, PROT_NONE, PROT_READ, PROT_WRITE};
use rvisor_kernel_abi::signal::SIG_SETMASK;
use rvisor_kernel_core::PlatformError;

use super::super::common::{
    EPOLLERR, EPOLLHUP, EPOLLIN, EpollEvent, FALLBACK_MAX_FD_CAP, SECCOMP_IOCTL_NOTIF_ID_VALID,
    SECCOMP_IOCTL_NOTIF_RECV, SeccompNotif, epoll_create1_cloexec, epoll_ctl_add, epoll_ctl_del,
    errno_to_platform_error, eventfd2_cloexec_nonblock, raw_atomic,
};
use super::abi::{
    CLONE_THREAD_FLAGS, KICK_SIG, NOTIF_SHUTDOWN_TOKEN, NOTIF_TOKEN_NONE, SPAWNER_GUARD_SIZE,
    SPAWNER_MAP_SIZE, SPAWNER_STACK_SIZE, SpawnRequest,
};
use super::bpf::{fallback_max_close_fd, random_probe_start_slot, stub_section_offsets};
use super::stub::StubProcess;
use super::stub_asm::__rvisor_arm64_systrap_spawner_loop;
use crate::host::OwnedFd;
use crate::sys;

// ---------------------------------------------------------------------------
// Dedicated process-lifetime raw-cloned spawner thread (`rseq == NULL`, guard page)
// ---------------------------------------------------------------------------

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
    // Allocate `PROT_NONE` guard page + RW spawner stack.
    // SAFETY: Private anonymous mapping owned for the lifetime of the warden process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_MAP_SIZE,
            PROT_NONE as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }
    .map_err(errno_to_platform_error)?;
    // SAFETY: `[stack_base + SPAWNER_GUARD_SIZE, stack_base + SPAWNER_MAP_SIZE)` lies
    // inside the fresh private mapping allocated immediately above.
    if let Err(err) = unsafe {
        sys::mprotect(
            stack_base + SPAWNER_GUARD_SIZE,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
        )
    } {
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
        return Err(errno_to_platform_error(err));
    }
    let stack_top = (stack_base + SPAWNER_MAP_SIZE) & !0xf;

    let spawner: &'static StubSpawner = Box::leak(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: UnsafeCell::new(SpawnRequest {
            state: AtomicU32::new(0),
            warden_pid: 0,
            code_fd: -1,
            mm_req_fd: -1,
            shm_fd: -1,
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
    let entry_ptr = __rvisor_arm64_systrap_spawner_loop as *const () as usize;
    let tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `x3 (tls) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq == NULL`, `robust_list == NULL`, `tpidr_el0 == 0`, and all signals masked.
    // - In the child thread (`x0 == 0`), `sp` is `stack_top` and execution moves `x19 = req_ptr`
    //   and branches straight to pure-asm `__rvisor_arm64_systrap_spawner_loop`.
    // - In the parent (`x0 != 0`), control skips directly to `2:` without touching `x19`.
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            "mov x29, #0",
            "mov x30, #0",
            "mov x19, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") CLONE_THREAD_FLAGS as isize => tid,
            in("x1") stack_top,
            in("x2") 0usize,
            in("x3") 0usize, // tls = 0 -> rseq == NULL
            in("x4") 0usize,
            in("x9") entry_ptr,
            in("x10") req_ptr,
            options(nostack),
        );
    }

    if masked {
        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);
    }

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` was mapped above and no spawner thread started.
        let _ = unsafe { sys::munmap(stack_base, SPAWNER_MAP_SIZE) };
        return Err(errno_to_platform_error(err));
    }

    Ok(spawner)
}

impl StubSpawner {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_stub(
        &self,
        code_fd: i32,
        mm_req_fd: i32,
        shm_fd: i32,
        parent_sock_fd: i32,
        child_sock_fd: i32,
        reply_fd: i32,
        skip_pdeathsig: bool,
    ) -> Result<i32, PlatformError> {
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let req_ptr = self.req.get();
        let (entry_off, _, _, _) = stub_section_offsets();

        // SAFETY: Caller holds `self.lock` and spawner thread is parked waiting for `state == 1`.
        // Raw pointer projection never forms `&SpawnRequest`.
        let state_word = unsafe {
            core::ptr::write_volatile(&raw mut (*req_ptr).warden_pid, sys::getpid());
            core::ptr::write_volatile(&raw mut (*req_ptr).code_fd, code_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).mm_req_fd, mm_req_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).shm_fd, shm_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).parent_sock_fd, parent_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).child_sock_fd, child_sock_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).reply_fd, reply_fd);
            core::ptr::write_volatile(&raw mut (*req_ptr).max_fd_fallback, fallback_max_close_fd());
            core::ptr::write_volatile(
                &raw mut (*req_ptr).skip_pdeathsig,
                u32::from(skip_pdeathsig),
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

        // SAFETY: Spawner published `state = 0` with Release barrier after writing `result`.
        let raw_pid = unsafe { core::ptr::read_volatile(&raw const (*req_ptr).result) };
        sys::decode_ret(raw_pid)
            .map(|pid| pid as i32)
            .map_err(errno_to_platform_error)
    }
}

// ---------------------------------------------------------------------------
// Single background `NotifWatcher` thread per `SeccompTrapPlatform`
// ---------------------------------------------------------------------------
//
// Handles the rare arm64 `-514`/`-516` (`args[0]_lo == 0xFFFF_FDFE || 0xFFFF_FDFC`)
// `SECCOMP_RET_USER_NOTIF` slow path so arbitrary 64-bit `x0` values (such as
// `0x0000_7EFD_FFFF_FDFC` or `0x1234_5678_FFFF_FDFC`) are recovered losslessly
// before Linux arm64 `do_signal()` can clobber them to `-EINTR`.

pub(super) type NotifEntryMap = HashMap<u64, (Arc<OwnedFd>, Weak<StubProcess>)>;

pub(super) struct NotifWatcherShared {
    pub(super) epfd: OwnedFd,
    pub(super) shutdown_efd: OwnedFd,
    pub(super) shutdown: AtomicBool,
    /// Monotonic, non-reusable `epoll_event.data` token allocator (`1..u64::MAX`).
    /// Keying `entries` by `u64` token rather than raw OS fd prevents fd-reuse ABA
    /// races when `destroy_address_space()` + `new_address_space()` reuse an OS fd
    /// while a stale epoll event for the old space is still queued in `events[..n]`.
    pub(super) next_token: AtomicU64,
    /// Map from unique registration `token` -> `(Arc<OwnedFd>, Weak<StubProcess>)`.
    /// Holding `Arc<OwnedFd>` during `ioctl` prevents fd closure/reuse races;
    /// `epoll_ctl(EPOLL_CTL_DEL)` always runs before the last `Arc<OwnedFd>` drops.
    pub(super) entries: Mutex<NotifEntryMap>,
}

impl NotifWatcherShared {
    pub(super) fn register(
        &self,
        fd_arc: Arc<OwnedFd>,
        stub: Weak<StubProcess>,
    ) -> Result<u64, PlatformError> {
        let raw_fd = fd_arc.as_raw_fd();
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);
        assert!(token != NOTIF_TOKEN_NONE && token != NOTIF_SHUTDOWN_TOKEN);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutdown.load(Ordering::Acquire) {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        entries.insert(token, (Arc::clone(&fd_arc), stub));
        if let Err(err) = epoll_ctl_add(self.epfd.as_raw_fd(), raw_fd, EPOLLIN, token) {
            entries.remove(&token);
            return Err(err);
        }
        Ok(token)
    }

    pub(super) fn unregister(&self, token: u64) {
        if token == NOTIF_TOKEN_NONE || token == NOTIF_SHUTDOWN_TOKEN {
            return;
        }
        let removed = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let item = entries.remove(&token);
            if let Some((ref fd_arc, _)) = item {
                // Always remove from epoll BEFORE `fd_arc` can drop and close the OS fd!
                epoll_ctl_del(self.epfd.as_raw_fd(), fd_arc.as_raw_fd());
            }
            item
        };
        drop(removed);
    }

    /// Mark the watcher shut down, drain all registered notification fds from
    /// `epoll`, and kick any active vCPU slots so no thread blocked in
    /// `seccomp_do_user_notification` can hang forever after a fatal watcher error.
    pub(super) fn fail_and_wake_all(&self) {
        self.shutdown.store(true, Ordering::Release);
        let drained: Vec<(Arc<OwnedFd>, Weak<StubProcess>)> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .drain()
                .map(|(_, (fd_arc, weak))| {
                    epoll_ctl_del(self.epfd.as_raw_fd(), fd_arc.as_raw_fd());
                    (fd_arc, weak)
                })
                .collect()
        };
        for (_, weak_stub) in &drained {
            if let Some(stub) = weak_stub.upgrade() {
                stub.wake_all_active_slots();
            }
        }
        drop(drained);
    }
}

pub(super) struct NotifWatcher {
    shared: Arc<NotifWatcherShared>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl NotifWatcher {
    pub(super) fn start() -> Result<Self, PlatformError> {
        let epfd = epoll_create1_cloexec()?;
        let shutdown_efd = eventfd2_cloexec_nonblock()?;
        epoll_ctl_add(
            epfd.as_raw_fd(),
            shutdown_efd.as_raw_fd(),
            EPOLLIN,
            NOTIF_SHUTDOWN_TOKEN,
        )?;

        let shared = Arc::new(NotifWatcherShared {
            epfd,
            shutdown_efd,
            shutdown: AtomicBool::new(false),
            next_token: AtomicU64::new(1),
            entries: Mutex::new(HashMap::new()),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvisor-arm64-notif".to_owned())
            .spawn(move || notif_watcher_loop(&thread_shared))
            .map_err(|_| PlatformError::OutOfMemory)?;

        Ok(Self {
            shared,
            thread: Mutex::new(Some(handle)),
        })
    }

    pub(super) fn shared(&self) -> Arc<NotifWatcherShared> {
        Arc::clone(&self.shared)
    }

    pub(super) fn shutdown_and_join(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        let val: u64 = 1;
        let _ = sys::write_all(self.shared.shutdown_efd.as_raw_fd(), &val.to_ne_bytes());
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
        // Clean up any leftover registered fds after thread exit.
        let leftover: Vec<(Arc<OwnedFd>, Weak<StubProcess>)> = {
            let mut entries = self
                .shared
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            entries
                .drain()
                .map(|(_, (fd_arc, w))| {
                    epoll_ctl_del(self.shared.epfd.as_raw_fd(), fd_arc.as_raw_fd());
                    (fd_arc, w)
                })
                .collect()
        };
        drop(leftover);
    }
}

impl Drop for NotifWatcher {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

pub(super) fn notif_watcher_loop(shared: &NotifWatcherShared) {
    let mut events = [EpollEvent::default(); 32];
    let epfd = shared.epfd.as_raw_fd();

    while !shared.shutdown.load(Ordering::Acquire) {
        // SAFETY: `events` is a valid writable array of 32 `EpollEvent` structs.
        let n = match sys::decode_ret(unsafe {
            sys::syscall6(
                sys::SYS_EPOLL_PWAIT,
                epfd as isize as usize,
                events.as_mut_ptr() as usize,
                events.len(),
                (-1isize) as usize,
                0,
                0,
            )
        }) {
            Ok(n) => n,
            Err(e) if e == Errno::EINTR.raw() => continue,
            Err(_) => {
                shared.fail_and_wake_all();
                break;
            }
        };

        for ev in &events[..n] {
            let token = ev.data;
            if token == NOTIF_SHUTDOWN_TOKEN {
                return;
            }
            if (ev.events & (EPOLLHUP | EPOLLERR)) != 0 {
                // Safe against fd-reuse ABA: if `token` was already unregistered,
                // `unregister(token)` is a no-op and never touches a newer space's token.
                shared.unregister(token);
                continue;
            }
            if (ev.events & EPOLLIN) == 0 {
                continue;
            }

            let entry_opt = {
                let entries = shared
                    .entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                entries
                    .get(&token)
                    .map(|(fd_arc, weak)| (Arc::clone(fd_arc), weak.clone()))
            };
            let Some((fd_arc, weak_stub)) = entry_opt else {
                // Stale event from an already-unregistered space; ignore cleanly.
                continue;
            };
            let Some(stub) = weak_stub.upgrade() else {
                shared.unregister(token);
                continue;
            };

            // Linux requires `SeccompNotif` to be zero-initialized before `SECCOMP_IOCTL_NOTIF_RECV`.
            let mut req = SeccompNotif::default();
            // SAFETY: `fd_arc` keeps `notif_fd` open for the entire `ioctl`, and `req` is valid/zeroed.
            let recv_res = unsafe {
                sys::ioctl(
                    fd_arc.as_raw_fd(),
                    SECCOMP_IOCTL_NOTIF_RECV,
                    (&raw mut req) as usize,
                )
            };
            if recv_res.is_ok() {
                handle_user_notif(&stub, fd_arc.as_raw_fd(), &req);
            }
        }
    }
}

/// Synchronized `USER_NOTIF` handler (serialized with `run()` exit by `slot.notif_mu`).
///
/// `req.pid` names the notifying vCPU thread. Holding that slot's `notif_mu` across
/// `NOTIF_ID_VALID`, `notif_x0`/`notif_pc`/`notif_gen` publication, and the
/// thread-directed `KICK_SIG` ensures `NotifWatcher` can NEVER send a stray
/// `KICK_SIG (64)` after `Platform::run` has exited and drained kicks, and can NEVER
/// overwrite `notif_x0`/`notif_pc` belonging to a later `run_gen`.
pub(super) fn handle_user_notif(stub: &StubProcess, notif_fd: i32, req: &SeccompNotif) {
    let Some(slot) = stub.slot_by_tid(req.pid as i32) else {
        return;
    };
    let _guard = slot
        .notif_mu
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let g = stub.slot_run_gen(slot.index).load(Ordering::Acquire);
    // Only act while a `run()` is actively in guest code (`run_gen` is odd).
    if (g & 1) == 0 {
        return;
    }
    // Idempotent guard: at most one notification per `run_gen`.
    if stub.slot_notif_gen(slot.index).load(Ordering::Acquire) == g {
        return;
    }

    // Confirm the vCPU thread is STILL blocked inside `seccomp_do_user_notification`
    // (if an async `kick()` or `SIGKILL` already interrupted it, `ID_VALID` fails `ENOENT`).
    let mut id = req.id;
    // SAFETY: `notif_fd` is kept live by `fd_arc` and `id` is a valid `u64`.
    if unsafe {
        sys::ioctl(
            notif_fd,
            SECCOMP_IOCTL_NOTIF_ID_VALID,
            (&raw mut id) as usize,
        )
    }
    .is_err()
    {
        return;
    }

    let ro = stub.slot_ro(slot.index);
    // SAFETY: `ro` is mapped RW in warden (RO in stub) and serialized by `notif_mu`
    // while `run_gen == g` (odd); warden reads `notif_x0`/`notif_pc` only after acquiring
    // `notif_mu` on exit.
    unsafe {
        core::ptr::write_volatile(&raw mut (*ro).notif_x0, req.data.args[0]);
        core::ptr::write_volatile(&raw mut (*ro).notif_pc, req.data.instruction_pointer);
    }
    stub.slot_notif_gen(slot.index).store(g, Ordering::Release);
    let _ = slot.signal(KICK_SIG);
}
