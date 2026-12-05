use std::fs::{self, Permissions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use rvisor_kernel_platform::kvm::missing::probe_userfaultfd;
use rvisor_protocol::{
    ExitReason, PROTOCOL_VERSION, RECORD_VERSION, RuntimeControlMessage, RuntimeStatus,
    RuntimeTerminate,
};
use rvisor_vivid::monitor::{error_codes, probe_kvm};
use rvisor_warden_control::ExitJournal;

#[cfg(target_arch = "aarch64")]
use rvisor_vivid::arm64::layout::MIN_RAM_BYTES;
#[cfg(target_arch = "x86_64")]
use rvisor_vivid::x86_64::layout::MIN_RAM_BYTES;

use crate::helpers::*;

#[test]
fn probe_reports_host_capabilities() {
    let kvm = probe_kvm();
    let expected = [kvm.is_ok(), probe_userfaultfd().is_ok()];
    let run =
        ChildGuard::spawn(&["--probe"]).wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    let (report, view) = probe_report("host", run);
    assert_eq!(
        report.each_ref().map(Option::is_none),
        expected,
        "{report:?}"
    );
    let digest = kvm
        .ok()
        .map(|d| d.iter().map(|b| format!("{b:02x}")).collect::<String>());
    assert_eq!(view.is_some(), digest.is_some());
    if one_view_per_host() {
        assert_eq!(view, digest);
    }
}

/// A probe that runs out of descriptors says `kvm=0` and gives errno 24 as the reason,
/// whichever step ran out. The child closes descriptors 3 to 9, so under a limit of `n` it
/// has exactly `n - 3` free whatever the test harness passed down. Two are too few for
/// `/dev/kvm`, a VM and a vCPU; how many are enough is the machine builder's business and is
/// not asserted. The probe without a limit says whether this host builds a machine at all.
#[test]
fn probe_says_kvm_0_when_it_runs_out_of_descriptors() {
    let run =
        ChildGuard::spawn(&["--probe"]).wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    let (report, view) = probe_report("no limit", run);
    if let [Some(reason), _] = report {
        eprintln!("skipping the descriptor limits: this host builds no machine ({reason})");
        return;
    }
    let one_view = one_view_per_host();
    for limit in 4..=10 {
        let child = Command::new("sh")
            .args([
                "-c",
                "exec 3>&- 4>&- 5>&- 6>&- 7>&- 8>&- 9>&-; ulimit -n \"$1\" && exec \"$0\" --probe",
            ])
            .arg(monitor_bin())
            .arg(limit.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let run = ChildGuard { child: Some(child) }
            .wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
        let (report, limited_view) = probe_report(&format!("limit {limit}"), run);
        match &report[0] {
            None => {
                assert!(limit > 5, "a machine built with {} descriptors", limit - 3);
                assert!(limited_view.is_some(), "limit {limit}");
                if one_view {
                    assert_eq!(limited_view, view, "limit {limit}");
                }
            }
            Some(reason) => assert!(reason.contains("errno 24"), "limit {limit}: {reason}"),
        }
    }
}

#[test]
fn monitor_start_to_ready() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("start-ready");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);

    send_msg(
        &mut client,
        1,
        &RuntimeControlMessage::Hello {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        },
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 1);
    assert!(matches!(msg, RuntimeControlMessage::HelloAck { .. }));

    send_msg(&mut client, 2, &RuntimeControlMessage::QueryStatus);
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 2);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Idle));

    let start = sample_cold_boot(101, 60_000);
    send_msg(&mut client, 3, &RuntimeControlMessage::StartColdBoot(start));
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 3);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    send_msg(&mut client, 4, &RuntimeControlMessage::QueryStatus);
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 4);
    assert_eq!(msg, RuntimeControlMessage::Status(RuntimeStatus::Running));

    send_msg(
        &mut client,
        5,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 500 }),
    );
    let (hdr, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 5);
    assert!(matches!(msg, RuntimeControlMessage::Exited(_)));
    drop(client);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert!(journal_path.is_file());
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}

#[test]
fn monitor_terminate_writes_journal_before_exited_and_answers_second_client() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("terminate");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) =
        spawn_fixture_monitor(dir.path(), &kernel, &rootfs, "init=/sbin/vivid-init");

    let mut client1 =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(202, 60_000);
    send_msg(
        &mut client1,
        10,
        &RuntimeControlMessage::StartColdBoot(start),
    );
    let (_, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    send_msg(
        &mut client1,
        11,
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 500 }),
    );
    let (hdr, msg) = recv_msg(&mut client1, CONTROL_TIMEOUT);
    assert_eq!(hdr.correlation_id, 11);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited after Terminate, got {msg:?}");
    };

    // Read the journal immediately upon receiving `Exited` (before any wait) to
    // verify the monitor persists the journal atomically before sending `Exited`.
    let on_disk = ExitJournal::read_file(&journal_path)
        .expect("exit journal must exist on disk before Exited is sent");
    assert_eq!(on_disk, record);
    assert_eq!(record.record_version, RECORD_VERSION);
    assert_eq!(record.job_id, start.job_id);
    assert_eq!(record.worker_id, start.worker_id);
    assert_eq!(record.epoch, start.epoch);
    assert_eq!(record.attempt, start.attempt);
    assert_eq!(record.reason, ExitReason::Killed);
    assert_eq!(record.exit_code, 9);
    assert!(record.exited_at_unix_ms > 0);

    // Keep client1 connected so the monitor stays inside its client-drain window
    // while client2 connects and queries the final state.
    let mut client2 =
        UnixStream::connect(&sock_path).expect("second client must connect before monitor exits");
    send_msg(&mut client2, 20, &RuntimeControlMessage::QueryStatus);
    let (hdr2, status_msg) = recv_msg(&mut client2, CONTROL_TIMEOUT);
    assert_eq!(hdr2.correlation_id, 20);
    assert_eq!(
        status_msg,
        RuntimeControlMessage::Status(RuntimeStatus::Exited)
    );
    let (hdr2_ex, exited_msg2) = recv_msg(&mut client2, CONTROL_TIMEOUT);
    assert_eq!(hdr2_ex.correlation_id, 20);
    assert_eq!(exited_msg2, RuntimeControlMessage::Exited(record));

    drop(client2);
    drop(client1);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}

#[test]
fn monitor_guest_self_exit_via_reboot() {
    let Some((kernel, fixture_rootfs)) = kvm_and_fixture() else {
        return;
    };
    let dir = temp_dir("guest-self-exit");
    let rootfs = copy_rootfs_into(&fixture_rootfs, dir.path());
    let (mut child, sock_path, journal_path) = spawn_fixture_monitor(
        dir.path(),
        &kernel,
        &rootfs,
        "init=/sbin/vivid-init vivid.exit=reboot",
    );

    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(303, BOOT_EXIT_TIMEOUT.as_millis() as u64 + 30_000);
    send_msg(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);

    let (_, msg) = recv_msg(&mut client, BOOT_EXIT_TIMEOUT);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited from guest self-exit, got {msg:?}");
    };
    let on_disk = ExitJournal::read_file(&journal_path)
        .expect("exit journal must exist before Exited is sent");
    assert_eq!(on_disk, record);
    assert_eq!(record.job_id, start.job_id);
    assert_eq!(record.worker_id, start.worker_id);
    assert_eq!(record.epoch, start.epoch);
    assert_eq!(record.attempt, start.attempt);
    assert_eq!(record.reason, ExitReason::Exited);
    assert_eq!(record.exit_code, 0);
    drop(client);

    let (status, stdout, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
    assert!(stdout.is_empty(), "unexpected stdout: {stdout:?}");
    assert_dir_entries(dir.path(), &["exit.journal", "rootfs.ext4"]);
}

const INIT_TOKEN: &[u8] = b"VIVID-INITRD-INIT-RAN";

const INIT_BASE: u32 = 0x40_0000;
const INIT_CODE_OFF: u32 = 120;
const INIT_NAMES: &[u8] = b"devtmpfs\0/dev\0/dev/vda\0";

/// A static x86-64 program for `/init`: mounts devtmpfs on `/dev`, writes [`INIT_TOKEN`] at the
/// start of `/dev/vda`, and restarts the machine with `reboot(2)` and its magic numbers.
#[cfg(target_arch = "x86_64")]
fn token_writing_init() -> Vec<u8> {
    const CODE_LEN: u32 = 85;
    const EAX: u8 = 0xb8;
    const EDX: u8 = 0xba;
    const ESI: u8 = 0xbe;
    const EDI: u8 = 0xbf;
    const SYSCALL: [u8; 2] = [0x0f, 0x05];
    fn mov(code: &mut Vec<u8>, register: u8, value: u32) {
        code.push(register);
        code.extend_from_slice(&value.to_le_bytes());
    }
    let names = INIT_BASE + INIT_CODE_OFF + CODE_LEN;
    let mut code = Vec::new();
    mov(&mut code, EDI, names); // mount("devtmpfs", "/dev", "devtmpfs", 0, NULL)
    mov(&mut code, ESI, names + 9);
    code.extend_from_slice(&[0x89, 0xfa]); // mov edx, edi
    code.extend_from_slice(&[0x45, 0x31, 0xd2]); // xor r10d, r10d
    code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
    mov(&mut code, EAX, 165);
    code.extend_from_slice(&SYSCALL);
    mov(&mut code, EDI, names + 14); // open("/dev/vda", O_WRONLY | O_SYNC)
    mov(&mut code, ESI, 0x10_1001);
    mov(&mut code, EAX, 2);
    code.extend_from_slice(&SYSCALL);
    code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax; write(fd, token, len)
    mov(&mut code, ESI, names + INIT_NAMES.len() as u32);
    mov(&mut code, EDX, INIT_TOKEN.len() as u32);
    mov(&mut code, EAX, 1);
    code.extend_from_slice(&SYSCALL);
    mov(&mut code, EAX, 169); // reboot(0xfee1dead, 0x28121969, LINUX_REBOOT_CMD_RESTART)
    mov(&mut code, EDI, 0xfee1_dead);
    mov(&mut code, ESI, 0x2812_1969);
    mov(&mut code, EDX, 0x0123_4567);
    code.extend_from_slice(&SYSCALL);
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp .
    assert_eq!(code.len(), CODE_LEN as usize);
    code.extend_from_slice(INIT_NAMES);
    code.extend_from_slice(INIT_TOKEN);

    init_elf(&code, 62, 4096) // EM_X86_64
}

#[cfg(target_arch = "aarch64")]
fn token_writing_init() -> Vec<u8> {
    const WORDS: usize = 27;
    let program: [u32; WORDS] = [
        0x1000_0009 | ((WORDS as u32) << 5),             // adr x9, names
        0xaa09_03e0,                                     // mov x0, x9 (devtmpfs)
        0x9100_2521,                                     // add x1, x9, #9 (/dev)
        0xaa09_03e2,                                     // mov x2, x9 (devtmpfs)
        0xd280_0003,                                     // movz x3, #0
        0xd280_0004,                                     // movz x4, #0
        0xd280_0508,                                     // movz x8, #40 (mount)
        0xd400_0001,                                     // svc #0
        0x9280_0c60,                                     // movn x0, #99 (AT_FDCWD)
        0x9100_3921,                                     // add x1, x9, #14 (/dev/vda)
        0xd282_0022,                                     // movz x2, #0x1001
        0xf2a0_0202, // movk x2, #0x10, lsl #16 (O_WRONLY | O_SYNC)
        0xd280_0708, // movz x8, #56 (openat)
        0xd400_0001, // svc #0 (fd in x0)
        0x9100_0121 | ((INIT_NAMES.len() as u32) << 10), // add x1, x9, #23 (token)
        0xd280_0002 | ((INIT_TOKEN.len() as u32) << 5), // movz x2, #21
        0xd280_0808, // movz x8, #64 (write)
        0xd400_0001, // svc #0
        0x529b_d5a0, // movz w0, #0xdead
        0x72bf_dc20, // movk w0, #0xfee1, lsl #16
        0x5283_2d21, // movz w1, #0x1969
        0x72a5_0241, // movk w1, #0x2812, lsl #16
        0x5288_ace2, // movz w2, #0x4567
        0x72a0_2462, // movk w2, #0x0123, lsl #16
        0xd280_11c8, // movz x8, #142 (reboot)
        0xd400_0001, // svc #0
        0x1400_0000, // b .
    ];
    let mut code = Vec::new();
    for word in program {
        code.extend_from_slice(&word.to_le_bytes());
    }
    code.extend_from_slice(INIT_NAMES);
    code.extend_from_slice(INIT_TOKEN);
    init_elf(&code, 183, 1 << 16) // EM_AARCH64
}

const OVERLAY_NAMES: &[u8] = b"devtmpfs\0/dev\0proc\0/proc\0/dev/vdb\0/dev/vda\0/proc/cmdline\0";

#[cfg(target_arch = "x86_64")]
fn overlay_init() -> Vec<u8> {
    const CODE_LEN: u8 = 208;
    let mut code = Vec::new();
    code.extend_from_slice(&[0x48, 0x8d, 0x1d, CODE_LEN - 7, 0x00, 0x00, 0x00]); // lea rbx, [rip + 0xc9] (names)
    code.extend_from_slice(&[0x48, 0x81, 0xec, 0x00, 0x02, 0x00, 0x00]); // sub rsp, 512
    code.extend_from_slice(&[0x48, 0x89, 0xdf]); // mov rdi, rbx (devtmpfs)
    code.extend_from_slice(&[0x48, 0x8d, 0x73, 0x09]); // lea rsi, [rbx + 9] (/dev)
    code.extend_from_slice(&[0x48, 0x89, 0xfa]); // mov rdx, rdi (devtmpfs)
    code.extend_from_slice(&[0x45, 0x31, 0xd2]); // xor r10d, r10d
    code.extend_from_slice(&[0x45, 0x31, 0xc0]); // xor r8d, r8d
    code.extend_from_slice(&[0xb8, 0xa5, 0x00, 0x00, 0x00]); // mov eax, 165 (mount)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x0e]); // lea rdi, [rbx + 14] (proc)
    code.extend_from_slice(&[0x48, 0x8d, 0x73, 0x13]); // lea rsi, [rbx + 19] (/proc)
    code.extend_from_slice(&[0x48, 0x89, 0xfa]); // mov rdx, rdi (proc)
    code.extend_from_slice(&[0xb8, 0xa5, 0x00, 0x00, 0x00]); // mov eax, 165 (mount)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x19]); // lea rdi, [rbx + 25] (/dev/vdb)
    code.extend_from_slice(&[0xbe, 0x01, 0x10, 0x10, 0x00]); // mov esi, 0x101001 (O_WRONLY | O_SYNC)
    code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xc5]); // mov ebp, eax (upper fd)
    code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x22]); // lea rdi, [rbx + 34] (/dev/vda)
    code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi (O_RDONLY)
    code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (lower fd)
    code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
    code.extend_from_slice(&[0xba, 0x00, 0x02, 0x00, 0x00]); // mov edx, 512
    code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax (read)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
    code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x22]); // lea rdi, [rbx + 34] (/dev/vda)
    code.extend_from_slice(&[0xbe, 0x01, 0x00, 0x00, 0x00]); // mov esi, 1 (O_WRONLY)
    code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (lower fd, or the open's error)
    code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
    code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x89, 0x04, 0x24]); // mov [rsp], rax
    code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
    code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
    code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x48, 0x8d, 0x7b, 0x2b]); // lea rdi, [rbx + 43] (/proc/cmdline)
    code.extend_from_slice(&[0x31, 0xf6]); // xor esi, esi (O_RDONLY)
    code.extend_from_slice(&[0xb8, 0x02, 0x00, 0x00, 0x00]); // mov eax, 2 (open)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xc7]); // mov edi, eax (cmdline fd)
    code.extend_from_slice(&[0x48, 0x89, 0xe6]); // mov rsi, rsp
    code.extend_from_slice(&[0x31, 0xc0]); // xor eax, eax (read)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0x89, 0xef]); // mov edi, ebp
    code.extend_from_slice(&[0xb8, 0x01, 0x00, 0x00, 0x00]); // mov eax, 1 (write)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0xbf, 0xad, 0xde, 0xe1, 0xfe]); // mov edi, 0xfee1dead
    code.extend_from_slice(&[0xbe, 0x69, 0x19, 0x12, 0x28]); // mov esi, 0x28121969
    code.extend_from_slice(&[0xba, 0x67, 0x45, 0x23, 0x01]); // mov edx, 0x01234567
    code.extend_from_slice(&[0xb8, 0xa9, 0x00, 0x00, 0x00]); // mov eax, 169 (reboot)
    code.extend_from_slice(&[0x0f, 0x05]); // syscall
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp .
    assert_eq!(code.len(), usize::from(CODE_LEN));
    code.extend_from_slice(OVERLAY_NAMES);
    init_elf(&code, 62, 4096) // EM_X86_64
}

#[cfg(target_arch = "aarch64")]
fn overlay_init() -> Vec<u8> {
    const WORDS: usize = 67;
    let program: [u32; WORDS] = [
        0x1000_0009 | ((WORDS as u32) << 5), // adr x9, names
        0xd108_03ff,                         // sub sp, sp, #512
        0xaa09_03e0,                         // mov x0, x9 (devtmpfs)
        0x9100_2521,                         // add x1, x9, #9 (/dev)
        0xaa09_03e2,                         // mov x2, x9 (devtmpfs)
        0xd280_0003,                         // movz x3, #0
        0xd280_0004,                         // movz x4, #0
        0xd280_0508,                         // movz x8, #40 (mount)
        0xd400_0001,                         // svc #0
        0x9100_3920,                         // add x0, x9, #14 (proc)
        0x9100_4d21,                         // add x1, x9, #19 (/proc)
        0xaa00_03e2,                         // mov x2, x0 (proc)
        0xd400_0001,                         // svc #0 (mount)
        0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
        0x9100_6521,                         // add x1, x9, #25 (/dev/vdb)
        0xd282_0022,                         // movz x2, #0x1001
        0xf2a0_0202,                         // movk x2, #0x10, lsl #16 (O_WRONLY | O_SYNC)
        0xd280_0708,                         // movz x8, #56 (openat)
        0xd400_0001,                         // svc #0
        0xaa00_03ea,                         // mov x10, x0 (upper fd)
        0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
        0x9100_8921,                         // add x1, x9, #34 (/dev/vda)
        0xd280_0002,                         // movz x2, #0 (O_RDONLY)
        0xd400_0001,                         // svc #0 (openat)
        0x9100_03e1,                         // mov x1, sp
        0xd280_4002,                         // movz x2, #512
        0xd280_07e8,                         // movz x8, #63 (read)
        0xd400_0001,                         // svc #0
        0xaa0a_03e0,                         // mov x0, x10
        0xd280_0808,                         // movz x8, #64 (write)
        0xd400_0001,                         // svc #0
        0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
        0x9100_8921,                         // add x1, x9, #34 (/dev/vda)
        0xd280_0022,                         // movz x2, #1 (O_WRONLY)
        0xd280_0708,                         // movz x8, #56 (openat)
        0xd400_0001,                         // svc #0 (lower fd, or the open's error)
        0x9100_03e1,                         // mov x1, sp
        0xd280_4002,                         // movz x2, #512
        0xd280_0808,                         // movz x8, #64 (write)
        0xd400_0001,                         // svc #0
        0xf900_03e0,                         // str x0, [sp]
        0xaa0a_03e0,                         // mov x0, x10
        0x9100_03e1,                         // mov x1, sp
        0xd280_4002,                         // movz x2, #512
        0xd280_0808,                         // movz x8, #64 (write)
        0xd400_0001,                         // svc #0
        0x9280_0c60,                         // movn x0, #99 (AT_FDCWD)
        0x9100_ad21,                         // add x1, x9, #43 (/proc/cmdline)
        0xd280_0002,                         // movz x2, #0 (O_RDONLY)
        0xd280_0708,                         // movz x8, #56 (openat)
        0xd400_0001,                         // svc #0
        0x9100_03e1,                         // mov x1, sp
        0xd280_4002,                         // movz x2, #512
        0xd280_07e8,                         // movz x8, #63 (read)
        0xd400_0001,                         // svc #0
        0xaa0a_03e0,                         // mov x0, x10
        0xd280_0808,                         // movz x8, #64 (write)
        0xd400_0001,                         // svc #0
        0x529b_d5a0,                         // movz w0, #0xdead
        0x72bf_dc20,                         // movk w0, #0xfee1, lsl #16
        0x5283_2d21,                         // movz w1, #0x1969
        0x72a5_0241,                         // movk w1, #0x2812, lsl #16
        0x5288_ace2,                         // movz w2, #0x4567
        0x72a0_2462,                         // movk w2, #0x0123, lsl #16
        0xd280_11c8,                         // movz x8, #142 (reboot)
        0xd400_0001,                         // svc #0
        0x1400_0000,                         // b .
    ];
    let mut code = Vec::new();
    for word in program {
        code.extend_from_slice(&word.to_le_bytes());
    }
    code.extend_from_slice(OVERLAY_NAMES);
    init_elf(&code, 183, 1 << 16) // EM_AARCH64
}

fn init_elf(code: &[u8], machine: u16, align: u64) -> Vec<u8> {
    let len = u64::from(INIT_CODE_OFF) + code.len() as u64;
    let base = u64::from(INIT_BASE);
    let mut elf = Vec::new();
    elf.extend_from_slice(b"\x7fELF\x02\x01\x01\0\0\0\0\0\0\0\0\0");
    elf.extend_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    elf.extend_from_slice(&machine.to_le_bytes());
    elf.extend_from_slice(&1u32.to_le_bytes());
    elf.extend_from_slice(&(base + u64::from(INIT_CODE_OFF)).to_le_bytes());
    elf.extend_from_slice(&64u64.to_le_bytes()); // program headers follow the header
    elf.extend_from_slice(&0u64.to_le_bytes());
    elf.extend_from_slice(&0u32.to_le_bytes());
    for half in [64u16, 56, 1, 0, 0, 0] {
        elf.extend_from_slice(&half.to_le_bytes());
    }
    elf.extend_from_slice(&1u32.to_le_bytes()); // PT_LOAD
    elf.extend_from_slice(&5u32.to_le_bytes()); // read and execute
    for word in [0, base, base, len, len, align] {
        elf.extend_from_slice(&word.to_le_bytes());
    }
    elf.extend_from_slice(code);
    elf
}

pub(crate) fn newc_entry(out: &mut Vec<u8>, name: &str, mode: u32, rdev: (u32, u32), data: &[u8]) {
    let ino = out.len() as u32 + 1;
    out.extend_from_slice(b"070701");
    for field in [
        ino,
        mode,
        0,
        0,
        1,
        0,
        data.len() as u32,
        0,
        0,
        rdev.0,
        rdev.1,
        name.len() as u32 + 1,
        0,
    ] {
        write!(out, "{field:08x}").unwrap();
    }
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

fn initrd_kernel() -> Option<PathBuf> {
    let (kernel, _) = kvm_and_fixture()?;
    let config = fs::read_to_string(kernel.with_file_name("kernel.config"))
        .expect("read Vivid fixture kernel.config");
    assert!(
        config.lines().any(|line| line == "CONFIG_BLK_DEV_INITRD=y"),
        "Vivid fixture is old: rebuild with CONFIG_BLK_DEV_INITRD=y"
    );
    Some(kernel)
}

fn boot_initrd(kernel: &Path, dir: &Path, mut archive: Vec<u8>, disk_args: &[&str]) {
    newc_entry(&mut archive, "TRAILER!!!", 0, (0, 0), &[]);
    let initrd = dir.join("initrd.cpio");
    fs::write(&initrd, archive).expect("write initrd");

    let sock_path = dir.join("warden.sock");
    let journal_path = dir.join("exit.journal");
    let mut args = vec![
        "--control-socket",
        sock_path.to_str().expect("utf8 sock path"),
        "--exit-journal",
        journal_path.to_str().expect("utf8 journal path"),
        "--kernel",
        kernel.to_str().expect("utf8 kernel path"),
        "--initrd",
        initrd.to_str().expect("utf8 initrd path"),
    ];
    args.extend_from_slice(disk_args);
    let mut child = ChildGuard::spawn(&args);
    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(309, BOOT_EXIT_TIMEOUT.as_millis() as u64 + 30_000);
    send_msg(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    assert_eq!(msg, RuntimeControlMessage::Ready);
    let (_, msg) = recv_msg(&mut client, BOOT_EXIT_TIMEOUT);
    let RuntimeControlMessage::Exited(record) = msg else {
        panic!("expected Exited from the RAM disk's init, got {msg:?}");
    };
    assert_eq!(record.reason, ExitReason::Exited);
    assert_eq!(record.exit_code, 0);
}

/// With `--initrd` the guest's first program is the RAM disk's `/init`, root disk or not: the
/// program leaves a token on the disk, which nothing else writes, and restarts the machine.
#[test]
fn monitor_boots_the_init_of_its_initial_ram_disk() {
    let Some(kernel) = initrd_kernel() else {
        return;
    };
    let dir = temp_dir("initrd");
    let mut archive = Vec::new();
    newc_entry(
        &mut archive,
        "init",
        0o100755,
        (0, 0),
        &token_writing_init(),
    );
    let disk = dir.path().join("disk.img");
    fs::write(&disk, vec![0; 1 << 20]).expect("write disk");
    boot_initrd(
        &kernel,
        dir.path(),
        archive,
        &["--root-disk", disk.to_str().unwrap()],
    );
    let written = fs::read(&disk).expect("read disk");
    assert_eq!(&written[..INIT_TOKEN.len()], INIT_TOKEN);
}

/// With the pair the guest has the lower as `/dev/vda`, read-only, and the upper as
/// `/dev/vdb`, and the monitor's two words come before `--cmdline`'s text. The RAM disk's
/// `/init` writes three sectors to the upper: the lower's first, what a write to the lower
/// returned (this kernel opens a read-only disk for writing and refuses the write), and
/// `/proc/cmdline`.
#[test]
fn monitor_boots_with_a_lower_and_an_upper_disk() {
    let Some(kernel) = initrd_kernel() else {
        return;
    };
    let dir = temp_dir("overlay");
    let mut archive = Vec::new();
    newc_entry(&mut archive, "proc", 0o040755, (0, 0), &[]);
    newc_entry(&mut archive, "init", 0o100755, (0, 0), &overlay_init());
    let lower = dir.path().join("lower.img");
    let upper = dir.path().join("upper.img");
    let mut original = vec![0; 1 << 20];
    fs::write(&upper, &original).expect("write upper disk");
    for (i, byte) in original[..512].iter_mut().enumerate() {
        *byte = (i % 251 + 1) as u8;
    }
    fs::write(&lower, &original).expect("write lower disk");
    fs::set_permissions(&lower, Permissions::from_mode(0o444)).expect("chmod lower disk");
    boot_initrd(
        &kernel,
        dir.path(),
        archive,
        &[
            "--lower-disk",
            lower.to_str().unwrap(),
            "--upper-disk",
            upper.to_str().unwrap(),
            "--cmdline",
            "vivid.test=after",
        ],
    );

    assert!(
        fs::read(lower).expect("read lower disk") == original,
        "lower disk changed"
    );
    let written = fs::read(upper).expect("read upper disk");
    assert_eq!(&written[..512], &original[..512]);
    let result = i64::from_le_bytes(written[512..520].try_into().unwrap());
    assert!(result < 0, "a write to /dev/vda returned {result}");
    let sector = String::from_utf8_lossy(&written[1024..1536]);
    let cmdline = sector.lines().next().unwrap_or_default();
    assert!(
        cmdline.ends_with(" rvisor.lower=/dev/vda rvisor.upper=/dev/vdb vivid.test=after")
            && !cmdline.split_ascii_whitespace().any(|word| word == "--"),
        "unexpected /proc/cmdline: {cmdline:?}"
    );
}

/// A start fails, without waiting, on an initial RAM disk that is missing, is not a regular
/// file (a directory, a FIFO nobody writes to), or is larger than the guest's RAM.
#[test]
fn monitor_refuses_an_initial_ram_disk_it_cannot_load() {
    let dir = temp_dir("initrd-refused");
    let kernel = dir.path().join("kernel");
    fs::write(&kernel, b"").expect("write kernel placeholder");
    let fifo = dir.path().join("fifo");
    let made = Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .expect("run mkfifo");
    assert!(made.success());
    let large = dir.path().join("large");
    fs::File::create(&large)
        .and_then(|file| file.set_len(MIN_RAM_BYTES + 1))
        .expect("create large file");
    let resolve = error_codes::IMAGE_RESOLVE_FAILED;
    let cases = [
        (dir.path().join("missing"), resolve, "No such file"),
        (dir.path().to_path_buf(), resolve, "not a regular file"),
        (fifo, resolve, "not a regular file"),
        (large, error_codes::RUNTIME_INIT_FAILED, "does not fit"),
    ];
    for (initrd, code, reason) in cases {
        assert_initrd_refused(&kernel, &initrd, MIN_RAM_BYTES >> 20, code, reason);
    }
}

fn assert_initrd_refused(kernel: &Path, initrd: &Path, memory_mib: u64, code: i32, reason: &str) {
    let dir = temp_dir("initrd-start");
    let sock_path = dir.path().join("warden.sock");
    let mut child = ChildGuard::spawn(&[
        "--job-dir",
        dir.path().to_str().unwrap(),
        "--kernel",
        kernel.to_str().expect("utf8 kernel path"),
        "--initrd",
        initrd.to_str().expect("utf8 initrd path"),
        "--memory-mib",
        &memory_mib.to_string(),
    ]);
    let mut client =
        connect_with_deadline(&sock_path, &mut child, Instant::now() + CONNECT_DEADLINE);
    let start = sample_cold_boot(420, 60_000);
    send_msg(&mut client, 1, &RuntimeControlMessage::StartColdBoot(start));
    let (_, msg) = recv_msg(&mut client, CONTROL_TIMEOUT);
    let RuntimeControlMessage::Error { code: got, message } = msg else {
        panic!("expected Error for {}, got {msg:?}", initrd.display());
    };
    assert_eq!(got, code, "{message}");
    assert!(message.contains(reason), "{message}");
    drop(client);
    let (status, _, stderr) = child.wait_with_deadline(Instant::now() + EXIT_WAIT_DEADLINE);
    assert_eq!(status.code(), Some(0), "stderr: {stderr}");
}
