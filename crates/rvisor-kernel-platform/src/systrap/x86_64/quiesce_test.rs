//! Unit tests for `/proc/<pid>/task/<tid>/{syscall,status}` parsing used by `quiesce()`.

use super::{
    FUTEX_WAIT_OP, ProcStatus, ProcSyscall, SYS_FUTEX_X86_64, StatusProbe, parse_proc_status,
    parse_proc_syscall, read_slot_status,
};

#[test]
fn parse_syscall_extracts_futex_fields_including_arg3_and_pc() {
    let line = "202 0x7f0000010000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10\n";
    assert_eq!(
        parse_proc_syscall(line),
        Some(ProcSyscall {
            nr: SYS_FUTEX_X86_64,
            arg0: 0x7f00_0001_0000,
            arg1: FUTEX_WAIT_OP,
            arg3: 0,
            pc: 0x7f00_0000_0c10,
        })
    );
}

#[test]
fn parse_syscall_distinguishes_nonzero_timeout_and_gadget_pc() {
    // Non-NULL arg3 (timed FUTEX_WAIT) and gadget PC are surfaced verbatim so
    // `probe_slot_parked` rejects both.
    let timed = "202 0x7f0000010000 0x0 0x4 0x7f000012fe00 0x0 0x0 0x7f000012fff0 0x7f0000000d99\n";
    let parsed = parse_proc_syscall(timed).expect("valid 9-field syscall line");
    assert_eq!(parsed.nr, SYS_FUTEX_X86_64);
    assert_eq!(parsed.arg3, 0x7f00_0012_fe00);
    assert_eq!(parsed.pc, 0x7f00_0000_0d99);
}

#[test]
fn parse_syscall_rejects_running_negative_truncated_and_extra_tokens() {
    assert_eq!(parse_proc_syscall("running\n"), None);
    assert_eq!(parse_proc_syscall("running"), None);
    assert_eq!(parse_proc_syscall(""), None);
    assert_eq!(
        parse_proc_syscall("-1 0x7f000012fff0 0x7f0000000c10\n"),
        None
    );
    assert_eq!(parse_proc_syscall("garbage not a number\n"), None);
    // Missing pc token.
    assert_eq!(
        parse_proc_syscall("202 0x7f0000010000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0\n"),
        None
    );
    // Trailing unexpected token.
    assert_eq!(
        parse_proc_syscall(
            "202 0x7f0000010000 0x0 0x4 0x0 0x0 0x0 0x7f000012fff0 0x7f0000000c10 0x1\n"
        ),
        None
    );
}

#[test]
fn parse_status_extracts_state_and_context_switches() {
    let status = "\
Name:\trvisor-test
Umask:\t0022
State:\tS (sleeping)
Tgid:\t1234
Pid:\t1235
voluntary_ctxt_switches:\t42
nonvoluntary_ctxt_switches:\t7
";
    assert_eq!(
        parse_proc_status(status),
        Some(ProcStatus {
            state: b'S',
            voluntary_ctxt_switches: 42,
            nonvoluntary_ctxt_switches: 7,
        })
    );
}

#[test]
fn parse_status_rejects_missing_fields() {
    assert_eq!(parse_proc_status("State:\tS (sleeping)\n"), None);
    assert_eq!(
        parse_proc_status("State:\tR (running)\nvoluntary_ctxt_switches:\t1\n"),
        None
    );
}

#[test]
fn read_nonexistent_tid_reports_exited() {
    assert_eq!(read_slot_status(i32::MAX, i32::MAX), StatusProbe::Exited);
}
