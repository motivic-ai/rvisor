use crate::plugin::abi::{
    ABI_OUT_LEN, PLACE_HEADER_OFFSET, PLUGIN_INITIAL_MEMORY_PAGES, PLUGIN_MAX_MEMORY_PAGES,
};

use super::builder::{FnBuilder, VALTYPE_I32, assemble_place_module};

/// Build an adversarial Wasm plugin that runs an unbounded infinite loop,
/// verifying fuel metering traps cleanly with zero hang or panic.
pub fn build_infinite_loop_wasm() -> Vec<u8> {
    let mut b = FnBuilder::new();
    // local 7 (i32) counter mutated inside infinite loop so Cranelift cannot optimize it out.
    const L_CNT: u32 = 7;
    b.i32_const(0);
    b.local_set(L_CNT);
    b.loop_();
    {
        b.local_get(L_CNT);
        b.i32_const(1);
        b.i32_add();
        b.local_set(L_CNT);
        b.br(0);
    }
    b.end();
    b.local_get(L_CNT);

    assemble_place_module(
        PLUGIN_INITIAL_MEMORY_PAGES,
        Some(PLUGIN_MAX_MEMORY_PAGES),
        &[(1, VALTYPE_I32)],
        &b.code,
    )
}

/// Build an adversarial Wasm plugin that attempts to grow linear memory past the
/// 4 MiB `StoreLimits` ceiling (`memory.grow(1000)` ~64 MiB) and traps when refused.
pub fn build_oom_plugin_wasm() -> Vec<u8> {
    let mut b = FnBuilder::new();
    // Try to grow by 1000 pages (64 MiB) on an unbounded-declared memory; StoreLimits
    // refuses growth (`-1`), after which attempting to write past 4 MiB (or trapping) triggers OOM containment.
    b.i32_const(1000);
    b.memory_grow();
    b.i32_const(-1);
    b.i32_eq();
    b.if_();
    {
        b.unreachable();
    }
    b.end();
    b.i32_const(0);

    assemble_place_module(PLUGIN_INITIAL_MEMORY_PAGES, None, &[], &b.code)
}

/// Build an adversarial Wasm plugin that ignores all built-in filters and capacity
/// and unconditionally attempts to place EVERY request onto `(target_worker_idx, target_worker_id)`.
///
/// Used to verify that host post-validation rejects invalid plugin outputs and falls back safely.
pub fn build_hostile_bypass_wasm(target_worker_idx: u32, target_worker_id: u64) -> Vec<u8> {
    const P_OUT: u32 = 5;
    const L_B: u32 = 7;
    const L_I: u32 = 8;
    const L_PTR: u32 = 9;

    let mut b = FnBuilder::new();
    b.i32_const(PLACE_HEADER_OFFSET as i32);
    b.i32_load(2, 8); // request_count
    b.local_set(L_B);

    b.i32_const(0);
    b.local_set(L_I);
    b.block();
    b.loop_();
    {
        b.local_get(L_I);
        b.local_get(L_B);
        b.i32_ge_u();
        b.br_if(1);

        b.local_get(P_OUT);
        b.local_get(L_I);
        b.i32_const(ABI_OUT_LEN as i32);
        b.i32_mul();
        b.i32_add();
        b.local_set(L_PTR);

        b.local_get(L_PTR);
        b.i32_const(target_worker_idx as i32);
        b.i32_store(2, 0);
        b.local_get(L_PTR);
        b.i32_const(1);
        b.i32_store(2, 4);
        b.local_get(L_PTR);
        b.i64_const(target_worker_id as i64);
        b.i64_store(3, 8);

        b.local_get(L_I);
        b.i32_const(1);
        b.i32_add();
        b.local_set(L_I);
        b.br(0);
    }
    b.end();
    b.end();

    b.local_get(L_B);

    assemble_place_module(
        PLUGIN_INITIAL_MEMORY_PAGES,
        Some(PLUGIN_MAX_MEMORY_PAGES),
        &[(3, VALTYPE_I32)],
        &b.code,
    )
}
