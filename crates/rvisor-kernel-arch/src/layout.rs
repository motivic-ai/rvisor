//! Rule H2 guest address-space layout.
//!
//! The guest address-space layout (size, reserved holes, and the signal-return
//! trampoline page) is fixed from G1 and identical across every platform
//! backend (ptrace, seccomp-trap, KVM) so a sandbox can snapshot, restore,
//! clone, upgrade, or migrate across platforms without invalidating saved
//! guest addresses or signal frames.

/// Half-open guest virtual address range `[start, end)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct AddressRange {
    pub start: u64,
    pub end: u64,
}

impl AddressRange {
    pub const fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    pub const fn len(self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn contains(self, addr: u64) -> bool {
        addr >= self.start && addr < self.end
    }

    pub const fn contains_range(self, start: u64, len: u64) -> bool {
        match start.checked_add(len) {
            Some(end) => start >= self.start && end <= self.end && start <= end,
            None => false,
        }
    }

    pub const fn overlaps(self, start: u64, len: u64) -> bool {
        if len == 0 || self.is_empty() {
            return false;
        }
        match start.checked_add(len) {
            Some(end) => start < self.end && self.start < end,
            None => true,
        }
    }
}

/// Fixed Rule H2 guest address-space layout for a target architecture.
///
/// Every platform backend on the same architecture MUST enforce this exact
/// layout so guest virtual addresses and saved signal-return trampoline
/// pointers (`x30` on arm64) remain valid across platforms, restores, clones,
/// moves, and upgrades.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct AddressSpaceLayout {
    /// Guest virtual page size in bytes (4 KiB).
    pub page_size: u64,
    /// Low null-guard hole (`[0, low_reserved.end)`) that guest code may never map.
    pub low_reserved: AddressRange,
    /// Region available for guest `mmap`, `brk`, ELF segments, and stacks.
    pub user_mappable: AddressRange,
    /// Fixed reserved window for the signal-return trampoline page and future vDSO/vvar growth.
    pub vdso_reserved: AddressRange,
    /// Page-aligned guest virtual address of the read+exec signal-return trampoline page.
    pub sigreturn_trampoline_page: u64,
    /// Entry point inside [`Self::sigreturn_trampoline_page`] placed in the link register when
    /// a handler is installed without `SA_RESTORER`.
    pub sigreturn_trampoline_addr: u64,
    /// Upper hole reserved for stub-process backends (ptrace, seccomp-trap); KVM leaves it unmapped.
    pub stub_reserved: AddressRange,
    /// Exclusive upper bound of guest-visible virtual addresses (`== vdso_reserved.end`).
    pub guest_max_addr: u64,
    /// Initial top of the main thread stack (16-byte aligned, inside `user_mappable`).
    pub default_stack_top: u64,
    /// Default top-down `mmap` allocation ceiling (inside `user_mappable`).
    pub default_mmap_top: u64,
    /// Default load base for position-independent executables (`ET_DYN`).
    pub default_pie_base: u64,
}

impl AddressSpaceLayout {
    /// Returns `true` if `[start, start + len)` lies completely within `user_mappable`
    /// and does not intersect any reserved hole (`low_reserved`, `vdso_reserved`, `stub_reserved`).
    pub const fn is_user_mappable(&self, start: u64, len: u64) -> bool {
        len > 0 && self.user_mappable.contains_range(start, len)
    }

    /// Returns `true` if `[start, start + len)` overlaps any reserved region.
    pub const fn overlaps_reserved(&self, start: u64, len: u64) -> bool {
        self.low_reserved.overlaps(start, len)
            || self.vdso_reserved.overlaps(start, len)
            || self.stub_reserved.overlaps(start, len)
    }
}
