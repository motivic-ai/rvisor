#![forbid(unsafe_code)]

//! Acceptance tests for Package R7a (`rvisor-kernel-sys` v0: run loop,
//! generated-table dispatch, static arm64 ELF loader, and core process syscalls
//! `getpid`, `set_tid_address`, `exit`, `exit_group`).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R7a"]
fn r7a_static_elf_loader_maps_segments_stack_auxv_and_trampoline() {
    // Required behaviour:
    // Load the static musl arm64 `spinloop` ELF binary from RVISOR_FIXTURES_DIR
    // into a fresh address space. Verify:
    // (1) every PT_LOAD segment is mapped with matching R/W/X permissions and
    //     zero-filled BSS (memsz > filesz),
    // (2) the initial guest stack is 16-byte aligned and contains argc, argv,
    //     envp, and auxv (AT_PAGESZ=4096, AT_PHDR, AT_ENTRY, AT_RANDOM, AT_NULL),
    // (3) ARM64_LAYOUT.sigreturn_trampoline_page is mapped read+exec,
    // (4) initial pc equals the ELF entry point.
    unimplemented!("R7a: implement static arm64 ELF64 loader and initial stack setup");
}

#[test]
#[ignore = "acceptance: G1 R7a"]
fn r7a_core_syscalls_registered_one_file_each_and_unknown_enosys() {
    // Required behaviour:
    // Verify getpid (172), set_tid_address (96), exit (93), and exit_group (94)
    // are present in the build-time generated sys::SYSCALL_TABLE (from individual
    // files in src/sys/), return expected values (getpid -> pid, set_tid_address -> tid),
    // and that an unregistered syscall number returns -ENOSYS.
    unimplemented!("R7a: implement one-file-per-item getpid, set_tid_address, exit, exit_group");
}

#[test]
#[ignore = "acceptance: G1 R7a"]
fn r7a_run_loop_executes_arm64_guest_to_exit_group_on_linux() {
    // Required behaviour (Linux arm64):
    // Boot a minimal static arm64 guest program on the ptrace Platform through
    // the run loop, verify it invokes getpid, set_tid_address, and exit_group(42),
    // drains the deferred list on syscall exit, and returns exit status 42 cleanly.
    unimplemented!("R7a: implement task run loop driving Platform::run to exit_group");
}
