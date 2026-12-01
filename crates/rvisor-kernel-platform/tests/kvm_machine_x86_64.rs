//! Integration tests for Linux x86-64 KVM [`Machine`] / [`MachineArch`] and
//! [`GuestRam`].
//!
//! On hosts without `/dev/kvm`, [`Kvm::open`] returns
//! `Err(PlatformError::Unsupported)` and each KVM test skips cleanly.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::ffi::c_int;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_arch::x86_64::PAGE_SIZE;
use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::x86_64::machine::{
    X86_64, X86_64BootState, X86_64VcpuConfig, X86_64VmConfig, install_kick_handler,
};
use rvisor_kernel_platform::{
    BackingRegistry, GuestRam, Kvm, LinuxHost, Machine, MachineArch, SystemEvent, VmExit,
};

const PAGE: usize = PAGE_SIZE as usize;
const EFD_CLOEXEC: c_int = 0x80000;
const EFD_NONBLOCK: c_int = 0x800;

unsafe extern "C" {
    fn eventfd(initval: u32, flags: c_int) -> c_int;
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
        assert_eq!(X86_64::irq_line(&machine.irqchip, 3), None);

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
        note("install kick handler".into());
        install_kick_handler().expect("install_kick_handler");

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
        let start = Instant::now();
        let exit3 = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(20));
                kicker.kick();
            });
            machine.vcpus[0].run().expect("run 3")
        });
        let elapsed = start.elapsed();
        assert_eq!(exit3, VmExit::Interrupted);
        assert!(
            elapsed >= Duration::from_millis(10),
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
        note("install kick handler".into());
        install_kick_handler().expect("install_kick_handler");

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
