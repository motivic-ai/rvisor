//! Acceptance tests for Package R3 (`rvisor-kernel-platform`: Linux `Host` and
//! arm64 `ptrace` `Platform` backend).
//!
//! Run on Linux via `cargo xtask linux-test rvisor-kernel-platform acceptance_r3`.
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_linux_host_alloc_private_map_and_pagemap_dirty_pages() {
    // Required behaviour (Linux):
    // Create a LinuxHost, allocate an anonymous region, map a read-only temp
    // file (in a fresh temp dir) privately via map_readonly_private, touch one
    // page (leaving other pages read-only or untouched), and assert
    // Host::dirty_pages reports ONLY the written page (present + not file-backed).
    // Assert monotonic_nanos and realtime_nanos advance and release_region frees
    // mappings cleanly.
    unimplemented!(
        "R3: implement LinuxHost memory regions, private mapping, and pagemap dirty query"
    );
}

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_ptrace_runs_arm64_guest_traps_syscall_and_preserves_tpidr_el0() {
    // Required behaviour (Linux arm64):
    // Map a page of arm64 instructions issuing `svc #0` with known x8 and x0..x5
    // inside ARM64_LAYOUT.user_mappable, set a non-zero tpidr_el0 in Regs, run
    // the vCPU via Platform::run, and assert Exit::Syscall is returned with exact
    // x8/x0..x5 and preserved tpidr_el0 (via NT_ARM_TLS).
    unimplemented!("R3: implement arm64 ptrace Platform::run with PTRACE_SYSEMU and NT_ARM_TLS");
}

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_ptrace_preserves_fp_state_across_guest_run() {
    // Required behaviour (Linux arm64):
    // Populate non-zero NEON/FP registers (vregs, fpsr, fpcr) in Regs::fp, run
    // guest code that does not clobber them (or modifies a known v-register),
    // and verify Platform::run transfers FpState faithfully via NT_PRFPREG.
    unimplemented!("R3: implement arm64 ptrace FpState transfer via NT_PRFPREG");
}

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_ptrace_surfaces_fault_address_and_signal_info() {
    // Required behaviour (Linux arm64):
    // Execute guest instructions that dereference an unmapped guest address and
    // verify Exit::Fault { addr, access } reports the exact faulting address
    // (access may be Access::UNKNOWN under ptrace), and verify a synchronous
    // trap/signal surfaces Exit::Signal(SignalInfo) with signo, code, and addr.
    unimplemented!("R3: implement ptrace fault and SignalInfo reporting");
}

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_ptrace_protect_unmap_kick_and_clean_reap() {
    // Required behaviour (Linux arm64):
    // (1) Map RW, write from guest, call Platform::protect to READ, verify next
    //     guest write faults; call Platform::unmap, verify access faults.
    // (2) Run a guest infinite loop on thread A and call Platform::kick(vcpu_id)
    //     from thread B; verify Platform::run returns Exit::Kicked promptly.
    // (3) Drop address space and vCPU and verify no zombie stub process remains.
    unimplemented!("R3: implement ptrace protect, unmap, cross-thread kick, and clean teardown");
}

#[test]
#[ignore = "acceptance: G1 R3"]
fn r3_ptrace_enforces_rule_h2_address_space_layout() {
    // Required behaviour (Linux arm64):
    // Verify Platform::layout() == rvisor_kernel_arch::arm64::ARM64_LAYOUT and
    // verify Platform::map rejects ranges overlapping low_reserved or stub_reserved
    // with PlatformError::InvalidAddress while permitting sigreturn_trampoline_page.
    unimplemented!("R3: enforce ARM64_LAYOUT (Rule H2) in ptrace Platform");
}
