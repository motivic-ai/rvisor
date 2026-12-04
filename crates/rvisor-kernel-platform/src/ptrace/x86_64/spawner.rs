//! Process-lifetime `rseq`-free stub spawner thread and raw stub lifecycle.

use core::arch::asm;
use core::mem::offset_of;
use core::sync::atomic::{AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::{Mutex, OnceLock};

use rvisor_kernel_abi::signal::{SIG_SETMASK, SIGKILL};
use rvisor_kernel_core::PlatformError;

use crate::sys::{
    self, MAP_ANONYMOUS, MAP_PRIVATE, PROT_READ, PROT_WRITE, SYS_CLONE, errno_to_platform_error,
};

use super::stub_asm::{__rvisor_ptrace_spawner_loop, StubTemplate};
use super::{create_socketpair, kill_and_reap_tid, recv_stub_resp};

const CLONE_SPAWNER_FLAGS: usize = sys::CLONE_VM
    | sys::CLONE_FS
    | sys::CLONE_FILES
    | sys::CLONE_SIGHAND
    | sys::CLONE_THREAD
    | sys::CLONE_SETTLS;
const SPAWNER_STACK_SIZE: usize = 16 * 1024;

/// Shared request block synchronized between callers and the raw-cloned
/// process-lifetime stub spawner thread.
///
/// Every field read or written across the futex handshake is atomic so callers
/// only ever hold `&SpawnRequest` (eliminating `&mut` aliasing UB across
/// concurrent spawner-thread accesses and requiring no `unsafe impl Sync`).
#[repr(C)]
struct SpawnRequest {
    /// Futex state: `0` = idle, `1` = spawn requested.
    state: AtomicU32,
    _pad0: u32,
    warden_pid: AtomicI32,
    child_sock: AtomicI32,
    stub_base: AtomicU64,
    parent_sock: AtomicI32,
    _pad1: u32,
    result: AtomicIsize,
}

const _: () = {
    assert!(core::mem::size_of::<AtomicU32>() == 4);
    assert!(core::mem::size_of::<AtomicI32>() == 4);
    assert!(core::mem::size_of::<AtomicU64>() == 8);
    assert!(core::mem::size_of::<AtomicIsize>() == 8);
    assert!(offset_of!(SpawnRequest, state) == 0);
    assert!(offset_of!(SpawnRequest, warden_pid) == 8);
    assert!(offset_of!(SpawnRequest, child_sock) == 12);
    assert!(offset_of!(SpawnRequest, stub_base) == 16);
    assert!(offset_of!(SpawnRequest, parent_sock) == 24);
    assert!(offset_of!(SpawnRequest, result) == 32);
    assert!(core::mem::size_of::<SpawnRequest>() == 40);
};

pub(super) struct StubSpawner {
    lock: Mutex<()>,
    req: SpawnRequest,
}

static STUB_SPAWNER: OnceLock<Result<&'static StubSpawner, i32>> = OnceLock::new();

pub(super) fn stub_spawner() -> Result<&'static StubSpawner, i32> {
    *STUB_SPAWNER.get_or_init(init_stub_spawner)
}

fn init_stub_spawner() -> Result<&'static StubSpawner, i32> {
    // Allocate a dedicated stack for the raw-cloned spawner thread.
    // SAFETY: Private anonymous stack mapping owned for the lifetime of the process.
    let stack_base = unsafe {
        sys::mmap(
            0,
            SPAWNER_STACK_SIZE,
            (PROT_READ | PROT_WRITE) as usize,
            (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
            -1,
            0,
        )
    }?;
    let stack_top = (stack_base + SPAWNER_STACK_SIZE) & !0xf;

    let server_ptr = Box::into_raw(Box::new(StubSpawner {
        lock: Mutex::new(()),
        req: SpawnRequest {
            state: AtomicU32::new(0),
            _pad0: 0,
            warden_pid: AtomicI32::new(0),
            child_sock: AtomicI32::new(-1),
            stub_base: AtomicU64::new(0),
            parent_sock: AtomicI32::new(-1),
            _pad1: 0,
            result: AtomicIsize::new(0),
        },
    }));

    // Block all maskable signals across `SYS_clone` so the permanent raw spawner
    // thread starts with every signal masked (preventing host signal handlers from
    // ever running on its stack with `fs_base == 0`), then restore `old_mask` in
    // the parent immediately afterward. Stub children unmask all signals on entry.
    let all_masked = !0u64;
    let mut old_mask = 0u64;
    if let Err(err) = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)) {
        // SAFETY: Spawner thread was never started; reclaim both allocations.
        unsafe {
            let _ = sys::munmap(stack_base, SPAWNER_STACK_SIZE);
            drop(Box::from_raw(server_ptr));
        }
        return Err(err);
    }

    // SAFETY: `server_ptr` is live and properly aligned.
    let req_ptr = unsafe { core::ptr::addr_of!((*server_ptr).req) } as usize;
    let entry_ptr = __rvisor_ptrace_spawner_loop as *const () as usize;
    let mut tid: isize;

    // SAFETY:
    // - `CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD | CLONE_SETTLS`
    //   with `tls (r8) = 0` spawns a raw kernel thread inside the current process with
    //   `rseq = NULL`, `robust_list = NULL`, `fs_base = 0` (never aliasing a dying
    //   caller's TLS), and all maskable signals blocked.
    // - In the child thread (`rax == 0`), `rsp` is already `stack_top` and
    //   control jumps straight to `__rvisor_ptrace_spawner_loop` with `r15 = req_ptr`.
    // - In the parent (`rax != 0`), control jumps to `2:` without clobbering state.
    unsafe {
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "jmp r14",
            "2:",
            inlateout("rax") SYS_CLONE as isize => tid,
            in("rdi") CLONE_SPAWNER_FLAGS,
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

    let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);

    if let Err(err) = sys::decode_ret(tid) {
        // SAFETY: `stack_base` and `server_ptr` were allocated above and no spawner thread started.
        unsafe {
            let _ = sys::munmap(stack_base, SPAWNER_STACK_SIZE);
            drop(Box::from_raw(server_ptr));
        }
        return Err(err);
    }

    // SAFETY: Spawner thread is live for the lifetime of the process; leak `server_ptr` as `'static`.
    Ok(unsafe { &*server_ptr })
}

/// Spawn a fresh isolated stub process via the process-lifetime `rseq`-free
/// raw-cloned spawner thread.
fn spawn_stub_process(
    template: StubTemplate,
    warden_pid: i32,
    child_sock: RawFd,
    parent_sock: RawFd,
) -> Result<i32, i32> {
    let spawner = stub_spawner()?;
    let _guard = spawner
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let req = &spawner.req;
    req.warden_pid.store(warden_pid, Ordering::Relaxed);
    req.child_sock.store(child_sock, Ordering::Relaxed);
    req.stub_base.store(template.base, Ordering::Relaxed);
    req.parent_sock.store(parent_sock, Ordering::Relaxed);
    req.result.store(0, Ordering::Relaxed);

    req.state.store(1, Ordering::Release);
    sys::futex_wake_private(&req.state, 1);

    while req.state.load(Ordering::Acquire) == 1 {
        sys::futex_wait_private(&req.state, 1);
    }

    sys::decode_ret(req.result.load(Ordering::Acquire)).map(|p| p as i32)
}

/// Guard ensuring a newly forked stub is killed and reaped if startup fails.
struct InitStubGuard {
    pid: i32,
    armed: bool,
}

impl InitStubGuard {
    fn new(pid: i32) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InitStubGuard {
    fn drop(&mut self) {
        if self.armed && self.pid > 0 {
            let _ = sys::kill(self.pid, SIGKILL);
            kill_and_reap_tid(self.pid, self.pid);
        }
    }
}

/// A freshly spawned, ready-to-use stub process that has not yet been bound to
/// a `SpaceId`.
pub(super) struct PooledStub {
    pub(super) tgid: i32,
    parent_sock: Option<OwnedFd>,
}

impl PooledStub {
    pub(super) fn into_parts(mut self) -> (i32, OwnedFd) {
        let tgid = self.tgid;
        self.tgid = 0;
        let parent_sock = self
            .parent_sock
            .take()
            .expect("PooledStub parent_sock already taken");
        (tgid, parent_sock)
    }
}

impl Drop for PooledStub {
    fn drop(&mut self) {
        let tgid = self.tgid;
        if tgid > 0 {
            self.tgid = 0;
            let _ = sys::kill(tgid, SIGKILL);
            // Close the control socket before waiting so EOF is delivered alongside SIGKILL.
            self.parent_sock = None;
            kill_and_reap_tid(tgid, tgid);
        }
    }
}

pub(super) fn spawn_raw_stub(template: StubTemplate) -> Result<PooledStub, PlatformError> {
    let (parent_sock, child_sock) = create_socketpair().map_err(errno_to_platform_error)?;
    let warden_pid = sys::getpid();
    let stub_pid = spawn_stub_process(
        template,
        warden_pid,
        child_sock.as_raw_fd(),
        parent_sock.as_raw_fd(),
    )
    .map_err(errno_to_platform_error)?;

    // Close parent's copy of child_sock immediately so EOF detects stub exit.
    drop(child_sock);
    let mut guard = InitStubGuard::new(stub_pid);

    // Wait for the stub's ready notification (confirms PDEATHSIG + munmap done).
    let ready = recv_stub_resp(parent_sock.as_raw_fd()).map_err(errno_to_platform_error)?;
    if ready.result != 0 {
        return Err(errno_to_platform_error((-ready.result) as i32));
    }

    guard.disarm();
    Ok(PooledStub {
        tgid: stub_pid,
        parent_sock: Some(parent_sock),
    })
}
