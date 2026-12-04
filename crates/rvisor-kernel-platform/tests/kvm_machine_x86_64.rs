//! Integration tests for Linux x86-64 KVM [`Machine`] / [`MachineArch`] and
//! [`GuestRam`].
//!
//! On hosts without `/dev/kvm`, [`Kvm::open`] returns
//! `Err(PlatformError::Unsupported)` and each KVM test skips cleanly.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::ffi::{c_int, c_long};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_abi::signal::SIGUSR1;
use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_core::{Host, PlatformError, RegionId};
use rvisor_kernel_platform::kvm::x86_64::{
    X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
use rvisor_kernel_platform::{
    BackingEntry, BackingRegistry, DirtyPage, GuestRam, Kvm, LinuxHost, Machine, MachineArch,
    RegionKind, SystemEvent, VmExit, dirty_page_bytes,
};

const PAGE: usize = PAGE_SIZE as usize;
const EFD_CLOEXEC: c_int = 0x80000;
const EFD_NONBLOCK: c_int = 0x800;
const SYS_GETTID: c_long = 186;
const SYS_TGKILL: c_long = 234;

unsafe extern "C" {
    fn eventfd(initval: u32, flags: c_int) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
}

fn current_tid() -> c_int {
    // SAFETY: `SYS_gettid` takes no arguments and always returns the calling thread ID.
    unsafe { syscall(SYS_GETTID) as c_int }
}

fn send_signal_to_thread(tid: c_int, sig: c_int) {
    let pid = std::process::id() as c_int;
    // SAFETY: `SYS_tgkill` takes integer thread-group ID, thread ID, and signal number.
    unsafe {
        let _ = syscall(SYS_TGKILL, pid as c_long, tid as c_long, sig as c_long);
    }
}

fn new_eventfd(nonblock: bool) -> OwnedFd {
    let flags = if nonblock {
        EFD_CLOEXEC | EFD_NONBLOCK
    } else {
        EFD_CLOEXEC
    };
    // SAFETY: `eventfd(2)` takes integer flags and returns a new fd or `-1`.
    let raw = unsafe { eventfd(0, flags) };
    assert!(
        raw >= 0,
        "eventfd failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw` is a freshly created valid owned file descriptor.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

fn try_kvm() -> Option<Kvm> {
    match Kvm::open() {
        Ok(kvm) => Some(kvm),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    }
}

struct KickOnDrop(rvisor_kernel_platform::Kicker);

impl Drop for KickOnDrop {
    fn drop(&mut self) {
        self.0.kick();
    }
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn run_bounded(limit: Duration, body: impl FnOnce(&dyn Fn(String)) + Send + 'static) {
    let step = Arc::new(Mutex::new(String::from("start")));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let step = Arc::clone(&step);
        std::thread::spawn(move || {
            body(&|s| *step.lock().unwrap() = s);
            let _ = tx.send(());
        })
    };
    match rx.recv_timeout(limit) {
        Ok(()) => {}
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("body dropped its sender"))
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "not finished after {limit:?}; last step: {}",
                step.lock().unwrap()
            )
        }
    }
}

fn build_single_vcpu_with_ram(
    kvm: &Kvm,
    ram_bytes: usize,
) -> (
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<X86_64>,
) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let machine = X86_64::build(kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
    assert_eq!(machine.vcpus.len(), 1);
    assert_eq!(machine.vcpus[0].index(), 0);
    assert_eq!(machine.config, (X86_64VmConfig, vec![X86_64VcpuConfig]));
    machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
    (host, region, ram, machine)
}

#[test]
fn machine_x86_64_port_write_exits_with_port_and_data() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Zero-limit IDTR at 0x0900 triggers a triple fault (`KVM_EXIT_SHUTDOWN`)
        // on `int 3`; with an in-kernel IRQCHIP, `hlt` blocks in KVM instead of
        // returning `KVM_EXIT_HLT`.
        ram.write(0x0900, &[0u8; 6]).expect("ram.write idtr");
        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, 0x41, // mov al, 0x41
            0xee, // out dx, al
            0x0f, 0x01, 0x1e, 0x00, 0x09, // lidt [0x0900]
            0xcc, // int 3 (triple fault -> Crash)
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run pio".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x3f8,
                size: 1,
                write: true,
                data: [0x41, 0, 0, 0],
            }
        );

        note("run crash".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(exit2, VmExit::SystemEvent(SystemEvent::Crash));

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_port_input_is_completed_by_the_monitor() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xe4, 0x60, // in al, 0x60
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run pio in".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x60,
                size: 1,
                write: false,
                data: [0; 4],
            }
        );

        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
        assert_eq!(
            machine.vcpus[0].complete_read(&[]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a, 0x00]),
            Err(PlatformError::InvalidArgument)
        );

        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete_read");
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a]),
            Err(PlatformError::InvalidArgument)
        );

        note("run pio out".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_mmio_write_and_read_round_trip() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x3c, // mov byte ptr [0x8000], 0x3c
            0xa0, 0x00, 0x90, // mov al, byte ptr [0x9000]
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run mmio write".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Mmio {
                addr: 0x8000,
                len: 1,
                write: true,
                data: [0x3c, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("run mmio read".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: false,
                data: [0; 8],
            }
        );

        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a, 0x00]),
            Err(PlatformError::InvalidArgument)
        );
        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete_read");
        assert_eq!(
            machine.vcpus[0].complete_read(&[0x5a]),
            Err(PlatformError::InvalidArgument)
        );

        note("run pio".into());
        let exit3 = machine.vcpus[0].run().expect("run 3");
        assert_eq!(
            exit3,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_ioeventfd_signals_without_an_exit() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let notify = new_eventfd(true);
        machine
            .vm
            .ioeventfd(0x8000, 1, notify.as_fd())
            .expect("vm.ioeventfd");

        // Zero-limit IDTR at 0x0900 triggers a triple fault (`KVM_EXIT_SHUTDOWN`)
        // on `int 3` after the MMIO write; with an in-kernel IRQCHIP, `hlt`
        // blocks in KVM instead of returning `KVM_EXIT_HLT`.
        ram.write(0x0900, &[0u8; 6]).expect("ram.write idtr");
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x01, // mov byte ptr [0x8000], 0x01
            0x0f, 0x01, 0x1e, 0x00, 0x09, // lidt [0x0900]
            0xcc, // int 3 (triple fault -> Crash)
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(exit, VmExit::SystemEvent(SystemEvent::Crash));

        let mut file = File::from(notify);
        let mut count_bytes = [0u8; 8];
        file.read_exact(&mut count_bytes)
            .expect("read ioeventfd counter");
        assert_eq!(u64::from_ne_bytes(count_bytes), 1);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_irqfd_wakes_a_halted_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let line = X86_64::irq_line(&machine.irqchip, 0).expect("irq_line(0)");
        assert_eq!(line, 5);
        assert_eq!(X86_64::irq_line(&machine.irqchip, 1), Some(6));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 2), Some(7));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 3), Some(9));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 4), Some(10));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 5), Some(11));
        assert_eq!(X86_64::irq_line(&machine.irqchip, 6), None);
        assert_eq!(X86_64::irq_line(&machine.irqchip, u32::MAX), None);

        let trigger = new_eventfd(false);
        machine.vm.irqfd(line, trigger.as_fd()).expect("vm.irqfd");

        // Handler at 0x1200 for vector 0x25 (IRQ 5).
        let isr: &[u8] = &[
            0xb0, 0x99, // mov al, 0x99
            0xe6, 0x80, // out 0x80, al
            0xcf, // iret
        ];
        ram.write(0x1200, isr).expect("ram.write isr");

        // Guest setup at 0x1000: program master & slave 8259 PICs, install IVT
        // vector 0x25 at 0x0094..0x0098, signal ready at 0x0800, then sti; hlt.
        let code: &[u8] = &[
            0xbc, 0xf0, 0x0f, // mov sp, 0x0ff0
            0xb0, 0x11, // mov al, 0x11 (ICW1: init + ICW4)
            0xe6, 0x20, // out 0x20, al (master PIC command)
            0xe6, 0xa0, // out 0xa0, al (slave PIC command)
            0xb0, 0x20, // mov al, 0x20 (ICW2: master base 0x20)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x28, // mov al, 0x28 (ICW2: slave base 0x28)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x04, // mov al, 0x04 (ICW3: master slave on IRQ2)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x02, // mov al, 0x02 (ICW3: slave cascade identity 2)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x01, // mov al, 0x01 (ICW4: 8086 mode)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x00, // mov al, 0x00 (OCW1: unmask all lines)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xc7, 0x06, 0x94, 0x00, 0x00,
            0x12, // mov word ptr [0x0094], 0x1200 (IVT[0x25].ip)
            0xc7, 0x06, 0x96, 0x00, 0x00,
            0x00, // mov word ptr [0x0096], 0x0000 (IVT[0x25].cs)
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01 (ready marker)
            0xfb, // sti
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        let mut trigger_file = File::from(trigger);
        let exit = std::thread::scope(|s| {
            note("spawn vcpu".into());
            let vcpu_thread = s.spawn(|| machine.vcpus[0].run());

            note("wait for guest ready".into());
            let mut ready = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut ready).expect("ram.read ready");
                if ready[0] == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(ready[0], 1, "guest did not reach sti; hlt");
            // Let the vCPU execute `sti; hlt` and block in KVM_RUN.
            std::thread::sleep(Duration::from_millis(5));

            note("trigger irqfd".into());
            trigger_file
                .write_all(&1u64.to_ne_bytes())
                .expect("write irqfd");

            note("join vcpu".into());
            vcpu_thread
                .join()
                .expect("vcpu thread panicked")
                .expect("run")
        });
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x99, 0, 0, 0],
            }
        );

        drop(trigger_file);
        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_kick_interrupts_a_spinning_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();

        note("kick 1 while spinning".into());
        let exit1 = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                kicker.kick();
            });
            machine.vcpus[0].run().expect("run 1")
        });
        assert_eq!(exit1, VmExit::Interrupted);

        note("kick 2 before run".into());
        kicker.kick();
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(exit2, VmExit::Interrupted);

        note("kick 3 while spinning again".into());
        let kick_delay = Duration::from_millis(20);
        let (exit3, elapsed) = std::thread::scope(|s| {
            let start = Instant::now();
            s.spawn(|| {
                std::thread::sleep(kick_delay);
                kicker.kick();
            });
            let exit = machine.vcpus[0].run().expect("run 3");
            let elapsed = start.elapsed();
            (exit, elapsed)
        });
        assert_eq!(exit3, VmExit::Interrupted);
        assert!(
            elapsed >= kick_delay / 2,
            "expected run 3 to enter guest and wait for kick 3, returned after {elapsed:?}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_second_concurrent_run_is_refused() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        assert!(!machine.vcpus[0].is_running());
        assert!(!machine.vcpus[0].has_run());

        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write");
        let boot = X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: None,
        };
        X86_64::set_boot_state(&machine, &boot).expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            note("spawn spinning vcpu".into());
            let runner = s.spawn(|| machine.vcpus[0].run());

            note("wait for vcpu running".into());
            let mut entered = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut entered).expect("ram.read entered");
                if entered[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(entered[0], 1, "guest did not enter spinning loop");
            assert!(machine.vcpus[0].is_running());

            note("check concurrent run and set_boot_state".into());
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::InvalidArgument));
            assert_eq!(
                X86_64::set_boot_state(&machine, &boot),
                Err(PlatformError::InvalidArgument)
            );

            note("kick first run".into());
            kicker.kick();
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        assert!(!machine.vcpus[0].is_running());
        assert!(machine.vcpus[0].has_run());
        assert_eq!(
            X86_64::set_boot_state(&machine, &boot),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_guest_ram_outlives_the_callers_handle() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0500, &[0x20]).expect("ram.write initial data");
        let code: &[u8] = &[
            0xa0, 0x00, 0x05, // mov al, byte ptr [0x0500]
            0x04, 0x17, // add al, 0x17
            0xa2, 0x01, 0x05, // mov byte ptr [0x0501], al
            0x30, 0xc0, // xor al, al
            0xa0, 0x01, 0x05, // mov al, byte ptr [0x0501]
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        drop(ram);

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x37, 0, 0, 0],
            }
        );

        drop(machine);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_build_rejects_invalid_vcpu_count() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    assert_eq!(
        X86_64::build(&kvm, &X86_64VmConfig, &[]).err(),
        Some(PlatformError::InvalidArgument)
    );
    let too_many = vec![X86_64VcpuConfig; 256];
    assert_eq!(
        X86_64::build(&kvm, &X86_64VmConfig, &too_many).err(),
        Some(PlatformError::InvalidArgument)
    );
}

#[test]
fn guest_ram_rejects_out_of_range_access() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

    let len = ram.len();
    assert_eq!(len, (2 * PAGE) as u64);
    assert!(!ram.is_empty());

    let mut one = [0u8; 1];
    let mut two = [0u8; 2];
    assert_eq!(ram.read(len, &mut one), Err(PlatformError::InvalidArgument));
    assert_eq!(ram.write(len, &[0xaa]), Err(PlatformError::InvalidArgument));
    assert_eq!(
        ram.read(len - 1, &mut two),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(len - 1, &[0xaa, 0xbb]),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.read(u64::MAX, &mut one),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(u64::MAX, &[0xaa]),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.read(u64::MAX, &mut []),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        ram.write(u64::MAX, &[]),
        Err(PlatformError::InvalidArgument)
    );

    let payload = b"rvisor-guest-ram-round-trip";
    ram.write(0x123, payload).expect("write in range");
    let mut readback = vec![0u8; payload.len()];
    ram.read(0x123, &mut readback).expect("read in range");
    assert_eq!(&readback, payload);

    let tail = [0xde, 0xad, 0xbe, 0xef];
    ram.write(len - 4, &tail).expect("write tail");
    let mut tail_read = [0u8; 4];
    ram.read(len - 4, &mut tail_read).expect("read tail");
    assert_eq!(tail_read, tail);

    drop(ram);
    host.release_region(region.id).expect("release_region");
}

static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn machine_x86_64_builds_two_vcpus_and_boots_only_the_first() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
            .expect("X86_64::build");
        assert_eq!(machine.vcpus.len(), 2);
        assert_eq!(machine.vcpus[0].index(), 0);
        assert_eq!(machine.vcpus[1].index(), 1);
        assert_eq!(
            machine.config,
            (X86_64VmConfig, vec![X86_64VcpuConfig, X86_64VcpuConfig])
        );
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");

        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb0, 0x42, // mov al, 0x42
            0xee, // out dx, al
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");
        assert!(!machine.vcpus[0].has_run());
        assert!(!machine.vcpus[1].has_run());

        note("run vcpu 0".into());
        let exit = machine.vcpus[0].run().expect("run vcpu 0");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x3f8,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert!(machine.vcpus[0].has_run());
        assert!(!machine.vcpus[1].has_run());

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_read_only_ram_turns_guest_writes_into_mmio_exits() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let rw_region = host.alloc_backing(2 * PAGE).expect("alloc rw backing");
        let ro_region = host.alloc_backing(PAGE).expect("alloc ro backing");
        let rw_ram = GuestRam::map(&registry, rw_region.id).expect("map rw");
        let ro_ram = GuestRam::map(&registry, ro_region.id).expect("map ro");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &rw_ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, 0x4000, &ro_ram, true)
            .expect("set_ram slot 1 read-only");

        ro_ram.write(0, &[0x5c]).expect("ro_ram.write");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, byte ptr [0x4000]
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x40, 0x99, // mov byte ptr [0x4000], 0x99
        ];
        rw_ram.write(0x1000, code).expect("rw_ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run read".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5c, 0, 0, 0],
            }
        );

        note("run write to read-only slot".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Mmio {
                addr: 0x4000,
                len: 1,
                write: true,
                data: [0x99, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut byte = [0u8; 1];
        ro_ram.read(0, &mut byte).expect("ro_ram.read");
        assert_eq!(byte, [0x5c]);

        drop(machine);
        drop(ro_ram);
        drop(rw_ram);
        host.release_region(ro_region.id).expect("release ro");
        host.release_region(rw_region.id).expect("release rw");
    });
}

#[test]
fn vm_set_ram_rejects_unaligned_and_overlapping_ranges() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region0 = host.alloc_backing(2 * PAGE).expect("alloc region0");
        let region1 = host.alloc_backing(PAGE).expect("alloc region1");
        let ram0 = GuestRam::map(&registry, region0.id).expect("map ram0");
        let ram1 = GuestRam::map(&registry, region1.id).expect("map ram1");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");

        assert_eq!(
            machine.vm.set_ram(0, 1, &ram0, false),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.vm.set_ram(0, (PAGE as u64) + 0x100, &ram0, false),
            Err(PlatformError::InvalidArgument)
        );

        machine
            .vm
            .set_ram(0, 0, &ram0, false)
            .expect("set_ram slot 0");

        let err = machine
            .vm
            .set_ram(1, PAGE as u64, &ram1, false)
            .expect_err("overlapping memslot must fail");
        assert!(
            matches!(err, PlatformError::Backend(_)),
            "expected KVM backend error for overlapping memslot, got {err:?}"
        );

        let code: &[u8] = &[
            0xb0, 0x77, // mov al, 0x77
            0xe6, 0x80, // out 0x80, al
        ];
        ram0.write(0x1000, code).expect("ram0.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run slot 0 after rejected overlap".into());
        let exit = machine.vcpus[0].run().expect("run");
        assert_eq!(
            exit,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x77, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram1);
        drop(ram0);
        host.release_region(region1.id).expect("release region1");
        host.release_region(region0.id).expect("release region0");
    });
}

#[test]
fn guest_ram_map_rejects_unknown_and_private_regions() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));

    assert_eq!(
        GuestRam::map(&registry, RegionId(u64::MAX)).err(),
        Some(PlatformError::InvalidArgument)
    );

    let priv_anon = host.alloc_region(PAGE).expect("alloc_region");
    assert_eq!(
        GuestRam::map(&registry, priv_anon.id).err(),
        Some(PlatformError::InvalidArgument)
    );
    host.release_region(priv_anon.id)
        .expect("release priv_anon");

    let tmp = TempDir::new("guest-ram-private-file");
    let path = tmp.path().join("backing.bin");
    fs::write(&path, vec![0x33u8; PAGE]).expect("write temp file");
    let src = host
        .register_readonly_path(&path)
        .expect("register_readonly_path");
    let priv_file = host
        .map_readonly_private(src, 0, PAGE)
        .expect("map_readonly_private");
    assert_eq!(
        GuestRam::map(&registry, priv_file.id).err(),
        Some(PlatformError::InvalidArgument)
    );
    host.release_region(priv_file.id)
        .expect("release priv_file");
    host.unregister_source(src).expect("unregister_source");

    let short = host.alloc_backing(PAGE).expect("alloc_backing");
    let short_entry = registry.get(short.id).expect("short entry");
    let too_long_id = RegionId(BackingRegistry::next_id());
    registry.register(
        too_long_id,
        BackingEntry {
            fd: short_entry.fd,
            fd_offset: 0,
            base: 0,
            len: 2 * PAGE,
            kind: RegionKind::SharedMemfd,
        },
    );
    assert_eq!(
        GuestRam::map(&registry, too_long_id).err(),
        Some(PlatformError::InvalidArgument)
    );
    registry.unregister(too_long_id);

    let past_eof_id = RegionId(BackingRegistry::next_id());
    registry.register(
        past_eof_id,
        BackingEntry {
            fd: short_entry.fd,
            fd_offset: PAGE as u64,
            base: 0,
            len: PAGE,
            kind: RegionKind::SharedMemfd,
        },
    );
    assert_eq!(
        GuestRam::map(&registry, past_eof_id).err(),
        Some(PlatformError::InvalidArgument)
    );
    registry.unregister(past_eof_id);
    host.release_region(short.id).expect("release short");
}

#[test]
fn guest_ram_stays_usable_after_the_host_releases_the_region() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(2 * PAGE).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

    let payload = b"rvisor-guest-ram-survives-release";
    ram.write(0x200, payload).expect("write before release");
    host.release_region(region.id).expect("release_region");
    assert_eq!(
        GuestRam::map(&registry, region.id).err(),
        Some(PlatformError::InvalidArgument)
    );

    let mut readback = vec![0u8; payload.len()];
    ram.read(0x200, &mut readback).expect("read after release");
    assert_eq!(&readback, payload);

    let updated = [0xca, 0xfe, 0xba, 0xbe];
    ram.write(0x400, &updated).expect("write after release");
    let mut updated_read = [0u8; 4];
    ram.read(0x400, &mut updated_read)
        .expect("read updated after release");
    assert_eq!(updated_read, updated);
}

#[test]
fn machine_x86_64_wide_port_and_mmio_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0xb8, 0x34, 0x12, // mov ax, 0x1234
            0xef, // out dx, ax
            0x66, 0xb8, 0x78, 0x56, 0x34, 0x12, // mov eax, 0x12345678
            0x66, 0xef, // out dx, eax
            0xc7, 0x06, 0x00, 0x80, 0xef, 0xbe, // mov word ptr [0x8000], 0xbeef
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run pio width 2".into());
        let exit1 = machine.vcpus[0].run().expect("run 1");
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x3f8,
                size: 2,
                write: true,
                data: [0x34, 0x12, 0, 0],
            }
        );

        note("run pio width 4".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data: [0x78, 0x56, 0x34, 0x12],
            }
        );

        note("run mmio width 2".into());
        let exit3 = machine.vcpus[0].run().expect("run 3");
        assert_eq!(
            exit3,
            VmExit::Mmio {
                addr: 0x8000,
                len: 2,
                write: true,
                data: [0xef, 0xbe, 0, 0, 0, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

/// A guest finds KVM the way Linux does: the hypervisor bit of CPUID leaf 1, then the signature
/// at leaf 0x4000_0000. The first is the machine's to set; KVM does not report it on every host.
#[test]
fn machine_x86_64_guest_sees_the_hypervisor_bit_and_the_kvm_signature() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            0x66, 0xb8, 0x00, 0x00, 0x00, 0x40, // mov eax, 0x4000_0000
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xd8, // mov eax, ebx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run leaf 1".into());
        let VmExit::Pio {
            port: 0x3f8,
            size: 4,
            write: true,
            data,
        } = machine.vcpus[0].run().expect("run 1")
        else {
            panic!("the guest did not report leaf 1");
        };
        let ecx = u32::from_le_bytes(data);
        assert_ne!(
            ecx & (1 << 31),
            0,
            "CPUID.1:ECX {ecx:#010x} lacks the hypervisor bit"
        );

        note("run leaf 0x4000_0000".into());
        let exit2 = machine.vcpus[0].run().expect("run 2");
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data: *b"KVMK",
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

/// Hardware PMU CPUID leaves and feature bits are masked out of Vivid x86-64 guests (#2847) so
/// guest kernels do not program unsaved, host-microarchitecture-specific PMU MSRs across snapshots.
#[test]
fn machine_x86_64_guest_does_not_see_pmu_cpuid_leaves() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Query CPUID leaves 0x1 (ECX), 0xa (EAX|EBX|ECX|EDX), 0x8000_0001 (ECX), and
        // 0x8000_0022 (EAX|EBX|ECX|EDX), emitting each 32-bit result to port 0x3f8.
        let code: &[u8] = &[
            // Leaf 0x0000_0001 -> out ECX
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 0x0000_0001
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x0000_000a -> out EAX|EBX|ECX|EDX
            0x66, 0xb8, 0x0a, 0x00, 0x00, 0x00, // mov eax, 0x0000_000a
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x09, 0xd8, // or eax, ebx
            0x66, 0x09, 0xc8, // or eax, ecx
            0x66, 0x09, 0xd0, // or eax, edx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x8000_0001 -> out ECX
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x80, // mov eax, 0x8000_0001
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x89, 0xc8, // mov eax, ecx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
            // Leaf 0x8000_0022 -> out EAX|EBX|ECX|EDX
            0x66, 0xb8, 0x22, 0x00, 0x00, 0x80, // mov eax, 0x8000_0022
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0x09, 0xd8, // or eax, ebx
            0x66, 0x09, 0xc8, // or eax, ecx
            0x66, 0x09, 0xd0, // or eax, edx
            0xba, 0xf8, 0x03, // mov dx, 0x3f8
            0x66, 0xef, // out dx, eax
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        let mut read_u32 = |label: &str| -> u32 {
            note(label.into());
            let VmExit::Pio {
                port: 0x3f8,
                size: 4,
                write: true,
                data,
            } = machine.vcpus[0].run().expect(label)
            else {
                panic!("guest did not emit {label}");
            };
            u32::from_le_bytes(data)
        };

        let leaf1_ecx = read_u32("leaf 0x1 ECX");
        let leaf0a_any = read_u32("leaf 0xa EAX|EBX|ECX|EDX");
        let ext1_ecx = read_u32("leaf 0x8000_0001 ECX");
        let ext22_any = read_u32("leaf 0x8000_0022 EAX|EBX|ECX|EDX");

        assert_eq!(
            leaf1_ecx & (1 << 15),
            0,
            "CPUID.1:ECX {leaf1_ecx:#010x} must mask PDCM"
        );
        assert_eq!(leaf0a_any, 0, "CPUID.0x0a must be zeroed");
        assert_eq!(
            ext1_ecx & ((1 << 23) | (1 << 24) | (1 << 28)),
            0,
            "CPUID.80000001H:ECX {ext1_ecx:#010x} must mask AMD PerfCtrExt* bits"
        );
        assert_eq!(ext22_any, 0, "CPUID.80000022H must be zeroed");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

fn copy_ram_bytes(ram: &GuestRam) -> Vec<u8> {
    let mut bytes = vec![0u8; ram.len() as usize];
    ram.read(0, &mut bytes).expect("ram.read all");
    bytes
}

fn build_from_encoded_config(
    kvm: &Kvm,
    cfg_bytes: &[u8],
    ram_bytes: &[u8],
) -> (
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<X86_64>,
) {
    let (vm_cfg, vcpu_cfgs) = X86_64::decode_config(cfg_bytes).expect("decode_config");
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes.len()).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    ram.write(0, ram_bytes).expect("ram.write snapshot");
    let machine = X86_64::build(kvm, &vm_cfg, &vcpu_cfgs).expect("X86_64::build");
    machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
    (host, region, ram, machine)
}

fn split_state_sections(blob: &[u8]) -> Vec<(usize, &[u8])> {
    assert!(blob.len() >= 8);
    assert_eq!(&blob[0..8], b"RVVX0002");
    let mut pos = 8usize;
    let mut out = Vec::new();
    while pos < blob.len() {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
        let payload_start = pos + 4;
        let payload_end = payload_start + len;
        out.push((pos, &blob[payload_start..payload_end]));
        pos = payload_end;
    }
    assert_eq!(pos, blob.len());
    out
}

#[test]
fn machine_x86_64_save_after_a_port_write_exit_resumes_after_the_instruction() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x22, // mov al, 0x22
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run first pio".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x11, 0, 0, 0],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and resume".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x22, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_after_an_mmio_write_exit_resumes_after_the_instruction() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x80, 0x3c, // mov byte ptr [0x8000], 0x3c
            0xb0, 0x44, // mov al, 0x44
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: 0x8000,
                len: 1,
                write: true,
                data: [0x3c, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and resume".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x44, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_refuses_an_unanswered_read() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xe4, 0x60, // in al, 0x60
            0xe6, 0x80, // out 0x80, al
            0xa0, 0x00, 0x90, // mov al, byte ptr [0x9000]
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("pio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run pio in"),
            VmExit::Pio {
                port: 0x60,
                size: 1,
                write: false,
                data: [0; 4],
            }
        );
        assert_eq!(
            machine.vcpus[0].settle(),
            Err(PlatformError::InvalidArgument)
        );
        let mut ignored_state = Vec::new();
        assert_eq!(
            X86_64::save(&machine, &mut ignored_state),
            Err(PlatformError::InvalidArgument)
        );
        assert!(ignored_state.is_empty());

        machine.vcpus[0]
            .complete_read(&[0x5a])
            .expect("complete pio read");
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(
            machine.vcpus[0].run().expect("run pio out"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        note("mmio read".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run mmio read"),
            VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: false,
                data: [0; 8],
            }
        );
        assert_eq!(
            machine.vcpus[0].settle(),
            Err(PlatformError::InvalidArgument)
        );
        machine.vcpus[0]
            .complete_read(&[0xa5])
            .expect("complete mmio read");
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save after settled mmio read");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore after settled mmio read".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0xa5, 0, 0, 0],
            }
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_refuses_an_unsettled_vcpu() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("unrun vcpu is settled already".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut initial_state = Vec::new();
        X86_64::save(&machine, &mut initial_state).expect("save before first run");
        assert!(!initial_state.is_empty());

        note("run clears settled mark".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        let mut refused = vec![0xaa];
        assert_eq!(
            X86_64::save(&machine, &mut refused),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(refused, vec![0xaa]);

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut settled_state = Vec::new();
        X86_64::save(&machine, &mut settled_state).expect("save after settle");
        assert!(!settled_state.is_empty());

        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );
        let mut refused2 = Vec::new();
        assert_eq!(
            X86_64::save(&machine, &mut refused2),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_keeps_a_pending_kick() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x80, // out 0x80, al
            0xb0, 0x22, // mov al, 0x22
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run 1".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x11, 0, 0, 0],
            }
        );

        note("kick then settle".into());
        let kicker = machine.vcpus[0].kicker();
        kicker.kick();
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("run observes pending kick then resumes".into());
        assert_eq!(machine.vcpus[0].run(), Ok(VmExit::Interrupted));
        assert_eq!(
            machine.vcpus[0].run().expect("run after kick"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x22, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_continues_a_counting_guest() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0500, &[0u8; 4]).expect("zero counter");
        let code: &[u8] = &[
            0x66, 0xff, 0x06, 0x00, 0x05, // inc dword ptr [0x0500]
            0x66, 0xa1, 0x00, 0x05, // mov eax, dword ptr [0x0500]
            0xa9, 0xff, 0xff, // test ax, 0xffff
            0x75, 0xf2, // jnz 0x1000
            0x66, 0xc1, 0xe8, 0x10, // shr eax, 16
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xea, // jmp 0x1000
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run initial exits".into());
        let mut last_byte = 0u8;
        for expected in 1u8..=3 {
            let exit = machine.vcpus[0].run().expect("run initial");
            assert_eq!(
                exit,
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
            last_byte = expected;
        }

        note("kick while counting".into());
        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                kicker.kick();
            });
            loop {
                match machine.vcpus[0].run().expect("run until kick") {
                    VmExit::Pio {
                        port: 0x80,
                        size: 1,
                        write: true,
                        data,
                    } => {
                        assert_eq!(data[0], last_byte.wrapping_add(1));
                        last_byte = data[0];
                    }
                    VmExit::Interrupted => break,
                    other => panic!("unexpected exit while waiting for kick: {other:?}"),
                }
            }
        });

        note("settle and save".into());
        loop {
            match machine.vcpus[0].settle().expect("settle") {
                None => break,
                Some(VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data,
                }) => {
                    assert_eq!(data[0], last_byte.wrapping_add(1));
                    last_byte = data[0];
                }
                Some(other) => panic!("unexpected settle exit: {other:?}"),
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut ctr_bytes = [0u8; 4];
        ram.read(0x0500, &mut ctr_bytes).expect("read counter");
        let counter_at_save = u32::from_le_bytes(ctr_bytes);
        assert!(counter_at_save >= 3 * 65_536);

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and continue counting".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        let exit1 = machine2.vcpus[0].run().expect("run restored 1");
        let expected1 = last_byte.wrapping_add(1);
        assert_eq!(
            exit1,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [expected1, 0, 0, 0],
            }
        );
        ram2.read(0x0500, &mut ctr_bytes)
            .expect("read counter after 1");
        let counter_after_1 = u32::from_le_bytes(ctr_bytes);
        assert!(
            counter_after_1 >= counter_at_save,
            "counter moved backwards: {counter_after_1} < {counter_at_save}"
        );

        let exit2 = machine2.vcpus[0].run().expect("run restored 2");
        let expected2 = expected1.wrapping_add(1);
        assert_eq!(
            exit2,
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [expected2, 0, 0, 0],
            }
        );
        ram2.read(0x0500, &mut ctr_bytes)
            .expect("read counter after 2");
        let counter_after_2 = u32::from_le_bytes(ctr_bytes);
        assert!(
            counter_after_2 > counter_at_save && counter_after_2 > counter_after_1,
            "counter did not advance: save={counter_at_save} after1={counter_after_1} after2={counter_after_2}"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_vector_registers() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut pattern = [0u8; 128];
        for (i, byte) in pattern.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(37).wrapping_add(0x13);
        }
        ram.write(0x0600, &pattern).expect("ram.write xmm pattern");
        ram.write(0x0700, &[0u8; 128]).expect("zero xmm output");

        let code: &[u8] = &[
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x25, 0xfb, 0xff, // and ax, 0xfffb (clear CR0.EM)
            0x0d, 0x02, 0x00, // or ax, 0x0002 (set CR0.MP)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x0f, 0x20, 0xe0, // mov eax, cr4
            0x0d, 0x00, 0x06, // or ax, 0x0600 (set CR4.OSFXSR | CR4.OSXMMEXCPT)
            0x0f, 0x22, 0xe0, // mov cr4, eax
            0x0f, 0x28, 0x06, 0x00, 0x06, // movaps xmm0, [0x0600]
            0x0f, 0x28, 0x0e, 0x10, 0x06, // movaps xmm1, [0x0610]
            0x0f, 0x28, 0x16, 0x20, 0x06, // movaps xmm2, [0x0620]
            0x0f, 0x28, 0x1e, 0x30, 0x06, // movaps xmm3, [0x0630]
            0x0f, 0x28, 0x26, 0x40, 0x06, // movaps xmm4, [0x0640]
            0x0f, 0x28, 0x2e, 0x50, 0x06, // movaps xmm5, [0x0650]
            0x0f, 0x28, 0x36, 0x60, 0x06, // movaps xmm6, [0x0660]
            0x0f, 0x28, 0x3e, 0x70, 0x06, // movaps xmm7, [0x0670]
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0x0f, 0x29, 0x06, 0x00, 0x07, // movaps [0x0700], xmm0
            0x0f, 0x29, 0x0e, 0x10, 0x07, // movaps [0x0710], xmm1
            0x0f, 0x29, 0x16, 0x20, 0x07, // movaps [0x0720], xmm2
            0x0f, 0x29, 0x1e, 0x30, 0x07, // movaps [0x0730], xmm3
            0x0f, 0x29, 0x26, 0x40, 0x07, // movaps [0x0740], xmm4
            0x0f, 0x29, 0x2e, 0x50, 0x07, // movaps [0x0750], xmm5
            0x0f, 0x29, 0x36, 0x60, 0x07, // movaps [0x0760], xmm6
            0x0f, 0x29, 0x3e, 0x70, 0x07, // movaps [0x0770], xmm7
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("load xmm0..xmm7 and save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and re-save".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");

        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");

        let secs1 = split_state_sections(&state1);
        let secs2 = split_state_sections(&state2);
        // Section 10: config(0), clock(1), pit2(2), irqchip(3..=5), mp(6), regs(7), sregs(8), xcrs(9), xsave(10).
        let xsave1 = secs1[10].1;
        let xsave2 = secs2[10].1;
        assert_eq!(xsave1.len(), xsave2.len());
        assert!(xsave1.len() >= 512);
        assert_eq!(&xsave1[..512], &xsave2[..512]);
        assert_eq!(&xsave2[160..288], &pattern);

        note("resume and store xmm0..xmm7 back to ram".into());
        assert_eq!(
            machine2.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );
        let mut readback = [0u8; 128];
        ram2.read(0x0700, &mut readback)
            .expect("readback xmm pattern");
        assert_eq!(readback, pattern);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_a_pending_timer_interrupt_source() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0802, &[0u8]).expect("zero tick counter");

        // Handler at 0x1200 for vector 0x20 (IRQ 0 from PIT channel 0).
        let isr: &[u8] = &[
            0xb0, 0x20, // mov al, 0x20 (EOI)
            0xe6, 0x20, // out 0x20, al (master PIC command)
            0xfe, 0x06, 0x02, 0x08, // inc byte ptr [0x0802]
            0xa0, 0x02, 0x08, // mov al, byte ptr [0x0802]
            0xe6, 0x80, // out 0x80, al
            0xcf, // iret
        ];
        ram.write(0x1200, isr).expect("ram.write isr");

        // Program master & slave 8259 PICs, install IVT[0x20], program PIT
        // channel 0 in mode 2 (~5ms period, reload 5966 = 0x174e), then halt in a loop.
        let code: &[u8] = &[
            0xbc, 0xf0, 0x0f, // mov sp, 0x0ff0
            0xb0, 0x11, // mov al, 0x11 (ICW1: init + ICW4)
            0xe6, 0x20, // out 0x20, al
            0xe6, 0xa0, // out 0xa0, al
            0xb0, 0x20, // mov al, 0x20 (ICW2: master base 0x20)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x28, // mov al, 0x28 (ICW2: slave base 0x28)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x04, // mov al, 0x04 (ICW3: slave on IRQ2)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0x02, // mov al, 0x02 (ICW3: slave cascade id 2)
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0x01, // mov al, 0x01 (ICW4: 8086 mode)
            0xe6, 0x21, // out 0x21, al
            0xe6, 0xa1, // out 0xa1, al
            0xb0, 0xfe, // mov al, 0xfe (OCW1: unmask IRQ0 only)
            0xe6, 0x21, // out 0x21, al
            0xb0, 0xff, // mov al, 0xff (OCW1: mask slave)
            0xe6, 0xa1, // out 0xa1, al
            0xc7, 0x06, 0x80, 0x00, 0x00,
            0x12, // mov word ptr [0x0080], 0x1200 (IVT[0x20].ip)
            0xc7, 0x06, 0x82, 0x00, 0x00,
            0x00, // mov word ptr [0x0082], 0x0000 (IVT[0x20].cs)
            0xb0, 0x34, // mov al, 0x34 (PIT ch0, lo/hi, mode 2, binary)
            0xe6, 0x43, // out 0x43, al
            0xb0, 0x4e, // mov al, 0x4e (reload low byte)
            0xe6, 0x40, // out 0x40, al
            0xb0, 0x17, // mov al, 0x17 (reload high byte)
            0xe6, 0x40, // out 0x40, al
            0xfb, // sti
            0xf4, // hlt
            0xeb, 0xfd, // jmp $-1
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("wait for initial timer ticks".into());
        for expected in 1u8..=2 {
            assert_eq!(
                machine.vcpus[0].run().expect("run before save"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
        }

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and wait for three more timer ticks".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        for expected in 3u8..=5 {
            assert_eq!(
                machine2.vcpus[0].run().expect("run after restore"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [expected, 0, 0, 0],
                }
            );
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

fn saved_msrs(blob: &[u8], vcpu: usize) -> Vec<(u32, u64)> {
    let msrs = split_state_sections(blob)[6 + vcpu * 9 + 8].1;
    let count = u32::from_le_bytes(msrs[0..4].try_into().unwrap()) as usize;
    (0..count)
        .map(|i| {
            let entry = &msrs[4 + i * 12..16 + i * 12];
            (
                u32::from_le_bytes(entry[0..4].try_into().unwrap()),
                u64::from_le_bytes(entry[4..12].try_into().unwrap()),
            )
        })
        .collect()
}

fn saved_msr(blob: &[u8], vcpu: usize, index: u32) -> Option<u64> {
    saved_msrs(blob, vcpu)
        .into_iter()
        .find_map(|(i, v)| (i == index).then_some(v))
}

#[test]
fn machine_x86_64_save_restore_keeps_an_armed_tsc_deadline_timer() {
    const IA32_TSC_DEADLINE: u32 = 0x6e0;
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // Switch the LAPIC to x2APIC, enable it, put its timer in TSC-deadline
        // mode and arm it 2^40 ticks ahead, far beyond the life of this test.
        let code: &[u8] = &[
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x04, 0x00, 0x00, // or eax, 0x400 (x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (spurious vector)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff (software enable)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x32, 0x08, 0x00, 0x00, // mov ecx, 0x832 (LVT timer)
            0x66, 0xb8, 0xef, 0x00, 0x04,
            0x00, // mov eax, 0x400ef (TSC-deadline, vector 0xef)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x0f, 0x31, // rdtsc
            0x66, 0x81, 0xc2, 0x00, 0x01, 0x00, 0x00, // add edx, 0x100
            0x66, 0xb9, 0xe0, 0x06, 0x00, 0x00, // mov ecx, 0x6e0 (IA32_TSC_DEADLINE)
            0x0f, 0x30, // wrmsr
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run until the timer is armed".into());
        assert!(matches!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                write: true,
                ..
            }
        ));

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);
        let deadline = saved_msr(&state, 0, IA32_TSC_DEADLINE).expect("IA32_TSC_DEADLINE is saved");
        assert_ne!(deadline, 0, "the guest could not arm a TSC-deadline timer");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and save again".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save restored");
        assert_eq!(saved_msr(&state2, 0, IA32_TSC_DEADLINE), Some(deadline));

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_a_machine_that_has_run() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("save clean state".into());
        let (host1, region1, ram1, machine1) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut state = Vec::new();
        X86_64::save(&machine1, &mut state).expect("save");
        drop(machine1);
        drop(ram1);
        host1.release_region(region1.id).expect("release_region");

        note("run destination machine once".into());
        let (host2, region2, ram2, machine2) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram2.write(0x1000, code).expect("ram2.write");
        X86_64::set_boot_state(
            &machine2,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");
        let _ = machine2.vcpus[0].run().expect("run");
        assert_eq!(machine2.vcpus[0].settle(), Ok(None));
        assert!(machine2.vcpus[0].has_run());

        assert_eq!(
            X86_64::restore(&machine2, &state),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_a_different_vcpu_count() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build 1-vcpu and 2-vcpu machines".into());
        let m1 = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build 1");
        let m2 = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
            .expect("build 2");

        let mut s1 = Vec::new();
        X86_64::save(&m1, &mut s1).expect("save 1");
        let mut s2 = Vec::new();
        X86_64::save(&m2, &mut s2).expect("save 2");

        assert_eq!(
            X86_64::restore(&m2, &s1),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            X86_64::restore(&m1, &s2),
            Err(PlatformError::InvalidArgument)
        );
    });
}

#[test]
fn machine_x86_64_save_refuses_a_running_vcpu() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            note("spawn runner".into());
            let runner = s.spawn(|| machine.vcpus[0].run());

            let mut entered = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut entered).expect("ram.read");
                if entered[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(entered[0], 1);
            assert!(machine.vcpus[0].is_running());

            note("check flush, settle, and save refused while running".into());
            assert_eq!(
                X86_64::flush_to_guest_ram(&machine),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].settle(),
                Err(PlatformError::InvalidArgument)
            );
            let mut state = Vec::new();
            assert_eq!(
                X86_64::save(&machine, &mut state),
                Err(PlatformError::InvalidArgument)
            );
            assert!(state.is_empty());

            kicker.kick();
            assert_eq!(
                runner.join().expect("runner panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_malformed_state() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("capture valid state".into());
        let src = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build src");
        let mut state = Vec::new();
        X86_64::save(&src, &mut state).expect("save src");
        drop(src);

        let dest = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build dest");

        note("check empty and partial magic".into());
        for trunc in 0..8 {
            assert_eq!(
                X86_64::restore(&dest, &state[..trunc]),
                Err(PlatformError::InvalidArgument),
                "truncation at {trunc} should fail"
            );
        }

        note("check wrong magic".into());
        let mut wrong_magic = state.clone();
        wrong_magic[..8].copy_from_slice(b"RVVX0001");
        assert_eq!(
            X86_64::restore(&dest, &wrong_magic),
            Err(PlatformError::InvalidArgument)
        );
        wrong_magic[..8].copy_from_slice(b"BADMAGIC");
        assert_eq!(
            X86_64::restore(&dest, &wrong_magic),
            Err(PlatformError::InvalidArgument)
        );

        note("check truncation at every section boundary and one byte in".into());
        let sections = split_state_sections(&state);
        assert_eq!(sections.len(), 1 + 5 + 9 + 1);
        for &(boundary, payload) in &sections {
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary]),
                Err(PlatformError::InvalidArgument),
                "truncation at section boundary {boundary} should fail"
            );
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary + 1]),
                Err(PlatformError::InvalidArgument),
                "truncation mid-length at {boundary} should fail"
            );
            assert_eq!(
                X86_64::restore(&dest, &state[..boundary + 4]),
                Err(PlatformError::InvalidArgument),
                "truncation at empty payload {boundary} should fail"
            );
            if !payload.is_empty() {
                assert_eq!(
                    X86_64::restore(&dest, &state[..boundary + 5]),
                    Err(PlatformError::InvalidArgument),
                    "truncation 1 byte into section at {boundary} should fail"
                );
            }

            let mut oversized = state.clone();
            let bad_len = (payload.len() as u32).saturating_add(1);
            oversized[boundary..boundary + 4].copy_from_slice(&bad_len.to_le_bytes());
            assert_eq!(
                X86_64::restore(&dest, &oversized),
                Err(PlatformError::InvalidArgument),
                "oversized length at section {boundary} should fail"
            );
        }

        note("check trailing bytes".into());
        let mut trailing = state.clone();
        trailing.push(0);
        assert_eq!(
            X86_64::restore(&dest, &trailing),
            Err(PlatformError::InvalidArgument)
        );

        note("valid restore still succeeds on untouched destination".into());
        X86_64::restore(&dest, &state).expect("valid restore after refused attempts");
    });
}

#[test]
fn machine_x86_64_config_encoding_round_trips() {
    for count in [1usize, 2, 4, 255] {
        let vcpus = vec![X86_64VcpuConfig; count];
        let mut buf = Vec::new();
        X86_64::encode_config(&X86_64VmConfig, &vcpus, &mut buf);
        let decoded = X86_64::decode_config(&buf).expect("decode_config");
        assert_eq!(decoded, (X86_64VmConfig, vcpus));
    }

    let mut prefixed = vec![0xde, 0xad];
    X86_64::encode_config(
        &X86_64VmConfig,
        &[X86_64VcpuConfig, X86_64VcpuConfig],
        &mut prefixed,
    );
    assert_eq!(&prefixed[..2], &[0xde, 0xad]);
    assert_eq!(
        X86_64::decode_config(&prefixed[2..]),
        Ok((X86_64VmConfig, vec![X86_64VcpuConfig; 2]))
    );

    let mut valid = Vec::new();
    X86_64::encode_config(&X86_64VmConfig, &[X86_64VcpuConfig], &mut valid);
    for trunc in 0..valid.len() {
        assert_eq!(
            X86_64::decode_config(&valid[..trunc]),
            Err(PlatformError::InvalidArgument)
        );
    }

    let mut wrong_version = valid.clone();
    wrong_version[..8].copy_from_slice(b"RVXC0002");
    assert_eq!(
        X86_64::decode_config(&wrong_version),
        Err(PlatformError::InvalidArgument)
    );

    let mut trailing = valid.clone();
    trailing.push(0);
    assert_eq!(
        X86_64::decode_config(&trailing),
        Err(PlatformError::InvalidArgument)
    );

    let mut zero_vcpus = valid.clone();
    zero_vcpus[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert_eq!(
        X86_64::decode_config(&zero_vcpus),
        Err(PlatformError::InvalidArgument)
    );

    let mut too_many = valid;
    too_many[8..12].copy_from_slice(&256u32.to_le_bytes());
    assert_eq!(
        X86_64::decode_config(&too_many),
        Err(PlatformError::InvalidArgument)
    );
}

fn saved_clock(blob: &[u8]) -> u64 {
    let clock_sec = split_state_sections(blob)[1].1;
    u64::from_le_bytes(clock_sec[0..8].try_into().unwrap())
}

#[test]
fn machine_x86_64_restore_does_not_advance_the_clock_by_time_spent_saved() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x42, // mov al, 0x42
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run, settle, save".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);
        let clock1 = saved_clock(&state1);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("sleep 500 ms".into());
        std::thread::sleep(Duration::from_millis(500));

        note("restore and save at once".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");
        let clock2 = saved_clock(&state2);
        let delta_ns = clock2.saturating_sub(clock1);
        eprintln!("clock1={clock1} ns clock2={clock2} ns delta={delta_ns} ns");

        assert!(
            clock2 >= clock1,
            "restored clock moved backwards: {clock2} < {clock1}"
        );
        assert!(
            delta_ns < 250_000_000,
            "restored clock jumped by {delta_ns} ns across 500 ms sleep"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

fn push_wrmsr(code: &mut Vec<u8>, msr: u32, val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    code.extend_from_slice(&[0x66, 0xb9]); // mov ecx, imm32
    code.extend_from_slice(&msr.to_le_bytes());
    code.extend_from_slice(&[0x66, 0xb8]); // mov eax, imm32
    code.extend_from_slice(&lo.to_le_bytes());
    code.extend_from_slice(&[0x66, 0xba]); // mov edx, imm32
    code.extend_from_slice(&hi.to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x30]); // wrmsr
}

#[test]
fn machine_x86_64_save_restore_keeps_every_saved_msr() {
    const IA32_TSC: u32 = 0x0000_0010;
    const IA32_SPEC_CTRL: u32 = 0x0000_0048;
    const IA32_SYSENTER_CS: u32 = 0x0000_0174;
    const IA32_SYSENTER_ESP: u32 = 0x0000_0175;
    const IA32_SYSENTER_EIP: u32 = 0x0000_0176;
    const IA32_MTRR_PHYSBASE0: u32 = 0x0000_0200;
    const IA32_MTRR_PHYSMASK0: u32 = 0x0000_0201;
    const IA32_PAT: u32 = 0x0000_0277;
    const IA32_MTRR_DEF_TYPE: u32 = 0x0000_02ff;
    const MSR_STAR: u32 = 0xc000_0081;
    const MSR_LSTAR: u32 = 0xc000_0082;
    const MSR_SFMASK: u32 = 0xc000_0084;
    const MSR_KERNEL_GS_BASE: u32 = 0xc000_0102;
    const MSR_TSC_AUX: u32 = 0xc000_0103;
    const MSR_KVM_ASYNC_PF_EN: u32 = 0x4b56_4d02;
    const MSR_KVM_ASYNC_PF_INT: u32 = 0x4b56_4d06;

    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0800, &[0u8; 2]).expect("zero cpuid markers");

        let written: &[(u32, u64)] = &[
            (MSR_KVM_ASYNC_PF_INT, 0x0000_0000_0000_00f2),
            (IA32_PAT, 0x0007_0106_0007_0406),
            (MSR_STAR, 0x001b_0008_0000_0000),
            (MSR_LSTAR, 0xffff_ffff_8100_1234),
            (MSR_SFMASK, 0x0000_0000_0004_7700),
            (MSR_KERNEL_GS_BASE, 0xffff_ffff_8200_5678),
            (IA32_SYSENTER_CS, 0x0000_0000_0000_0010),
            (IA32_SYSENTER_ESP, 0x0000_0000_0000_8000),
            (IA32_SYSENTER_EIP, 0x0000_0000_0000_9000),
            (IA32_MTRR_DEF_TYPE, 0x0000_0000_0000_0c06),
            (IA32_MTRR_PHYSBASE0, 0x0000_0000_0010_0006),
            (IA32_MTRR_PHYSMASK0, 0x0000_000f_fff0_0800),
        ];

        let mut code = Vec::new();
        for &(msr, val) in written {
            push_wrmsr(&mut code, msr, val);
        }

        // Write TSC_AUX if CPUID.8000_0001:EDX[27] (RDTSCP) is set.
        code.extend_from_slice(&[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x80, // mov eax, 0x8000_0001
            0x0f, 0xa2, // cpuid
            0x66, 0xf7, 0xc2, 0x00, 0x00, 0x00, 0x08, // test edx, 1 << 27
        ]);
        let jz_tsc_aux = code.len();
        code.extend_from_slice(&[0x74, 0x00]); // jz skip_tsc_aux
        push_wrmsr(&mut code, MSR_TSC_AUX, 0x2a);
        code.extend_from_slice(&[0xc6, 0x06, 0x01, 0x08, 0x01]); // mov byte ptr [0x0801], 1
        code[jz_tsc_aux + 1] = u8::try_from(code.len() - (jz_tsc_aux + 2)).unwrap();

        // Write IA32_SPEC_CTRL = 1 if CPUID.7.0:EDX[26] (IBRS/IBPB) is set.
        code.extend_from_slice(&[
            0x66, 0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x0f, 0xa2, // cpuid
            0x66, 0xf7, 0xc2, 0x00, 0x00, 0x00, 0x04, // test edx, 1 << 26
        ]);
        let jz_spec = code.len();
        code.extend_from_slice(&[0x74, 0x00]); // jz skip_spec_ctrl
        push_wrmsr(&mut code, IA32_SPEC_CTRL, 1);
        code.extend_from_slice(&[0xc6, 0x06, 0x00, 0x08, 0x01]); // mov byte ptr [0x0800], 1
        code[jz_spec + 1] = u8::try_from(code.len() - (jz_spec + 2)).unwrap();

        code.extend_from_slice(&[
            0xb0, 0x55, // mov al, 0x55
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);
        ram.write(0x1000, &code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run guest wrmsr sequence".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x55, 0, 0, 0],
            }
        );
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut markers = [0u8; 2];
        ram.read(0x0800, &mut markers).expect("read markers");
        let wrote_spec_ctrl = markers[0] != 0;
        let wrote_tsc_aux = markers[1] != 0;

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state1 = Vec::new();
        X86_64::save(&machine, &mut state1).expect("save 1");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and save again".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state1).expect("restore");
        let mut state2 = Vec::new();
        X86_64::save(&machine2, &mut state2).expect("save 2");

        let msrs1 = saved_msrs(&state1, 0);
        let msrs2 = saved_msrs(&state2, 0);
        assert_eq!(msrs1.len(), msrs2.len());
        eprintln!(
            "saved_msrs count={} wrote_spec_ctrl={wrote_spec_ctrl} wrote_tsc_aux={wrote_tsc_aux}",
            msrs1.len()
        );
        for (&(idx1, val1), &(idx2, val2)) in msrs1.iter().zip(&msrs2) {
            assert_eq!(idx1, idx2);
            eprintln!("  msr 0x{idx1:08x}: state1=0x{val1:016x} state2=0x{val2:016x}");
            if idx1 != IA32_TSC {
                assert_eq!(
                    val2, val1,
                    "MSR 0x{idx1:08x} changed across restore: 0x{val1:016x} -> 0x{val2:016x}"
                );
            }
        }

        for &(msr, expected) in written {
            assert_eq!(
                saved_msr(&state1, 0, msr),
                Some(expected),
                "MSR 0x{msr:08x} mismatch in state1"
            );
            assert_eq!(
                saved_msr(&state2, 0, msr),
                Some(expected),
                "MSR 0x{msr:08x} mismatch in state2"
            );
        }
        if wrote_tsc_aux {
            assert_eq!(saved_msr(&state1, 0, MSR_TSC_AUX), Some(0x2a));
            assert_eq!(saved_msr(&state2, 0, MSR_TSC_AUX), Some(0x2a));
        }
        if wrote_spec_ctrl {
            assert_eq!(saved_msr(&state1, 0, IA32_SPEC_CTRL), Some(1));
            assert_eq!(saved_msr(&state2, 0, IA32_SPEC_CTRL), Some(1));
        }

        let pos_int = msrs1
            .iter()
            .position(|&(i, _)| i == MSR_KVM_ASYNC_PF_INT)
            .expect("MSR_KVM_ASYNC_PF_INT present");
        let pos_en = msrs1
            .iter()
            .position(|&(i, _)| i == MSR_KVM_ASYNC_PF_EN)
            .expect("MSR_KVM_ASYNC_PF_EN present");
        assert!(
            pos_int < pos_en,
            "MSR_KVM_ASYNC_PF_INT ({pos_int}) must precede MSR_KVM_ASYNC_PF_EN ({pos_en})"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_refuses_an_altered_msr_list() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("capture valid state".into());
        let src = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build src");
        let mut state = Vec::new();
        X86_64::save(&src, &mut state).expect("save src");
        drop(src);

        let dest = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build dest");
        let sections = split_state_sections(&state);
        let (msr_section, msr_payload) = sections[14];
        let count = u32::from_le_bytes(msr_payload[0..4].try_into().unwrap()) as usize;
        assert!(count >= 2, "expected at least 2 saved MSRs, got {count}");
        let entry0 = msr_section + 8;
        let entry1 = entry0 + 12;

        note("replace index with unsaved MSR 0x10a".into());
        let mut foreign = state.clone();
        foreign[entry0..entry0 + 4].copy_from_slice(&0x10au32.to_le_bytes());
        assert_eq!(
            X86_64::restore(&dest, &foreign),
            Err(PlatformError::InvalidArgument)
        );

        note("swap two entries".into());
        let mut swapped = state.clone();
        let e0: [u8; 12] = swapped[entry0..entry0 + 12].try_into().unwrap();
        let e1: [u8; 12] = swapped[entry1..entry1 + 12].try_into().unwrap();
        swapped[entry0..entry0 + 12].copy_from_slice(&e1);
        swapped[entry1..entry1 + 12].copy_from_slice(&e0);
        assert_eq!(
            X86_64::restore(&dest, &swapped),
            Err(PlatformError::InvalidArgument)
        );

        note("duplicate entry over neighbour".into());
        let mut dup = state.clone();
        dup[entry1..entry1 + 12].copy_from_slice(&e0);
        assert_eq!(
            X86_64::restore(&dest, &dup),
            Err(PlatformError::InvalidArgument)
        );

        note("valid blob still restores destination".into());
        X86_64::restore(&dest, &state).expect("restore valid blob after refusals");
    });
}

#[test]
fn machine_x86_64_save_restore_two_running_vcpus() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(15), move |note| {
        note("build 2-vcpu machine".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(3 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
            .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
        ram.write(0x0500, &[0u8; 12]).expect("zero counters");

        // BSP at 0x1000: enable x2APIC, send INIT then retry SIPI (vector 0x02 -> 0x2000)
        // to APIC ID 1 via ICR (MSR 0x830) until the AP sets [0x0508] = 1, then
        // increment [0x0500] and write to port 0x80.
        let bsp_code: &[u8] = &[
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00 (APIC + x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (SVR)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830 (ICR)
            0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT assert)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            // send_sipi:
            0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI vector 0x02 -> 0x2000)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            0xbb, 0x00, 0x04, // mov bx, 0x0400
            0x4b, // dec bx
            0x75, 0xfd, // jnz $-1
            0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
            0x74, 0xe5, // jz send_sipi
            0xba, 0x80, 0x00, // mov dx, 0x0080
            0x66, 0xff, 0x06, 0x00, 0x05, // inc dword ptr [0x0500]
            0x66, 0xa1, 0x00, 0x05, // mov eax, dword ptr [0x0500]
            0x66, 0xef, // out dx, eax
            0xeb, 0xf3, // jmp $-13
        ];
        // AP at 0x2000 (CS=0x0200, IP=0): zero DS, mark [0x0508] = 1, then increment
        // [0x0504] and write to port 0x84.
        let ap_code: &[u8] = &[
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
            0xba, 0x84, 0x00, // mov dx, 0x0084
            0x66, 0xff, 0x06, 0x04, 0x05, // inc dword ptr [0x0504]
            0x66, 0xa1, 0x04, 0x05, // mov eax, dword ptr [0x0504]
            0x66, 0xef, // out dx, eax
            0xeb, 0xf3, // jmp $-13
        ];
        ram.write(0x1000, bsp_code).expect("ram.write bsp");
        ram.write(0x2000, ap_code).expect("ram.write ap");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run both vcpus on separate threads".into());
        let stop = AtomicBool::new(false);
        let seen0 = AtomicU32::new(0);
        let seen1 = AtomicU32::new(0);
        let k0 = machine.vcpus[0].kicker();
        let k1 = machine.vcpus[1].kicker();

        let (mut last0, mut last1) = std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut last = 0u32;
                while !stop.load(Ordering::Acquire) {
                    match machine.vcpus[0].run().expect("run vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 4,
                            write: true,
                            data,
                        } => {
                            let v = u32::from_le_bytes(data);
                            assert_eq!(v, last + 1);
                            last = v;
                            seen0.store(v, Ordering::Release);
                        }
                        VmExit::Interrupted => {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu 0 exit: {other:?}"),
                    }
                }
                last
            });
            let t1 = s.spawn(|| {
                let mut last = 0u32;
                while !stop.load(Ordering::Acquire) {
                    match machine.vcpus[1].run().expect("run vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 4,
                            write: true,
                            data,
                        } => {
                            let v = u32::from_le_bytes(data);
                            assert_eq!(v, last + 1);
                            last = v;
                            seen1.store(v, Ordering::Release);
                        }
                        VmExit::Interrupted => {
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu 1 exit: {other:?}"),
                    }
                }
                last
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if seen0.load(Ordering::Acquire) >= 5 && seen1.load(Ordering::Acquire) >= 5 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            stop.store(true, Ordering::Release);
            k0.kick();
            k1.kick();
            let res = (
                t0.join().expect("t0 panicked"),
                t1.join().expect("t1 panicked"),
            );
            assert!(seen0.load(Ordering::Acquire) >= 5, "vcpu 0 did not advance");
            assert!(seen1.load(Ordering::Acquire) >= 5, "vcpu 1 did not advance");
            res
        });

        note("settle and save".into());
        for (vcpu, port, last) in [
            (&machine.vcpus[0], 0x80u16, &mut last0),
            (&machine.vcpus[1], 0x84u16, &mut last1),
        ] {
            loop {
                match vcpu.settle().expect("settle") {
                    None => break,
                    Some(VmExit::Pio {
                        port: p,
                        size: 4,
                        write: true,
                        data,
                    }) if p == port => {
                        let v = u32::from_le_bytes(data);
                        assert_eq!(v, *last + 1);
                        *last = v;
                    }
                    Some(other) => panic!("unexpected settle exit on port 0x{port:x}: {other:?}"),
                }
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into new 2-vcpu machine and continue".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        assert_eq!(machine2.vcpus.len(), 2);
        X86_64::restore(&machine2, &state).expect("restore");

        std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut expected = last0;
                for _ in 0..5 {
                    expected += 1;
                    loop {
                        match machine2.vcpus[0].run().expect("run restored vcpu 0") {
                            VmExit::Interrupted => continue,
                            exit => {
                                assert_eq!(
                                    exit,
                                    VmExit::Pio {
                                        port: 0x80,
                                        size: 4,
                                        write: true,
                                        data: expected.to_le_bytes(),
                                    }
                                );
                                break;
                            }
                        }
                    }
                }
            });
            let t1 = s.spawn(|| {
                let mut expected = last1;
                for _ in 0..5 {
                    expected += 1;
                    loop {
                        match machine2.vcpus[1].run().expect("run restored vcpu 1") {
                            VmExit::Interrupted => continue,
                            exit => {
                                assert_eq!(
                                    exit,
                                    VmExit::Pio {
                                        port: 0x84,
                                        size: 4,
                                        write: true,
                                        data: expected.to_le_bytes(),
                                    }
                                );
                                break;
                            }
                        }
                    }
                }
            });
            t0.join().expect("restored t0 panicked");
            t1.join().expect("restored t1 panicked");
        });

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_returns_the_exit_that_finishing_an_instruction_produces() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        // A 2-byte MMIO write straddling a 4 KiB page boundary (0x8fff..0x9001)
        // is split by KVM into two 1-byte fragments within one instruction:
        // `run` returns the first, `settle` completes the instruction by returning
        // the second before reaching the instruction boundary.
        let code: &[u8] = &[
            0xc7, 0x06, 0xff, 0x8f, 0x12, 0x34, // mov word ptr [0x8fff], 0x3412
            0xb0, 0xcc, // mov al, 0xcc
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run first fragment of split mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Mmio {
                addr: 0x8fff,
                len: 1,
                write: true,
                data: [0x12, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("settle produces second fragment of split mmio write".into());
        assert_eq!(
            machine.vcpus[0].settle(),
            Ok(Some(VmExit::Mmio {
                addr: 0x9000,
                len: 1,
                write: true,
                data: [0x34, 0, 0, 0, 0, 0, 0, 0],
            }))
        );

        note("second settle reaches boundary".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));

        note("next run continues after split mmio write".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0xcc, 0, 0, 0],
            }
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_settle_after_a_kicked_halt_is_at_a_boundary() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        ram.write(0x0800, &[0u8]).expect("zero marker");
        let code: &[u8] = &[
            0xfa, // cli
            0xc6, 0x06, 0x00, 0x08, 0x01, // mov byte ptr [0x0800], 0x01
            0xf4, // hlt
            0xb0, 0x99, // mov al, 0x99
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run until halted then kick".into());
        let kicker = machine.vcpus[0].kicker();
        let exit = std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            let mut marker = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut marker).expect("ram.read marker");
                if marker[0] == 1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(marker[0], 1, "guest did not reach hlt");
            std::thread::sleep(Duration::from_millis(5));
            kicker.kick();
            runner.join().expect("runner panicked").expect("run")
        });
        assert_eq!(exit, VmExit::Interrupted);

        note("settle without blocking and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and confirm guest stays halted until kicked".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        let kicker2 = machine2.vcpus[0].kicker();
        let kick_delay = Duration::from_millis(20);
        let (exit2, elapsed) = std::thread::scope(|s| {
            let runner = s.spawn(|| machine2.vcpus[0].run());
            let start_deadline = Instant::now() + Duration::from_secs(5);
            while !machine2.vcpus[0].is_running()
                && !runner.is_finished()
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            assert!(
                machine2.vcpus[0].is_running(),
                "restored halted vcpu exited before kick"
            );
            let start = Instant::now();
            std::thread::sleep(kick_delay);
            assert!(
                machine2.vcpus[0].is_running(),
                "restored halted vcpu exited before kick"
            );
            kicker2.kick();
            let exit = runner.join().expect("runner2 panicked").expect("run 2");
            (exit, start.elapsed())
        });
        assert_eq!(exit2, VmExit::Interrupted);
        assert!(
            elapsed >= kick_delay / 2,
            "expected restored vcpu to stay halted until kick, returned after {elapsed:?}"
        );

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_save_restore_keeps_avx_registers() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 2 * PAGE);
        let mut pattern = [0u8; 256];
        for (i, byte) in pattern.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_mul(53).wrapping_add(0x29);
        }
        ram.write(0x0600, &pattern).expect("ram.write ymm pattern");
        ram.write(0x0700, &[0u8; 256]).expect("zero ymm output");

        // 3-entry GDT at 0x0900 (null, 32-bit flat code 0x08, 32-bit flat data 0x10)
        // and GDTR at 0x0920 so VEX-encoded AVX instructions execute in 32-bit protected mode.
        let gdt: [u8; 24] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x0900, &gdt).expect("ram.write gdt");
        let gdtr: [u8; 6] = [23, 0, 0x00, 0x09, 0x00, 0x00];
        ram.write(0x0920, &gdtr).expect("ram.write gdtr");

        // Real-mode preamble at 0x1000: check CPUID.1:ECX for XSAVE (26) + AVX (28),
        // enable CR4.OSXSAVE, set XCR0 = 7, enter 32-bit protected mode at 0x1100.
        let rm_code: &[u8] = &[
            0x66, 0xb8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
            0x0f, 0xa2, // cpuid
            0x66, 0x81, 0xe1, 0x00, 0x00, 0x00, 0x14, // and ecx, 0x1400_0000 (XSAVE | AVX)
            0x66, 0x81, 0xf9, 0x00, 0x00, 0x00, 0x14, // cmp ecx, 0x1400_0000
            0x74, 0x05, // je avx_present
            0xb0, 0x00, // mov al, 0x00
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
            // avx_present:
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x66, 0x25, 0xfb, 0xff, 0xff, 0xff, // and eax, ~0x4 (clear CR0.EM)
            0x66, 0x0d, 0x02, 0x00, 0x00, 0x00, // or eax, 0x2 (set CR0.MP)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0x0f, 0x20, 0xe0, // mov eax, cr4
            0x66, 0x0d, 0x00, 0x06, 0x04,
            0x00, // or eax, 0x0004_0600 (OSFXSR | OSXMMEXCPT | OSXSAVE)
            0x0f, 0x22, 0xe0, // mov cr4, eax
            0x66, 0x31, 0xc9, // xor ecx, ecx
            0x66, 0xb8, 0x07, 0x00, 0x00, 0x00, // mov eax, 7 (x87 | SSE | AVX)
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x01, 0xd1, // xsetbv
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x09, // lgdt [0x0920]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x66, 0x0d, 0x01, 0x00, 0x00, 0x00, // or eax, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x00, 0x11, 0x08, 0x00, // jmp far 0x0008:0x1100
        ];
        ram.write(0x1000, rm_code).expect("ram.write rm_code");

        // 32-bit protected mode at 0x1100: load ymm0..ymm7, exit, then store ymm0..ymm7.
        let mut pm_code = vec![
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x10
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
        ];
        for reg in 0u8..8 {
            let addr = 0x0600u32 + u32::from(reg) * 32;
            // vmovdqu ymm{reg}, [addr]
            pm_code.extend_from_slice(&[0xc5, 0xfe, 0x6f, 0x05 | (reg << 3)]);
            pm_code.extend_from_slice(&addr.to_le_bytes());
        }
        pm_code.extend_from_slice(&[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
        ]);
        for reg in 0u8..8 {
            let addr = 0x0700u32 + u32::from(reg) * 32;
            // vmovdqu [addr], ymm{reg}
            pm_code.extend_from_slice(&[0xc5, 0xfe, 0x7f, 0x05 | (reg << 3)]);
            pm_code.extend_from_slice(&addr.to_le_bytes());
        }
        pm_code.extend_from_slice(&[
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);
        ram.write(0x1100, &pm_code).expect("ram.write pm_code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("load ymm0..ymm7".into());
        match machine.vcpus[0].run().expect("run 1") {
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x00, 0, 0, 0],
            } => {
                eprintln!("skipping AVX test: guest CPUID lacks XSAVE or AVX");
                drop(machine);
                drop(ram);
                host.release_region(region.id).expect("release_region");
                return;
            }
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            } => {}
            other => panic!("unexpected exit loading ymm0..ymm7: {other:?}"),
        }

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and store ymm0..ymm7 back to ram".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");
        assert_eq!(
            machine2.vcpus[0].run().expect("run 2"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );

        let mut readback = [0u8; 256];
        ram2.read(0x0700, &mut readback)
            .expect("readback ymm pattern");
        assert_eq!(readback, pattern);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

fn assert_dirty_set(
    reported: &[DirtyPage],
    required: &BTreeSet<DirtyPage>,
    extra_allowed: &BTreeSet<DirtyPage>,
) {
    assert!(
        reported.windows(2).all(|w| w[0] < w[1]),
        "dirty pages must be strictly sorted and deduplicated: {reported:?}"
    );
    let reported_set: BTreeSet<DirtyPage> = reported.iter().copied().collect();
    let missing: Vec<DirtyPage> = required.difference(&reported_set).copied().collect();
    assert!(
        missing.is_empty(),
        "missing expected dirty pages (count {}): {:?}",
        missing.len(),
        &missing[..missing.len().min(16)]
    );
    let allowed: BTreeSet<DirtyPage> = required.union(extra_allowed).copied().collect();
    let unexpected: Vec<DirtyPage> = reported_set.difference(&allowed).copied().collect();
    assert!(
        unexpected.is_empty(),
        "unexpected dirty pages reported (count {}): {:?}",
        unexpected.len(),
        &unexpected[..unexpected.len().min(16)]
    );
}

#[test]
fn machine_x86_64_dirty_reports_pages_the_guest_wrote() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        assert_eq!(dirty_page_bytes(), PAGE as u64);
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 32 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x30, 0x11, // mov byte ptr [0x3000], 0x11
            0xc6, 0x06, 0x10, 0x50, 0x22, // mov byte ptr [0x5010], 0x22
            0xc6, 0x06, 0x00, 0xa0, 0x33, // mov byte ptr [0xa000], 0x33
            0xc6, 0x06, 0x00, 0xf0, 0x44, // mov byte ptr [0xf000], 0x44
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        let required: BTreeSet<DirtyPage> = [3, 5, 10, 15]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_reports_pages_written_through_guest_ram() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("write single byte, cross-page range, and exact page-boundary range".into());
        ram.write(PAGE as u64 + 7, &[0xaa]).expect("write 1 byte");
        ram.write(3 * PAGE as u64 - 2, &[0xbb, 0xcc, 0xdd, 0xee])
            .expect("write crossing boundary");
        let to_boundary = vec![0x11u8; PAGE - 100];
        ram.write(5 * PAGE as u64 + 100, &to_boundary)
            .expect("write ending at page boundary");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        assert_eq!(
            dirty,
            vec![
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 2 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 0, page: 5 },
            ]
        );

        note("read records nothing".into());
        let mut buf = vec![0u8; 8 * PAGE];
        ram.read(0, &mut buf).expect("read all");
        let mut after_read = Vec::new();
        machine
            .take_dirty(&mut after_read)
            .expect("take_dirty after read");
        assert!(after_read.is_empty());

        note("pre-existing entries in out are left untouched".into());
        let sentinel = DirtyPage { slot: 99, page: 42 };
        let mut with_prefix = vec![sentinel];
        ram.write(7 * PAGE as u64, &[0x55]).expect("write page 7");
        machine
            .take_dirty(&mut with_prefix)
            .expect("take_dirty with prefix");
        assert_eq!(with_prefix, vec![sentinel, DirtyPage { slot: 0, page: 7 }]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_is_the_union_of_guest_and_device_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 16 * PAGE);
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x20, 0x11, // mov byte ptr [0x2000], 0x11
            0xc6, 0x06, 0x00, 0x40, 0x22, // mov byte ptr [0x4000], 0x22
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("guest writes pages 2 and 4".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        note("device writes pages 4 (overlap) and 6".into());
        ram.write(0x4100, &[0x33]).expect("ram.write page 4");
        ram.write(0x6000, &[0x44]).expect("ram.write page 6");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [2, 4, 6]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert_eq!(
            dirty
                .iter()
                .filter(|&&d| d == DirtyPage { slot: 0, page: 4 })
                .count(),
            1
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_ignores_writes_before_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 16 * PAGE);
        ram.write(0x2000, &[0x11]).expect("device write before");
        ram.write(0x3000, &[0x22]).expect("device write before");
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x40, 0x33, // mov byte ptr [0x4000], 0x33
            0xc6, 0x06, 0x00, 0x50, 0x44, // mov byte ptr [0x5000], 0x44
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("guest writes before tracking".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        ram.write(0x6000, &[0x55])
            .expect("device write before start");

        note("start tracking and take".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        assert!(dirty.is_empty(), "expected no dirty pages, got {dirty:?}");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_ring_full_exit_is_resumable() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const TARGET_PAGES: u64 = 8192;
        let total_pages = (FIRST_TARGET_PAGE + TARGET_PAGES) as usize;

        note("build 33 MiB guest".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, total_pages * PAGE);

        // Flat 32-bit GDT at 0x2000 (page 2): null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null descriptor
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 24 - 1 = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        // 16-bit real-mode entry at 0x1000: enter 32-bit protected mode (paging off) and jump to 0x1040.
        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        // 32-bit protected-mode payload at 0x1040: load flat data segments, write one byte to
        // each of 8,192 pages starting at 1 MiB (0x0010_0000), then emit a byte on port 0x80.
        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0 (stack in page 3)
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000 (page 256)
            0xb9, 0x00, 0x20, 0x00, 0x00, // mov ecx, 8192 (0x2000)
            // loop:
            0xc6, 0x07, 0x5a, // mov byte ptr [edi], 0x5a
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop (-12)
            0xb0, 0xdd, // mov al, 0xdd
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1040, code32).expect("ram.write code32");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("run until port 0x80 exit, harvesting on DirtyRingFull".into());
        let mut ring_full_exits = 0usize;
        let mut all_dirty: BTreeSet<DirtyPage> = BTreeSet::new();
        loop {
            match machine.vcpus[0].run().expect("run") {
                VmExit::DirtyRingFull => {
                    ring_full_exits += 1;
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty on DirtyRingFull");
                    all_dirty.extend(batch);
                }
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0xdd, 0, 0, 0],
                } => break,
                other => panic!("unexpected exit: {other:?}"),
            }
        }
        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        all_dirty.extend(final_batch);

        eprintln!(
            "machine_x86_64_dirty_ring_full_exit_is_resumable: DirtyRingFull exits = {ring_full_exits}, total dirty pages = {}",
            all_dirty.len()
        );
        assert!(
            ring_full_exits >= 1,
            "expected at least one VmExit::DirtyRingFull"
        );

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let required: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE..FIRST_TARGET_PAGE + TARGET_PAGES)
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        // Code (page 1), GDT (page 2), stack (page 3).
        let allowed_extra: BTreeSet<DirtyPage> = [1, 2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&reported, &required, &allowed_extra);

        let mut first_byte = [0u8; 1];
        let mut last_byte = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * PAGE as u64, &mut first_byte)
            .expect("read first written page");
        ram.read(
            (FIRST_TARGET_PAGE + TARGET_PAGES - 1) * PAGE as u64,
            &mut last_byte,
        )
        .expect("read last written page");
        assert_eq!(first_byte, [0x5a]);
        assert_eq!(last_byte, [0x5a]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_take_dirty_while_a_vcpu_runs() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xfe, 0x06, 0x00, 0x20, // inc byte ptr [0x2000]
            0xeb, 0xfa, // jmp 0x1000 (-6)
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        let kicker = machine.vcpus[0].kicker();
        let mut observed: BTreeSet<DirtyPage> = BTreeSet::new();
        std::thread::scope(|s| {
            note("spawn spinning writer vcpu".into());
            let runner = s.spawn(|| {
                let mut vcpu_dirty = Vec::new();
                loop {
                    match machine.vcpus[0].run().expect("run") {
                        VmExit::DirtyRingFull => {
                            machine
                                .take_dirty(&mut vcpu_dirty)
                                .expect("take_dirty in vcpu thread");
                        }
                        VmExit::Interrupted => break,
                        other => panic!("unexpected exit: {other:?}"),
                    }
                }
                vcpu_dirty
            });
            let _kick_guard = KickOnDrop(kicker.clone());

            note("wait for guest to start writing page 2".into());
            let mut val = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x2000, &mut val).expect("ram.read");
                if val[0] != 0 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_ne!(val[0], 0, "guest did not write page 2");
            assert!(machine.vcpus[0].is_running());

            note("call take_dirty repeatedly while vcpu runs".into());
            let mut takes = 0usize;
            let mut takes_while_running = 0usize;
            let mut takes_reporting_the_page = 0usize;
            let take_deadline = Instant::now() + Duration::from_secs(5);
            while (takes < 8 || takes_reporting_the_page < 2) && Instant::now() < take_deadline {
                if machine.vcpus[0].is_running() {
                    takes_while_running += 1;
                }
                let mut batch = Vec::new();
                machine
                    .take_dirty(&mut batch)
                    .expect("take_dirty while running");
                takes += 1;
                if batch.contains(&DirtyPage { slot: 0, page: 2 }) {
                    takes_reporting_the_page += 1;
                }
                observed.extend(batch);
                if takes < 8 || takes_reporting_the_page < 2 {
                    let mut prev = [0u8; 1];
                    ram.read(0x2000, &mut prev).expect("ram.read prev");
                    let mut cur = prev;
                    while cur[0] == prev[0] && Instant::now() < take_deadline {
                        std::thread::yield_now();
                        ram.read(0x2000, &mut cur).expect("ram.read cur");
                    }
                    assert_ne!(
                        cur[0], prev[0],
                        "guest counter at 0x2000 did not advance after take_dirty"
                    );
                }
            }
            assert!(takes_while_running >= 1);
            assert!(
                takes_reporting_the_page >= 2,
                "a page the guest keeps writing must be reported again after each take"
            );

            note("kick vcpu and collect final take".into());
            kicker.kick();
            let vcpu_dirty = runner.join().expect("vcpu thread panicked");
            observed.extend(vcpu_dirty);
        });

        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        observed.extend(final_batch);

        let reported: Vec<DirtyPage> = observed.into_iter().collect();
        let required: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&reported, &required, &allowed_extra);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_covers_ram_added_after_tracking_started() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region0 = host.alloc_backing(4 * PAGE).expect("alloc region0");
        let region1 = host.alloc_backing(4 * PAGE).expect("alloc region1");
        let ram0 = GuestRam::map(&registry, region0.id).expect("map ram0");
        let ram1 = GuestRam::map(&registry, region1.id).expect("map ram1");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram0, false)
            .expect("set_ram slot 0");

        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x50, 0x77, // mov byte ptr [0x5000], 0x77 (slot 1, page 1)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram0.write(0x1000, code).expect("ram0.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start tracking before slot 1 is added".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        // Pre-existing written bit on ram1 is kept when set_ram attaches it while tracking.
        ram1.write(3 * PAGE as u64, &[0x99])
            .expect("ram1.write page 3 before set_ram");
        machine
            .vm
            .set_ram(1, 0x4000, &ram1, false)
            .expect("set_ram slot 1 after start");
        ram1.write(2 * PAGE as u64, &[0x88])
            .expect("ram1.write page 2 after set_ram");

        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [1, 2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 1, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine);
        drop(ram1);
        drop(ram0);
        host.release_region(region1.id).expect("release region1");
        host.release_region(region0.id).expect("release region0");
    });
}

#[test]
fn machine_x86_64_dirty_read_only_slot_reports_no_guest_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let rw_region = host.alloc_backing(2 * PAGE).expect("alloc rw");
        let ro_region = host.alloc_backing(PAGE).expect("alloc ro");
        let rw_ram = GuestRam::map(&registry, rw_region.id).expect("map rw");
        let ro_ram = GuestRam::map(&registry, ro_region.id).expect("map ro");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &rw_ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, 0x4000, &ro_ram, true)
            .expect("set_ram slot 1 ro");

        ro_ram.write(0, &[0x5c]).expect("ro_ram.write");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, byte ptr [0x4000]
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x40, 0x99, // mov byte ptr [0x4000], 0x99
        ];
        rw_ram.write(0x1000, code).expect("rw_ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        assert_eq!(
            machine.vcpus[0].run().expect("run 1"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5c, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run 2"),
            VmExit::Mmio {
                addr: 0x4000,
                len: 1,
                write: true,
                data: [0x99, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = BTreeSet::new();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        let mut byte = [0u8; 1];
        ro_ram.read(0, &mut byte).expect("ro_ram.read");
        assert_eq!(byte, [0x5c]);

        drop(machine);
        drop(ro_ram);
        drop(rw_ram);
        host.release_region(ro_region.id).expect("release ro");
        host.release_region(rw_region.id).expect("release rw");
    });
}

#[test]
fn machine_x86_64_dirty_tracking_state_errors() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xfe, 0x06, 0x00, 0x20, // inc byte ptr [0x2000]
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xf6, // jmp 0x1000 (-10)
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("errors before start".into());
        let sentinel = DirtyPage { slot: 7, page: 7 };
        let mut out = vec![sentinel];
        assert_eq!(
            machine.take_dirty(&mut out),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(out, vec![sentinel]);
        assert_eq!(
            machine.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("start twice fails".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking 1");
        assert_eq!(
            machine.start_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("stop then errors".into());
        machine.stop_dirty_tracking().expect("stop_dirty_tracking");
        assert_eq!(
            machine.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine.take_dirty(&mut out),
            Err(PlatformError::InvalidArgument)
        );

        note("writes while stopped are ignored after restart".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run while stopped"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        ram.write(3 * PAGE as u64, &[0xab])
            .expect("device write while stopped");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking 2");
        let mut after_restart = Vec::new();
        machine
            .take_dirty(&mut after_restart)
            .expect("take_dirty after restart");
        assert!(
            after_restart.is_empty(),
            "expected empty take after restart, got {after_restart:?}"
        );

        note("writes after restart are reported".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run after restart"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );
        let mut dirty = Vec::new();
        machine
            .take_dirty(&mut dirty)
            .expect("take_dirty after run");
        let required: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 2 }].into();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_same_ram_in_two_slots_is_reported_under_both() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(4 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("set_ram slot 0");
        machine
            .vm
            .set_ram(1, 0x10000, &ram, false)
            .expect("set_ram slot 1");

        // Guest code at 0x0500 (page 0): writes page 2 through slot 0 (GPA 0x02000)
        // and page 3 through slot 1 (GPA 0x13000 via ES=0x1000).
        let code: &[u8] = &[
            0xc6, 0x06, 0x00, 0x20, 0x77, // mov byte ptr [0x2000], 0x77
            0xb8, 0x00, 0x10, // mov ax, 0x1000
            0x8e, 0xc0, // mov es, ax
            0x26, 0xc6, 0x06, 0x00, 0x30, 0x88, // mov byte ptr es:[0x3000], 0x88
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x0500, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x0500,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("device writes report under both slots".into());
        ram.write(PAGE as u64, &[0x42]).expect("write page 1");
        ram.write(3 * PAGE as u64, &[0x99]).expect("write page 3");

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        assert_eq!(
            dirty,
            vec![
                DirtyPage { slot: 0, page: 1 },
                DirtyPage { slot: 0, page: 3 },
                DirtyPage { slot: 1, page: 1 },
                DirtyPage { slot: 1, page: 3 },
            ]
        );

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(dirty2.is_empty());

        note("guest writes through either slot report under both slots".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut guest_dirty = Vec::new();
        machine
            .take_dirty(&mut guest_dirty)
            .expect("take_dirty after guest write");
        let required: BTreeSet<DirtyPage> = [
            DirtyPage { slot: 0, page: 2 },
            DirtyPage { slot: 0, page: 3 },
            DirtyPage { slot: 1, page: 2 },
            DirtyPage { slot: 1, page: 3 },
        ]
        .into();
        let allowed_extra: BTreeSet<DirtyPage> = [
            DirtyPage { slot: 0, page: 0 },
            DirtyPage { slot: 1, page: 0 },
        ]
        .into();
        assert_dirty_set(&guest_dirty, &required, &allowed_extra);

        let mut b2 = [0u8; 1];
        let mut b3 = [0u8; 1];
        ram.read(0x2000, &mut b2).expect("read page 2");
        ram.read(0x3000, &mut b3).expect("read page 3");
        assert_eq!(b2, [0x77]);
        assert_eq!(b3, [0x88]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restored_machine_starts_untracked_and_can_be_tracked() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build and run source machine with tracking active".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 4 * PAGE);
        let code: &[u8] = &[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xc6, 0x06, 0x00, 0x20, 0x55, // mov byte ptr [0x2000], 0x55
            0xc6, 0x06, 0x00, 0x30, 0x66, // mov byte ptr [0x3000], 0x66
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking on source");
        assert_eq!(
            machine.vcpus[0].run().expect("run source"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into fresh machine and verify tracking starts off".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        let mut dirty = Vec::new();
        assert_eq!(
            machine2.take_dirty(&mut dirty),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(
            machine2.stop_dirty_tracking(),
            Err(PlatformError::InvalidArgument)
        );

        note("start tracking on restored machine and run".into());
        machine2
            .start_dirty_tracking()
            .expect("start_dirty_tracking on restored");
        assert_eq!(
            machine2.vcpus[0].run().expect("run restored"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x02, 0, 0, 0],
            }
        );

        machine2
            .take_dirty(&mut dirty)
            .expect("take_dirty on restored");
        let required: BTreeSet<DirtyPage> = [2, 3]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

fn apply_dirty_pages(copy: &mut [u8], ram: &GuestRam, slot: u32, dirty: &[DirtyPage]) {
    let mut page_buf = [0u8; PAGE];
    for dp in dirty {
        if dp.slot != slot {
            continue;
        }
        let off = dp.page * PAGE as u64;
        ram.read(off, &mut page_buf).expect("ram.read dirty page");
        let start = off as usize;
        copy[start..start + PAGE].copy_from_slice(&page_buf);
    }
}

#[test]
fn machine_x86_64_take_dirty_survives_a_signal_during_the_ring_reset() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const TARGET_PAGES: u64 = 3000;
        let total_pages = (FIRST_TARGET_PAGE + TARGET_PAGES) as usize;

        note("build guest with 3000 target pages".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, total_pages * PAGE);

        // Flat 32-bit GDT at 0x2000: null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0
            // Pass 1: write 0x11 to 3000 pages starting at 0x0010_0000.
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000
            0xb9, 0xb8, 0x0b, 0x00, 0x00, // mov ecx, 3000 (0x0bb8)
            // loop1:
            0xc6, 0x07, 0x11, // mov byte ptr [edi], 0x11
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop1 (-12)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            // Pass 2: write 0x22 to the same 3000 pages starting at 0x0010_0000.
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000
            0xb9, 0xb8, 0x0b, 0x00, 0x00, // mov ecx, 3000 (0x0bb8)
            // loop2:
            0xc6, 0x07, 0x22, // mov byte ptr [edi], 0x22
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf4, // jnz loop2 (-12)
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1040, code32).expect("ram.write code32");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        let mut copy = copy_ram_bytes(&ram);

        note("pass 1: guest writes 3000 pages".into());
        loop {
            match machine.vcpus[0].run().expect("run pass 1") {
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x01, 0, 0, 0],
                } => break,
                VmExit::DirtyRingFull => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during pass 1");
                    apply_dirty_pages(&mut copy, &ram, 0, &batch);
                }
                VmExit::Interrupted => continue,
                other => panic!("unexpected pass 1 exit: {other:?}"),
            }
        }

        note("take_dirty under SIGUSR1 storm".into());
        let target_tid = current_tid();
        let stop_storm = AtomicBool::new(false);
        let signals_sent = AtomicU64::new(0);
        let mut batch1 = Vec::new();
        std::thread::scope(|s| {
            let storm = s.spawn(|| {
                while !stop_storm.load(Ordering::Relaxed) {
                    send_signal_to_thread(target_tid, SIGUSR1);
                    signals_sent.fetch_add(1, Ordering::Release);
                }
            });
            let _stop_storm = SetOnDrop(&stop_storm);

            let wait_deadline = Instant::now() + Duration::from_secs(2);
            while signals_sent.load(Ordering::Acquire) < 32 && Instant::now() < wait_deadline {
                std::thread::yield_now();
            }
            assert!(
                signals_sent.load(Ordering::Acquire) >= 32,
                "signal storm thread did not start"
            );

            machine
                .take_dirty(&mut batch1)
                .expect("take_dirty under SIGUSR1 storm");

            stop_storm.store(true, Ordering::Relaxed);
            storm.join().expect("storm thread panicked");
        });
        apply_dirty_pages(&mut copy, &ram, 0, &batch1);

        note("pass 2: guest overwrites the same 3000 pages".into());
        loop {
            match machine.vcpus[0].run().expect("run pass 2") {
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x02, 0, 0, 0],
                } => break,
                VmExit::DirtyRingFull => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during pass 2");
                    apply_dirty_pages(&mut copy, &ram, 0, &batch);
                }
                VmExit::Interrupted => continue,
                other => panic!("unexpected pass 2 exit: {other:?}"),
            }
        }

        note("settle and final take_dirty".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut batch2 = Vec::new();
        machine.take_dirty(&mut batch2).expect("final take_dirty");
        apply_dirty_pages(&mut copy, &ram, 0, &batch2);

        let actual = copy_ram_bytes(&ram);
        if copy != actual {
            let mismatched_pages: usize = (0..total_pages)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            let target_mismatched: usize = (FIRST_TARGET_PAGE as usize
                ..(FIRST_TARGET_PAGE + TARGET_PAGES) as usize)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .count();
            panic!(
                "monitor copy diverged from guest RAM: {mismatched_pages} mismatched pages total \
                 ({target_mismatched}/{TARGET_PAGES} target pages lost; batch1={}, batch2={})",
                batch1.len(),
                batch2.len()
            );
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_copy_converges_under_concurrent_guest_and_device_writes() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(20), move |note| {
        const TOTAL_PAGES: usize = 512;
        const GUEST_FIRST_PAGE: usize = 64;
        const GUEST_PAGE_COUNT: usize = 256;
        const DEV_FIRST_PAGE: usize = 256; // overlaps guest on 256..320
        const DEV_END_PAGE: usize = 448;

        note("build 2 MiB guest".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, TOTAL_PAGES * PAGE);
        ram.write(0x0500, &[0u8; 4]).expect("zero guest counter");

        // Flat 32-bit GDT at 0x2000: null, 32-bit flat code (0x08), 32-bit flat data (0x10).
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x2000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x20, 0x00, 0x00, // base = 0x0000_2000
        ];
        ram.write(0x2020, gdtr).expect("ram.write gdtr");

        let code16: &[u8] = &[
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x20, // lgdt [0x2020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1040
        ];
        ram.write(0x1000, code16).expect("ram.write code16");

        // 32-bit protected mode at 0x1040: write a rolling byte pattern across
        // pages 64..320 (0x0004_0000..0x0014_0000) and increment dword [0x0500].
        let code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x3f, 0x00, 0x00, // mov esp, 0x0000_3ff0
            0x31, 0xdb, // xor ebx, ebx
            // outer_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x04, 0x00, // mov edi, 0x0004_0000 (page 64)
            0xb9, 0x00, 0x01, 0x00, 0x00, // mov ecx, 256 (pages 64..320)
            // inner_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz inner_loop (-11)
            0xff, 0x05, 0x00, 0x05, 0x00, 0x00, // inc dword ptr [0x0500]
            0xeb, 0xe1, // jmp outer_loop (-31)
        ];
        ram.write(0x1040, code32).expect("ram.write code32");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        let mut copy = copy_ram_bytes(&ram);

        let read_guest_rounds = |ram: &GuestRam| -> u32 {
            let mut buf = [0u8; 4];
            ram.read(0x0500, &mut buf).expect("read guest counter");
            u32::from_le_bytes(buf)
        };

        let stop_vcpu = AtomicBool::new(false);
        let stop_device = AtomicBool::new(false);
        let device_rounds = AtomicU64::new(0);
        let kicker = machine.vcpus[0].kicker();
        let vcpu_dirty_queue: Mutex<Vec<DirtyPage>> = Mutex::new(Vec::new());

        let mut total_monitor_dirty = 0usize;
        std::thread::scope(|s| {
            note("spawn vcpu and device writer threads".into());
            let vcpu_thread = s.spawn(|| {
                while !stop_vcpu.load(Ordering::Acquire) {
                    match machine.vcpus[0].run().expect("run vcpu") {
                        VmExit::DirtyRingFull => {
                            let mut batch = Vec::new();
                            machine
                                .take_dirty(&mut batch)
                                .expect("take_dirty on DirtyRingFull");
                            vcpu_dirty_queue.lock().unwrap().extend(batch);
                        }
                        VmExit::Interrupted => {
                            if stop_vcpu.load(Ordering::Acquire) {
                                break;
                            }
                        }
                        other => panic!("unexpected vcpu exit: {other:?}"),
                    }
                }
            });

            let dev_thread = s.spawn(|| {
                let mut iter = 0u64;
                while !stop_device.load(Ordering::Acquire) {
                    iter += 1;
                    let val = (iter & 0xff) as u8;
                    let payload = [val; 16];
                    for page in DEV_FIRST_PAGE..DEV_END_PAGE {
                        let base = (page * PAGE) as u64;
                        ram.write(base + 16, &payload)
                            .expect("device write offset 16");
                        if page < DEV_FIRST_PAGE + 16 {
                            ram.write(base, &[val ^ 0x55])
                                .expect("device write shared offset 0");
                        }
                    }
                    device_rounds.store(iter, Ordering::Release);
                    std::thread::yield_now();
                }
            });
            let _kick = KickOnDrop(kicker.clone());
            let _stop_vcpu = SetOnDrop(&stop_vcpu);
            let _stop_device = SetOnDrop(&stop_device);

            note("wait for both writers to make progress".into());
            let start_deadline = Instant::now() + Duration::from_secs(5);
            while (read_guest_rounds(&ram) < 2 || device_rounds.load(Ordering::Acquire) < 2)
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            assert!(
                read_guest_rounds(&ram) >= 2,
                "guest did not advance before monitor rounds"
            );
            assert!(
                device_rounds.load(Ordering::Acquire) >= 2,
                "device thread did not advance before monitor rounds"
            );

            note("run monitor take_dirty + copy rounds while both run".into());
            let rounds_deadline = Instant::now() + Duration::from_secs(10);
            for _ in 0..10 {
                let mut batch = Vec::new();
                machine
                    .take_dirty(&mut batch)
                    .expect("monitor take_dirty while running");
                {
                    let mut queued = vcpu_dirty_queue.lock().unwrap();
                    batch.append(&mut *queued);
                }
                total_monitor_dirty += batch.len();
                apply_dirty_pages(&mut copy, &ram, 0, &batch);

                let prev_guest = read_guest_rounds(&ram);
                let prev_dev = device_rounds.load(Ordering::Acquire);
                while (read_guest_rounds(&ram) == prev_guest
                    || device_rounds.load(Ordering::Acquire) == prev_dev)
                    && Instant::now() < rounds_deadline
                {
                    std::thread::yield_now();
                }
            }

            note("stop device thread and park vcpu".into());
            stop_device.store(true, Ordering::Release);
            dev_thread.join().expect("device thread panicked");

            stop_vcpu.store(true, Ordering::Release);
            kicker.kick();
            vcpu_thread.join().expect("vcpu thread panicked");
        });

        note("settle, final take_dirty, and verify byte-for-byte equality".into());
        loop {
            match machine.vcpus[0].settle().expect("settle") {
                None => break,
                Some(VmExit::DirtyRingFull) => {
                    let mut batch = Vec::new();
                    machine
                        .take_dirty(&mut batch)
                        .expect("take_dirty during settle");
                    vcpu_dirty_queue.lock().unwrap().extend(batch);
                }
                Some(VmExit::Interrupted) => continue,
                Some(other) => panic!("unexpected settle exit: {other:?}"),
            }
        }
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut final_batch = Vec::new();
        machine
            .take_dirty(&mut final_batch)
            .expect("final take_dirty");
        let queued = vcpu_dirty_queue.into_inner().unwrap();
        apply_dirty_pages(&mut copy, &ram, 0, &queued);
        apply_dirty_pages(&mut copy, &ram, 0, &final_batch);

        assert!(
            total_monitor_dirty >= GUEST_PAGE_COUNT,
            "expected substantial dirty activity during monitor rounds, got {total_monitor_dirty}"
        );

        let actual = copy_ram_bytes(&ram);
        if copy != actual {
            let mismatched_pages: Vec<usize> = (0..TOTAL_PAGES)
                .filter(|&p| {
                    let s = p * PAGE;
                    copy[s..s + PAGE] != actual[s..s + PAGE]
                })
                .collect();
            panic!(
                "monitor copy diverged from guest RAM on {} pages (first 16: {:?}, guest range {}..{}, dev range {}..{})",
                mismatched_pages.len(),
                &mismatched_pages[..mismatched_pages.len().min(16)],
                GUEST_FIRST_PAGE,
                GUEST_FIRST_PAGE + GUEST_PAGE_COUNT,
                DEV_FIRST_PAGE,
                DEV_END_PAGE
            );
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_two_vcpus_dirty_concurrently_and_both_fill_their_rings() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        const FIRST_TARGET_PAGE: u64 = 256; // 1 MiB
        const PAGES_PER_VCPU: u64 = 6144; // > 4096 dirty ring entries
        const VCPU1_FIRST_PAGE: u64 = FIRST_TARGET_PAGE + PAGES_PER_VCPU;
        let total_pages = (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU) as usize;

        note("build 2-vcpu machine".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host
            .alloc_backing(total_pages * PAGE)
            .expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
            .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
        ram.write(0x0500, &[0u8; 16]).expect("zero handshake flags");

        // Shared flat 32-bit GDT at 0x3000 and GDTR at 0x3020.
        let gdt: &[u8] = &[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 0x00: null
            0xff, 0xff, 0x00, 0x00, 0x00, 0x9a, 0xcf, 0x00, // 0x08: 32-bit flat code
            0xff, 0xff, 0x00, 0x00, 0x00, 0x92, 0xcf, 0x00, // 0x10: 32-bit flat data
        ];
        ram.write(0x3000, gdt).expect("ram.write gdt");
        let gdtr: &[u8] = &[
            0x17, 0x00, // limit = 23
            0x00, 0x30, 0x00, 0x00, // base = 0x0000_3000
        ];
        ram.write(0x3020, gdtr).expect("ram.write gdtr");

        // BSP 16-bit entry at 0x1000: wake AP at 0x2000 via x2APIC INIT+SIPI,
        // wait for [0x0508] != 0, then enter 32-bit protected mode at 0x1080.
        let bsp_code16: &[u8] = &[
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00 (APIC + x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (SVR)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830 (ICR)
            0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT assert)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            // send_sipi:
            0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI vector 0x02 -> 0x2000)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            0xbb, 0x00, 0x04, // mov bx, 0x0400
            0x4b, // dec bx
            0x75, 0xfd, // jnz $-1
            0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
            0x74, 0xe5, // jz send_sipi
            0xfa, // cli
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x30, // lgdt [0x3020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x80, 0x10, 0x08, 0x00, // jmp far 0x0008:0x1080
        ];
        ram.write(0x1000, bsp_code16).expect("ram.write bsp_code16");

        // BSP 32-bit payload at 0x1080: wait for AP in protected mode ([0x0509] != 0),
        // then loop writing 6144 pages starting at 0x0010_0000 and signalling port 0x80.
        let bsp_code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x4f, 0x00, 0x00, // mov esp, 0x0000_4ff0 (page 4)
            // wait_ap:
            0x80, 0x3d, 0x09, 0x05, 0x00, 0x00, 0x00, // cmp byte ptr [0x0509], 0
            0x74, 0xf7, // jz wait_ap (-9)
            0xb3, 0x30, // mov bl, 0x30
            // pass_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x10, 0x00, // mov edi, 0x0010_0000 (page 256)
            0xb9, 0x00, 0x18, 0x00, 0x00, // mov ecx, 6144 (0x1800)
            // page_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz page_loop (-11)
            0x88, 0xd8, // mov al, bl
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xe3, // jmp pass_loop (-29)
        ];
        ram.write(0x1080, bsp_code32).expect("ram.write bsp_code32");

        // AP 16-bit entry at 0x2000 (CS=0x0200, IP=0): mark [0x0508] = 1 and enter
        // 32-bit protected mode at 0x2040.
        let ap_code16: &[u8] = &[
            0xfa, // cli
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
            0x66, 0x0f, 0x01, 0x16, 0x20, 0x30, // lgdt [0x3020]
            0x0f, 0x20, 0xc0, // mov eax, cr0
            0x0c, 0x01, // or al, 1 (CR0.PE)
            0x0f, 0x22, 0xc0, // mov cr0, eax
            0xea, 0x40, 0x20, 0x08, 0x00, // jmp far 0x0008:0x2040
        ];
        ram.write(0x2000, ap_code16).expect("ram.write ap_code16");

        // AP 32-bit payload at 0x2040: set [0x0509] = 1, then loop writing 6144 pages
        // starting at 0x0190_0000 (page 6400) and signalling port 0x84.
        let ap_code32: &[u8] = &[
            0x66, 0xb8, 0x10, 0x00, // mov ax, 0x0010
            0x8e, 0xd8, // mov ds, ax
            0x8e, 0xc0, // mov es, ax
            0x8e, 0xd0, // mov ss, ax
            0xbc, 0xf0, 0x5f, 0x00, 0x00, // mov esp, 0x0000_5ff0 (page 5)
            0xc6, 0x05, 0x09, 0x05, 0x00, 0x00, 0x01, // mov byte ptr [0x0509], 1
            0xb3, 0x70, // mov bl, 0x70
            // pass_loop:
            0xfe, 0xc3, // inc bl
            0xbf, 0x00, 0x00, 0x90, 0x01, // mov edi, 0x0190_0000 (page 6400)
            0xb9, 0x00, 0x18, 0x00, 0x00, // mov ecx, 6144 (0x1800)
            // page_loop:
            0x88, 0x1f, // mov byte ptr [edi], bl
            0x81, 0xc7, 0x00, 0x10, 0x00, 0x00, // add edi, 0x1000
            0x49, // dec ecx
            0x75, 0xf5, // jnz page_loop (-11)
            0x88, 0xd8, // mov al, bl
            0xe6, 0x84, // out 0x84, al
            0xeb, 0xe3, // jmp pass_loop (-29)
        ];
        ram.write(0x2040, ap_code32).expect("ram.write ap_code32");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        note("run both vcpus concurrently until each fills its dirty ring".into());
        let ((ring_full_0, last_val_0, dirty_0), (ring_full_1, last_val_1, dirty_1)) =
            std::thread::scope(|s| {
                let t0 = s.spawn(|| {
                    let mut ring_full = 0usize;
                    let mut local_dirty = Vec::new();
                    loop {
                        match machine.vcpus[0].run().expect("run vcpu 0") {
                            VmExit::DirtyRingFull => {
                                ring_full += 1;
                                machine
                                    .take_dirty(&mut local_dirty)
                                    .expect("vcpu 0 take_dirty");
                            }
                            VmExit::Pio {
                                port: 0x80,
                                size: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 0 exit: {other:?}"),
                        }
                    }
                });

                let t1 = s.spawn(|| {
                    let mut ring_full = 0usize;
                    let mut local_dirty = Vec::new();
                    loop {
                        match machine.vcpus[1].run().expect("run vcpu 1") {
                            VmExit::DirtyRingFull => {
                                ring_full += 1;
                                machine
                                    .take_dirty(&mut local_dirty)
                                    .expect("vcpu 1 take_dirty");
                            }
                            VmExit::Pio {
                                port: 0x84,
                                size: 1,
                                write: true,
                                data,
                            } => {
                                if ring_full >= 1 {
                                    return (ring_full, data[0], local_dirty);
                                }
                            }
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 1 exit: {other:?}"),
                        }
                    }
                });

                (
                    t0.join().expect("t0 panicked"),
                    t1.join().expect("t1 panicked"),
                )
            });

        assert!(ring_full_0 >= 1, "vcpu 0 did not hit DirtyRingFull");
        assert!(ring_full_1 >= 1, "vcpu 1 did not hit DirtyRingFull");

        note("settle both vcpus and take final dirty set".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(machine.vcpus[1].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut final_dirty = Vec::new();
        machine
            .take_dirty(&mut final_dirty)
            .expect("final take_dirty");

        let mut all_dirty: BTreeSet<DirtyPage> = BTreeSet::new();
        all_dirty.extend(dirty_0);
        all_dirty.extend(dirty_1);
        all_dirty.extend(final_dirty);

        let reported: Vec<DirtyPage> = all_dirty.into_iter().collect();
        let required: BTreeSet<DirtyPage> = (FIRST_TARGET_PAGE
            ..FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU)
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> =
            (0u64..=5).map(|page| DirtyPage { slot: 0, page }).collect();
        assert_dirty_set(&reported, &required, &allowed_extra);

        let mut b = [0u8; 1];
        ram.read(FIRST_TARGET_PAGE * PAGE as u64, &mut b)
            .expect("read vcpu 0 first page");
        assert_eq!(b, [last_val_0]);
        ram.read((VCPU1_FIRST_PAGE - 1) * PAGE as u64, &mut b)
            .expect("read vcpu 0 last page");
        assert_eq!(b, [last_val_0]);
        ram.read(VCPU1_FIRST_PAGE * PAGE as u64, &mut b)
            .expect("read vcpu 1 first page");
        assert_eq!(b, [last_val_1]);
        ram.read(
            (FIRST_TARGET_PAGE + 2 * PAGES_PER_VCPU - 1) * PAGE as u64,
            &mut b,
        )
        .expect("read vcpu 1 last page");
        assert_eq!(b, [last_val_1]);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_dirty_tracks_guest_writes_on_privately_mapped_piece() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("create backing file and reserved GuestRam".into());
        let tmp = TempDir::new("kvm-dirty-map-piece");
        let img_path = tmp.path().join("ram.img");
        let mut original = vec![0u8; 12 * PAGE];
        for p in 0..12usize {
            original[p * PAGE..(p + 1) * PAGE].fill(0x40u8 + p as u8);
        }
        fs::write(&img_path, &original).expect("write backing file");
        let file = File::open(&img_path).expect("open backing file");

        let ram = GuestRam::reserve((16 * PAGE) as u64).expect("GuestRam::reserve");
        ram.map_piece((2 * PAGE) as u64, file.as_fd(), 0, (12 * PAGE) as u64)
            .expect("GuestRam::map_piece");
        // Pre-populate pages 5 (read-only by guest) and 7 (written by guest) so
        // both cold-PTE and pre-populated-PTE private file pages are tested.
        ram.populate_read((5 * PAGE) as u64, PAGE as u64)
            .expect("populate_read page 5");
        ram.populate_read((7 * PAGE) as u64, PAGE as u64)
            .expect("populate_read page 7");

        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]  (read unpopulated page 4)
            0xe6, 0x81, // out 0x81, al
            0xa0, 0x00, 0x50, // mov al, [0x5000]  (read populated page 5)
            0xe6, 0x82, // out 0x82, al
            0xc6, 0x06, 0x00, 0x60, 0xaa, // mov byte ptr [0x6000], 0xaa (write page 6)
            0xc6, 0x06, 0x00, 0x70, 0xbb, // mov byte ptr [0x7000], 0xbb (write page 7)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("vm.set_ram reserved");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        assert_eq!(
            machine.vcpus[0].run().expect("run read page 4"),
            VmExit::Pio {
                port: 0x81,
                size: 1,
                write: true,
                data: [0x42, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read page 5"),
            VmExit::Pio {
                port: 0x82,
                size: 1,
                write: true,
                data: [0x43, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run done"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        let required: BTreeSet<DirtyPage> = [6u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        let allowed_extra: BTreeSet<DirtyPage> = [DirtyPage { slot: 0, page: 1 }].into();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 4 }));
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 5 }));
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 8 }));

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        note("monitor write to mapped page is also reported".into());
        ram.write((8 * PAGE) as u64, &[0xcc])
            .expect("monitor write page 8");
        let mut mon_dirty = Vec::new();
        machine
            .take_dirty(&mut mon_dirty)
            .expect("take_dirty after monitor write");
        assert_eq!(mon_dirty, vec![DirtyPage { slot: 0, page: 8 }]);

        let mut check = [0u8; 1];
        ram.read(0x4000, &mut check).expect("read page 4");
        assert_eq!(check, [0x42]);
        ram.read(0x6000, &mut check).expect("read page 6");
        assert_eq!(check, [0xaa]);
        ram.read(0x7000, &mut check).expect("read page 7");
        assert_eq!(check, [0xbb]);
        ram.read(0x8000, &mut check).expect("read page 8");
        assert_eq!(check, [0xcc]);

        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "guest and monitor writes must not modify the backing file"
        );
    });
}

#[test]
fn vm_set_ram_rejects_slot_above_u16_max() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");

        for bad_slot in [u16::MAX as u32 + 1, 1 << 16, (1 << 16) | 1, u32::MAX] {
            assert_eq!(
                machine.vm.set_ram(bad_slot, 0, &ram, false),
                Err(PlatformError::InvalidArgument),
                "slot {bad_slot:#x} must be rejected"
            );
        }

        machine
            .vm
            .set_ram(0, 0, &ram, false)
            .expect("valid slot 0 must still succeed");

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

const LONG_MODE_GDT_GPA: u64 = 0x0500;
const LONG_MODE_PML4_GPA: u64 = 0x2000;
const LONG_MODE_PDPT_GPA: u64 = 0x3000;
const LONG_MODE_PD_GPA: u64 = 0x4000;
const LONG_MODE_STACK_TOP: u64 = 0x6000;

fn write_long_mode_tables(ram: &GuestRam) -> X86_64LongMode {
    const PTE_P: u64 = 1 << 0;
    const PTE_RW: u64 = 1 << 1;
    const PTE_PS: u64 = 1 << 7;

    let mut pml4 = [0u8; PAGE];
    pml4[0..8].copy_from_slice(&(LONG_MODE_PDPT_GPA | PTE_P | PTE_RW).to_le_bytes());
    ram.write(LONG_MODE_PML4_GPA, &pml4).expect("write pml4");

    let mut pdpt = [0u8; PAGE];
    pdpt[0..8].copy_from_slice(&(LONG_MODE_PD_GPA | PTE_P | PTE_RW).to_le_bytes());
    ram.write(LONG_MODE_PDPT_GPA, &pdpt).expect("write pdpt");

    let mut pd = [0u8; PAGE];
    for i in 0..512u64 {
        let entry = (i << 21) | PTE_P | PTE_RW | PTE_PS;
        let off = (i as usize) * 8;
        pd[off..off + 8].copy_from_slice(&entry.to_le_bytes());
    }
    ram.write(LONG_MODE_PD_GPA, &pd).expect("write pd");

    let gdt_entries: [u64; 4] = [0, 0, 0x00af_9b00_0000_ffff, 0x00cf_9300_0000_ffff];
    let mut gdt = [0u8; 32];
    for (i, entry) in gdt_entries.iter().enumerate() {
        gdt[i * 8..(i + 1) * 8].copy_from_slice(&entry.to_le_bytes());
    }
    ram.write(LONG_MODE_GDT_GPA, &gdt).expect("write gdt");

    X86_64LongMode {
        cr3: LONG_MODE_PML4_GPA,
        gdt_base: LONG_MODE_GDT_GPA,
        gdt_limit: (gdt.len() - 1) as u16,
        rsp: LONG_MODE_STACK_TOP,
    }
}

#[test]
fn machine_x86_64_long_mode_entry_runs_64_bit_code_with_rsi() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);

        let expected_imm: u64 = 0xfeed_face_cafe_babe;
        let expected_rsi: u64 = 0x1122_3344_5566_7788;
        let expected_stack_val: u64 = 0xdead_beef_1337_c0de;

        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x48, 0xb8, 0xbe, 0xba, 0xfe, 0xca, 0xce, 0xfa, 0xed,
            0xfe, // mov rax, 0xfeedfacecafebabe
            0x48, 0x89, 0x07, // mov [rdi], rax
            0x48, 0x89, 0x77, 0x08, // mov [rdi + 0x08], rsi
            0x8c, 0x4f, 0x10, // mov word ptr [rdi + 0x10], cs
            0x8c, 0x5f, 0x12, // mov word ptr [rdi + 0x12], ds
            0x8c, 0x57, 0x14, // mov word ptr [rdi + 0x14], ss
            0x8c, 0x47, 0x16, // mov word ptr [rdi + 0x16], es
            0xb8, 0x18, 0x00, 0x00, 0x00, // mov eax, 0x18
            0x8e, 0xc0, // mov es, ax
            0x9c, // pushfq
            0x58, // pop rax
            0x48, 0x89, 0x47, 0x28, // mov [rdi + 0x28], rax
            0x48, 0xbb, 0xde, 0xc0, 0x37, 0x13, 0xef, 0xbe, 0xad,
            0xde, // mov rbx, 0xdeadbeef1337c0de
            0x53, // push rbx
            0x48, 0x31, 0xdb, // xor rbx, rbx
            0x59, // pop rcx
            0x48, 0x89, 0x4f, 0x18, // mov [rdi + 0x18], rcx
            0x48, 0x89, 0x67, 0x20, // mov [rdi + 0x20], rsp
            0xb0, 0x5a, // mov al, 0x5a
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("ram.write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: expected_rsi,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        note("run".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x5a, 0, 0, 0],
            }
        );

        let mut buf8 = [0u8; 8];
        let mut buf2 = [0u8; 2];

        ram.read(0x0800, &mut buf8).expect("read imm");
        assert_eq!(u64::from_le_bytes(buf8), expected_imm);

        ram.read(0x0808, &mut buf8).expect("read rsi");
        assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

        ram.read(0x0810, &mut buf2).expect("read cs");
        assert_eq!(u16::from_le_bytes(buf2), 0x10);

        ram.read(0x0812, &mut buf2).expect("read ds");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0814, &mut buf2).expect("read ss");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0816, &mut buf2).expect("read es");
        assert_eq!(u16::from_le_bytes(buf2), 0x18);

        ram.read(0x0818, &mut buf8).expect("read popped");
        assert_eq!(u64::from_le_bytes(buf8), expected_stack_val);

        ram.read(0x0820, &mut buf8).expect("read rsp");
        assert_eq!(u64::from_le_bytes(buf8), LONG_MODE_STACK_TOP);

        ram.read(0x0828, &mut buf8).expect("read rflags");
        let rflags = u64::from_le_bytes(buf8);
        assert_eq!(rflags & (1 << 9), 0, "RFLAGS.IF must be clear: {rflags:#x}");

        ram.read(LONG_MODE_STACK_TOP - 8, &mut buf8)
            .expect("read stack slot");
        assert_eq!(u64::from_le_bytes(buf8), expected_stack_val);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_guest_survives_save_and_restore() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);

        let ram_base: u64 = 0x0000_0001_0000_0000;
        let reg_base: u64 = 0x0000_0002_0000_0000;
        ram.write(0x0800, &ram_base.to_le_bytes())
            .expect("write initial ram counter");
        ram.write(0x0808, &0u64.to_le_bytes())
            .expect("zero reg counter mirror");

        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x49, 0x89, 0xf0, // mov r8, rsi
            0x48, 0xff, 0x07, // inc qword ptr [rdi]
            0x49, 0xff, 0xc0, // inc r8
            0x4c, 0x89, 0x47, 0x08, // mov [rdi + 0x08], r8
            0x44, 0x89, 0xc0, // mov eax, r8d
            0xe6, 0x80, // out 0x80, al
            0xeb, 0xef, // jmp 0x1008
        ];
        ram.write(0x1000, code).expect("ram.write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: reg_base,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        let mut buf8 = [0u8; 8];
        note("run initial exits".into());
        for round in 1u64..=3 {
            assert_eq!(
                machine.vcpus[0].run().expect("run initial"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [round as u8, 0, 0, 0],
                }
            );
            ram.read(0x0800, &mut buf8).expect("read ram counter");
            assert_eq!(u64::from_le_bytes(buf8), ram_base + round);
            ram.read(0x0808, &mut buf8).expect("read reg counter");
            assert_eq!(u64::from_le_bytes(buf8), reg_base + round);
        }

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");

        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore and continue".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        X86_64::restore(&machine2, &state).expect("restore");

        for round in 4u64..=6 {
            assert_eq!(
                machine2.vcpus[0].run().expect("run restored"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [round as u8, 0, 0, 0],
                }
            );
            ram2.read(0x0800, &mut buf8)
                .expect("read restored ram counter");
            assert_eq!(u64::from_le_bytes(buf8), ram_base + round);
            ram2.read(0x0808, &mut buf8)
                .expect("read restored reg counter");
            assert_eq!(u64::from_le_bytes(buf8), reg_base + round);
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_entry_with_bad_tables_is_a_crash_not_a_hang() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let mut long_mode = write_long_mode_tables(&ram);
        long_mode.cr3 = 0x7000;
        ram.write(0x7000, &[0u8; PAGE]).expect("zero pml4 page");
        ram.write(0x1000, &[0xf4]).expect("write hlt"); // hlt

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        note("run".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::SystemEvent(SystemEvent::Crash)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_set_boot_state_long_mode_follows_the_same_rules() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);
        let code: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0xc6, 0x07, 0x01, // mov byte ptr [rdi], 0x01
            0xeb, 0xfe, // jmp $
        ];
        ram.write(0x1000, code).expect("ram.write code");

        let boot = X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: Some(long_mode),
        };
        X86_64::set_boot_state(&machine, &boot).expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        std::thread::scope(|s| {
            note("spawn spinning vcpu".into());
            let runner = s.spawn(|| machine.vcpus[0].run());

            note("wait for vcpu running".into());
            let mut entered = [0u8; 1];
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                ram.read(0x0800, &mut entered).expect("ram.read entered");
                if entered[0] == 1 && machine.vcpus[0].is_running() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(entered[0], 1, "guest did not enter spinning loop");
            assert!(machine.vcpus[0].is_running());

            note("check set_boot_state refused while running".into());
            assert_eq!(
                X86_64::set_boot_state(&machine, &boot),
                Err(PlatformError::InvalidArgument)
            );

            note("kick vcpu".into());
            kicker.kick();
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Ok(VmExit::Interrupted)
            );
        });

        assert!(!machine.vcpus[0].is_running());
        assert!(machine.vcpus[0].has_run());
        assert_eq!(
            X86_64::set_boot_state(&machine, &boot),
            Err(PlatformError::InvalidArgument)
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_long_mode_refuses_cr3_outside_ram_or_unaligned() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let code: &[u8] = &[
            0xb0, 0x5a, // mov al, 0x5a
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let expected_exit = VmExit::Pio {
            port: 0x80,
            size: 1,
            write: true,
            data: [0x5a, 0, 0, 0],
        };

        note("unaligned cr3 inside RAM".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code).expect("ram.write code");

            for bad_cr3 in [LONG_MODE_PML4_GPA + 1, LONG_MODE_PML4_GPA + 0xfff] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after unaligned refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("aligned cr3 past end of RAM".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code).expect("ram.write code");

            for bad_cr3 in [(8 * PAGE) as u64, u64::MAX - (PAGE as u64 - 1)] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after past-end refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("aligned cr3 in hole between two RAM slots".into());
        {
            let registry = Arc::new(BackingRegistry::new());
            let host = LinuxHost::with_registry(Arc::clone(&registry));
            let region0 = host.alloc_backing(8 * PAGE).expect("alloc slot 0");
            let region1 = host.alloc_backing(PAGE).expect("alloc slot 1");
            let ram0 = GuestRam::map(&registry, region0.id).expect("map slot 0");
            let ram1 = GuestRam::map(&registry, region1.id).expect("map slot 1");

            let machine =
                X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
            machine
                .vm
                .set_ram(0, 0, &ram0, false)
                .expect("set_ram slot 0");
            machine
                .vm
                .set_ram(1, 0xa000, &ram1, false)
                .expect("set_ram slot 1");

            let long_mode = write_long_mode_tables(&ram0);
            ram0.write(0x1000, code).expect("ram0.write code");

            for bad_cr3 in [0x8000u64, 0x9000u64] {
                let mut bad = long_mode;
                bad.cr3 = bad_cr3;
                assert_eq!(
                    X86_64::set_boot_state(
                        &machine,
                        &X86_64BootState {
                            rip: 0x1000,
                            rsi: 0,
                            long_mode: Some(bad),
                        },
                    ),
                    Err(PlatformError::InvalidArgument)
                );
            }

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: Some(long_mode),
                },
            )
            .expect("valid set_boot_state after hole refusal");
            assert_eq!(machine.vcpus[0].run().expect("run"), expected_exit);

            drop(machine);
            drop(ram1);
            drop(ram0);
            host.release_region(region1.id).expect("release region1");
            host.release_region(region0.id).expect("release region0");
        }
    });
}

#[test]
fn machine_x86_64_set_boot_state_is_single_shot() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let expected_rsi: u64 = 0x1122_3344_5566_7788;
        let code64: &[u8] = &[
            0xbf, 0x00, 0x08, 0x00, 0x00, // mov edi, 0x0800
            0x48, 0x89, 0x37, // mov [rdi], rsi
            0xb0, 0x64, // mov al, 0x64
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let code16: &[u8] = &[
            0xbc, 0x00, 0x09, // mov sp, 0x0900
            0x06, // push es
            0x07, // pop es
            0xb0, 0x16, // mov al, 0x16
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        let alt_code: &[u8] = &[
            0xb0, 0x99, // mov al, 0x99
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];

        note("Some then None".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1800, code16).expect("write code16");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: expected_rsi,
                    long_mode: Some(long_mode),
                },
            )
            .expect("first set_boot_state (Some)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1800,
                        rsi: 0,
                        long_mode: None,
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x64, 0, 0, 0],
                }
            );
            let mut buf8 = [0u8; 8];
            ram.read(0x0800, &mut buf8).expect("read rsi");
            assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("None then Some".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1800, code16).expect("write code16");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1800,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("first set_boot_state (None)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1000,
                        rsi: expected_rsi,
                        long_mode: Some(long_mode),
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x16, 0, 0, 0],
                }
            );

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("None then None".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            ram.write(0x1800, code16).expect("write code16");
            ram.write(0x1900, alt_code).expect("write alt_code");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1800,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("first set_boot_state (None)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1900,
                        rsi: 0,
                        long_mode: None,
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x16, 0, 0, 0],
                }
            );

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }

        note("Some then Some".into());
        {
            let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
            let long_mode = write_long_mode_tables(&ram);
            ram.write(0x1000, code64).expect("write code64");
            ram.write(0x1900, alt_code).expect("write alt_code");

            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: expected_rsi,
                    long_mode: Some(long_mode),
                },
            )
            .expect("first set_boot_state (Some)");
            assert_eq!(
                X86_64::set_boot_state(
                    &machine,
                    &X86_64BootState {
                        rip: 0x1900,
                        rsi: 0x9999,
                        long_mode: Some(long_mode),
                    },
                ),
                Err(PlatformError::InvalidArgument)
            );
            assert_eq!(
                machine.vcpus[0].run().expect("run"),
                VmExit::Pio {
                    port: 0x80,
                    size: 1,
                    write: true,
                    data: [0x64, 0, 0, 0],
                }
            );
            let mut buf8 = [0u8; 8];
            ram.read(0x0800, &mut buf8).expect("read rsi");
            assert_eq!(u64::from_le_bytes(buf8), expected_rsi);

            drop(machine);
            drop(ram);
            host.release_region(region.id).expect("release_region");
        }
    });
}

#[test]
fn machine_x86_64_long_mode_fault_loop_ends_on_kick() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("build".into());
        let (host, region, ram, machine) = build_single_vcpu_with_ram(&kvm, 8 * PAGE);
        let long_mode = write_long_mode_tables(&ram);
        let unmapped_pdpt_entry: u64 = 0x4000_0000 | 0x3;
        ram.write(LONG_MODE_PML4_GPA, &unmapped_pdpt_entry.to_le_bytes())
            .expect("write unmapped pml4[0]");
        // out 0x80, al; hlt: a guest that runs at all comes back with a port exit.
        ram.write(0x1000, &[0xe6, 0x80, 0xf4]).expect("write code");

        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: Some(long_mode),
            },
        )
        .expect("set_boot_state");

        let kicker = machine.vcpus[0].kicker();
        let kick_delay = Duration::from_millis(20);
        let returned_at = std::sync::OnceLock::<Instant>::new();
        let (kicked_at, exit) = std::thread::scope(|s| {
            note("spawn faulting vcpu".into());
            let runner = s.spawn(|| {
                let exit = machine.vcpus[0].run();
                let _ = returned_at.set(Instant::now());
                exit
            });
            let _kick_guard = KickOnDrop(kicker.clone());

            let start_deadline = Instant::now() + Duration::from_secs(5);
            while !machine.vcpus[0].has_run()
                && !runner.is_finished()
                && Instant::now() < start_deadline
            {
                std::thread::yield_now();
            }
            std::thread::sleep(kick_delay);

            note("kick faulting vcpu".into());
            let kicked_at = Instant::now();
            kicker.kick();
            (kicked_at, runner.join().expect("vcpu thread panicked"))
        });
        let returned_at = *returned_at
            .get()
            .expect("the vcpu thread records when run returned");
        assert!(
            machine.vcpus[0].has_run(),
            "the vcpu never reached KVM_RUN; run returned {exit:?}"
        );
        // Whether KVM keeps a vCPU in the kernel on page tables it cannot walk, or gives it back
        // to the monitor, is the host's. One outcome of the second kind is known and accepted:
        // `KVM_EXIT_INTERNAL_ERROR` with suberror 3 (`KVM_INTERNAL_ERROR_DELIVERY_EV`), seen on
        // Intel hosts running Linux 6.6. Any other return fails here.
        match exit {
            Ok(VmExit::Interrupted) => assert!(
                returned_at >= kicked_at,
                "the vcpu's run returned Interrupted {:?} before the kick",
                kicked_at - returned_at
            ),
            Ok(VmExit::InternalError(3)) => eprintln!(
                "skipping the kick check: this host's KVM gave the faulting vcpu back with \
                 internal error 3 instead of keeping it in the kernel"
            ),
            other => panic!("the faulting vcpu's run returned {other:?}"),
        }

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");
    });
}

#[test]
fn machine_x86_64_restore_continues_the_tsc_from_its_saved_value() {
    const IA32_TSC: u32 = 0x0000_0010;
    // Far above what a fresh VM can reach during a test, and distinct per vCPU.
    const TARGET_TSC_0: u64 = 1u64 << 46;
    const TARGET_TSC_1: u64 = 2u64 << 46;
    // 10 GHz ceiling on x86-64 TSC rate plus 100 ms wall-time margin.
    const MAX_TSC_GHZ: u64 = 10;
    const BOUND_MARGIN_NS: u64 = 100_000_000;

    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(15), move |note| {
        note("build 2-vcpu machine".into());
        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let region = host.alloc_backing(3 * PAGE).expect("alloc_backing");
        let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
            .expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
        ram.write(0x0500, &[0u8; 32]).expect("zero scratch");

        let mut bsp_code = vec![
            0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b (IA32_APICBASE)
            0x0f, 0x32, // rdmsr
            0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00 (APIC + x2APIC enable)
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f (SVR)
            0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
            0x66, 0x31, 0xd2, // xor edx, edx
            0x0f, 0x30, // wrmsr
            0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830 (ICR)
            0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT assert)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1 (dest APIC ID 1)
            0x0f, 0x30, // wrmsr
            0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI -> 0x2000)
            0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
            0x0f, 0x30, // wrmsr
            0xbb, 0x00, 0x04, // mov bx, 0x0400
            0x4b, // dec bx
            0x75, 0xfd, // jnz $-1
            0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
            0x74, 0xe5, // jz send_sipi
        ];
        push_wrmsr(&mut bsp_code, IA32_TSC, TARGET_TSC_0);
        bsp_code.extend_from_slice(&[
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0x0f, 0x31, // rdtsc
            0x66, 0xa3, 0x10, 0x05, // mov dword ptr [0x0510], eax
            0x66, 0x89, 0x16, 0x14, 0x05, // mov dword ptr [0x0514], edx
            0xb0, 0x02, // mov al, 0x02
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ]);

        let mut ap_code = vec![
            0x31, 0xc0, // xor ax, ax
            0x8e, 0xd8, // mov ds, ax
            0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
        ];
        push_wrmsr(&mut ap_code, IA32_TSC, TARGET_TSC_1);
        ap_code.extend_from_slice(&[
            0xb0, 0x11, // mov al, 0x11
            0xe6, 0x84, // out 0x84, al
            0x0f, 0x31, // rdtsc
            0x66, 0xa3, 0x18, 0x05, // mov dword ptr [0x0518], eax
            0x66, 0x89, 0x16, 0x1c, 0x05, // mov dword ptr [0x051c], edx
            0xb0, 0x12, // mov al, 0x12
            0xe6, 0x84, // out 0x84, al
            0xf4, // hlt
        ]);

        ram.write(0x1000, &bsp_code).expect("ram.write bsp");
        ram.write(0x2000, &ap_code).expect("ram.write ap");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run both vcpus to pre-save port exit".into());
        let abort = AtomicBool::new(false);
        let k0 = machine.vcpus[0].kicker();
        let k1 = machine.vcpus[1].kicker();
        struct AbortOnDrop<'a> {
            abort: &'a AtomicBool,
            kicker: Option<rvisor_kernel_platform::Kicker>,
        }
        impl Drop for AbortOnDrop<'_> {
            fn drop(&mut self) {
                if let Some(kicker) = self.kicker.take() {
                    self.abort.store(true, Ordering::Release);
                    kicker.kick();
                }
            }
        }
        std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                let mut guard = AbortOnDrop {
                    abort: &abort,
                    kicker: Some(k1.clone()),
                };
                loop {
                    match machine.vcpus[0].run().expect("run vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 1,
                            write: true,
                            data: [0x01, 0, 0, 0],
                        } => {
                            guard.kicker = None;
                            break;
                        }
                        VmExit::Interrupted if !abort.load(Ordering::Acquire) => continue,
                        other => panic!("unexpected vcpu 0 pre-save exit: {other:?}"),
                    }
                }
            });
            let t1 = s.spawn(|| {
                let mut guard = AbortOnDrop {
                    abort: &abort,
                    kicker: Some(k0.clone()),
                };
                loop {
                    match machine.vcpus[1].run().expect("run vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 1,
                            write: true,
                            data: [0x11, 0, 0, 0],
                        } => {
                            guard.kicker = None;
                            break;
                        }
                        VmExit::Interrupted if !abort.load(Ordering::Acquire) => continue,
                        other => panic!("unexpected vcpu 1 pre-save exit: {other:?}"),
                    }
                }
            });
            t0.join().expect("vcpu 0 pre-save thread panicked");
            t1.join().expect("vcpu 1 pre-save thread panicked");
        });

        note("settle and save".into());
        assert_eq!(machine.vcpus[0].settle(), Ok(None));
        assert_eq!(machine.vcpus[1].settle(), Ok(None));
        X86_64::flush_to_guest_ram(&machine).expect("flush_to_guest_ram");
        let mut cfg_bytes = Vec::new();
        X86_64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
        let mut state = Vec::new();
        X86_64::save(&machine, &mut state).expect("save");
        let ram_bytes = copy_ram_bytes(&ram);

        let saved_tsc0 = saved_msr(&state, 0, IA32_TSC).expect("vcpu 0 IA32_TSC saved");
        let saved_tsc1 = saved_msr(&state, 1, IA32_TSC).expect("vcpu 1 IA32_TSC saved");
        assert!(
            saved_tsc0 >= TARGET_TSC_0,
            "vcpu 0 saved TSC below programmed value: {saved_tsc0} < {TARGET_TSC_0}"
        );
        assert!(
            saved_tsc1 >= TARGET_TSC_1,
            "vcpu 1 saved TSC below programmed value: {saved_tsc1} < {TARGET_TSC_1}"
        );
        assert!(
            saved_tsc1 >= saved_tsc0 + (1u64 << 45),
            "vcpu TSCs did not stay distinct before save: vcpu0={saved_tsc0}, vcpu1={saved_tsc1}"
        );

        drop(machine);
        drop(ram);
        host.release_region(region.id).expect("release_region");

        note("restore into fresh machine and read rdtsc".into());
        let (host2, region2, ram2, machine2) =
            build_from_encoded_config(&kvm, &cfg_bytes, &ram_bytes);
        let before_restore = Instant::now();
        X86_64::restore(&machine2, &state).expect("restore");

        let (elapsed0, elapsed1) = std::thread::scope(|s| {
            let t0 = s.spawn(|| {
                loop {
                    match machine2.vcpus[0].run().expect("run restored vcpu 0") {
                        VmExit::Pio {
                            port: 0x80,
                            size: 1,
                            write: true,
                            data: [0x02, 0, 0, 0],
                        } => return before_restore.elapsed(),
                        VmExit::Interrupted => continue,
                        other => panic!("unexpected vcpu 0 post-restore exit: {other:?}"),
                    }
                }
            });
            let t1 = s.spawn(|| {
                loop {
                    match machine2.vcpus[1].run().expect("run restored vcpu 1") {
                        VmExit::Pio {
                            port: 0x84,
                            size: 1,
                            write: true,
                            data: [0x12, 0, 0, 0],
                        } => return before_restore.elapsed(),
                        VmExit::Interrupted => continue,
                        other => panic!("unexpected vcpu 1 post-restore exit: {other:?}"),
                    }
                }
            });
            (
                t0.join().expect("vcpu 0 post-restore thread panicked"),
                t1.join().expect("vcpu 1 post-restore thread panicked"),
            )
        });

        let mut buf0 = [0u8; 8];
        let mut buf1 = [0u8; 8];
        ram2.read(0x0510, &mut buf0).expect("read vcpu 0 rdtsc");
        ram2.read(0x0518, &mut buf1).expect("read vcpu 1 rdtsc");
        let observed0 = u64::from_le_bytes(buf0);
        let observed1 = u64::from_le_bytes(buf1);

        for (vcpu, saved, observed, elapsed) in [
            (0usize, saved_tsc0, observed0, elapsed0),
            (1usize, saved_tsc1, observed1, elapsed1),
        ] {
            assert!(
                observed >= saved,
                "vcpu {vcpu} TSC moved backwards after restore: observed={observed} < saved={saved}"
            );
            let delta = observed - saved;
            let elapsed_ns = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
            let max_delta = elapsed_ns
                .saturating_add(BOUND_MARGIN_NS)
                .saturating_mul(MAX_TSC_GHZ);
            assert!(
                delta <= max_delta,
                "vcpu {vcpu} TSC jumped by {delta} ticks (saved={saved}, observed={observed}, elapsed={elapsed:?}, bound={max_delta})"
            );
        }

        drop(machine2);
        drop(ram2);
        host2.release_region(region2.id).expect("release_region");
    });
}

fn try_watch_missing<F>(
    ram: &GuestRam,
    ranges: &[(u64, u64)],
    on_fault: F,
) -> Option<rvisor_kernel_platform::MissingWatch>
where
    F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
{
    match ram.watch_missing(ranges, on_fault) {
        Ok(w) => Some(w),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping userfaultfd test: kernel-mode userfaultfd unavailable");
            None
        }
        Err(e) => panic!("unexpected watch_missing error: {e:?}"),
    }
}

#[test]
fn machine_x86_64_missing_guest_read_and_write_fill_and_map_piece_dirty_tracking() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        note("setup backing file and reserved GuestRam".into());
        let tmp = TempDir::new("kvm-missing-rw-dirty");
        let img_path = tmp.path().join("missing.img");
        let mut original = vec![0u8; 2 * PAGE];
        original[0..PAGE].fill(0x61);
        original[PAGE..2 * PAGE].fill(0x62);
        fs::write(&img_path, &original).expect("write image");
        let file = Arc::new(File::open(&img_path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve((16 * PAGE) as u64).expect("reserve"));
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]  (missing read -> fill)
            0xe6, 0x81, // out 0x81, al
            0xc6, 0x06, 0x00, 0x50,
            0xaa, // mov byte ptr [0x5000], 0xaa (missing write -> fill)
            0xa0, 0x00, 0x60, // mov al, [0x6000]  (missing read -> map_piece)
            0xe6, 0x82, // out 0x82, al
            0xc6, 0x06, 0x00, 0x70,
            0xbb, // mov byte ptr [0x7000], 0xbb (missing write -> map_piece)
            0xb0, 0x01, // mov al, 0x01
            0xe6, 0x80, // out 0x80, al
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let fault_offsets_cb = Arc::clone(&fault_offsets);
        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::clone(&file);
        let Some(watch) = try_watch_missing(
            &ram,
            &[((4 * PAGE) as u64, (4 * PAGE) as u64)],
            move |off, len| {
                assert_eq!(len, PAGE as u64);
                fault_offsets_cb.lock().unwrap().push(off);
                match off {
                    0x4000 => ram_cb.fill(0x4000, &vec![0x41u8; PAGE]),
                    0x5000 => ram_cb.fill(0x5000, &vec![0x42u8; PAGE]),
                    0x6000 => ram_cb.map_piece(0x6000, file_cb.as_fd(), 0, PAGE as u64),
                    0x7000 => ram_cb.map_piece(0x7000, file_cb.as_fd(), PAGE as u64, PAGE as u64),
                    other => panic!("unexpected fault offset outside declared range: 0x{other:x}"),
                }
            },
        ) else {
            return;
        };

        let machine =
            X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");

        assert_eq!(
            machine.vcpus[0].run().expect("run read fill"),
            VmExit::Pio {
                port: 0x81,
                size: 1,
                write: true,
                data: [0x41, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read map_piece"),
            VmExit::Pio {
                port: 0x82,
                size: 1,
                write: true,
                data: [0x61, 0, 0, 0],
            }
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run done"),
            VmExit::Pio {
                port: 0x80,
                size: 1,
                write: true,
                data: [0x01, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let required: BTreeSet<DirtyPage> = [5u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        // Page 1 (code) and page 4 (`UFFDIO_COPY` installs a writable anon PTE)
        // may be logged by KVM's dirty ring on first SPTE creation.
        let allowed_extra: BTreeSet<DirtyPage> = [1u64, 4]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&dirty, &required, &allowed_extra);
        assert!(!dirty.contains(&DirtyPage { slot: 0, page: 6 }));

        let mut check = [0u8; 2];
        ram.read(0x4000, &mut check).expect("read 0x4000");
        assert_eq!(check, [0x41, 0x41]);
        ram.read(0x5000, &mut check).expect("read 0x5000");
        assert_eq!(check, [0xaa, 0x42]);
        ram.read(0x6000, &mut check).expect("read 0x6000");
        assert_eq!(check, [0x61, 0x61]);
        ram.read(0x7000, &mut check).expect("read 0x7000");
        assert_eq!(check, [0xbb, 0x62]);

        let seen: BTreeSet<u64> = fault_offsets.lock().unwrap().iter().copied().collect();
        assert_eq!(seen, [0x4000, 0x5000, 0x6000, 0x7000].into_iter().collect());

        watch.stop().expect("watch stop");
        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "backing file must remain unmodified"
        );
    });
}

#[test]
fn machine_x86_64_missing_two_vcpus_fault_one_range_single_supply() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(15), move |note| {
        for use_map_piece in [false, true] {
            note(format!(
                "start 2-vcpu missing test map_piece={use_map_piece}"
            ));
            let tmp = TempDir::new("kvm-missing-2vcpu");
            let img_path = tmp.path().join("unit.img");
            let mut unit = vec![0u8; 2 * PAGE];
            unit[0..PAGE].fill(0x73);
            unit[PAGE..2 * PAGE].fill(0x74);
            fs::write(&img_path, &unit).expect("write unit");
            let file = Arc::new(File::open(&img_path).expect("open unit"));

            let ram = Arc::new(GuestRam::reserve((8 * PAGE) as u64).expect("reserve"));
            ram.write(0x0500, &[0u8; 16]).expect("zero sync area");

            // BSP at 0x1000: wake AP at 0x2000, wait for [0x0508]==1, set [0x0509]=1,
            // read missing [0x4000] and out 0x81, then hlt.
            let bsp_code: &[u8] = &[
                0x66, 0xb9, 0x1b, 0x00, 0x00, 0x00, // mov ecx, 0x1b
                0x0f, 0x32, // rdmsr
                0x66, 0x0d, 0x00, 0x0c, 0x00, 0x00, // or eax, 0x0c00
                0x0f, 0x30, // wrmsr
                0x66, 0xb9, 0x0f, 0x08, 0x00, 0x00, // mov ecx, 0x80f
                0x66, 0xb8, 0xff, 0x01, 0x00, 0x00, // mov eax, 0x1ff
                0x66, 0x31, 0xd2, // xor edx, edx
                0x0f, 0x30, // wrmsr
                0x66, 0xb9, 0x30, 0x08, 0x00, 0x00, // mov ecx, 0x830
                0x66, 0xb8, 0x00, 0x45, 0x00, 0x00, // mov eax, 0x4500 (INIT)
                0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
                0x0f, 0x30, // wrmsr
                // send_sipi:
                0x66, 0xb8, 0x02, 0x46, 0x00, 0x00, // mov eax, 0x4602 (SIPI -> 0x2000)
                0x66, 0xba, 0x01, 0x00, 0x00, 0x00, // mov edx, 1
                0x0f, 0x30, // wrmsr
                0xbb, 0x00, 0x04, // mov bx, 0x0400
                0x4b, // dec bx
                0x75, 0xfd, // jnz $-1
                0x80, 0x3e, 0x08, 0x05, 0x00, // cmp byte ptr [0x0508], 0
                0x74, 0xe5, // jz send_sipi
                0xc6, 0x06, 0x09, 0x05, 0x01, // mov byte ptr [0x0509], 1
                0xa0, 0x00, 0x40, // mov al, [0x4000]
                0xe6, 0x81, // out 0x81, al
                0xf4, // hlt
            ];
            // AP at 0x2000: zero ds, set [0x0508]=1, wait for [0x0509]==1,
            // read missing [0x5000] and out 0x82, then hlt.
            let ap_code: &[u8] = &[
                0x31, 0xc0, // xor ax, ax
                0x8e, 0xd8, // mov ds, ax
                0xc6, 0x06, 0x08, 0x05, 0x01, // mov byte ptr [0x0508], 1
                // wait_go:
                0x80, 0x3e, 0x09, 0x05, 0x00, // cmp byte ptr [0x0509], 0
                0x74, 0xf9, // jz wait_go
                0xa0, 0x00, 0x50, // mov al, [0x5000]
                0xe6, 0x82, // out 0x82, al
                0xf4, // hlt
            ];
            ram.write(0x1000, bsp_code).expect("write bsp");
            ram.write(0x2000, ap_code).expect("write ap");

            let supply_calls = Arc::new(AtomicU32::new(0));
            let supply_calls_cb = Arc::clone(&supply_calls);
            let ram_cb = Arc::clone(&ram);
            let file_cb = Arc::clone(&file);
            let unit_cb = unit.clone();
            let Some(watch) =
                try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_off, _len| {
                    std::thread::sleep(Duration::from_millis(10));
                    supply_calls_cb.fetch_add(1, Ordering::SeqCst);
                    if use_map_piece {
                        ram_cb.map_piece(0x4000, file_cb.as_fd(), 0, (2 * PAGE) as u64)
                    } else {
                        ram_cb.fill(0x4000, &unit_cb)
                    }
                })
            else {
                return;
            };

            let machine =
                X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig, X86_64VcpuConfig])
                    .expect("X86_64::build");
            machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("set_boot_state");

            let k0 = machine.vcpus[0].kicker();
            let k1 = machine.vcpus[1].kicker();
            let (out0, out1) = std::thread::scope(|s| {
                let _g0 = KickOnDrop(k0);
                let _g1 = KickOnDrop(k1);
                let t0 = s.spawn(|| {
                    loop {
                        match machine.vcpus[0].run().expect("run vcpu 0") {
                            VmExit::Pio {
                                port: 0x81,
                                size: 1,
                                write: true,
                                data,
                            } => return data[0],
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 0 exit: {other:?}"),
                        }
                    }
                });
                let t1 = s.spawn(|| {
                    loop {
                        match machine.vcpus[1].run().expect("run vcpu 1") {
                            VmExit::Pio {
                                port: 0x82,
                                size: 1,
                                write: true,
                                data,
                            } => return data[0],
                            VmExit::Interrupted => continue,
                            other => panic!("unexpected vcpu 1 exit: {other:?}"),
                        }
                    }
                });
                (t0.join().expect("join 0"), t1.join().expect("join 1"))
            });

            assert_eq!(out0, 0x73);
            assert_eq!(out1, 0x74);
            assert_eq!(supply_calls.load(Ordering::SeqCst), 1);
            watch.stop().expect("watch stop");
        }
    });
}

#[test]
fn machine_x86_64_missing_failing_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        for (label, cb_err, expected_err) in [
            (
                "explicit error",
                Err(PlatformError::Backend(5)),
                PlatformError::Backend(5),
            ),
            ("ok without supply", Ok(()), PlatformError::InvalidArgument),
        ] {
            note(format!("failing resolver case: {label}"));
            let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
            let code: &[u8] = &[
                0xa0, 0x00, 0x40, // mov al, [0x4000]
                0xe6, 0x80, // out 0x80, al (must never be reached!)
                0xf4, // hlt
            ];
            ram.write(0x1000, code).expect("write code");

            let Some(watch) = try_watch_missing(&ram, &[(0x4000, PAGE as u64)], move |_, _| cb_err)
            else {
                return;
            };

            let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build");
            machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
            X86_64::set_boot_state(
                &machine,
                &X86_64BootState {
                    rip: 0x1000,
                    rsi: 0,
                    long_mode: None,
                },
            )
            .expect("set_boot_state");

            // KVM_RUN must unblock with EFAULT (14) without reaching `out 0x80`.
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
            assert_eq!(watch.error(), Some(expected_err));
            assert_eq!(watch.stop(), Err(expected_err));
            // Even after watch drop, the failed page stays PROT_NONE (never zero bytes).
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        }
    });
}

#[test]
fn machine_x86_64_missing_panicking_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]
            0xe6, 0x80, // out 0x80, al (must never be reached!)
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let Some(watch) = try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_, _| {
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };

        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page".into());
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));
        // The watch ended with its thread: the page nobody touched cannot be supplied any more.
        assert_eq!(
            ram.fill(0x5000, &vec![0u8; PAGE]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
    });
}

#[test]
fn machine_x86_64_missing_resolver_panicking_during_stop_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(10), move |note| {
        let ram = GuestRam::reserve((8 * PAGE) as u64).expect("reserve");
        let code: &[u8] = &[
            0xa0, 0x00, 0x40, // mov al, [0x4000]
            0xe6, 0x80, // out 0x80, al (must never be reached!)
            0xf4, // hlt
        ];
        ram.write(0x1000, code).expect("write code");

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (stopping_tx, stopping_rx) = std::sync::mpsc::channel::<()>();
        let Some(watch) = try_watch_missing(&ram, &[(0x4000, (2 * PAGE) as u64)], move |_, _| {
            let _ = entered_tx.send(());
            let _ = stopping_rx.recv_timeout(Duration::from_secs(5));
            // `stop` sets its flag before it joins this thread; give it time to get there.
            std::thread::sleep(Duration::from_millis(300));
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };

        let machine = X86_64::build(&kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("build");
        machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
        X86_64::set_boot_state(
            &machine,
            &X86_64BootState {
                rip: 0x1000,
                rsi: 0,
                long_mode: None,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page, then stop while the resolver is running".into());
        std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the resolver was called");
            stopping_tx.send(()).expect("the resolver is waiting");
            assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Err(PlatformError::Backend(14))
            );
        });
    });
}
