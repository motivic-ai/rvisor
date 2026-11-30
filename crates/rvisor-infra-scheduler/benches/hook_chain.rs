#![forbid(unsafe_code)]

//! Committed reproducible `--release` scaling benchmark for Netfilter-style
//! hotpluggable hook chains (`#687` Section 5).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-infra-scheduler --bench hook_chain
//! ```
//!
//! Measures:
//! 1. Native Rust hook chain evaluation latency (`ns/op`, p50/p99) across hook counts
//!    `N in {0, 1, 2, 4, 8, 16, 32}` (early-match and full-chain fallthrough) plus
//!    marginal per-check overhead (`ns/hook`).
//! 2. Wasmtime [`WasmHook`] chain evaluation latency (`ns/op`, p50/p99) across
//!    `N in {0, 1, 2, 4, 8}` with fuel metering ON, plus marginal per-check overhead.
//! 3. Declarative whole-chain CAS swap latency/throughput and concurrent reader
//!    scaling across `{1, 2, 4, 8}` threads.

use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    DEFAULT_WASM_HOOK_FUEL, Hook, HookChain, HookChainHandle, HookVerdict, NoopGuardrail,
    TerminalFallback, WasmHook, build_wasm_hook_never_match, build_wasm_hook_select_constant,
};

struct NativePredicateHook {
    id: String,
    match_target: i64,
    action_value: u64,
}

impl Hook<i64, u64> for NativePredicateHook {
    fn id(&self) -> &str {
        &self.id
    }

    #[inline]
    fn match_predicate(&self, ctx: &i64) -> bool {
        *ctx == self.match_target
    }

    #[inline]
    fn evaluate(&self, _ctx: &i64) -> HookVerdict<u64> {
        HookVerdict::Action(self.action_value)
    }
}

struct BenchTerminalFallback;

impl TerminalFallback<i64, u64> for BenchTerminalFallback {
    fn id(&self) -> &str {
        "bench_terminal_fallback"
    }

    #[inline]
    fn evaluate(&self, ctx: &i64) -> u64 {
        (*ctx as u64).wrapping_add(1)
    }
}

fn percentile_ns(samples_ns: &mut [f64], pct: f64) -> f64 {
    samples_ns.sort_by(|a, b| a.total_cmp(b));
    let idx = (((samples_ns.len() - 1) as f64) * pct).round() as usize;
    samples_ns[idx.min(samples_ns.len() - 1)]
}

fn measure_batched_ns<F: FnMut()>(
    warmup_batches: usize,
    batches: usize,
    ops_per_batch: usize,
    mut f: F,
) -> (f64, f64) {
    for _ in 0..warmup_batches {
        for _ in 0..ops_per_batch {
            f();
        }
    }
    let mut samples = Vec::with_capacity(batches);
    for _ in 0..batches {
        let t0 = Instant::now();
        for _ in 0..ops_per_batch {
            f();
        }
        let elapsed_ns = t0.elapsed().as_nanos() as f64;
        samples.push(elapsed_ns / (ops_per_batch as f64));
    }
    (
        percentile_ns(&mut samples, 0.50),
        percentile_ns(&mut samples, 0.99),
    )
}

fn build_native_chain(n: usize, match_first: bool) -> HookChain<i64, u64> {
    let mut hooks: Vec<Arc<dyn Hook<i64, u64>>> = Vec::with_capacity(n);
    for i in 0..n {
        let target = if match_first && i == 0 {
            42
        } else {
            1_000_000 + i as i64
        };
        hooks.push(Arc::new(NativePredicateHook {
            id: format!("native_hook_{i}"),
            match_target: target,
            action_value: 100 + i as u64,
        }));
    }
    HookChain::new(
        hooks,
        Arc::new(BenchTerminalFallback),
        Arc::new(NoopGuardrail),
    )
}

fn build_wasm_chain(n: usize, match_first: bool) -> HookChain<i64, u64> {
    let never_bytes = build_wasm_hook_never_match();
    let match_bytes = build_wasm_hook_select_constant(42, 777);
    let mut hooks: Vec<Arc<dyn Hook<i64, u64>>> = Vec::with_capacity(n);
    for i in 0..n {
        let bytes = if match_first && i == 0 {
            &match_bytes
        } else {
            &never_bytes
        };
        let hook = WasmHook::compile(
            format!("wasm_hook_{i}"),
            bytes,
            DEFAULT_WASM_HOOK_FUEL,
            |ctx: &i64| (*ctx, 0),
            |_ctx: &i64, raw: i64| Some(raw as u64),
        )
        .expect("compile wasm bench hook");
        hooks.push(Arc::new(hook));
    }
    HookChain::new(
        hooks,
        Arc::new(BenchTerminalFallback),
        Arc::new(NoopGuardrail),
    )
}

fn main() {
    println!("=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===");

    // 1. Native hook chain scaling vs hook count N.
    println!("\n[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)");
    println!(
        "  {:>4} | {:>22} | {:>22} | {:>14}",
        "N", "Fallthrough p50 | p99", "EarlyMatch p50 | p99", "Marginal/hook"
    );
    let mut native_base_p50 = 0.0f64;
    for &n in &[0usize, 1, 2, 4, 8, 16, 32] {
        let ft_handle = HookChainHandle::new(build_native_chain(n, false));
        let (ft_p50, ft_p99) = measure_batched_ns(10, 100, 2_000, || {
            let out = ft_handle.evaluate(black_box(&42));
            black_box(out.action);
        });
        if n == 0 {
            native_base_p50 = ft_p50;
        }
        let em_handle = HookChainHandle::new(build_native_chain(n, true));
        let (em_p50, em_p99) = measure_batched_ns(10, 100, 2_000, || {
            let out = em_handle.evaluate(black_box(&42));
            black_box(out.action);
        });
        let marginal = if n > 0 {
            (ft_p50 - native_base_p50).max(0.0) / (n as f64)
        } else {
            0.0
        };
        println!(
            "  {n:>4} | {ft_p50:>8.1} ns | {ft_p99:>8.1} ns | {em_p50:>8.1} ns | {em_p99:>8.1} ns | {marginal:>9.2} ns/hk"
        );
    }

    // 2. Wasmtime WasmHook chain scaling vs hook count N (fuel metering ON).
    println!(
        "\n[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)"
    );
    println!(
        "  {:>4} | {:>22} | {:>22} | {:>14}",
        "N", "Fallthrough p50 | p99", "EarlyMatch p50 | p99", "Marginal/hook"
    );
    let mut wasm_base_p50 = 0.0f64;
    for &n in &[0usize, 1, 2, 4, 8] {
        let ft_handle = HookChainHandle::new(build_wasm_chain(n, false));
        let (ft_p50, ft_p99) = measure_batched_ns(5, 60, 500, || {
            let out = ft_handle.evaluate(black_box(&42));
            black_box(out.action);
        });
        if n == 0 {
            wasm_base_p50 = ft_p50;
        }
        let em_handle = HookChainHandle::new(build_wasm_chain(n, true));
        let (em_p50, em_p99) = measure_batched_ns(5, 60, 500, || {
            let out = em_handle.evaluate(black_box(&42));
            black_box(out.action);
        });
        let marginal = if n > 0 {
            (ft_p50 - wasm_base_p50).max(0.0) / (n as f64)
        } else {
            0.0
        };
        println!(
            "  {n:>4} | {ft_p50:>8.1} ns | {ft_p99:>8.1} ns | {em_p50:>8.1} ns | {em_p99:>8.1} ns | {marginal:>9.2} ns/hk"
        );
    }

    // 3. Declarative whole-chain CAS swap throughput & concurrent reader scaling.
    println!("\n[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling");
    {
        let swap_handle = HookChainHandle::new(build_native_chain(4, false));
        let mut epoch = 0u64;
        let (swap_p50, swap_p99) = measure_batched_ns(5, 100, 100, || {
            let next = build_native_chain(4, epoch.is_multiple_of(2));
            let receipt = swap_handle.swap_chain(epoch, next).expect("cas swap");
            epoch = receipt.new_epoch;
            black_box(receipt.chain_hash[0]);
        });
        let swaps_per_sec = 1e9 / swap_p50;
        println!(
            "  CAS whole-chain swap (4 hooks + SHA-256 hash): p50={swap_p50:>7.1} ns | p99={swap_p99:>7.1} ns | {swaps_per_sec:>9.0} swaps/s"
        );
    }

    for &readers in &[1usize, 2, 4, 8] {
        let handle = Arc::new(HookChainHandle::new(build_native_chain(4, false)));
        let stop = Arc::new(AtomicBool::new(false));
        let duration = Duration::from_millis(200);

        let writer_handle = Arc::clone(&handle);
        let writer_stop = Arc::clone(&stop);
        let writer = thread::spawn(move || {
            let mut swaps = 0u64;
            let mut ep = 0u64;
            while !writer_stop.load(Ordering::Relaxed) {
                let next = build_native_chain(4, ep.is_multiple_of(2));
                if let Ok(r) = writer_handle.swap_chain(ep, next) {
                    ep = r.new_epoch;
                    swaps += 1;
                }
                thread::sleep(Duration::from_millis(2));
            }
            swaps
        });

        let t0 = Instant::now();
        let mut joins = Vec::with_capacity(readers);
        for _ in 0..readers {
            let h = Arc::clone(&handle);
            let s = Arc::clone(&stop);
            joins.push(thread::spawn(move || {
                let mut ops = 0u64;
                while !s.load(Ordering::Relaxed) {
                    for _ in 0..256 {
                        let out = h.evaluate(black_box(&42));
                        black_box(out.action);
                    }
                    ops += 256;
                }
                ops
            }));
        }

        thread::sleep(duration);
        stop.store(true, Ordering::Relaxed);
        let total_ops: u64 = joins.into_iter().map(|j| j.join().unwrap()).sum();
        let elapsed = t0.elapsed().as_secs_f64();
        let total_swaps = writer.join().unwrap();
        let mops = (total_ops as f64) / elapsed / 1e6;
        println!(
            "  Concurrent readers={readers} (4 native hooks + live swaps={total_swaps:>3}): {mops:>6.2} M evals/s ({total_ops} ops in {:.1} ms)",
            elapsed * 1000.0
        );
    }
}
