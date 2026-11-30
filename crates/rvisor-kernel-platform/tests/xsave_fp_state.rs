//! `get_fp_state` / `set_fp_state` on x86-64 `SeccompTrapPlatform`, `PtracePlatform`,
//! and `KvmPlatform` carry the standard-format XSAVE image (issue 384), and no image
//! a guest can hand them breaks the stub or vCPU.

#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::arch::x86_64::__cpuid_count;
use std::sync::Arc;

use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::x86_64::{PAGE_SIZE, X86_64};
use rvisor_kernel_core::{
    Exit, ExtentRun, GuestRange, Host, HostRegion, MapSource, Platform, PlatformError, Prot,
    SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{
    BackingRegistry, KvmPlatform, LinuxHost, PtracePlatform, SeccompTrapConfig, SeccompTrapPlatform,
};

const CODE_VA: u64 = 0x0100_0000;
const STACK_VA: u64 = 0x0101_0000;
const BV: usize = 512;
const XMM: usize = 160;
const MXCSR: usize = 24;
const RUNS: u64 = 40;

/// Standard-format offset of XSAVE component `i` (`CPUID.(0xD, i).EBX`).
fn comp(i: u32) -> usize {
    __cpuid_count(0xd, i).ebx as usize
}

fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn wr64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// The size and features of a signal frame on this host, as Linux computes them.
fn host_frame() -> (usize, u64) {
    if __cpuid_count(1, 0).ecx & (1 << 27) == 0 {
        return (512, 3);
    }
    let xcr0 = {
        let (lo, hi): (u32, u32);
        // SAFETY: OSXSAVE is set, so `xgetbv` with `ecx = 0` is defined.
        unsafe { std::arch::asm!("xgetbv", in("ecx") 0, out("eax") lo, out("edx") hi) };
        u64::from(hi) << 32 | u64::from(lo)
    };
    let features = xcr0 & !(1 << 18);
    let size = (2..63)
        .filter(|i| features & (1 << i) != 0)
        .map(|i| {
            let c = __cpuid_count(0xd, i);
            (c.ebx + c.eax) as usize
        })
        .fold(576, usize::max);
    (size, features)
}

struct Guest<P: Platform> {
    plat: Arc<P>,
    host: LinuxHost,
    space: SpaceId,
    code: HostRegion,
    stack: HostRegion,
}

impl<P: Platform> Guest<P> {
    /// `L: vpaddq ymm0, ymm0, ymm1 (paddq xmm0, xmm1 without AVX2); mov eax, 39; syscall; jmp L`
    fn new(plat: P, host: LinuxHost) -> Self {
        let plat = Arc::new(plat);
        let space = plat.new_address_space().expect("space");
        let code = host.alloc_backing(PAGE_SIZE as usize).expect("code");
        let stack = host.alloc_backing(PAGE_SIZE as usize).expect("stack");
        let add: [u8; 4] = if (plat.caps().fp_state.feature_mask & 0x4) != 0
            && std::is_x86_feature_detected!("avx2")
        {
            [0xc5, 0xfd, 0xd4, 0xc1]
        } else {
            [0x66, 0x0f, 0xd4, 0xc1]
        };
        let mut text = add.to_vec();
        text.extend_from_slice(&[0xb8, 0x27, 0, 0, 0, 0x0f, 0x05, 0xeb, 0xf3]);
        // SAFETY: `code` is a fresh writable backing of one page.
        unsafe { std::ptr::copy_nonoverlapping(text.as_ptr(), code.base as *mut u8, text.len()) };
        for (va, r, prot) in [
            (CODE_VA, code.id, Prot::READ.union(Prot::EXEC)),
            (STACK_VA, stack.id, Prot::READ.union(Prot::WRITE)),
        ] {
            let run = ExtentRun {
                region: r,
                offset: 0,
                len: PAGE_SIZE,
            };
            plat.map(
                space,
                GuestRange::new(va, PAGE_SIZE),
                MapSource::Extents(run),
                prot,
            )
            .expect("map");
        }
        Self {
            plat,
            host,
            space,
            code,
            stack,
        }
    }

    fn size(&self) -> usize {
        self.plat.caps().fp_state.size as usize
    }

    fn get(&self, vcpu: VcpuId) -> Vec<u8> {
        let mut out = vec![0u8; self.size()];
        self.plat
            .get_fp_state(vcpu, &mut out)
            .expect("get_fp_state");
        out
    }

    fn run(&self, vcpu: VcpuId) {
        let mut regs = X86_64::init_user_regs(CODE_VA, STACK_VA + PAGE_SIZE);
        assert_eq!(
            self.plat.run(vcpu, self.space, &mut regs),
            Ok(Exit::Syscall)
        );
    }
}

impl<P: Platform> Drop for Guest<P> {
    fn drop(&mut self) {
        let _ = self.plat.destroy_address_space(self.space);
        let _ = self.host.release_region(self.code.id);
        let _ = self.host.release_region(self.stack.id);
    }
}

fn systrap(config: SeccompTrapConfig) -> Guest<SeccompTrapPlatform> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = SeccompTrapPlatform::with_registry_and_config(registry, config)
        .expect("SeccompTrapPlatform");
    Guest::new(plat, host)
}

fn ptrace() -> Guest<PtracePlatform> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = PtracePlatform::with_registry(registry).expect("PtracePlatform");
    Guest::new(plat, host)
}

fn layout_is_the_hosts_signal_frame<P: Platform>(g: &Guest<P>) {
    let (size, features) = host_frame();
    let fp = g.plat.caps().fp_state;
    assert_eq!((fp.size as usize, fp.feature_mask), (size, features));
    assert_eq!(fp.align, if size > 512 { 64 } else { 16 });
    let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
    let init = g.get(vcpu);
    assert_eq!(&init[..2], &0x037fu16.to_le_bytes());
    assert_eq!(&init[MXCSR..MXCSR + 4], &0x1f80u32.to_le_bytes());
    if size > 512 {
        assert_eq!(rd64(&init, BV), 3);
        assert!(
            init[XMM..]
                .iter()
                .enumerate()
                .all(|(i, &b)| b == 0 || i + XMM == BV)
        );
    }
}

/// Every vector component the host has goes in, survives runs (through the patched path
/// on systrap), and comes back out: `ymm0 += ymm1` per run, the rest untouched.
fn extended_state_round_trips<P: Platform>(g: &Guest<P>) {
    let features = g.plat.caps().fp_state.feature_mask;
    let avx = features & 0x4 != 0 && std::is_x86_feature_detected!("avx2");
    let avx512 = features & 0xe0 == 0xe0;
    if !avx {
        eprintln!("NOTE: no AVX2 on this host; only xmm state is checked");
    }
    if !avx512 {
        eprintln!("NOTE: no AVX-512 on this host; zmm16-31 and k0-7 are NOT checked");
    }
    let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
    let mut img = g.get(vcpu);
    let lanes: [u64; 4] = [1, 0x100, 0x1_0000, 0x100_0000];
    let start: [u64; 4] = [0x1111, 0x2222, 0x3333, 0x4444];
    for i in 0..2 {
        wr64(&mut img, XMM + 8 * i, start[i]);
        wr64(&mut img, XMM + 16 + 8 * i, lanes[i]);
    }
    let mut bv = 3;
    if avx {
        for i in 0..2 {
            wr64(&mut img, comp(2) + 8 * i, start[2 + i]);
            wr64(&mut img, comp(2) + 16 + 8 * i, lanes[2 + i]);
        }
        bv |= 0x4;
    }
    if avx512 {
        img[comp(6) + 32..comp(6) + 64].fill(0x61); // zmm1 bits 256..511
        img[comp(7) + 64..comp(7) + 128].fill(0x71); // zmm17
        wr64(&mut img, comp(5) + 8, 0x0123_4567_89ab_cdef); // k1
        bv |= 0xe0;
    }
    if img.len() > 512 {
        wr64(&mut img, BV, bv);
    }
    g.plat.set_fp_state(vcpu, &img).expect("set_fp_state");
    for _ in 0..RUNS {
        g.run(vcpu);
    }
    let out = g.get(vcpu);
    let mut want = img.clone();
    for i in 0..2 {
        wr64(&mut want, XMM + 8 * i, start[i] + RUNS * lanes[i]);
        if avx {
            wr64(
                &mut want,
                comp(2) + 8 * i,
                start[2 + i] + RUNS * lanes[2 + i],
            );
        }
    }
    if !avx {
        // `paddq` leaves the upper ymm halves alone; nothing else to compare.
        assert_eq!(&out[XMM..XMM + 32], &want[XMM..XMM + 32]);
        return;
    }
    let bv_out = rd64(&out, BV);
    assert_eq!(bv_out & bv, bv, "xstate_bv {bv_out:#x}");
    for (name, r) in [("x87/sse", 0..416), ("avx", comp(2)..comp(2) + 256)] {
        assert_eq!(&out[r.clone()], &want[r], "{name}");
    }
    if avx512 {
        for (name, r) in [
            ("opmask", comp(5)..comp(5) + 64),
            ("zmm_hi256", comp(6)..comp(6) + 512),
            ("hi16_zmm", comp(7)..comp(7) + 1024),
        ] {
            assert_eq!(&out[r.clone()], &want[r], "{name}");
        }
    }
}

type Mangle = Box<dyn Fn(&mut Vec<u8>)>;

/// Images no kernel would load are cleaned up, never refused at run time, never fatal.
fn hostile_images_are_sanitised<P: Platform>(g: &Guest<P>) {
    let size = g.size();
    let features = g.plat.caps().fp_state.feature_mask;
    let mut mangles: Vec<(&str, Mangle)> = vec![
        ("mxcsr", Box::new(|b| b[MXCSR..MXCSR + 4].fill(0xff))),
        ("bytes 416..512", Box::new(|b| b[416..512].fill(0xa5))),
        ("all ones", Box::new(|b| b.fill(0xff))),
        (
            "oversized",
            Box::new(|b| b.extend_from_slice(&[0xee; 4096])),
        ),
    ];
    if size > 512 {
        mangles.extend::<[(&str, Mangle); 4]>([
            ("header reserved", Box::new(|b| b[528..576].fill(0x5a))),
            ("xstate_bv all bits", Box::new(|b| wr64(b, BV, u64::MAX))),
            ("xcomp_bv", Box::new(|b| wr64(b, BV + 8, 1 << 1))),
            (
                "compacted",
                Box::new(move |b| wr64(b, BV + 8, 1 << 63 | features)),
            ),
        ]);
    }
    for (attached, label) in [(false, "fresh vCPU"), (true, "after a run")] {
        for (name, mangle) in &mangles {
            let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
            if attached {
                g.run(vcpu);
            }
            let mut img = g.get(vcpu);
            mangle(&mut img);
            g.plat
                .set_fp_state(vcpu, &img)
                .unwrap_or_else(|e| panic!("{label} {name}: {e:?}"));
            g.run(vcpu);
            g.run(vcpu);
            let out = g.get(vcpu);
            let mxcsr = u32::from_le_bytes(out[MXCSR..MXCSR + 4].try_into().unwrap());
            let mask = u32::from_le_bytes(out[MXCSR + 4..MXCSR + 8].try_into().unwrap());
            assert_eq!(
                mxcsr & !mask,
                0,
                "{label} {name}: mxcsr {mxcsr:#x} mask {mask:#x}"
            );
            if size > 512 {
                assert_eq!(rd64(&out, BV) & !features, 0, "{label} {name}");
                assert!(out[BV + 8..576].iter().all(|&b| b == 0), "{label} {name}");
            }
            g.plat.destroy_vcpu(vcpu).unwrap();
        }
    }
    let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
    let mut short = vec![0u8; size - 1];
    assert_eq!(
        g.plat.get_fp_state(vcpu, &mut short),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        g.plat.set_fp_state(vcpu, &short),
        Err(PlatformError::InvalidArgument)
    );
    g.run(vcpu);
}

/// PKRU is never loaded from an image: a guest that denies every key does not wedge the stub.
fn pkru_is_not_loaded_from_images<P: Platform>(g: &Guest<P>) {
    if g.plat.caps().fp_state.feature_mask & (1 << 9) == 0 {
        eprintln!("NOTE: this host has no PKRU in XCR0; the PKRU check is NOT run");
        return;
    }
    let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
    g.run(vcpu);
    let mut img = g.get(vcpu);
    let host_pkru = img[comp(9)..comp(9) + 4].to_vec();
    img[comp(9)..comp(9) + 4].copy_from_slice(&0xffff_fffcu32.to_le_bytes());
    let bv = rd64(&img, BV) | 1 << 9;
    wr64(&mut img, BV, bv);
    g.plat.set_fp_state(vcpu, &img).expect("set_fp_state");
    g.run(vcpu);
    g.run(vcpu);
    let out = g.get(vcpu);
    assert_eq!(&out[comp(9)..comp(9) + 4], &host_pkru[..]);
}

#[test]
fn systrap_fp_state_is_the_hosts_xsave_image() {
    // Trap path (the stub's signal frame) and patched path (`xsave64` / `xrstor64`).
    for patch in [0, SeccompTrapConfig::DEFAULT_PATCH_THRESHOLD] {
        let g = systrap(SeccompTrapConfig::default().with_patch_threshold(patch));
        layout_is_the_hosts_signal_frame(&g);
        extended_state_round_trips(&g);
        let st = g.plat.debug_usertrap_stats(g.space).unwrap();
        if patch == 0 {
            assert_eq!(st.patched_exits, 0, "{st:?}");
        } else if st.patched_sites == 0 {
            eprintln!("NOTE: no syscall-site patching on this host (FSGSBASE?): {st:?}");
        } else {
            assert!(
                st.patched_exits > 0,
                "the patched path was not exercised: {st:?}"
            );
        }
        hostile_images_are_sanitised(&g);
        pkru_is_not_loaded_from_images(&g);
    }
}

#[test]
fn ptrace_fp_state_is_the_hosts_xsave_image() {
    let g = ptrace();
    layout_is_the_hosts_signal_frame(&g);
    extended_state_round_trips(&g);
    hostile_images_are_sanitised(&g);
    pkru_is_not_loaded_from_images(&g);
}

#[test]
fn kvm_fp_state_is_the_kvm_xsave_image() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let plat = match KvmPlatform::with_registry(registry) {
        Ok(p) => p,
        Err(PlatformError::Unsupported) => {
            eprintln!("NOTE: no usable /dev/kvm; KvmPlatform XSAVE check skipped");
            return;
        }
        Err(e) => panic!("unexpected KvmPlatform::with_registry error: {e:?}"),
    };
    let g = Guest::new(plat, host);
    let fp = g.plat.caps().fp_state;
    // KVM exposes x87/SSE/AVX/AVX-512 (never PKRU/MPX/AMX).
    assert_eq!(
        fp.feature_mask & !0xe7,
        0,
        "unexpected KVM xcr0 {:#x}",
        fp.feature_mask
    );
    assert_eq!(fp.align, if fp.size > 512 { 64 } else { 16 });
    let vcpu = g.plat.new_vcpu(&VcpuConfig::default()).unwrap();
    let init = g.get(vcpu);
    assert_eq!(&init[..2], &0x037fu16.to_le_bytes());
    assert_eq!(&init[MXCSR..MXCSR + 4], &0x1f80u32.to_le_bytes());
    if fp.size > 512 {
        assert_eq!(rd64(&init, BV), 3);
    }
    g.plat.destroy_vcpu(vcpu).unwrap();

    extended_state_round_trips(&g);
    hostile_images_are_sanitised(&g);
}
