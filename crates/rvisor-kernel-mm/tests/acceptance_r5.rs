#![forbid(unsafe_code)]

//! Acceptance tests for Package R5 (`rvisor-kernel-mm` v0).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R5"]
fn r5_brk_mmap_munmap_mprotect_enforce_rule_h2_layout() {
    // Required behaviour:
    // Create an address space, grow and shrink brk, perform anonymous mmap
    // (including MAP_FIXED), munmap (splitting an existing mapping), and
    // mprotect. Verify every call rejects addresses overlapping low_reserved,
    // vdso_reserved, or stub_reserved in ARM64_LAYOUT.
    unimplemented!("R5: implement brk, anonymous mmap, munmap, mprotect with Rule H2 enforcement");
}

#[test]
#[ignore = "acceptance: G1 R5"]
fn r5_trampoline_page_mapped_rx_and_immutable_at_fixed_address() {
    // Required behaviour:
    // Verify every newly created address space maps the arm64 signal-return
    // trampoline bytes read+exec (non-writable) at
    // ARM64_LAYOUT.sigreturn_trampoline_page, and rejects guest munmap or
    // mprotect attempts targeting the trampoline/vdso reserved region.
    unimplemented!(
        "R5: map fixed read+exec signal-return trampoline page on address-space creation"
    );
}

#[test]
#[ignore = "acceptance: G1 R5"]
fn r5_imprecise_ptrace_fault_read_then_write_breaks_cow() {
    // Required behaviour:
    // Map a shared copy-on-write writable VMA, deliver a fault with
    // Access::UNKNOWN (simulating ptrace) for a read (maps READ only), then
    // deliver a second fault with Access::UNKNOWN at the same address for a
    // write. Verify mm infers a write because the page is already mapped readable,
    // breaks sharing into a private extent, upgrades protection to READ|WRITE,
    // and leaves the original shared extent untouched.
    unimplemented!(
        "R5: resolve imprecise Access::UNKNOWN read-then-write faults via installed prot"
    );
}

#[test]
#[ignore = "acceptance: G1 R5"]
fn r5_guest_copy_breaks_sharing_holds_active_lock_and_marks_dirty() {
    // Required behaviour:
    // Copy bytes into a guest virtual address backed by a shared extent via
    // mm's virtual-address copy path. Verify:
    // (1) sharing is broken (original extent bytes unchanged),
    // (2) AddressSpaceActive is held shared during resident copy so a concurrent
    //     fork/sharing transition cannot interleave mid-copy,
    // (3) R2's software dirty set records every written guest 4 KiB page.
    unimplemented!("R5: implement virtual-address guest copy with CoW break and dirty tracking");
}

#[test]
#[ignore = "acceptance: G1 R5"]
fn r5_fault_path_lock_order_and_linux_platform_integration() {
    // Required behaviour:
    // Verify fault handling acquires AddressSpaceMapping -> AddressSpaceActive
    // in LockLevel order, releases AddressSpaceMapping before calling Platform::map,
    // and works end to end against the real ptrace Platform on Linux arm64
    // (a guest writes to a newly mapped page and reads back the written value).
    unimplemented!("R5: verify fault lock ordering and ptrace Platform mapping integration");
}
