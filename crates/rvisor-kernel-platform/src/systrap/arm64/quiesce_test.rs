use super::{ProcStatus, ProcSyscall, parse_proc_status, parse_proc_syscall};

#[test]
fn parse_proc_syscall_accepts_blocked_futex_wait() {
    let raw = "98 0x7f0000026000 0x0 0x4 0x0 0x0 0x0 0x7f000100eff0 0x7f0000001420\n";
    assert_eq!(
        parse_proc_syscall(raw),
        Some(ProcSyscall {
            nr: 98,
            arg0: 0x7f00_0002_6000,
            arg1: 0,
            arg3: 0,
            pc: 0x7f00_0000_1420,
        })
    );
}

#[test]
fn parse_proc_syscall_rejects_running_and_malformed() {
    assert_eq!(parse_proc_syscall("running\n"), None);
    assert_eq!(parse_proc_syscall(""), None);
    assert_eq!(parse_proc_syscall("98 0x1 0x0\n"), None);
    assert_eq!(
        parse_proc_syscall("98 0x1 0x0 0x0 0x0 0x0 0x0 0x1 0x2 0x3\n"),
        None
    );
    assert_eq!(
        parse_proc_syscall("98 1234 0x0 0x0 0x0 0x0 0x0 0x1 0x2\n"),
        None
    );
}

#[test]
fn parse_proc_status_extracts_state_and_context_switches() {
    let raw = "\
Name:\trvisor-stub\n\
State:\tS (sleeping)\n\
Tgid:\t42\n\
Pid:\t42\n\
voluntary_ctxt_switches:\t17\n\
nonvoluntary_ctxt_switches:\t3\n";
    assert_eq!(
        parse_proc_status(raw),
        Some(ProcStatus {
            state: b'S',
            voluntary_ctxt_switches: 17,
            nonvoluntary_ctxt_switches: 3,
        })
    );
}

#[test]
fn parse_proc_status_rejects_missing_fields() {
    assert_eq!(parse_proc_status("State:\tR (running)\n"), None);
    assert_eq!(
        parse_proc_status("State:\tS (sleeping)\nvoluntary_ctxt_switches:\t1\n"),
        None
    );
}
