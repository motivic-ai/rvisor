//! Guest futex key resolution and robust-list cleanup at thread exit.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::AddressSpace;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{FutexKey, FutexMemError, GuestFutexMemory, RobustListState, TaskTables};

use crate::GuestMm;

/// Copy-based futex word access for robust-list cleanup at thread exit.
/// Resolve the futex key for `(as_handle, uaddr, private)` outside all kernel locks.
///
/// For `private == true`, returns `FutexKey::Private` directly without touching
/// guest memory (matching Linux, which allows e.g. `uaddr1 == NULL` in private
/// `FUTEX_WAKE_OP`). For `private == false`, resolves the VMA/backing via
/// `GuestMm::resolve_shared_futex_key`, faulting in unmaterialized anonymous
/// `MAP_SHARED` pages if needed.
pub(crate) fn resolve_futex_key(
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    uaddr: u64,
    private: bool,
) -> Result<FutexKey, Errno> {
    if (uaddr & 3) != 0 {
        return Err(Errno::EINVAL);
    }
    if private {
        return Ok(FutexKey::Private {
            address_space: as_handle,
            uaddr,
        });
    }
    for _ in 0..64 {
        match mm.resolve_shared_futex_key(as_handle, uaddr) {
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::PrivateMapping)) => {
                return Ok(FutexKey::SharedPrivate {
                    address_space: as_handle,
                    uaddr,
                });
            }
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::File {
                file_content_id,
                offset,
            })) => {
                return Ok(FutexKey::Shared {
                    backing_id: file_content_id,
                    offset,
                });
            }
            Ok(Some(rvisor_kernel_mm::SharedFutexBacking::SharedAnon { extent_id, offset })) => {
                return Ok(FutexKey::SharedAnon { extent_id, offset });
            }
            Ok(None) => {
                let mut buf = [0u8; 4];
                mm.copy_in(as_handle, uaddr, &mut buf)
                    .map_err(|e| e.to_errno())?;
            }
            Err(rvisor_kernel_mm::MmError::Unsupported) => {
                return Ok(FutexKey::SharedPrivate {
                    address_space: as_handle,
                    uaddr,
                });
            }
            Err(err) => return Err(err.to_errno()),
        }
    }
    Err(Errno::EAGAIN)
}

/// Non-faulting atomic read/CAS view over a single writable guest `u32` word,
/// used during `exit_robust_list_guest` under `AddressSpaceActive` shared (100)
/// before acquiring `FutexBucket` (140).
struct RobustWordMem<'a> {
    load: &'a crate::ctx::GuestU32Reader<'a>,
    cas: &'a crate::ctx::GuestU32Cas<'a>,
    uaddr: u64,
}

impl GuestFutexMemory for RobustWordMem<'_> {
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

fn read_guest_u64(mm: &dyn GuestMm, as_handle: Handle<AddressSpace>, uaddr: u64) -> Option<u64> {
    if (uaddr & 7) != 0 {
        return None;
    }
    let mut b = [0u8; 8];
    mm.copy_in(as_handle, uaddr, &mut b).ok()?;
    Some(u64::from_le_bytes(b))
}

/// Walk a dying thread's robust futex list with zero locks held, marking each
/// futex owned by `tid` with `FUTEX_OWNER_DIED` via `with_writable_u32_word`
/// (preserving strict lock order `AddressSpaceActive (100) < FutexBucket (140)`)
/// and waking a waiting task outside all locks.
pub(super) fn exit_robust_list_guest(
    tasks: &TaskTables,
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    tid: u32,
    robust: RobustListState,
) {
    if !robust.is_active() || tid == 0 {
        return;
    }
    let head = robust.head;
    let Some(mut entry) = read_guest_u64(mm, as_handle, head) else {
        return;
    };
    let Some(offset_addr) = head.checked_add(8) else {
        return;
    };
    let Some(futex_offset_raw) = read_guest_u64(mm, as_handle, offset_addr) else {
        return;
    };
    let futex_offset = futex_offset_raw as i64;
    let Some(pending_ptr_addr) = head.checked_add(16) else {
        return;
    };
    let Some(pending_raw) = read_guest_u64(mm, as_handle, pending_ptr_addr) else {
        return;
    };
    let pending_is_pi = (pending_raw & 1) != 0;
    let pending_addr = pending_raw & !1u64;

    let mut count = 0usize;
    while (entry & !1u64) != head && count < rvisor_kernel_task::ROBUST_LIST_LIMIT {
        let entry_is_pi = (entry & 1) != 0;
        let curr = entry & !1u64;
        if curr == 0 {
            break;
        }
        let Some(next_entry) = read_guest_u64(mm, as_handle, curr) else {
            break;
        };
        if curr != pending_addr {
            let uaddr = curr.wrapping_add(futex_offset as u64);
            handle_robust_futex_death_guest(tasks, mm, as_handle, tid, uaddr, entry_is_pi);
        }
        if (next_entry & !1u64) == curr {
            break;
        }
        entry = next_entry;
        count += 1;
    }

    if pending_addr != 0 && pending_addr != head {
        let uaddr = pending_addr.wrapping_add(futex_offset as u64);
        handle_robust_futex_death_guest(tasks, mm, as_handle, tid, uaddr, pending_is_pi);
    }
}

fn handle_robust_futex_death_guest(
    tasks: &TaskTables,
    mm: &dyn GuestMm,
    as_handle: Handle<AddressSpace>,
    tid: u32,
    uaddr: u64,
    is_pi: bool,
) {
    if (uaddr & 3) != 0 {
        return;
    }
    let Ok(key) = resolve_futex_key(mm, as_handle, uaddr, false) else {
        return;
    };
    let alt_key = match key {
        FutexKey::SharedPrivate {
            address_space,
            uaddr,
        } => Some(FutexKey::Private {
            address_space,
            uaddr,
        }),
        _ => None,
    };
    let futex = tasks.futex_table();

    for _ in 0..64 {
        let mut res = None;
        match mm.with_writable_u32_word(as_handle, uaddr, &mut |load, cas| {
            let mem = RobustWordMem { load, cas, uaddr };
            res = Some(futex.mark_robust_futex_died_locked(tid, key, alt_key, is_pi, uaddr, &mem));
        }) {
            Ok(true) => match res.expect("callback ran") {
                Ok((_, to_wake)) => {
                    if let Some(task) = to_wake {
                        let _ = tasks.wake_task(task);
                    }
                    return;
                }
                Err(rvisor_kernel_task::FutexError::WouldFault(_)) => {
                    if mm
                        .handle_fault(as_handle, uaddr, rvisor_kernel_core::Access::WRITE)
                        .is_err()
                    {
                        return;
                    }
                }
                Err(_) => return,
            },
            Ok(false) => {
                if mm
                    .handle_fault(as_handle, uaddr, rvisor_kernel_core::Access::WRITE)
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => return,
        }
    }
}
