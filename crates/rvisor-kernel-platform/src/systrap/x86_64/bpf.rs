//! Classic-BPF seccomp filter builders for the Linux x86-64 `systrap` stub
//! (MM thread, stacked vCPU thread, and standalone slot-0 vCPU thread).

use super::super::common::{
    BPF_JMP_JEQ_K, BPF_JMP_JGE_K, BPF_LD_W_ABS, BPF_RET_K, MSG_PEEK_DONTWAIT, SECCOMP_DATA_ARCH,
    SECCOMP_DATA_ARGS0_HI, SECCOMP_DATA_ARGS0_LO, SECCOMP_DATA_ARGS3_HI, SECCOMP_DATA_ARGS3_LO,
    SECCOMP_DATA_ARGS4_HI, SECCOMP_DATA_ARGS4_LO, SECCOMP_DATA_IP_HI, SECCOMP_DATA_IP_LO,
    SECCOMP_DATA_NR, SECCOMP_RET_ALLOW, SECCOMP_RET_KILL_PROCESS, SECCOMP_RET_TRAP, SockFilter,
    SockFprog,
};
use super::abi::{
    AUDIT_ARCH_X86_64, MAX_BPF_INSNS, MAX_SLOT0_VCPU_BPF_INSNS, MM_ALLOWED_SYSCALLS,
    PR_SET_SECCOMP, ProcShm, STUB_REPLY_FD, STUB_SOCK_FD, SYS_CLONE_NR, SYS_PRCTL_NR,
    SYS_PWRITE64_NR, SYS_RECVFROM_NR, VCPU_ALLOWED_SYSCALLS_FSGSBASE,
    VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE, VCPU_CLONE_FLAGS, stub_section_offsets,
};

#[derive(Copy, Clone)]
enum BpfJump {
    Next,
    Kill,
    Trap,
    Allow,
    Label(usize),
}

/// Tiny classic-BPF assembler with forward labels; `finish` appends the three
/// shared `KILL_PROCESS` / `TRAP` / `ALLOW` returns and resolves every jump.
struct BpfBuilder {
    ops: Vec<(u16, BpfJump, BpfJump, u32)>,
    labels: Vec<usize>,
}

impl BpfBuilder {
    fn new() -> Self {
        Self {
            ops: Vec::new(),
            labels: Vec::new(),
        }
    }

    fn label(&mut self) -> usize {
        self.labels.push(usize::MAX);
        self.labels.len() - 1
    }

    fn bind(&mut self, label: usize) {
        self.labels[label] = self.ops.len();
    }

    fn ld(&mut self, k: u32) {
        self.ops
            .push((BPF_LD_W_ABS, BpfJump::Next, BpfJump::Next, k));
    }

    fn jeq(&mut self, k: u32, t: BpfJump, f: BpfJump) {
        self.ops.push((BPF_JMP_JEQ_K, t, f, k));
    }

    fn jge(&mut self, k: u32, t: BpfJump, f: BpfJump) {
        self.ops.push((BPF_JMP_JGE_K, t, f, k));
    }

    fn ret(&mut self, k: u32) {
        self.ops.push((BPF_RET_K, BpfJump::Next, BpfJump::Next, k));
    }

    fn finish(self) -> ([SockFilter; MAX_BPF_INSNS], u16) {
        let n = self.ops.len();
        let (kill, trap, allow) = (n, n + 1, n + 2);
        assert!(n + 3 <= MAX_BPF_INSNS);
        let target = |j: BpfJump, i: usize| -> u8 {
            let to = match j {
                BpfJump::Next => i + 1,
                BpfJump::Kill => kill,
                BpfJump::Trap => trap,
                BpfJump::Allow => allow,
                BpfJump::Label(l) => self.labels[l],
            };
            u8::try_from(to - (i + 1)).expect("BPF jump out of range")
        };
        let mut f = [SockFilter::default(); MAX_BPF_INSNS];
        for (i, &(code, t, fl, k)) in self.ops.iter().enumerate() {
            let (jt, jf) = if code == BPF_RET_K || code == BPF_LD_W_ABS {
                (0, 0)
            } else {
                (target(t, i), target(fl, i))
            };
            f[i] = SockFilter { code, jt, jf, k };
        }
        for (i, k) in [
            (kill, SECCOMP_RET_KILL_PROCESS),
            (trap, SECCOMP_RET_TRAP),
            (allow, SECCOMP_RET_ALLOW),
        ] {
            f[i] = SockFilter {
                code: BPF_RET_K,
                jt: 0,
                jf: 0,
                k,
            };
        }
        (f, (n + 3) as u16)
    }
}

/// Build the MM-thread filter, which every vCPU thread also inherits when Thread 0 clones it.
///
/// With `ip` the address after the `syscall` instruction:
/// - `ip` outside the stub code, in Section 1, or anywhere not covered below -> `TRAP`
///   (Thread 0 keeps every signal blocked, so a `TRAP` there kills the process).
/// - `[mm_start + 2 .. vcpu_start)`: `AUDIT_ARCH_X86_64` and [`MM_ALLOWED_SYSCALLS`],
///   `clone(VCPU_CLONE_FLAGS)`, or `prctl(PR_SET_SECCOMP)` -> `ALLOW`, else `TRAP`.
/// - `[vcpu_start + 2 .. code_end)`: `AUDIT_ARCH_X86_64` and the vCPU allowlist
///   (`rt_sigreturn`, `futex`, `rt_sigtimedwait`, `exit_group`, plus `arch_prctl` only
///   without `FSGSBASE`) -> `ALLOW`, else `KILL_PROCESS`.
///
/// With `base == 0` the `ip` comparisons in instructions 3..=6 hold offsets, and the
/// spawner child patches `filters[1].k = stub_hi` and adds `stub_lo` to `filters[3..=6].k`.
pub(super) fn build_mm_bpf(
    base: u64,
    mm_start_off: u32,
    vcpu_start_off: u32,
    code_end_off: u32,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let vcpu_allowed = if has_fsgsbase {
        VCPU_ALLOWED_SYSCALLS_FSGSBASE
    } else {
        VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE
    };
    let mut b = BpfBuilder::new();
    let (mm, vcpu, clone, prctl, write, recvfrom) = (
        b.label(),
        b.label(),
        b.label(),
        b.label(),
        b.label(),
        b.label(),
    );
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(mm_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(
        lo.wrapping_add(vcpu_start_off),
        BpfJump::Next,
        BpfJump::Label(mm),
    );
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(
        lo.wrapping_add(code_end_off),
        BpfJump::Trap,
        BpfJump::Label(vcpu),
    );

    b.bind(vcpu);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Kill);
    b.ld(SECCOMP_DATA_NR);
    for &nr in vcpu_allowed {
        b.jeq(nr, BpfJump::Allow, BpfJump::Next);
    }
    b.ret(SECCOMP_RET_KILL_PROCESS);

    b.bind(mm);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_NR);
    for &nr in MM_ALLOWED_SYSCALLS {
        b.jeq(nr, BpfJump::Allow, BpfJump::Next);
    }
    b.jeq(SYS_CLONE_NR, BpfJump::Label(clone), BpfJump::Next);
    b.jeq(SYS_PWRITE64_NR, BpfJump::Label(write), BpfJump::Next);
    b.jeq(SYS_RECVFROM_NR, BpfJump::Label(recvfrom), BpfJump::Next);
    b.jeq(SYS_PRCTL_NR, BpfJump::Label(prctl), BpfJump::Trap);

    b.bind(write);
    b.ld(SECCOMP_DATA_ARGS0_LO);
    b.jeq(STUB_REPLY_FD as u32, BpfJump::Allow, BpfJump::Trap);

    // Lifeline probe: recvfrom(STUB_SOCK_FD=3, buf, len, MSG_PEEK|MSG_DONTWAIT, NULL, NULL).
    b.bind(recvfrom);
    b.ld(SECCOMP_DATA_ARGS0_LO);
    b.jeq(STUB_SOCK_FD as u32, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARGS0_HI);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARGS3_LO);
    b.jeq(MSG_PEEK_DONTWAIT, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARGS3_HI);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARGS4_LO);
    b.jeq(0, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_ARGS4_HI);
    b.jeq(0, BpfJump::Allow, BpfJump::Trap);

    b.bind(clone);
    b.ld(SECCOMP_DATA_ARGS0_LO);
    b.jeq(VCPU_CLONE_FLAGS as u32, BpfJump::Allow, BpfJump::Trap);

    b.bind(prctl);
    b.ld(SECCOMP_DATA_ARGS0_LO);
    b.jeq(PR_SET_SECCOMP, BpfJump::Allow, BpfJump::Trap);
    b.finish()
}

/// Build the vCPU filter a new vCPU thread stacks on top of the inherited MM-thread filter.
///
/// It only withdraws the MM-window permissions: any `ip` inside the stub's 4 GiB
/// window but outside `[vcpu_start + 2 .. code_end)` -> `TRAP`; everything else
/// -> `ALLOW` (the MM-thread filter still decides, and the stricter action wins).
pub(super) fn build_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    code_end_off: u32,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let mut b = BpfBuilder::new();
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Allow);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(lo.wrapping_add(code_end_off), BpfJump::Trap, BpfJump::Allow);
    b.finish()
}

/// Build the standalone vCPU filter installed by slot 0 (cloned before `mm_bpf`).
///
/// Equivalent in policy for every `(ip, arch, nr)` to `build_mm_bpf` + `build_vcpu_bpf`:
/// - `ip` outside `[vcpu_start + 2 .. code_end)` -> `TRAP`
/// - `arch != AUDIT_ARCH_X86_64` -> `KILL_PROCESS`
/// - `nr` in the vCPU allowlist -> `ALLOW`
/// - anything else inside the vCPU window -> `KILL_PROCESS`
///
/// With `base == 0`, `filters[1].k` holds `stub_hi` (`0`) and `filters[3..=4].k` hold
/// relative offsets patched with `stub_lo` by the spawner child before `__rvisor_stub_entry`.
pub(super) fn build_standalone_vcpu_bpf(
    base: u64,
    vcpu_start_off: u32,
    code_end_off: u32,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_SLOT0_VCPU_BPF_INSNS], u16) {
    let hi = (base >> 32) as u32;
    let lo = base as u32;
    let vcpu_allowed = if has_fsgsbase {
        VCPU_ALLOWED_SYSCALLS_FSGSBASE
    } else {
        VCPU_ALLOWED_SYSCALLS_NO_FSGSBASE
    };
    let mut b = BpfBuilder::new();
    b.ld(SECCOMP_DATA_IP_HI);
    b.jeq(hi, BpfJump::Next, BpfJump::Trap);
    b.ld(SECCOMP_DATA_IP_LO);
    b.jge(
        lo.wrapping_add(vcpu_start_off + 2),
        BpfJump::Next,
        BpfJump::Trap,
    );
    b.jge(lo.wrapping_add(code_end_off), BpfJump::Trap, BpfJump::Next);
    b.ld(SECCOMP_DATA_ARCH);
    b.jeq(AUDIT_ARCH_X86_64, BpfJump::Next, BpfJump::Kill);
    b.ld(SECCOMP_DATA_NR);
    for (idx, &nr) in vcpu_allowed.iter().enumerate() {
        let on_false = if idx + 1 == vcpu_allowed.len() {
            BpfJump::Kill
        } else {
            BpfJump::Next
        };
        b.jeq(nr, BpfJump::Allow, on_false);
    }
    let (full, len) = b.finish();
    assert!(
        (len as usize) <= MAX_SLOT0_VCPU_BPF_INSNS,
        "standalone vCPU BPF ({len} insns) exceeds MAX_SLOT0_VCPU_BPF_INSNS ({MAX_SLOT0_VCPU_BPF_INSNS})"
    );
    let mut out = [SockFilter::default(); MAX_SLOT0_VCPU_BPF_INSNS];
    out[..len as usize].copy_from_slice(&full[..len as usize]);
    (out, len)
}

/// Pre-populate the MM-thread and standalone slot-0 vCPU filter templates in `proc` before
/// spawning a stub.
pub(super) fn init_mm_bpf_template(proc_shm: *mut ProcShm, has_fsgsbase: bool) {
    let (_, mm_start, vcpu_start, code_end) = stub_section_offsets();
    let (filters, len) = build_mm_bpf(
        0,
        mm_start as u32,
        vcpu_start as u32,
        code_end as u32,
        has_fsgsbase,
    );
    let fprog = SockFprog {
        len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    let (slot0_filters, slot0_len) =
        build_standalone_vcpu_bpf(0, vcpu_start as u32, code_end as u32, has_fsgsbase);
    let slot0_fprog = SockFprog {
        len: slot0_len,
        _pad: [0; 3],
        filter: 0, // patched by child bootstrap
    };
    // SAFETY: `proc_shm` is our writable `ProcShm` mapping, accessed before stub clone.
    unsafe {
        core::ptr::write_volatile(&raw mut (*proc_shm).mm_bpf_filters, filters);
        core::ptr::write_volatile(&raw mut (*proc_shm).mm_bpf_fprog, fprog);
        core::ptr::write_volatile(&raw mut (*proc_shm).slot0_vcpu_bpf_filters, slot0_filters);
        core::ptr::write_volatile(&raw mut (*proc_shm).slot0_vcpu_bpf_fprog, slot0_fprog);
    }
}
