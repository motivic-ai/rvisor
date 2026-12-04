#![forbid(unsafe_code)]

//! Guest virtual address spaces, VMA mappings, file backing content (`FileContent`),
//! reverse-mapped shared/private file `mmap`, extent-backed page cache, copy-on-write,
//! page-fault resolution (`SIGSEGV` / `SIGBUS`), virtual-address guest copy, and fixed
//! Rule H2 signal-return trampoline mapping (`rvisor-kernel-mm`, Packages R5 + F3).
//!
//! # Architecture
//! - **Columnar tables (`rvisor-kernel-table`):** `AddressSpace`, `Mapping`, and
//!   `FileContent` rows live in `Table<AddressSpace>`, `Table<Mapping>`, and
//!   `Table<FileContent>` with cache-line-padded per-row lock columns strictly ordered
//!   per [`rvisor_kernel_core::LockLevel`]:
//!   `LockLevel::AddressSpaceMapping` (40) < `LockLevel::FileContent` (50) <
//!   `LockLevel::AddressSpaceActive` (100) < `LockLevel::ExtentMap` (110).
//! - **File content & reverse map (Package F3):** `FileContent` owns an extent-backed
//!   page cache (`FileExtentMap`), optional lock-free lazy [`FileBacking`], and a
//!   `SortedPrunedVec` reverse map (`ReverseMap`, see `BENCHMARKS.md`) enabling
//!   synchronous invalidation across all mapped address spaces on `truncate_file` and
//!   `MAP_SHARED` extent copy-up (Hazard A:F6).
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
mod device;
pub mod error;
pub mod file_content;
mod file_mm;
mod guest_word;
mod pinned;
mod platform_ops;
pub mod space;
pub mod trampoline;
pub mod types;
mod vma;

pub use device::{DeviceIo, DeviceMapping, DeviceRunInfo};
pub use error::{FaultError, FaultResolution, MmError};
pub use file_content::{
    FileBacking, FileContentInfo, FileExtentInit, PageInExtent, PageInOutcome, RmapEntry,
};
pub use guest_word::{ResolvedGuestWord, SharedFutexBacking};
pub use pinned::PinnedGuestBacking;
pub use space::{ForkHints, MmConfig, MmManager, VdsoConfig};
pub use trampoline::{ARM64_SIGRETURN_TRAMPOLINE, TrampolineConfig, X86_64_SIGRETURN_TRAMPOLINE};
pub use types::{
    AddressSpaceActiveMeta, AddressSpaceMappingMeta, FileContentMeta, Madvise, MappingFlags,
    MappingKind, MappingRow, NamedVmaInfo, VmaInfo, VmaOrigin, align_down, align_up, prot_from_abi,
    prot_to_abi,
};
