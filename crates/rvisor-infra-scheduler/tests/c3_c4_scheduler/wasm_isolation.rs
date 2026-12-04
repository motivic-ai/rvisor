use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    BatchPlacementRequest, CompiledPlugin, FallbackReason, FilterReject, MAX_PLUGIN_MEMORY_BYTES,
    PluginError, PluginHost, PluginHostConfig, PluginInstance, ReservationTracker, WorkerHostMeta,
    WorkerTable, build_hostile_bypass_wasm, build_pack_plugin_wasm,
};
use rvisor_protocol::{HostArch, JobId, JobTier};

use crate::harness::{make_request, make_worker_row};

// =========================================================================
// Minimal pure-Rust Wasm binary builders for adversarial isolation tests
// =========================================================================

fn push_uleb(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_sleb(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if !done {
            byte |= 0x80;
        }
        out.push(byte);
        if done {
            break;
        }
    }
}

fn push_wasm_sec(module: &mut Vec<u8>, id: u8, payload: &[u8]) {
    module.push(id);
    push_uleb(module, payload.len() as u32);
    module.extend_from_slice(payload);
}

fn push_wasm_name(out: &mut Vec<u8>, s: &str) {
    push_uleb(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn assemble_test_wasm(
    table_sec: Option<&[u8]>,
    mem_sec: &[u8],
    global_sec: Option<&[u8]>,
    local_groups: &[(u32, u8)],
    body: &[u8],
) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(b"\0asm\x01\x00\x00\x00");
    // Type 0: (i32, i32, i32, i32, i64, i32, i32) -> (i32)
    push_wasm_sec(
        &mut m,
        1,
        &[
            1, 0x60, 7, 0x7F, 0x7F, 0x7F, 0x7F, 0x7E, 0x7F, 0x7F, 1, 0x7F,
        ],
    );
    // Func 0 -> type 0
    push_wasm_sec(&mut m, 3, &[1, 0]);
    if let Some(t) = table_sec {
        push_wasm_sec(&mut m, 4, t);
    }
    push_wasm_sec(&mut m, 5, mem_sec);
    if let Some(g) = global_sec {
        push_wasm_sec(&mut m, 6, g);
    }
    let mut exp = Vec::new();
    push_uleb(&mut exp, 2);
    push_wasm_name(&mut exp, "memory");
    exp.push(0x02);
    push_uleb(&mut exp, 0);
    push_wasm_name(&mut exp, "place");
    exp.push(0x00);
    push_uleb(&mut exp, 0);
    push_wasm_sec(&mut m, 7, &exp);

    let mut fn_body = Vec::new();
    push_uleb(&mut fn_body, local_groups.len() as u32);
    for &(cnt, ty) in local_groups {
        push_uleb(&mut fn_body, cnt);
        fn_body.push(ty);
    }
    fn_body.extend_from_slice(body);
    fn_body.push(0x0B);
    let mut code = Vec::new();
    push_uleb(&mut code, 1);
    push_uleb(&mut code, fn_body.len() as u32);
    code.extend_from_slice(&fn_body);
    push_wasm_sec(&mut m, 10, &code);
    m
}

/// Adversarial module declaring TWO linear memories (testing `wasm_multi_memory(false)` and
/// `ResourceLimiter::memories()` forwarding).
fn build_multi_memory_wasm() -> Vec<u8> {
    // 2 memories: mem0 (min=1), mem1 (min=1)
    let mem_sec = [2, 0x00, 1, 0x00, 1];
    assemble_test_wasm(None, &mem_sec, None, &[], &[0x41, 0x00])
}

/// Adversarial module declaring an oversized table (`initial_elems > 1024`).
fn build_oversized_table_init_wasm(initial_elems: u32) -> Vec<u8> {
    let mut table_sec = vec![1, 0x70, 0x00]; // 1 funcref table, min only
    push_uleb(&mut table_sec, initial_elems);
    let mem_sec = [1, 0x00, 2];
    assemble_test_wasm(Some(&table_sec), &mem_sec, None, &[], &[0x41, 0x00])
}

/// Adversarial module with a small initial table (1 elem) that attempts `table.grow(delta)`
/// at runtime and returns `Ok(0)` without trapping!
fn build_table_grow_oom_wasm(delta_elems: i32) -> Vec<u8> {
    let table_sec = [1, 0x70, 0x00, 1]; // 1 funcref table, min=1
    let mem_sec = [1, 0x00, 2];
    let mut body = Vec::new();
    body.extend_from_slice(&[0xD0, 0x70]); // ref.null funcref
    body.push(0x41); // i32.const delta_elems
    push_sleb(&mut body, delta_elems);
    body.extend_from_slice(&[0xFC, 0x0F, 0x00]); // table.grow 0
    body.push(0x1A); // drop
    body.extend_from_slice(&[0x41, 0x00]); // i32.const 0 (returns Ok(0) without trapping)
    assemble_test_wasm(Some(&table_sec), &mem_sec, None, &[], &body)
}

/// Emit instructions that write `out[0] = { worker_idx: local wi, status: 1, worker_id: wid[wi] }`
/// and return `1`. Assumes `local 5` is `$out`, `local 7` holds `wi`, `local 8` is i32 scratch,
/// and `local 9` is i64 scratch.
fn emit_write_out0_from_local_wi(body: &mut Vec<u8>) {
    // local 7 = local 7 % worker_count (at PlaceHeader + 4 = 0x1004)
    body.extend_from_slice(&[0x20, 7]); // local.get 7
    body.push(0x41);
    push_sleb(body, 0x1004);
    body.extend_from_slice(&[0x28, 2, 0]); // i32.load align=2 offset=0
    body.push(0x70); // i32.rem_u
    body.extend_from_slice(&[0x21, 7]); // local.set 7

    // local 9 (i64) = i64.load(col_wid + wi * 8), where col_wid is at PlaceHeader + 72 = 0x1048
    body.push(0x41);
    push_sleb(body, 0x1048);
    body.extend_from_slice(&[0x28, 2, 0]); // col_wid
    body.extend_from_slice(&[0x20, 7]); // wi
    body.extend_from_slice(&[0x41, 3, 0x74, 0x6A]); // << 3, i32.add
    body.extend_from_slice(&[0x29, 3, 0]); // i64.load align=3 offset=0
    body.extend_from_slice(&[0x21, 9]); // local.set 9

    // out[0].worker_idx = wi
    body.extend_from_slice(&[0x20, 5, 0x20, 7, 0x36, 2, 0]);
    // out[0].status = 1
    body.extend_from_slice(&[0x20, 5, 0x41, 1, 0x36, 2, 4]);
    // out[0].worker_id = wid
    body.extend_from_slice(&[0x20, 5, 0x20, 9, 0x37, 3, 8]);
    // return 1
    body.extend_from_slice(&[0x41, 1]);
}

/// Stateful module storing counters in `mem[0]` (`0..PLACE_HEADER_OFFSET`) and in tail memory
/// (`tail_offset` beyond `layout.end_off`). If either region leaks across calls, `wi` increments.
fn build_stateful_memory_poison_wasm(tail_offset: i32) -> Vec<u8> {
    let mem_sec = [1, 0x00, 2]; // 2 pages = 128 KiB
    let mut body = Vec::new();

    // local 7 = i32.load(0); i32.store(0, local 7 + 1)
    body.extend_from_slice(&[0x41, 0, 0x28, 2, 0, 0x21, 7]);
    body.extend_from_slice(&[0x41, 0, 0x20, 7, 0x41, 1, 0x6A, 0x36, 2, 0]);

    // local 8 = i32.load(tail_offset); i32.store(tail_offset, local 8 + 1)
    body.push(0x41);
    push_sleb(&mut body, tail_offset);
    body.extend_from_slice(&[0x28, 2, 0, 0x21, 8]);
    body.push(0x41);
    push_sleb(&mut body, tail_offset);
    body.extend_from_slice(&[0x20, 8, 0x41, 1, 0x6A, 0x36, 2, 0]);

    // local 7 = local 7 + local 8
    body.extend_from_slice(&[0x20, 7, 0x20, 8, 0x6A, 0x21, 7]);
    emit_write_out0_from_local_wi(&mut body);

    assemble_test_wasm(None, &mem_sec, None, &[(2, 0x7F), (1, 0x7E)], &body)
}

/// Stateful module storing a counter in `(global (mut i32) (i32.const 0))`.
fn build_stateful_mutable_global_wasm() -> Vec<u8> {
    let mem_sec = [1, 0x00, 2];
    // Global section: 1 global, i32 (0x7F), mut (0x01), i32.const 0 (0x41 0x00), end (0x0B)
    let global_sec = [1, 0x7F, 0x01, 0x41, 0x00, 0x0B];
    let mut body = Vec::new();
    // local 7 = global.get 0; global.set 0 (local 7 + 1)
    body.extend_from_slice(&[0x23, 0, 0x21, 7]);
    body.extend_from_slice(&[0x20, 7, 0x41, 1, 0x6A, 0x24, 0]);
    emit_write_out0_from_local_wi(&mut body);

    assemble_test_wasm(
        None,
        &mem_sec,
        Some(&global_sec),
        &[(2, 0x7F), (1, 0x7E)],
        &body,
    )
}

#[test]
fn c4_multi_memory_table_limits_and_fail_closed_fuel() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(2);
    table.upsert(make_worker_row(1, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Multi-memory Wasm module rejected at compile time by `wasm_multi_memory(false)`.
    let multi_mem = build_multi_memory_wasm();
    assert!(
        matches!(
            CompiledPlugin::compile("multi_mem", &multi_mem),
            Err(PluginError::CompileFailed(_))
        ),
        "shared engine must reject multi-memory modules"
    );

    // 2. Even on a custom engine with `wasm_multi_memory(true)`, forwarded
    //    `ResourceLimiter::memories()` (limit=1) rejects multi-memory instantiation!
    {
        let mut cfg = wasmtime::Config::new();
        cfg.consume_fuel(true);
        cfg.wasm_multi_memory(true);
        let engine = wasmtime::Engine::new(&cfg).expect("custom engine");
        let compiled = CompiledPlugin::compile_on_engine(engine, "multi_mem_custom", 1, &multi_mem)
            .expect("compiles on multi-memory engine");
        assert!(
            matches!(
                PluginInstance::instantiate(compiled, MAX_PLUGIN_MEMORY_BYTES, false),
                Err(PluginError::InstantiateFailed(_))
            ),
            "forwarded ResourceLimiter::memories() must reject 2-memory module"
        );
    }

    // 3. Oversized initial table (> 1024 elements) rejected at instantiation by `.table_elements(1024)`.
    let big_table = build_oversized_table_init_wasm(2048);
    let big_compiled = CompiledPlugin::compile("big_table", &big_table).expect("valid wasm");
    assert!(
        matches!(
            PluginInstance::instantiate(big_compiled, MAX_PLUGIN_MEMORY_BYTES, false),
            Err(PluginError::InstantiateFailed(_))
        ),
        "oversized table must fail instantiation under StoreLimits table_elements(1024)"
    );

    // 4. Runtime `table.grow(2048)` that returns `Ok(0)` without trapping is STILL caught via
    //    `table_growing` setting `memory_limit_denied = true` and falls back cleanly!
    let grow_table = build_table_grow_oom_wasm(2048);
    let host = PluginHost::with_compiled(
        PluginHostConfig::default(),
        CompiledPlugin::compile("table_grow_oom", &grow_table).expect("compile table_grow"),
    )
    .expect("instantiate small initial table");
    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(
        res.trace.batch_fallback_reason,
        FallbackReason::MemoryLimitExceeded
    );
    assert_eq!(res.decisions[0].worker_id, Some(1));

    // 5. Fail-closed fuel metering: engine with `consume_fuel(false)` must fail instantiation!
    {
        let mut cfg = wasmtime::Config::new();
        cfg.consume_fuel(false);
        let no_fuel_engine = wasmtime::Engine::new(&cfg).expect("no-fuel engine");
        let compiled = CompiledPlugin::compile_on_engine(
            no_fuel_engine,
            "pack_no_fuel",
            1,
            &build_pack_plugin_wasm(),
        )
        .expect("compile");
        assert!(
            matches!(
                PluginInstance::instantiate(compiled, MAX_PLUGIN_MEMORY_BYTES, false),
                Err(PluginError::EngineInit(_))
            ),
            "PluginInstance::instantiate must fail closed when engine lacks fuel metering"
        );
    }
}

#[test]
fn c4_pure_function_isolation_blocks_cross_call_memory_and_global_poisoning() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(3);
    table.upsert(make_worker_row(10, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.upsert(make_worker_row(20, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.upsert(make_worker_row(30, 1, 1, 10, 100, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let reservations = ReservationTracker::new(0);
    let reqs = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];

    // 1. Linear-memory poisoning in BOTH `0..PLACE_HEADER_OFFSET` (`mem[0]`) and tail past `end_off`
    //    (`0x1F000`, inside 2-page 128 KiB memory) must be zeroed between calls!
    let mem_poison =
        CompiledPlugin::compile("stateful_mem", &build_stateful_memory_poison_wasm(0x1F000))
            .expect("compile stateful_mem");
    assert!(!mem_poison.has_mutable_state());
    let host_mem =
        PluginHost::with_compiled(PluginHostConfig::default(), mem_poison).expect("host");
    for call in 0..5 {
        let res = host_mem.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(
            res.decisions[0].worker_id,
            Some(10),
            "call {call} leaked cross-call linear-memory state!"
        );
        assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    }

    // 2. Mutable Wasm global poisoning must be detected (`has_mutable_state() == true`) and
    //    reset cleanly across calls so pure-function isolation still holds!
    let global_poison =
        CompiledPlugin::compile("stateful_global", &build_stateful_mutable_global_wasm())
            .expect("compile stateful_global");
    assert!(
        global_poison.has_mutable_state(),
        "module with mutable global must be flagged as stateful"
    );
    let host_glob =
        PluginHost::with_compiled(PluginHostConfig::default(), global_poison).expect("host");
    for call in 0..5 {
        let res = host_glob.place_batch(&table, &reservations, &reqs, 0, now);
        assert_eq!(
            res.decisions[0].worker_id,
            Some(10),
            "call {call} leaked cross-call mutable global state!"
        );
        assert_eq!(res.decisions[0].fallback_reason, FallbackReason::None);
    }

    // 3. Hostile module returning `Ok(_)` with an invalid/draining worker triggers post-validation
    //    rejection AND resets the reused instance cleanly.
    table.set_draining(10, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let bypass = CompiledPlugin::compile("bypass_drain", &build_hostile_bypass_wasm(0, 10))
        .expect("compile");
    let host_bypass = PluginHost::with_compiled(PluginHostConfig::default(), bypass).expect("host");
    let res_b = host_bypass.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(res_b.trace.fallback_count, 1);
    assert_eq!(
        res_b.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::Draining)
    );
    assert!(matches!(res_b.decisions[0].worker_id, Some(20 | 30)));
}
