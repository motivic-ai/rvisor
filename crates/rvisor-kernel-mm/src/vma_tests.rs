use super::*;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;

fn make_entry(start: u64, len: u64, idx: u32) -> VmaEntry {
    VmaEntry::new(
        start,
        start + len,
        Handle::from_raw_parts(idx, 1),
        Prot::READ.union(Prot::WRITE),
        MappingKind::Anonymous,
        MappingFlags::PRIVATE.union(MappingFlags::ANONYMOUS),
    )
}

#[test]
fn vma_index_lookup_coverage_and_top_down_gaps() {
    let mut idx = VmaIndex::new();
    let e1 = make_entry(0x10_0000, 0x4000, 1);
    let e2 = make_entry(0x10_4000, 0x2000, 2);
    let e3 = make_entry(0x11_0000, 0x4000, 3);
    for e in [e3, e1, e2] {
        let p = idx.insert_pos(e.start);
        idx.insert_at(p, e, None);
    }

    assert_eq!(idx.lookup(0x10_0000), Some(e1));
    assert_eq!(idx.lookup(0x10_3FFF), Some(e1));
    assert_eq!(idx.lookup(0x10_4000), Some(e2));
    assert_eq!(idx.lookup(0x10_6000), None);
    assert_eq!(idx.lookup(0x11_0000), Some(e3));

    assert!(idx.is_fully_covered(0x10_0000, 0x10_6000));
    assert!(!idx.is_fully_covered(0x10_0000, 0x10_7000));
    assert!(!idx.is_fully_covered(0x10_5000, 0x11_1000));

    // Top-down gap below 0x11_2000 (straddling e3!) of 0x4000 bytes must land at [0x10_C000, 0x11_0000).
    assert_eq!(
        idx.find_top_down_gap(0x11_2000, 0x1_0000, 0x4000),
        Some(0x10_C000)
    );
    // Request larger than [0x10_6000, 0x11_0000) (0xA000 bytes) skips down below e1.
    assert_eq!(
        idx.find_top_down_gap(0x11_0000, 0x1_0000, 0xB000),
        Some(0x0F_5000)
    );
}

#[test]
fn rule_h2_rejects_all_reserved_holes_and_overflow() {
    let l = ARM64_LAYOUT;
    assert_eq!(
        validate_user_range(&l, 0, 4096),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, l.low_reserved.end - 4096, 8192),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, l.sigreturn_trampoline_page, 4096),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, l.vdso_reserved.start - 4096, 8192),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, l.stub_reserved.start, 4096),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, u64::MAX - 4095, 8192),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        validate_user_range(&l, l.user_mappable.start + 1, 4096),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        validate_user_range(&l, l.user_mappable.start, 4096),
        Ok(GuestRange::new(l.user_mappable.start, 4096))
    );
}

#[test]
fn elf_load_trimmed_advances_file_offset_and_restore_bias() {
    let h1 = Handle::from_raw_parts(1, 1);
    let h2 = Handle::from_raw_parts(2, 1);
    let h3 = Handle::from_raw_parts(3, 1);
    let entry = VmaEntry::new_file(
        0x40_0000,
        0x40_3000,
        h1,
        Prot::READ.union(Prot::EXEC),
        MappingKind::ElfLoad,
        MappingFlags::PRIVATE,
        Handle::INVALID,
        0x2000,
    );
    let mid = entry.trimmed(0x40_1000, 0x40_2000, h2);
    let right = entry.trimmed(0x40_2000, 0x40_3000, h3);
    assert_eq!(mid.file_offset, 0x3000);
    assert_eq!(right.file_offset, 0x4000);

    // Device mappings also advance file_offset when split.
    let dev = VmaEntry::new_file(
        0x50_0000,
        0x50_3000,
        h1,
        Prot::READ.union(Prot::WRITE),
        MappingKind::Device,
        MappingFlags::SHARED.union(MappingFlags::DEVICE),
        Handle::INVALID,
        0x5000,
    );
    assert_eq!(dev.trimmed(0x50_1000, 0x50_2000, h2).file_offset, 0x6000);

    // Anonymous mappings keep file_offset == 0 when split.
    let anon = make_entry(0x60_0000, 0x3000, 4);
    assert_eq!(anon.trimmed(0x60_1000, 0x60_2000, h2).file_offset, 0);

    // Restoring an origin with a non-zero saved_file_offset onto a 0-offset lazy backing
    // records offset_bias without mutating the backing's file_offset.
    let mut idx = VmaIndex::new();
    let restored_lazy = VmaEntry::new_file(
        0x70_0000,
        0x70_3000,
        h1,
        Prot::READ,
        MappingKind::File,
        MappingFlags::PRIVATE,
        Handle::from_raw_parts(7, 1),
        0,
    );
    idx.insert_at(0, restored_lazy, None);
    let orig = Arc::new(VmaOrigin::path_only("/tmp/file.bin"));
    assert!(idx.set_origin_exact(0x70_0000, 0x70_3000, 0x4000, orig));
    assert_eq!(idx.entries()[0].file_offset, 0);
    assert_eq!(idx.origin_at(0).unwrap().offset_bias, 0x4000);
}
