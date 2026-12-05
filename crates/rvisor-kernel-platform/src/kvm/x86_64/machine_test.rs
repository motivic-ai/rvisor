use std::sync::Arc;

use rvisor_kernel_core::Host;

use crate::host::{BackingRegistry, LinuxHost};

use super::super::super::guest_ram::GuestRam;
use super::super::super::machine::VmExit;
use super::super::super::sys::EINVAL;
use super::*;

#[test]
fn machine_x86_64_irqchip_after_vcpu_is_refused_by_kvm() {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            return;
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    };
    let vm = kvm.create_vm(0).expect("create_vm");
    let _vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let err = kvm_ioctl(vm.as_raw_fd(), KVM_CREATE_IRQCHIP, 0)
        .expect_err("KVM_CREATE_IRQCHIP after KVM_CREATE_VCPU must fail");
    assert_eq!(err, EINVAL);
}

#[test]
fn vcpu_fd_returns_halt_without_irqchip() {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            return;
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    };
    let vm = kvm.create_vm(0).expect("create_vm");
    let Some(ring_bytes) = vm.enable_dirty_ring() else {
        eprintln!("skipping KVM test: dirty ring not available on this host");
        return;
    };
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(8192).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    vm.set_ram(0, 0, &ram, false).expect("set_ram");
    ram.write(0x1000, &[0xf4]).expect("write hlt"); // hlt

    let mmap_size = kvm.vcpu_mmap_size().expect("vcpu_mmap_size");
    let raw_vcpu = vm.create_vcpu(0).expect("create_vcpu");
    let run = RunPage::map(raw_vcpu.as_raw_fd(), mmap_size).expect("RunPage::map");
    let dirty_ring =
        VcpuDirtyRing::map(raw_vcpu.as_raw_fd(), ring_bytes).expect("VcpuDirtyRing::map");
    let vcpu = VcpuFd::new(raw_vcpu, 0, run, dirty_ring, vm.ram_slots_handle());
    set_vcpu_boot_state(
        &vcpu,
        &X86_64BootState {
            rip: 0x1000,
            rsi: 0,
            long_mode: None,
        },
    )
    .expect("set_vcpu_boot_state");

    // A signal pending for the process (another test's child exiting) can end a run early.
    let exit = (0..100)
        .map(|_| vcpu.run().expect("run"))
        .find(|exit| *exit != VmExit::Interrupted);
    assert_eq!(exit, Some(VmExit::Halt));

    drop(vcpu);
    drop(vm);
    drop(ram);
    host.release_region(region.id).expect("release_region");
}

#[test]
fn kicker_keeps_ram_mapping_alive_until_dropped() {
    let kvm = match Kvm::open() {
        Ok(kvm) => kvm,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            return;
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    };
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(8192).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let weak = ram.downgrade_mapping();

    let machine = X86_64::build(&kvm, &X86_64VmConfig::default(), &[X86_64VcpuConfig])
        .expect("X86_64::build");
    machine.vm.set_ram(0, 0, &ram, false).expect("set_ram");
    let kicker = machine.vcpus[0].kicker();

    drop(machine);
    drop(ram);
    assert!(
        weak.upgrade().is_some(),
        "RAM mapping must stay alive while Kicker holds the run page"
    );
    assert_eq!(weak.strong_count(), 1);

    drop(kicker);
    assert!(
        weak.upgrade().is_none(),
        "RAM mapping must be released once Kicker is dropped"
    );
    assert_eq!(weak.strong_count(), 0);

    host.release_region(region.id).expect("release_region");
}

#[test]
fn build_vcpu_cpuid_sanitized_masks_pmu_and_sets_vcpu_fields() {
    use super::super::cpu_profile::CPUID_1_ECX_HYPERVISOR;
    use super::super::uapi::KvmCpuidEntry2;

    const CPUID_1_ECX_PDCM: u32 = 1 << 15;
    const CPUID_EXT1_ECX_PMU_MASK: u32 = (1 << 23) | (1 << 24) | (1 << 28);

    let entries = [
        KvmCpuidEntry2 {
            function: 0x0000_0001,
            ebx: 0xff12_3456,
            ecx: CPUID_1_ECX_PDCM | (1 << 20), // PDCM + SSE4.2
            edx: 0x078b_fbff,
            ..Default::default()
        },
        KvmCpuidEntry2 {
            function: 0x0000_000a,
            eax: 0x0730_0404,
            ebx: 0x0000_007f,
            ecx: 0x0000_000f,
            edx: 0x0000_0603,
            ..Default::default()
        },
        KvmCpuidEntry2 {
            function: 0x0000_000b,
            edx: 99,
            ..Default::default()
        },
        KvmCpuidEntry2 {
            function: 0x0000_001f,
            edx: 99,
            ..Default::default()
        },
        KvmCpuidEntry2 {
            function: 0x8000_0001,
            ecx: CPUID_EXT1_ECX_PMU_MASK | (1 << 22) | (1 << 0), // PMU bits + TopoExt + LAHF
            edx: 0x2fd3_fbff,
            ..Default::default()
        },
        KvmCpuidEntry2 {
            function: 0x8000_0022,
            eax: 0x0000_0003,
            ebx: 0x0004_0006,
            ecx: 0x0000_0001,
            edx: 0x0000_0002,
            ..Default::default()
        },
    ];

    let out = build_vcpu_cpuid(&entries, None, 3, 4, CPUID_1_ECX_TSC_DEADLINE).unwrap();
    let find = |func: u32| out.iter().find(|e| e.function == func);

    let l1 = find(0x0000_0001).unwrap();
    assert_eq!(l1.ebx, 0x0312_3456);
    assert_eq!(
        l1.ecx,
        (1 << 20) | CPUID_1_ECX_TSC_DEADLINE | CPUID_1_ECX_HYPERVISOR
    );
    assert_eq!(l1.ecx & CPUID_1_ECX_PDCM, 0);
    // PMU leaves (0x0a, 0x8000_0022) and basic leaves > 0x0d (0x1f) are stripped.
    assert!(find(0x0000_000a).is_none());
    assert!(find(0x0000_001f).is_none());
    assert!(find(0x8000_0022).is_none());
    assert_eq!(find(0x0000_000b).unwrap().edx, 3);
    let ext1 = find(0x8000_0001).unwrap();
    assert_eq!(ext1.ecx, (1 << 22) | (1 << 0));
    assert_eq!(ext1.edx, 0x2fd3_fbff);
}
