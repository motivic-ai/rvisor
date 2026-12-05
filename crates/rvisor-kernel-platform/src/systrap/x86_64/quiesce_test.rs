//! Unit tests for `/proc/<pid>/task/<tid>/syscall` parsing used by `quiesce()`.

use super::{
    FUTEX_WAIT_OP, SYS_FUTEX_X86_64, ThreadSyscallState, parse_proc_syscall,
    read_thread_syscall_state,
};

#[test]
fn parse_matches_futex_wait_on_expected_uaddr() {
    let expected = 0x7f00_0001_0000u64;
    let line = "202 0x7f0000010000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10\n";
    assert_eq!(
        parse_proc_syscall(line, expected),
        ThreadSyscallState::ParkedInFutex
    );
}

#[test]
fn parse_rejects_wrong_syscall_number() {
    let expected = 0x7f00_0001_0000u64;
    let line = "39 0x7f0000010000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10\n";
    assert_eq!(
        parse_proc_syscall(line, expected),
        ThreadSyscallState::OtherSyscall {
            nr: 39,
            arg0: Some(expected),
            arg1: Some(FUTEX_WAIT_OP),
        }
    );
    assert_eq!(
        parse_proc_syscall("-1 0x7f000012fff0 0x7f0000000c10\n", expected),
        ThreadSyscallState::OtherSyscall {
            nr: -1,
            arg0: None,
            arg1: None,
        }
    );
}

#[test]
fn parse_rejects_wrong_uaddr_or_futex_op() {
    let expected = 0x7f00_0001_0000u64;
    let other_uaddr = 0x7f00_0001_1000u64;
    let wrong_addr = "202 0x7f0000011000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10\n";
    assert_eq!(
        parse_proc_syscall(wrong_addr, expected),
        ThreadSyscallState::OtherSyscall {
            nr: SYS_FUTEX_X86_64,
            arg0: Some(other_uaddr),
            arg1: Some(FUTEX_WAIT_OP),
        }
    );
    // FUTEX_WAKE (op == 1) must not be accepted as parked in FUTEX_WAIT.
    let futex_wake = "202 0x7f0000010000 0x1 0x1 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10\n";
    assert_eq!(
        parse_proc_syscall(futex_wake, expected),
        ThreadSyscallState::OtherSyscall {
            nr: SYS_FUTEX_X86_64,
            arg0: Some(expected),
            arg1: Some(1),
        }
    );
}

#[test]
fn parse_detects_running_and_malformed() {
    let expected = 0x7f00_0001_0000u64;
    assert_eq!(
        parse_proc_syscall("running\n", expected),
        ThreadSyscallState::Running
    );
    assert_eq!(
        parse_proc_syscall("running", expected),
        ThreadSyscallState::Running
    );
    assert_eq!(
        parse_proc_syscall("", expected),
        ThreadSyscallState::Malformed
    );
    assert_eq!(
        parse_proc_syscall("garbage not a number\n", expected),
        ThreadSyscallState::Malformed
    );
}

#[test]
fn read_nonexistent_tid_reports_exited() {
    // Non-existent PID/TID returns ENOENT -> Exited.
    assert_eq!(
        read_thread_syscall_state(i32::MAX, i32::MAX, 0x7f00_0001_0000),
        Ok(ThreadSyscallState::Exited)
    );
}
