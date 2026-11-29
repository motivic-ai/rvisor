//! Per-call guest identity context (`ThreadGroup`, `uid`, `gid`) and shared wire validators.

use core::cell::Cell;
use core::marker::PhantomData;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_fs::AttrContext;
use rvisor_kernel_table::Handle;

/// Calling task context for `/run/rvisor` operations that inspect credentials
/// (`0o600` root-only knobs) or scope state to a [`ThreadGroup`] (`/run/rvisor/signal`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct CallingContext {
    pub thread_group: Handle<ThreadGroup>,
    pub uid: u32,
    pub gid: u32,
}

impl Default for CallingContext {
    fn default() -> Self {
        Self {
            thread_group: Handle::INVALID,
            uid: 0,
            gid: 0,
        }
    }
}

thread_local! {
    static CALLING_CTX: Cell<CallingContext> = const {
        Cell::new(CallingContext {
            thread_group: Handle::INVALID,
            uid: 0,
            gid: 0,
        })
    };
}

/// RAII guard restoring the previous thread-local [`CallingContext`] on drop.
#[must_use = "CallingContextGuard restores the previous CallingContext when dropped"]
pub struct CallingContextGuard {
    prev: CallingContext,
    _not_send: PhantomData<*const ()>,
}

impl Drop for CallingContextGuard {
    fn drop(&mut self) {
        let _ = CALLING_CTX.try_with(|slot| slot.set(self.prev));
    }
}

/// Install a scoped [`CallingContext`] on the current thread until the returned guard drops.
pub fn enter_calling_context(ctx: CallingContext) -> CallingContextGuard {
    let prev = CALLING_CTX.with(|slot| slot.replace(ctx));
    CallingContextGuard {
        prev,
        _not_send: PhantomData,
    }
}

/// Execute `f` with `ctx` installed as the calling task context.
pub fn with_calling_context<R>(ctx: CallingContext, f: impl FnOnce() -> R) -> R {
    let _guard = enter_calling_context(ctx);
    f()
}

/// Execute `f` with `thread_group` set on the current [`CallingContext`] (preserving `uid`/`gid`).
pub fn with_calling_thread_group<R>(tg: Handle<ThreadGroup>, f: impl FnOnce() -> R) -> R {
    let mut ctx = current_calling_context();
    ctx.thread_group = tg;
    with_calling_context(ctx, f)
}

/// Execute `f` with `uid` set on the current [`CallingContext`] (preserving `thread_group`/`gid`).
pub fn with_calling_uid<R>(uid: u32, f: impl FnOnce() -> R) -> R {
    let mut ctx = current_calling_context();
    ctx.uid = uid;
    with_calling_context(ctx, f)
}

/// Return the active thread-local [`CallingContext`].
#[inline]
pub fn current_calling_context() -> CallingContext {
    CALLING_CTX.with(Cell::get)
}

/// Return the effective caller UID (`AttrContext::uid` if non-zero, else the scoped calling UID).
#[inline]
pub(crate) fn effective_uid(attr_ctx: &AttrContext) -> u32 {
    if attr_ctx.uid != 0 {
        attr_ctx.uid
    } else {
        current_calling_context().uid
    }
}

/// Enforce root-only (`uid == 0`) access on `0o600` control files.
#[inline]
pub(crate) fn require_root(attr_ctx: &AttrContext) -> Result<(), Errno> {
    if effective_uid(attr_ctx) != 0 {
        return Err(Errno::EACCES);
    }
    Ok(())
}

/// Reject writable open flags on read-only (`0o444`) attribute files.
#[inline]
pub(crate) fn require_readonly_open(attr_ctx: &AttrContext) -> Result<(), Errno> {
    if attr_ctx.flags.is_writable() {
        return Err(Errno::EACCES);
    }
    Ok(())
}

/// Validate that `token` is a non-empty single wire token with no whitespace or control bytes.
pub(crate) fn validate_single_token(token: &str) -> Result<(), Errno> {
    if token.is_empty()
        || token
            .chars()
            .any(|c| c.is_ascii_whitespace() || c.is_control())
    {
        return Err(Errno::EINVAL);
    }
    Ok(())
}
