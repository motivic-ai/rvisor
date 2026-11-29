#![forbid(unsafe_code)]

//! Acceptance tests for Package R7b (`brk`, `mmap`, `munmap`, `mprotect` in
//! `rvisor-kernel-sys/src/sys/`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R7b"]
fn r7b_brk_query_grow_shrink_and_invalid_returns_current_break() {
    // Required behaviour:
    // Dispatch SYS_BRK (214): brk(0) returns initial break; growing maps zeroed
    // RW pages; shrinking unmaps tail pages; requesting an invalid or reserved
    // address returns the unchanged current break (Linux semantics, not -ENOMEM).
    unimplemented!("R7b: implement src/sys/brk.rs");
}

#[test]
#[ignore = "acceptance: G1 R7b"]
fn r7b_anonymous_mmap_and_munmap_enforce_h2_and_alignment() {
    // Required behaviour:
    // Dispatch SYS_MMAP (222) and SYS_MUNMAP (215): MAP_PRIVATE|MAP_ANONYMOUS
    // allocates zeroed pages inside ARM64_LAYOUT.user_mappable; MAP_FIXED
    // replaces user mappings but refuses low_reserved, vdso_reserved, and
    // stub_reserved; munmap rejects unaligned addresses or zero length with -EINVAL.
    unimplemented!("R7b: implement src/sys/mmap.rs and src/sys/munmap.rs");
}

#[test]
#[ignore = "acceptance: G1 R7b"]
fn r7b_mprotect_updates_prot_and_protects_trampoline() {
    // Required behaviour:
    // Dispatch SYS_MPROTECT (226): change a guest mapping RW -> R -> RW, verify
    // permissions update in mm, and reject any mprotect targeting the fixed
    // trampoline/vdso reserved region or unaligned addresses.
    unimplemented!("R7b: implement src/sys/mprotect.rs");
}
