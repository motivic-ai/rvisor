#![forbid(unsafe_code)]

//! Competing ABI dispatch benchmark for `rvisor-warden-gpu::abi`.
//!
//! Compares four lookup designs across realistic NVIDIA CUDA / UVM / frontend /
//! RM-alloc / rejected-command mixes on the real R620 (`620.70.10`) ABI tables:
//!   1. Design A: Compile-time generated `match` (zero heap allocation)
//!   2. Design B: Pre-sorted `&'static [Spec]` slice with `binary_search_by_key` (zero heap)
//!   3. Design C: Materialized `std::collections::HashMap<u32, Spec>` via version-tree replay
//!   4. Design D (**Selected `DriverAbi`**): Compile-time static compact `.rodata` index
//!
//! Run in release mode:
//!   `cargo run --release -p rvisor-warden-gpu --example bench_abi_dispatch`

use std::collections::HashMap;
use std::hint::black_box;
use std::mem::size_of;
use std::time::Instant;

use rvisor_warden_gpu::abi::constants::*;
use rvisor_warden_gpu::abi::versions::{
    bench_lookup_frontend_match_latest, bench_lookup_rm_alloc_match_latest,
    bench_lookup_rm_control_match_latest, bench_lookup_uvm_match_latest,
};
use rvisor_warden_gpu::abi::{
    ClassId, DriverAbi, DriverVersion, IoctlSpec, RmAllocSpec, RmControlSpec, UvmIoctlSpec,
};

// ---------------------------------------------------------------------------
// Design B: Sorted `&'static [Spec]` slice with `binary_search_by_key`
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct BinarySearchAbi {
    frontend: &'static [IoctlSpec],
    rm_control: &'static [RmControlSpec],
    rm_alloc: &'static [RmAllocSpec],
    uvm: &'static [UvmIoctlSpec],
}

impl BinarySearchAbi {
    fn from_abi(abi: DriverAbi) -> Self {
        Self {
            frontend: abi.all_frontend_ioctls(),
            rm_control: abi.all_rm_controls(),
            rm_alloc: abi.all_rm_allocs(),
            uvm: abi.all_uvm_ioctls(),
        }
    }

    #[inline]
    fn frontend(&self, nr: u32) -> Option<&'static IoctlSpec> {
        self.frontend
            .binary_search_by_key(&nr, |s| s.nr)
            .ok()
            .map(|i| &self.frontend[i])
    }

    #[inline]
    fn rm_control(&self, cmd: u32) -> Option<&'static RmControlSpec> {
        self.rm_control
            .binary_search_by_key(&cmd, |s| s.cmd)
            .ok()
            .map(|i| &self.rm_control[i])
    }

    #[inline]
    fn rm_alloc(&self, class_id: u32) -> Option<&'static RmAllocSpec> {
        self.rm_alloc
            .binary_search_by_key(&class_id, |s| s.class_id.raw())
            .ok()
            .map(|i| &self.rm_alloc[i])
    }

    #[inline]
    fn uvm(&self, cmd: u32) -> Option<&'static UvmIoctlSpec> {
        self.uvm
            .binary_search_by_key(&cmd, |s| s.cmd)
            .ok()
            .map(|i| &self.uvm[i])
    }
}

// ---------------------------------------------------------------------------
// Design C: Materialized `HashMap<u32, Spec>` built by walking ancestry tree
// ---------------------------------------------------------------------------

struct HashMapAbi {
    frontend: HashMap<u32, IoctlSpec>,
    rm_control: HashMap<u32, RmControlSpec>,
    rm_alloc: HashMap<u32, RmAllocSpec>,
    uvm: HashMap<u32, UvmIoctlSpec>,
}

impl HashMapAbi {
    /// Fair single-pass materialization from the resolved profile's tables.
    fn resolve_single_pass(version: DriverVersion) -> Self {
        let abi = DriverAbi::for_version(version, false).expect("known version");
        let fe = abi.all_frontend_ioctls();
        let ctrl = abi.all_rm_controls();
        let alloc = abi.all_rm_allocs();
        let uvm_slice = abi.all_uvm_ioctls();

        let mut frontend = HashMap::with_capacity(fe.len());
        for &spec in fe {
            frontend.insert(spec.nr, spec);
        }
        let mut rm_control = HashMap::with_capacity(ctrl.len());
        for &spec in ctrl {
            rm_control.insert(spec.cmd, spec);
        }
        let mut rm_alloc = HashMap::with_capacity(alloc.len());
        for &spec in alloc {
            rm_alloc.insert(spec.class_id.raw(), spec);
        }
        let mut uvm = HashMap::with_capacity(uvm_slice.len());
        for &spec in uvm_slice {
            uvm.insert(spec.cmd, spec);
        }

        Self {
            frontend,
            rm_control,
            rm_alloc,
            uvm,
        }
    }

    /// Simulates parent-to-child sparse version-tree replay (6 ancestry hops for R620).
    fn resolve_ancestry_replay(version: DriverVersion) -> Self {
        let mut chain = DriverAbi::version_ancestry(version).expect("known version");
        chain.reverse(); // root -> target

        let mut frontend = HashMap::new();
        let mut rm_control = HashMap::new();
        let mut rm_alloc = HashMap::new();
        let mut uvm = HashMap::new();

        for ver in chain {
            let abi = DriverAbi::for_version(ver, true).expect("ancestry node valid");
            frontend.clear();
            for &spec in abi.all_frontend_ioctls() {
                frontend.insert(spec.nr, spec);
            }
            rm_control.clear();
            for &spec in abi.all_rm_controls() {
                rm_control.insert(spec.cmd, spec);
            }
            rm_alloc.clear();
            for &spec in abi.all_rm_allocs() {
                rm_alloc.insert(spec.class_id.raw(), spec);
            }
            uvm.clear();
            for &spec in abi.all_uvm_ioctls() {
                uvm.insert(spec.cmd, spec);
            }
        }

        Self {
            frontend,
            rm_control,
            rm_alloc,
            uvm,
        }
    }

    fn estimated_heap_bytes(&self) -> usize {
        self.frontend.capacity() * (size_of::<(u32, IoctlSpec)>() + 1)
            + self.rm_control.capacity() * (size_of::<(u32, RmControlSpec)>() + 1)
            + self.rm_alloc.capacity() * (size_of::<(u32, RmAllocSpec)>() + 1)
            + self.uvm.capacity() * (size_of::<(u32, UvmIoctlSpec)>() + 1)
    }

    #[inline]
    fn frontend(&self, nr: u32) -> Option<&IoctlSpec> {
        self.frontend.get(&nr)
    }

    #[inline]
    fn rm_control(&self, cmd: u32) -> Option<&RmControlSpec> {
        self.rm_control.get(&cmd)
    }

    #[inline]
    fn rm_alloc(&self, class_id: u32) -> Option<&RmAllocSpec> {
        self.rm_alloc.get(&class_id)
    }

    #[inline]
    fn uvm(&self, cmd: u32) -> Option<&UvmIoctlSpec> {
        self.uvm.get(&cmd)
    }
}

// ---------------------------------------------------------------------------
// Deterministic PRNG & Query Trace Builders
// ---------------------------------------------------------------------------

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn choose<'a, T>(&mut self, slice: &'a [T]) -> &'a T {
        let idx = (self.next() as usize) % slice.len();
        &slice[idx]
    }
}

#[derive(Clone, Copy)]
enum MixedQuery {
    Frontend(u32),
    RmControl(u32),
    RmAlloc(u32),
    Uvm(u32),
}

fn bench_ns_per_op(iters: usize, trials: usize, mut f: impl FnMut() -> u64) -> (f64, f64, f64) {
    let mut sink = 0u64;
    for _ in 0..3 {
        sink ^= black_box(f());
    }
    black_box(sink);

    let mut samples = Vec::with_capacity(trials);
    for _ in 0..trials {
        let start = Instant::now();
        let res = f();
        let elapsed = start.elapsed();
        black_box(res);
        samples.push(elapsed.as_nanos() as f64 / iters as f64);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    let median = samples[samples.len() / 2];
    let min = samples[0];
    let max = samples[samples.len() - 1];
    (median, min, max)
}

fn main() {
    let target_ver = DriverVersion::new(620, 70, 10);
    let abi = DriverAbi::for_version(target_ver, false).expect("R620 supported");
    let bin = BinarySearchAbi::from_abi(abi);
    let map = HashMapAbi::resolve_single_pass(target_ver);

    println!("=== rvisor-warden-gpu ABI Dispatch Benchmark (target: {target_ver}) ===");
    println!(
        "Table sizes: frontend={}, rm_control={}, rm_alloc={}, uvm={} (total={})",
        abi.all_frontend_ioctls().len(),
        abi.all_rm_controls().len(),
        abi.all_rm_allocs().len(),
        abi.all_uvm_ioctls().len(),
        abi.all_frontend_ioctls().len()
            + abi.all_rm_controls().len()
            + abi.all_rm_allocs().len()
            + abi.all_uvm_ioctls().len(),
    );

    let static_table_bytes = std::mem::size_of_val(abi.all_frontend_ioctls())
        + std::mem::size_of_val(abi.all_rm_controls())
        + std::mem::size_of_val(abi.all_rm_allocs())
        + std::mem::size_of_val(abi.all_uvm_ioctls());
    let static_idx_bytes = abi.static_index_bytes();

    println!("\n--- Memory Footprint (R620 resolved instance) ---");
    println!(
        "  Design A (generated match)    : handle={} B, heap=0 B, shared_rodata={} B (+ .text match trees)",
        size_of::<DriverAbi>(),
        static_table_bytes
    );
    println!(
        "  Design B (sorted slice bsearch): handle={} B, heap=0 B, shared_rodata={} B",
        size_of::<BinarySearchAbi>(),
        static_table_bytes
    );
    println!(
        "  Design C (HashMap SipHash)    : handle={} B, heap=~{} B",
        size_of::<HashMapAbi>(),
        map.estimated_heap_bytes()
    );
    println!(
        "  Design D (StaticIndex .rodata): handle={} B, heap=0 B, shared_rodata={} B (tables {} B + idx {} B)",
        size_of::<DriverAbi>(),
        static_table_bytes + static_idx_bytes,
        static_table_bytes,
        static_idx_bytes
    );

    // Version resolution latency
    println!("\n--- DriverAbi::for_version(620.70.10) Resolution Latency ---");
    let res_iters = 50_000;
    let (m_static, _, _) = bench_ns_per_op(res_iters, 9, || {
        let mut acc = 0u64;
        for _ in 0..res_iters {
            let a = DriverAbi::for_version(black_box(target_ver), false).unwrap();
            acc = acc.wrapping_add(a.all_rm_controls().len() as u64);
        }
        acc
    });
    let (m_bsearch, _, _) = bench_ns_per_op(res_iters, 9, || {
        let mut acc = 0u64;
        for _ in 0..res_iters {
            let a = DriverAbi::for_version(black_box(target_ver), false).unwrap();
            let b = BinarySearchAbi::from_abi(a);
            acc = acc.wrapping_add(b.rm_control.len() as u64);
        }
        acc
    });
    let map_res_iters = 2_000;
    let (m_hashmap_single, _, _) = bench_ns_per_op(map_res_iters, 9, || {
        let mut acc = 0u64;
        for _ in 0..map_res_iters {
            let h = HashMapAbi::resolve_single_pass(black_box(target_ver));
            acc = acc.wrapping_add(h.rm_control.len() as u64);
        }
        acc
    });
    let (m_hashmap_replay, _, _) = bench_ns_per_op(map_res_iters, 9, || {
        let mut acc = 0u64;
        for _ in 0..map_res_iters {
            let h = HashMapAbi::resolve_ancestry_replay(black_box(target_ver));
            acc = acc.wrapping_add(h.rm_control.len() as u64);
        }
        acc
    });
    println!("  Design A (generated match)         : {m_static:8.2} ns/resolve");
    println!("  Design B (sorted slice bsearch)    : {m_bsearch:8.2} ns/resolve");
    println!("  Design C (HashMap single-pass)     : {m_hashmap_single:8.2} ns/resolve");
    println!("  Design C (HashMap 6-hop replay)    : {m_hashmap_replay:8.2} ns/resolve");
    println!("  Design D (StaticIndex .rodata)     : {m_static:8.2} ns/resolve");

    // Realistic shuffled 4096-entry traces (prevents branch-predictor memorization)
    let mut rng = XorShift64(0xCAFE_BABE_DEAD_BEEF);
    const TRACE_LEN: usize = 4096;
    const ROUNDS: usize = 2_000; // 8,192,000 lookups per trial
    const TOTAL_OPS: usize = TRACE_LEN * ROUNDS;
    const TRIALS: usize = 9;

    let hot_rm_controls = [
        NV2080_CTRL_CMD_GPU_GET_INFO_V2,
        NVC36F_CTRL_CMD_GPFIFO_GET_WORK_SUBMIT_TOKEN,
        NVA06C_CTRL_CMD_GPFIFO_SCHEDULE,
        NVA06F_CTRL_CMD_GPFIFO_SCHEDULE,
        NV0000_CTRL_CMD_GPU_GET_ATTACHED_IDS,
        NV2080_CTRL_CMD_FB_GET_INFO_V2,
        NV2080_CTRL_CMD_BUS_GET_PCI_INFO,
        NV0080_CTRL_CMD_GPU_GET_CLASSLIST_V2,
        NV2080_CTRL_CMD_GR_GET_CAPS_V2,
        NV2080_CTRL_CMD_GPU_GET_ENGINES_V2,
        NV2080_CTRL_CMD_GPU_GET_NAME_STRING,
        NV2080_CTRL_CMD_TIMER_GET_TIME,
    ];
    let hot_frontend = [
        NV_ESC_RM_CONTROL,
        NV_ESC_RM_ALLOC,
        NV_ESC_RM_FREE,
        NV_ESC_RM_MAP_MEMORY,
        NV_ESC_RM_UNMAP_MEMORY,
        NV_ESC_RM_VID_HEAP_CONTROL,
        NV_ESC_CARD_INFO,
        NV_ESC_CHECK_VERSION_STR,
        NV_ESC_REGISTER_FD,
        NV_ESC_RM_DUP_OBJECT,
    ];
    let hot_rm_alloc = [
        NV01_MEMORY_LOCAL_USER.raw(),
        NV01_MEMORY_SYSTEM.raw(),
        NV50_MEMORY_VIRTUAL.raw(),
        BLACKWELL_COMPUTE_A.raw(),
        HOPPER_COMPUTE_A.raw(),
        BLACKWELL_CHANNEL_GPFIFO_A.raw(),
        KEPLER_CHANNEL_GROUP_A.raw(),
        FERMI_VASPACE_A.raw(),
        FERMI_CONTEXT_SHARE_A.raw(),
        AMPERE_SMC_PARTITION_REF.raw(),
    ];
    let hot_uvm = [
        UVM_INITIALIZE,
        UVM_MAP_EXTERNAL_ALLOCATION,
        UVM_UNMAP_EXTERNAL,
        UVM_FREE,
        UVM_MIGRATE,
        UVM_REGISTER_GPU,
        UVM_REGISTER_CHANNEL,
        UVM_UNREGISTER_CHANNEL,
        UVM_SET_PREFERRED_LOCATION,
        UVM_MM_INITIALIZE,
    ];
    let rejected_rm_controls = [
        NV83DE_CTRL_CMD_DEBUG_READ_MEMORY,
        NV83DE_CTRL_CMD_DEBUG_WRITE_MEMORY,
        0x2080_FFFF,
        0x0000_9999,
        0xDEAD_BEEF,
        0x0080_0100,
        0x2080_01FF,
        0xC637_9999,
    ];

    let all_ctrl_cmds: Vec<u32> = abi.all_rm_controls().iter().map(|s| s.cmd).collect();
    let ctrl_hot_trace: Vec<u32> = (0..TRACE_LEN)
        .map(|_| *rng.choose(&hot_rm_controls))
        .collect();
    let ctrl_all_trace: Vec<u32> = (0..TRACE_LEN)
        .map(|_| *rng.choose(&all_ctrl_cmds))
        .collect();
    let fe_trace: Vec<u32> = (0..TRACE_LEN).map(|_| *rng.choose(&hot_frontend)).collect();
    let alloc_trace: Vec<u32> = (0..TRACE_LEN).map(|_| *rng.choose(&hot_rm_alloc)).collect();
    let uvm_trace: Vec<u32> = (0..TRACE_LEN).map(|_| *rng.choose(&hot_uvm)).collect();
    let reject_trace: Vec<u32> = (0..TRACE_LEN)
        .map(|_| *rng.choose(&rejected_rm_controls))
        .collect();

    let mixed_trace: Vec<MixedQuery> = (0..TRACE_LEN)
        .map(|_| {
            let r = rng.next() % 100;
            if r < 50 {
                MixedQuery::RmControl(*rng.choose(&hot_rm_controls))
            } else if r < 70 {
                MixedQuery::Frontend(*rng.choose(&hot_frontend))
            } else if r < 80 {
                MixedQuery::RmAlloc(*rng.choose(&hot_rm_alloc))
            } else if r < 90 {
                MixedQuery::Uvm(*rng.choose(&hot_uvm))
            } else {
                MixedQuery::RmControl(*rng.choose(&rejected_rm_controls))
            }
        })
        .collect();

    println!(
        "\n--- Lookup Latency (median ns/lookup over {TRIALS} trials x {TOTAL_OPS} lookups) ---"
    );
    println!(
        "{:<36} | {:>10} | {:>10} | {:>10} | {:>10}",
        "Workload", "Match (A)", "BSearch(B)", "HashMap(C)", "StaticI(D)"
    );
    println!("{}", "-".repeat(88));

    let run_u32_workload = |label: &str,
                            trace: &[u32],
                            fa: &dyn Fn(u32) -> u32,
                            fb: &dyn Fn(u32) -> u32,
                            fc: &dyn Fn(u32) -> u32,
                            fd: &dyn Fn(u32) -> u32| {
        let (a, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
            let mut sum = 0u64;
            for _ in 0..ROUNDS {
                for &k in trace {
                    sum = sum.wrapping_add(fa(k) as u64);
                }
            }
            sum
        });
        let (b, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
            let mut sum = 0u64;
            for _ in 0..ROUNDS {
                for &k in trace {
                    sum = sum.wrapping_add(fb(k) as u64);
                }
            }
            sum
        });
        let (c, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
            let mut sum = 0u64;
            for _ in 0..ROUNDS {
                for &k in trace {
                    sum = sum.wrapping_add(fc(k) as u64);
                }
            }
            sum
        });
        let (d, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
            let mut sum = 0u64;
            for _ in 0..ROUNDS {
                for &k in trace {
                    sum = sum.wrapping_add(fd(k) as u64);
                }
            }
            sum
        });
        println!("{label:<36} | {a:8.2}ns | {b:8.2}ns | {c:8.2}ns | {d:8.2}ns");
    };

    run_u32_workload(
        "Hot CUDA RM controls (12 hot)",
        &ctrl_hot_trace,
        &|k| bench_lookup_rm_control_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| map.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| abi.rm_control(k).map_or(0, |s| s.max_payload),
    );
    run_u32_workload(
        "Uniform all RM controls (153)",
        &ctrl_all_trace,
        &|k| bench_lookup_rm_control_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| map.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| abi.rm_control(k).map_or(0, |s| s.max_payload),
    );
    run_u32_workload(
        "Frontend ioctl escapes (10 hot)",
        &fe_trace,
        &|k| bench_lookup_frontend_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.frontend(k).map_or(0, |s| s.max_payload),
        &|k| map.frontend(k).map_or(0, |s| s.max_payload),
        &|k| abi.frontend_ioctl(k).map_or(0, |s| s.max_payload),
    );
    run_u32_workload(
        "RM alloc classes (10 hot)",
        &alloc_trace,
        &|k| bench_lookup_rm_alloc_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.rm_alloc(k).map_or(0, |s| s.max_payload),
        &|k| map.rm_alloc(k).map_or(0, |s| s.max_payload),
        &|k| abi.rm_alloc(ClassId::new(k)).map_or(0, |s| s.max_payload),
    );
    run_u32_workload(
        "UVM ioctls (10 hot)",
        &uvm_trace,
        &|k| bench_lookup_uvm_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.uvm(k).map_or(0, |s| s.max_payload),
        &|k| map.uvm(k).map_or(0, |s| s.max_payload),
        &|k| abi.uvm_ioctl(k).map_or(0, |s| s.max_payload),
    );
    run_u32_workload(
        "Rejected/unknown RM controls",
        &reject_trace,
        &|k| bench_lookup_rm_control_match_latest(k).map_or(0, |s| s.max_payload),
        &|k| bin.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| map.rm_control(k).map_or(0, |s| s.max_payload),
        &|k| abi.rm_control(k).map_or(0, |s| s.max_payload),
    );

    let (ma, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
        let mut sum = 0u64;
        for _ in 0..ROUNDS {
            for &q in &mixed_trace {
                let v = match q {
                    MixedQuery::Frontend(k) => {
                        bench_lookup_frontend_match_latest(k).map_or(0, |s| s.max_payload)
                    }
                    MixedQuery::RmControl(k) => {
                        bench_lookup_rm_control_match_latest(k).map_or(0, |s| s.max_payload)
                    }
                    MixedQuery::RmAlloc(k) => {
                        bench_lookup_rm_alloc_match_latest(k).map_or(0, |s| s.max_payload)
                    }
                    MixedQuery::Uvm(k) => {
                        bench_lookup_uvm_match_latest(k).map_or(0, |s| s.max_payload)
                    }
                };
                sum = sum.wrapping_add(v as u64);
            }
        }
        sum
    });
    let (mb, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
        let mut sum = 0u64;
        for _ in 0..ROUNDS {
            for &q in &mixed_trace {
                let v = match q {
                    MixedQuery::Frontend(k) => bin.frontend(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmControl(k) => bin.rm_control(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmAlloc(k) => bin.rm_alloc(k).map_or(0, |s| s.max_payload),
                    MixedQuery::Uvm(k) => bin.uvm(k).map_or(0, |s| s.max_payload),
                };
                sum = sum.wrapping_add(v as u64);
            }
        }
        sum
    });
    let (mc, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
        let mut sum = 0u64;
        for _ in 0..ROUNDS {
            for &q in &mixed_trace {
                let v = match q {
                    MixedQuery::Frontend(k) => map.frontend(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmControl(k) => map.rm_control(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmAlloc(k) => map.rm_alloc(k).map_or(0, |s| s.max_payload),
                    MixedQuery::Uvm(k) => map.uvm(k).map_or(0, |s| s.max_payload),
                };
                sum = sum.wrapping_add(v as u64);
            }
        }
        sum
    });
    let (md, _, _) = bench_ns_per_op(TOTAL_OPS, TRIALS, || {
        let mut sum = 0u64;
        for _ in 0..ROUNDS {
            for &q in &mixed_trace {
                let v = match q {
                    MixedQuery::Frontend(k) => abi.frontend_ioctl(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmControl(k) => abi.rm_control(k).map_or(0, |s| s.max_payload),
                    MixedQuery::RmAlloc(k) => {
                        abi.rm_alloc(ClassId::new(k)).map_or(0, |s| s.max_payload)
                    }
                    MixedQuery::Uvm(k) => abi.uvm_ioctl(k).map_or(0, |s| s.max_payload),
                };
                sum = sum.wrapping_add(v as u64);
            }
        }
        sum
    });
    println!(
        "{:<36} | {ma:8.2}ns | {mb:8.2}ns | {mc:8.2}ns | {md:8.2}ns",
        "Mixed CUDA workload (50/20/10/10/10)"
    );
}
