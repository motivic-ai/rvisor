use std::cell::Cell;

use super::*;

#[test]
fn build_leaf_pte_encodes_protections_and_backing_flags() {
    let gpa = 0x1_0000_2000u64;

    let none_ro = build_leaf_pte(gpa, Prot::NONE, false);
    assert_eq!(none_ro, gpa | PTE_SW_MAPPED);
    assert_eq!(none_ro & PTE_PRESENT, 0);
    assert_eq!(none_ro & PTE_USER, 0);
    assert_eq!(none_ro & PTE_WRITABLE, 0);
    assert_eq!(none_ro & PTE_NX, 0);
    assert_eq!(none_ro & PTE_SW_BACKING_WRITABLE, 0);

    let none_rw_backing = build_leaf_pte(gpa, Prot::NONE, true);
    assert_eq!(
        none_rw_backing,
        gpa | PTE_SW_MAPPED | PTE_SW_BACKING_WRITABLE
    );

    let ro = build_leaf_pte(gpa, Prot::READ, false);
    assert_eq!(ro, gpa | PTE_SW_MAPPED | PTE_PRESENT | PTE_USER | PTE_NX);

    let rw = build_leaf_pte(gpa, Prot::READ.union(Prot::WRITE), true);
    assert_eq!(
        rw,
        gpa | PTE_SW_MAPPED
            | PTE_SW_BACKING_WRITABLE
            | PTE_PRESENT
            | PTE_USER
            | PTE_WRITABLE
            | PTE_NX
    );

    let rx = build_leaf_pte(gpa, Prot::READ.union(Prot::EXEC), false);
    assert_eq!(rx, gpa | PTE_SW_MAPPED | PTE_PRESENT | PTE_USER);
    assert_eq!(rx & PTE_NX, 0);
    assert_eq!(rx & PTE_WRITABLE, 0);
}

#[test]
fn build_huge_pde_sets_ps_and_protections() {
    let gpa = 0x1_0020_0000u64;

    let none = build_huge_pde(gpa, Prot::NONE, true);
    assert!(is_huge_pde(none));
    assert_eq!(none, gpa | PDE_PS | PTE_SW_MAPPED | PTE_SW_BACKING_WRITABLE);

    let rx = build_huge_pde(gpa, Prot::READ.union(Prot::EXEC), false);
    assert!(is_huge_pde(rx));
    assert_eq!(rx, gpa | PDE_PS | PTE_SW_MAPPED | PTE_PRESENT | PTE_USER);

    let rw = build_huge_pde(gpa, Prot::READ.union(Prot::WRITE), true);
    assert!(is_huge_pde(rw));
    assert_eq!(
        rw,
        gpa | PDE_PS
            | PTE_SW_MAPPED
            | PTE_SW_BACKING_WRITABLE
            | PTE_PRESENT
            | PTE_USER
            | PTE_WRITABLE
            | PTE_NX
    );
}

#[test]
fn alloc_page_rolls_back_slot_id_when_add_slab_fails() {
    let mut arena = PageTableArena {
        slabs: Vec::new(),
        free_list: Vec::new(),
        next_slab_gpa: PT_ARENA_GPA_LIMIT,
    };
    let freed_slot = Cell::new(None);
    let err = arena
        .alloc_page(-1, || Ok(77), |slot_id| freed_slot.set(Some(slot_id)))
        .err()
        .expect("arena at PT_ARENA_GPA_LIMIT must fail");
    assert_eq!(err, PlatformError::OutOfMemory);
    assert_eq!(freed_slot.get(), Some(77));
}
