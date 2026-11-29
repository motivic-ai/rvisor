#![forbid(unsafe_code)]

//! Microbenchmark comparing three strategies for how kernel crates hold and
//! call `rvisor_kernel_core::Platform::run`:
//!
//! 1. Generic monomorphized `P: Platform` with associated `Space`/`Vcpu` types.
//! 2. Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles.
//! 3. Closed 3-variant enum dispatch.
//!
//! Run optimised via:
//! `cargo bench -p rvisor-warden --bench platform_dispatch`

use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

#[repr(C)]
#[derive(Copy, Clone)]
struct Regs {
    x: [u64; 34],
}

impl Default for Regs {
    fn default() -> Self {
        Self { x: [0; 34] }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Exit {
    Syscall,
    #[allow(dead_code)]
    Kicked,
}

#[derive(Copy, Clone)]
struct SpaceId(u32);
#[derive(Copy, Clone)]
struct VcpuId(u32);

trait GenericPlatform {
    type Space;
    type Vcpu;
    fn run(&self, vcpu: &mut Self::Vcpu, space: &Self::Space, regs: &mut Regs) -> Exit;
}

trait DynPlatform: Send + Sync {
    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Exit;
}

struct MockGeneric;
struct MockSpace {
    base: u64,
}
struct MockVcpu {
    count: u64,
}

impl GenericPlatform for MockGeneric {
    type Space = MockSpace;
    type Vcpu = MockVcpu;

    #[inline(never)]
    fn run(&self, vcpu: &mut Self::Vcpu, space: &Self::Space, regs: &mut Regs) -> Exit {
        vcpu.count = vcpu.count.wrapping_add(1);
        regs.x[0] = regs.x[0].wrapping_add(space.base ^ vcpu.count);
        Exit::Syscall
    }
}

struct MockDyn {
    spaces: Vec<u64>,
    vcpu_counts: Vec<AtomicU64>,
}

impl DynPlatform for MockDyn {
    #[inline(never)]
    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Exit {
        let base = self.spaces[space.0 as usize];
        let c = self.vcpu_counts[vcpu.0 as usize]
            .load(Ordering::Relaxed)
            .wrapping_add(1);
        self.vcpu_counts[vcpu.0 as usize].store(c, Ordering::Relaxed);
        regs.x[0] = regs.x[0].wrapping_add(base ^ c);
        Exit::Syscall
    }
}

enum EnumPlatform {
    A(MockGeneric),
    #[allow(dead_code)]
    B(MockGeneric),
    #[allow(dead_code)]
    C(MockGeneric),
}

impl EnumPlatform {
    #[inline(never)]
    fn run(&self, vcpu: &mut MockVcpu, space: &MockSpace, regs: &mut Regs) -> Exit {
        match self {
            Self::A(p) | Self::B(p) | Self::C(p) => p.run(vcpu, space, regs),
        }
    }
}

fn stats(samples: &[f64]) -> (f64, f64, f64) {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let min = sorted[0];
    let med = sorted[sorted.len() / 2];
    let max = sorted[sorted.len() - 1];
    (min, med, max)
}

fn main() {
    const N: u64 = 100_000_000;
    const TRIALS: usize = 3;

    let mut gen_samples = [0.0f64; TRIALS];
    let mut dyn_samples = [0.0f64; TRIALS];
    let mut enum_samples = [0.0f64; TRIALS];

    let p = MockGeneric;
    let s = MockSpace { base: 0x1234 };
    let dyn_impl = MockDyn {
        spaces: vec![0x1234],
        vcpu_counts: vec![AtomicU64::new(0)],
    };
    let dp: &dyn DynPlatform = black_box(&dyn_impl);
    let ep = black_box(EnumPlatform::A(MockGeneric));

    for t in 0..TRIALS {
        let mut v = MockVcpu { count: 0 };
        let mut regs = Regs::default();
        let t0 = Instant::now();
        for _ in 0..N {
            black_box(p.run(black_box(&mut v), black_box(&s), black_box(&mut regs)));
        }
        gen_samples[t] = t0.elapsed().as_nanos() as f64 / N as f64;
        black_box(regs.x[0]);

        let mut regs2 = Regs::default();
        let t1 = Instant::now();
        for _ in 0..N {
            black_box(dp.run(
                black_box(VcpuId(0)),
                black_box(SpaceId(0)),
                black_box(&mut regs2),
            ));
        }
        dyn_samples[t] = t1.elapsed().as_nanos() as f64 / N as f64;
        black_box(regs2.x[0]);

        let mut v3 = MockVcpu { count: 0 };
        let mut regs3 = Regs::default();
        let t2 = Instant::now();
        for _ in 0..N {
            black_box(ep.run(black_box(&mut v3), black_box(&s), black_box(&mut regs3)));
        }
        enum_samples[t] = t2.elapsed().as_nanos() as f64 / N as f64;
        black_box(regs3.x[0]);
    }

    let (g_min, g_med, g_max) = stats(&gen_samples);
    let (d_min, d_med, d_max) = stats(&dyn_samples);
    let (e_min, e_med, e_max) = stats(&enum_samples);

    println!("Platform dispatch microbenchmark ({N} iters/trial, {TRIALS} trials)");
    println!("generic_monomorphized: median={g_med:.3} ns/call (min={g_min:.3}, max={g_max:.3})");
    println!(
        "dyn_opaque_handles:    median={d_med:.3} ns/call (min={d_min:.3}, max={d_max:.3}, delta={:+.3} ns)",
        d_med - g_med
    );
    println!(
        "enum_dispatch:         median={e_med:.3} ns/call (min={e_min:.3}, max={e_max:.3}, delta={:+.3} ns)",
        e_med - g_med
    );
}
