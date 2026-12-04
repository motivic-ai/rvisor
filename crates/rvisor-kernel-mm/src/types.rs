#![forbid(unsafe_code)]

//! Plain columnar row schemas and mapping descriptors for `rvisor-kernel-mm`.

use std::sync::{Arc, OnceLock};

use rvisor_kernel_abi::mm::{PROT_EXEC, PROT_READ, PROT_WRITE};
use rvisor_kernel_core::Prot;
use rvisor_kernel_core::kind::{Dentry, FileContent, Mapping, Mount};
use rvisor_kernel_table::{Handle, ListHead, define_plain};

use crate::error::MmError;

/// Logical kind of a virtual memory area (`Mapping` row).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub enum MappingKind {
    /// Anonymous `mmap` mapping.
    #[default]
    Anonymous = 1,
    /// Program break (`brk`) heap mapping.
    Brk = 2,
    /// Initial ELF `PT_LOAD` segment.
    ElfLoad = 3,
    /// Fixed Rule H2 read+exec signal-return trampoline page (immutable).
    Trampoline = 4,
    /// Privately mapped pre-existing `ExtentSlice` (e.g., CoW backing or snapshot page).
    PrivateExtent = 5,
    /// File-backed `mmap` mapping referencing a [`FileContent`] row.
    File = 6,
    /// Host device descriptor mapped whole by the platform ([`crate::DeviceMapping`]):
    /// no extents, no copy-on-write, no dirty tracking, not inherited by `fork_cow`.
    /// (7 was the removed `FileSnapshot`; kept unused so old manifests never read as this.)
    Device = 8,
    /// Read-only `vvar` time data page shared by every address space (immutable).
    Vvar = 9,
    /// Read+exec vDSO image page named by `AT_SYSINFO_EHDR` (immutable).
    Vdso = 10,
}

impl MappingKind {
    /// Decode a raw `u8` stored in [`MappingRow::kind`].
    #[inline]
    pub const fn from_u8(raw: u8) -> Self {
        match raw {
            2 => Self::Brk,
            3 => Self::ElfLoad,
            4 => Self::Trampoline,
            5 => Self::PrivateExtent,
            6 => Self::File,
            8 => Self::Device,
            9 => Self::Vvar,
            10 => Self::Vdso,
            _ => Self::Anonymous,
        }
    }
}

/// `madvise(2)` operations implemented by [`crate::MmManager::madvise`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Madvise {
    /// Validate that the range is fully mapped (advisory hints).
    Check,
    /// `MADV_DONTNEED`.
    DontNeed,
    /// `MADV_FREE` (anonymous memory only).
    Free,
    /// `MADV_DONTFORK` (exclude range from child address spaces on `fork`).
    DontFork,
    /// `MADV_DOFORK` (restore normal inheritance across `fork`).
    DoFork,
    /// `MADV_HUGEPAGE` (selective 2 MiB dense-slab opt-in on anonymous VMAs >= 2 MiB).
    Hugepage,
}

/// Bitmask of mapping attributes stored in [`MappingRow::flags`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(transparent)]
pub struct MappingFlags(pub u32);

impl MappingFlags {
    /// Private copy-on-write mapping (`MAP_PRIVATE`).
    pub const PRIVATE: Self = Self(1 << 0);
    /// Shared mapping (`MAP_SHARED`): writes are visible to all sharers and do not CoW-break.
    pub const SHARED: Self = Self(1 << 1);
    /// Anonymous zero-filled backing (`MAP_ANONYMOUS`).
    pub const ANONYMOUS: Self = Self(1 << 2);
    /// Stack mapping hint (`MAP_STACK`).
    pub const STACK: Self = Self(1 << 3);
    /// Managed by `brk(2)` program break.
    pub const BRK: Self = Self(1 << 4);
    /// Kernel-managed immutable mapping (e.g. Rule H2 trampoline); guest `munmap`/`mprotect`/`MAP_FIXED` rejected.
    pub const IMMUTABLE: Self = Self(1 << 5);
    /// File-backed mapping referencing a `FileContent` object.
    pub const FILE: Self = Self(1 << 6);
    /// Shared file mapping whose fd was not writable: `mprotect` may not add `PROT_WRITE`.
    pub const NO_MAYWRITE: Self = Self(1 << 7);
    /// Device mapping ([`MappingKind::Device`]): never executable.
    pub const DEVICE: Self = Self(1 << 8);
    /// `MADV_DONTFORK`: omitted from child address spaces created by `fork_cow`.
    pub const DONTFORK: Self = Self(1 << 9);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn is_private(self) -> bool {
        self.contains(Self::PRIVATE)
    }

    #[inline]
    pub const fn is_shared(self) -> bool {
        self.contains(Self::SHARED)
    }

    #[inline]
    pub const fn is_anonymous(self) -> bool {
        self.contains(Self::ANONYMOUS)
    }

    #[inline]
    pub const fn is_brk(self) -> bool {
        self.contains(Self::BRK)
    }

    #[inline]
    pub const fn is_immutable(self) -> bool {
        self.contains(Self::IMMUTABLE)
    }

    #[inline]
    pub const fn is_file(self) -> bool {
        self.contains(Self::FILE)
    }

    #[inline]
    pub const fn is_dontfork(self) -> bool {
        self.contains(Self::DONTFORK)
    }
}

define_plain! {
    /// Canonical plain-data VMA row stored in `Table<Mapping>` (40 bytes, zero padding).
    ///
    /// Guarded by the owning `AddressSpace`'s `LockLevel::AddressSpaceMapping` lock
    /// via `ContainerGuardedColumn<AddressSpace, Mapping, MappingRow>`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct MappingRow {
        /// Page-aligned guest virtual start address.
        pub start: u64,
        /// Page-aligned byte length (`> 0`).
        pub len: u64,
        /// Page-aligned byte offset into `file_content` (`0` for non-file mappings).
        pub file_offset: u64,
        /// Backing `FileContent` handle (`Handle::INVALID` for non-file mappings).
        pub file_content: Handle<FileContent>,
        /// Guest virtual page protection bitmask (`Prot.0`).
        pub prot: u8,
        /// Logical mapping kind (`MappingKind as u8`).
        pub kind: u8,
        /// Explicit zero padding for deterministic serialization.
        pub _pad: u16,
        /// Mapping attribute bitmask (`MappingFlags.0`).
        pub flags: u32,
    }
}

impl MappingRow {
    #[inline]
    pub const fn new(
        start: u64,
        len: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
    ) -> Self {
        Self {
            start,
            len,
            file_offset: 0,
            file_content: Handle::INVALID,
            prot: prot.0,
            kind: kind as u8,
            _pad: 0,
            flags: flags.0,
        }
    }

    #[inline]
    pub const fn new_with_offset(
        start: u64,
        len: u64,
        prot: Prot,
        kind: MappingKind,
        flags: MappingFlags,
        file_offset: u64,
    ) -> Self {
        Self {
            start,
            len,
            file_offset,
            file_content: Handle::INVALID,
            prot: prot.0,
            kind: kind as u8,
            _pad: 0,
            flags: flags.0,
        }
    }

    #[inline]
    pub const fn new_file(
        start: u64,
        len: u64,
        prot: Prot,
        flags: MappingFlags,
        file_content: Handle<FileContent>,
        file_offset: u64,
    ) -> Self {
        Self {
            start,
            len,
            file_offset,
            file_content,
            prot: prot.0,
            kind: MappingKind::File as u8,
            _pad: 0,
            flags: flags.0,
        }
    }

    #[inline]
    pub const fn end(self) -> u64 {
        self.start + self.len
    }

    #[inline]
    pub const fn prot(self) -> Prot {
        Prot(self.prot)
    }

    #[inline]
    pub const fn kind(self) -> MappingKind {
        MappingKind::from_u8(self.kind)
    }

    #[inline]
    pub const fn flags(self) -> MappingFlags {
        MappingFlags(self.flags)
    }

    #[inline]
    pub const fn is_file_backed(self) -> bool {
        self.file_content.is_valid()
    }
}

define_plain! {
    /// Per-address-space mapping metadata stored in `Table<AddressSpace>` (72 bytes, zero padding).
    ///
    /// Guarded by `LockLevel::AddressSpaceMapping`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct AddressSpaceMappingMeta {
        /// Initial program break (page-aligned, immutable once configured by ELF loader).
        pub brk_start: u64,
        /// Current program break (exact byte value returned by `brk(2)`).
        pub brk_current: u64,
        /// Page-aligned upper end of currently mapped `brk` pages.
        pub brk_mapped_end: u64,
        /// Top-down anonymous `mmap` allocation cursor (page-aligned).
        pub mmap_cursor: u64,
        /// Monotonic sequence counter incremented on every VMA mutation.
        pub mapping_seq: u64,
        /// Sorted intrusive doubly-linked list of all `Mapping` rows in this address space.
        pub mappings: ListHead<Mapping>,
        /// Target guest architecture (`ArchKind as u32`).
        pub arch_kind: u32,
        /// Reserved flags (zero).
        pub flags: u32,
    }
}

define_plain! {
    /// Per-address-space active mapping metadata stored in `Table<AddressSpace>` (40 bytes, zero padding).
    ///
    /// Guarded by `LockLevel::AddressSpaceActive`.
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct AddressSpaceActiveMeta {
        /// Monotonic sequence counter incremented on every active mapping transition.
        pub active_seq: u64,
        /// Total 4 KiB pages currently backed by resident extents in this address space.
        pub backed_pages: u64,
        /// Total 4 KiB pages currently installed in the `Platform` backend.
        pub installed_pages: u64,
        /// Backing `ExtentId` of the immutable signal-return trampoline page.
        pub trampoline_extent: u64,
        /// Fixed Rule H2 guest virtual address of the signal-return trampoline page.
        pub trampoline_va: u64,
    }
}

define_plain! {
    /// Per-file-content metadata stored in `Table<FileContent>` (32 bytes, zero padding).
    ///
    /// Guarded by `LockLevel::FileContent` (Level 50).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    pub struct FileContentMeta {
        /// Exact byte length of the file (mirrored atomically in `fc_size`).
        pub size: u64,
        /// Monotonic sequence counter incremented on every content, extent, or size mutation.
        pub content_seq: u64,
        /// Total 4 KiB pages currently resident in this file's extent page cache.
        pub cached_pages: u64,
        /// Number of active reverse-map entries referencing this file.
        pub rmap_count: u32,
        /// Flags (`bit 0`: lazy backing attached).
        pub flags: u32,
    }
}

/// Read-only snapshot of a single VMA for inspection, `/proc/pid/maps`, and tests.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct VmaInfo {
    pub start: u64,
    pub end: u64,
    pub prot: Prot,
    pub kind: MappingKind,
    pub flags: MappingFlags,
    pub file_content: Handle<FileContent>,
    pub file_offset: u64,
}

impl VmaInfo {
    #[inline]
    pub const fn len(self) -> u64 {
        self.end - self.start
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    #[inline]
    pub const fn is_file_backed(self) -> bool {
        self.file_content.is_valid()
    }
}

/// Shared immutable identity of a named VMA for `/proc/<pid>/maps`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VmaOrigin {
    pub path: Box<str>,
    pub dev: u64,
    pub ino: u64,
    pub mount: Handle<Mount>,
    pub dentry: Handle<Dentry>,
    pub deleted: bool,
    /// Additive offset bias applied when formatting `/proc/<pid>/maps` so a restored
    /// private non-image file mapping (whose lazy snapshot backing starts at offset 0)
    /// still reports its original file offset and advances accurately on split.
    pub offset_bias: u64,
}

impl VmaOrigin {
    pub fn new(
        path: impl Into<Box<str>>,
        dev: u64,
        ino: u64,
        mount: Handle<Mount>,
        dentry: Handle<Dentry>,
        deleted: bool,
    ) -> Self {
        Self {
            path: path.into(),
            dev,
            ino,
            mount,
            dentry,
            deleted,
            offset_bias: 0,
        }
    }

    pub fn path_only(path: impl Into<Box<str>>) -> Self {
        Self::new(path, 0, 0, Handle::INVALID, Handle::INVALID, false)
    }

    pub fn stack() -> Arc<Self> {
        static STACK: OnceLock<Arc<VmaOrigin>> = OnceLock::new();
        Arc::clone(STACK.get_or_init(|| Arc::new(Self::path_only("[stack]"))))
    }

    pub fn heap() -> Arc<Self> {
        static HEAP: OnceLock<Arc<VmaOrigin>> = OnceLock::new();
        Arc::clone(HEAP.get_or_init(|| Arc::new(Self::path_only("[heap]"))))
    }
}

/// Read-only snapshot of a VMA together with its optional [`VmaOrigin`] for `/proc/<pid>/maps`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedVmaInfo {
    pub vma: VmaInfo,
    pub origin: Option<Arc<VmaOrigin>>,
}

/// Convert Linux UAPI `PROT_*` bits into a kernel [`Prot`], rejecting unknown bits.
#[inline]
pub const fn prot_from_abi(raw: u32) -> Result<Prot, MmError> {
    const VALID_MASK: u32 = PROT_READ | PROT_WRITE | PROT_EXEC;
    if (raw & !VALID_MASK) != 0 {
        return Err(MmError::InvalidArgument);
    }
    let mut bits = 0u8;
    if (raw & PROT_READ) != 0 {
        bits |= Prot::READ.0;
    }
    if (raw & PROT_WRITE) != 0 {
        bits |= Prot::WRITE.0;
    }
    if (raw & PROT_EXEC) != 0 {
        bits |= Prot::EXEC.0;
    }
    Ok(Prot(bits))
}

/// Convert a kernel [`Prot`] into Linux UAPI `PROT_*` bits.
#[inline]
pub const fn prot_to_abi(prot: Prot) -> u32 {
    let mut raw = 0u32;
    if prot.read() {
        raw |= PROT_READ;
    }
    if prot.write() {
        raw |= PROT_WRITE;
    }
    if prot.exec() {
        raw |= PROT_EXEC;
    }
    raw
}

/// Round `val` up to the next multiple of power-of-two `page_size`, returning `None` on overflow.
#[inline]
pub const fn align_up(val: u64, page_size: u64) -> Option<u64> {
    if page_size == 0 {
        return None;
    }
    let mask = page_size - 1;
    match val.checked_add(mask) {
        Some(v) => Some(v & !mask),
        None => None,
    }
}

/// Round `val` down to a multiple of power-of-two `page_size`.
#[inline]
pub const fn align_down(val: u64, page_size: u64) -> u64 {
    val & !(page_size - 1)
}
