#![forbid(unsafe_code)]

//! Guest virtual address spaces, VMA mappings, copy-on-write, page-fault resolution,
//! virtual-address guest copy, and fixed Rule H2 signal-return trampoline mapping
//! (`rvisor-kernel-mm`, Package R5).
//!
//! # Architecture
//! - **Columnar tables (`rvisor-kernel-table`):** `AddressSpace` and `Mapping` rows live
//!   in `Table<AddressSpace>` and `Table<Mapping>` with two cache-line-padded per-row lock
//!   columns strictly ordered per [`rvisor_kernel_core::LockLevel`]:
//!   `LockLevel::AddressSpaceMapping` (40) before `LockLevel::AddressSpaceActive` (100).
//! - **Derived sorted-vector VMA index:** Mirrors canonical `Table<Mapping>` rows for
//!   fast O(log N) fault lookups and top-down gap allocation (see `BENCHMARKS.md`).
//! - **Rule H2 layout & immutable trampoline:** Enforces `platform.layout()` generically
//!   (both `ARM64_LAYOUT` and future `X86_64_LAYOUT`), mapping a shared read+exec
//!   signal-return trampoline page at `layout.sigreturn_trampoline_page` on every new
//!   address space and rejecting any guest operation targeting reserved holes.
//! - **Fault path & imprecise `Access::UNKNOWN`:** Releases `AddressSpaceMapping` before
//!   calling `Platform::map` / `Platform::protect`, tracks installed per-page protections
//!   to infer write faults from `ptrace`'s imprecise `Access::UNKNOWN`, and breaks CoW
//!   sharing at 4 KiB page granularity without mutating shared extents.
//! - **Virtual-address guest copy:** Translates and copies resident ranges under
//!   `AddressSpaceActive` held **shared** (preventing concurrent `fork_cow` races),
//!   breaks CoW with atomic `downgrade()` before warden writes, delegates writes to
//!   `rvisor-kernel-frames` (marking software dirty pages), and drops all locks before
//!   faulting non-resident pages.

mod active;
pub mod error;
mod platform_ops;
pub mod space;
pub mod trampoline;
pub mod types;
mod vma;

pub use error::{FaultError, FaultResolution, MmError};
pub use space::{MmConfig, MmManager};
pub use trampoline::{ARM64_SIGRETURN_TRAMPOLINE, TrampolineConfig, X86_64_SIGRETURN_TRAMPOLINE};
pub use types::{
    AddressSpaceActiveMeta, AddressSpaceMappingMeta, MappingFlags, MappingKind, MappingRow,
    VmaInfo, align_down, align_up, prot_from_abi, prot_to_abi,
};
