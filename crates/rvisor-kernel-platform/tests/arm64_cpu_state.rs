//! What CPU state an arm64 guest keeps on both backends: pointer-authentication keys, and SVE
//! state beyond FPSIMD across a fault and across an FP reload (signal delivery, `rt_sigreturn`,
//! stop-the-world and a vCPU move all reload FP through `set_fp_state`; `PtracePlatform` also
//! writes FP on every resume).

#![cfg(all(target_os = "linux", target_arch = "aarch64"))]

use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{Arm64, FpState, PAGE_SIZE};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, MapSource, Platform, Prot, RegionId, SpaceId, VcpuConfig,
};
use rvisor_kernel_platform::{
    LinuxHost, PtracePlatform, SeccompTrapPlatform, arm64_ami_cpu_caps_mask, arm64_host_info,
    guest_pac_keys_disabled, host_cpu_features,
};

const HWCAP_FP: u64 = 1 << 0;
const HWCAP_ASIMD: u64 = 1 << 1;
const HWCAP_CPUID: u64 = 1 << 11;
const HWCAP_SVE: u64 = 1 << 22;
const HWCAP_PACA: u64 = 1 << 30;

const CODE_VA: u64 = 0x0020_0000;
const STACK_VA: u64 = 0x0021_0000;
const FAULT_A: u64 = 0x0030_0000;
const FAULT_B: u64 = 0x0031_0000;

// pacia1716; mov x13, x17; mov x17, x12; pacib1716; svc #0  (hint space: NOPs without PAC)
const PAC_HINT_GUEST: [u32; 5] = [
    0xD503_211F,
    0xAA11_03ED,
    0xAA0C_03F1,
    0xD503_215F,
    0xD400_0001,
];
// pacda x0, x1; pacdb x2, x3; svc #0  (undefined without PAC)
const PAC_DATA_GUEST: [u32; 3] = [0xDAC1_0820, 0xDAC1_0C62, 0xD400_0001];

// ptrue p1.b; mov z0.b, #7
// ldr x2, [x1]                       (fault 1: the page is mapped, FP is not touched)
// ptrue p3.b; cmpeq p2.b, p3/z, z0.b, #7; cntp x10, p3, p2.b; cntp x11, p3, p1.b
// ldr x2, [x4]                       (fault 2: get_fp_state + set_fp_state, then mapped)
// ptrue p3.b; cmpeq p2.b, p3/z, z0.b, #7; cntp x12, p3, p2.b; cntp x13, p3, p1.b
// cntb x14; svc #0
const SVE_GUEST: [u32; 14] = [
    0x2518_E3E1,
    0x2538_C0E0,
    0xF940_0022,
    0x2518_E3E3,
    0x2507_8C02,
    0x2520_8C4A,
    0x2520_8C2B,
    0xF940_0082,
    0x2518_E3E3,
    0x2507_8C02,
    0x2520_8C4C,
    0x2520_8C2D,
    0x0420_E3EE,
    0xD400_0001,
];

fn backends() -> Vec<(&'static str, Box<dyn Platform>)> {
    vec![
        (
            "systrap",
            Box::new(SeccompTrapPlatform::new().expect("SeccompTrapPlatform")),
        ),
        (
            "ptrace",
            Box::new(PtracePlatform::new().expect("PtracePlatform")),
        ),
    ]
}

fn map(plat: &dyn Platform, space: SpaceId, va: u64, region: RegionId, offset: u64, prot: Prot) {
    let src = MapSource::Extents(ExtentRun {
        region,
        offset,
        len: PAGE_SIZE,
    });
    plat.map(space, GuestRange::new(va, PAGE_SIZE), src, prot)
        .expect("map");
}

/// A space with `code` at `CODE_VA` and a stack page; returns the backing region for more pages.
fn load(host: &LinuxHost, plat: &dyn Platform, space: SpaceId, code: &[u32]) -> RegionId {
    let mem = host
        .alloc_backing(4 * PAGE_SIZE as usize)
        .expect("alloc_backing");
    for (i, w) in code.iter().enumerate() {
        // SAFETY: `mem` is a fresh writable mapping of four pages; `code` fits in the first.
        unsafe { (mem.base as *mut u32).add(i).write_volatile(*w) };
    }
    map(
        plat,
        space,
        CODE_VA,
        mem.id,
        0,
        Prot::READ.union(Prot::EXEC),
    );
    map(
        plat,
        space,
        STACK_VA,
        mem.id,
        PAGE_SIZE,
        Prot::READ.union(Prot::WRITE),
    );
    mem.id
}

#[test]
fn arm64_host_cpu_features_describe_this_host() {
    let f = host_cpu_features();
    println!("host: {f:#x?}");
    assert_eq!(f.hwcap & (HWCAP_FP | HWCAP_ASIMD), HWCAP_FP | HWCAP_ASIMD);
    assert_ne!(f.ctr_el0, 0);
    if f.hwcap & HWCAP_CPUID != 0 {
        assert!(
            matches!(f.id_aa64pfr0 & 0xF, 1 | 2),
            "EL0 field of ID_AA64PFR0_EL1"
        );
    }
}

/// `arm64_host_info()` agrees with the individual probes and reports sane geometry, a running
/// generic timer, and an AMI caps mask (`rvisor_infra_ami::cpu_caps::ARM64_*`) with NEON set.
#[test]
fn arm64_host_info_reports_geometry_counter_and_ami_caps() {
    let info = arm64_host_info();
    println!("host info: {info:#x?}");
    assert_eq!(info.features, host_cpu_features());
    assert_eq!(info.guest_view, info.features.guest_view());
    assert_eq!(info.pac_keys_disabled, guest_pac_keys_disabled());
    assert!(info.cntfrq_hz > 0, "CNTFRQ_EL0 must be programmed");
    assert!(
        info.page_size_bytes.is_power_of_two() && info.page_size_bytes >= 4096,
        "page size {}",
        info.page_size_bytes
    );
    assert!(
        info.ctr_dminline_bytes.is_power_of_two() && info.ctr_dminline_bytes >= 16,
        "DminLine {}",
        info.ctr_dminline_bytes
    );
    assert!(
        info.ctr_iminline_bytes.is_power_of_two() && info.ctr_iminline_bytes >= 16,
        "IminLine {}",
        info.ctr_iminline_bytes
    );
    assert_ne!(info.ami_cpu_caps_mask & (1 << 32), 0, "ARM64_NEON");
    assert_eq!(
        info.ami_cpu_caps_mask,
        arm64_ami_cpu_caps_mask(&info.features)
    );
    if let Some(b) = info.dczid_block_bytes {
        assert!(b.is_power_of_two() && b >= 4, "DC ZVA block {b}");
    }
}

/// A pointer signed in one stub process must authenticate in another (a vCPU moved to another
/// process, a snapshot restored into another warden): no guest PAC signature may depend on keys.
/// Several pointers and all four address keys, so a key that is still on cannot pass by chance.
#[test]
fn arm64_guest_pointer_authentication_does_not_depend_on_the_host_process() {
    let host = LinuxHost::new();
    let pac = host_cpu_features().hwcap & HWCAP_PACA != 0;
    if !pac {
        println!("NOT EXERCISED: this host has no pointer authentication (pacia1716 is a NOP)");
    }
    assert!(
        guest_pac_keys_disabled(),
        "host has PAC but its kernel cannot turn keys off"
    );
    let ptrs = [
        (0x0000_aaaa_bbbb_cccc, 0x1234),
        (0x0000_7efe_0000_1000, 0x0000_7eff_ff00_0000),
        (0x0000_5555_5555_0040, 0),
    ];
    for (name, plat) in backends() {
        let space = plat.new_address_space().expect("space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let hint = load(&host, plat.as_ref(), space, &PAC_HINT_GUEST);
        for &(ptr, modifier) in &ptrs {
            let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
            (regs.pt.x[17], regs.pt.x[16], regs.pt.x[12]) = (ptr, modifier, ptr ^ 0x10);
            assert_eq!(
                plat.run(vcpu, space, &mut regs),
                Ok(Exit::Syscall),
                "{name}"
            );
            assert_eq!(
                (regs.pt.x[13], regs.pt.x[17]),
                (ptr, ptr ^ 0x10),
                "{name}: guest pacia1716/pacib1716 signed with this process's keys"
            );
        }
        plat.destroy_address_space(space).expect("destroy space");
        host.release_region(hint).expect("release");
        if pac {
            let space = plat.new_address_space().expect("space");
            let data = load(&host, plat.as_ref(), space, &PAC_DATA_GUEST);
            for &(ptr, modifier) in &ptrs {
                let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
                (regs.pt.x[0], regs.pt.x[1]) = (ptr, modifier);
                (regs.pt.x[2], regs.pt.x[3]) = (ptr, modifier);
                assert_eq!(
                    plat.run(vcpu, space, &mut regs),
                    Ok(Exit::Syscall),
                    "{name}"
                );
                assert_eq!(
                    (regs.pt.x[0], regs.pt.x[2]),
                    (ptr, ptr),
                    "{name}: guest pacda/pacdb signed with this process's keys"
                );
            }
            plat.destroy_address_space(space).expect("destroy space");
            host.release_region(data).expect("release");
        }
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    }
}

/// On a host with SVE a guest can execute SVE whatever its auxv says. `SeccompTrapPlatform`
/// keeps it across a fault (the host signal frame carries it) and drops all but FPSIMD on an FP
/// reload. `PtracePlatform` drops it on every resume: it writes `NT_PRFPREG` each time, and Linux
/// zero-pads Z, P and FFR behind it. At a 128-bit vector length only `p1` tells kept from dropped.
#[test]
fn arm64_sve_state_survives_a_fault_and_is_dropped_by_an_fp_reload() {
    if host_cpu_features().hwcap & HWCAP_SVE == 0 {
        assert!(
            std::env::var_os("RVISOR_REQUIRE_SVE").is_none(),
            "RVISOR_REQUIRE_SVE is set but this host has no SVE"
        );
        println!("NOT RUN: this host has no SVE");
        return;
    }
    let host = LinuxHost::new();
    for (name, plat) in backends() {
        let space = plat.new_address_space().expect("space");
        let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("vcpu");
        let mem = load(&host, plat.as_ref(), space, &SVE_GUEST);
        let mut regs = Arm64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        regs.pt.x[1] = FAULT_A;
        regs.pt.x[4] = FAULT_B;

        let exit = plat.run(vcpu, space, &mut regs).expect("run 1");
        assert!(
            matches!(exit, Exit::Fault { addr: FAULT_A, .. }),
            "{name}: {exit:?}"
        );
        map(
            plat.as_ref(),
            space,
            FAULT_A,
            mem,
            2 * PAGE_SIZE,
            Prot::READ,
        );

        let exit = plat.run(vcpu, space, &mut regs).expect("run 2");
        assert!(
            matches!(exit, Exit::Fault { addr: FAULT_B, .. }),
            "{name}: {exit:?}"
        );
        let mut buf = [0u8; FpState::SIZE];
        plat.get_fp_state(vcpu, &mut buf).expect("get_fp_state");
        assert_eq!(
            FpState::from_le_bytes(&buf).vregs[0],
            [0x0707_0707_0707_0707; 2],
            "{name}"
        );
        plat.set_fp_state(vcpu, &buf).expect("set_fp_state");
        map(
            plat.as_ref(),
            space,
            FAULT_B,
            mem,
            3 * PAGE_SIZE,
            Prot::READ,
        );

        assert_eq!(
            plat.run(vcpu, space, &mut regs),
            Ok(Exit::Syscall),
            "{name}"
        );
        let x = regs.pt.x;
        let vl = x[14];
        println!(
            "{name}: VL {vl} bytes; after a fault z0 {}/{vl} p1 {}/{vl}; after an FP reload z0 {}/{vl} p1 {}/{vl}",
            x[10], x[11], x[12], x[13]
        );
        let after_fault = if name == "ptrace" { (16, 0) } else { (vl, vl) };
        assert_eq!(
            (x[10], x[11]),
            after_fault,
            "{name}: SVE state across a fault"
        );
        assert_eq!(
            (x[12], x[13]),
            (16, 0),
            "{name}: SVE state after an FP reload"
        );
        plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
        plat.destroy_address_space(space).expect("destroy space");
        host.release_region(mem).expect("release");
    }
}
