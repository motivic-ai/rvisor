//! Unit tests for the Linux x86-64 `systrap` backend.

use std::time::Duration;

use super::super::common::{
    BPF_JMP_JEQ_K, BPF_JMP_JGE_K, BPF_LD_W_ABS, BPF_RET_K, SECCOMP_DATA_ARCH,
    SECCOMP_DATA_ARGS0_HI, SECCOMP_DATA_ARGS0_LO, SECCOMP_DATA_ARGS3_HI, SECCOMP_DATA_ARGS3_LO,
    SECCOMP_DATA_ARGS4_HI, SECCOMP_DATA_ARGS4_LO, SECCOMP_DATA_IP_HI, SECCOMP_DATA_IP_LO,
    SECCOMP_DATA_NR, SockFilter,
};
use super::abi::{MAX_BPF_INSNS, MAX_SLOT0_VCPU_BPF_INSNS, stub_section_offsets};
use super::bpf::{build_mm_bpf, build_standalone_vcpu_bpf};
use super::platform::SeccompTrapPlatform;

mod clean_fp;
mod handover;
mod pool;
mod protect_batch;
mod unit;
mod usertrap;

/// Exact classic-BPF evaluator matching Linux `seccomp_run_filters` for `seccomp_data`.
pub(super) fn eval_bpf(prog: &[SockFilter], nr: u32, arch: u32, ip: u64) -> u32 {
    let mut acc: u32 = 0;
    let mut pc: usize = 0;
    let ip_lo = ip as u32;
    let ip_hi = (ip >> 32) as u32;
    loop {
        let insn = prog[pc];
        match insn.code {
            BPF_LD_W_ABS => {
                acc = match insn.k {
                    SECCOMP_DATA_NR => nr,
                    SECCOMP_DATA_ARCH => arch,
                    SECCOMP_DATA_IP_LO => ip_lo,
                    SECCOMP_DATA_IP_HI => ip_hi,
                    SECCOMP_DATA_ARGS0_LO
                    | SECCOMP_DATA_ARGS0_HI
                    | SECCOMP_DATA_ARGS3_LO
                    | SECCOMP_DATA_ARGS3_HI
                    | SECCOMP_DATA_ARGS4_LO
                    | SECCOMP_DATA_ARGS4_HI => 0,
                    other => panic!("unexpected BPF_LD_W_ABS offset {other}"),
                };
                pc += 1;
            }
            BPF_JMP_JEQ_K => {
                pc += 1 + if acc == insn.k {
                    insn.jt as usize
                } else {
                    insn.jf as usize
                };
            }
            BPF_JMP_JGE_K => {
                pc += 1 + if acc >= insn.k {
                    insn.jt as usize
                } else {
                    insn.jf as usize
                };
            }
            BPF_RET_K => return insn.k,
            other => panic!("unexpected BPF opcode {other:#x}"),
        }
    }
}

pub(super) fn eval_stack(progs: &[&[SockFilter]], nr: u32, arch: u32, ip: u64) -> u32 {
    progs
        .iter()
        .map(|p| eval_bpf(p, nr, arch, ip))
        .min_by_key(|&k| k as i32)
        .expect("at least one filter")
}

pub(super) fn patched_mm_bpf(
    stub_base: u64,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_BPF_INSNS], u16) {
    let (_, mm_off, vcpu_off, end_off) = stub_section_offsets();
    let (mut f, len) = build_mm_bpf(
        0,
        mm_off as u32,
        vcpu_off as u32,
        end_off as u32,
        has_fsgsbase,
    );
    // Simulate exact spawner-child patching.
    f[1].k = (stub_base >> 32) as u32;
    for insn in &mut f[3..=6] {
        insn.k = insn.k.wrapping_add(stub_base as u32);
    }
    (f, len)
}

pub(super) fn patched_standalone_vcpu_bpf(
    stub_base: u64,
    has_fsgsbase: bool,
) -> ([SockFilter; MAX_SLOT0_VCPU_BPF_INSNS], u16) {
    let (_, _, vcpu_off, end_off) = stub_section_offsets();
    let (mut f, len) = build_standalone_vcpu_bpf(0, vcpu_off as u32, end_off as u32, has_fsgsbase);
    // Simulate exact spawner-child patching.
    f[1].k = (stub_base >> 32) as u32;
    f[3].k = f[3].k.wrapping_add(stub_base as u32);
    f[4].k = f[4].k.wrapping_add(stub_base as u32);
    (f, len)
}

pub(super) fn is_our_child(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            let rest = stat.rsplit_once(')')?.1.to_owned();
            rest.split_whitespace().nth(1)?.parse::<u32>().ok()
        })
        .is_some_and(|ppid| ppid == std::process::id())
}

// Read-only on purpose: a `wait4` here could reap another test's child if the pid was reused.
pub(super) fn assert_pid_fully_reaped(pid: i32) {
    assert!(
        !is_our_child(pid),
        "stub pid {pid} still has our pid as ppid in /proc/{pid}/stat"
    );
}

pub(super) fn guest_vma_lines(pid: i32, limit: u64) -> Option<Vec<String>> {
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).ok()?;
    if maps.is_empty() {
        return None;
    }
    Some(
        maps.lines()
            .filter(|line| {
                line.split_once('-')
                    .and_then(|(lo, _)| u64::from_str_radix(lo, 16).ok())
                    .is_some_and(|lo| lo < limit)
            })
            .map(str::to_owned)
            .collect(),
    )
}

pub(super) struct TestChildGuard(Option<std::process::Child>);

impl Drop for TestChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(super) fn wait_for_pool_ready(plat: &SeccompTrapPlatform, target: usize, timeout: Duration) {
    let start = std::time::Instant::now();
    while plat.debug_pooled_stub_pids().len() < target {
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for pool to reach {target} (got {})",
            plat.debug_pooled_stub_pids().len()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

pub(super) fn max_backoff_attempts(elapsed: Duration) -> u64 {
    const EXPECTED_INITIAL: Duration = Duration::from_millis(50);
    const EXPECTED_MAX: Duration = Duration::from_secs(2);
    let mut remaining = elapsed;
    let mut delay = EXPECTED_INITIAL;
    // +2 slack for an already-waking retry at measurement start plus timer jitter.
    let mut allowed = 2u64;
    while remaining >= delay {
        remaining -= delay;
        allowed += 1;
        delay = (delay * 2).min(EXPECTED_MAX);
    }
    allowed
}

pub(super) fn wait_child_bounded(
    guard: &mut TestChildGuard,
    timeout: Duration,
) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    let child = guard.0.as_mut().expect("child present");
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                guard.0 = None;
                return status;
            }
            None => {
                assert!(
                    start.elapsed() < timeout,
                    "helper child timed out after {timeout:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
