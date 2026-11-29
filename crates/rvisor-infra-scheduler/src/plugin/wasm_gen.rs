//! Pure-Rust WebAssembly binary generator for built-in (`pack`, `spread`) and
//! adversarial containment-test plugins (`infinite_loop`, `oom`, `hostile_bypass`).
//!
//! Avoids adding a `wat` / `wasm-encoder` external dependency while emitting real,
//! spec-compliant WebAssembly 1.0 MVP binaries validated and JIT-compiled by
//! `wasmtime::Module::new`.

use crate::filter::BuiltinPolicy;
use crate::plugin::abi::{
    ABI_EXCLUSION_LEN, ABI_OUT_LEN, ABI_REQUEST_LEN, ABI_RESERVATION_LEN, ABI_TRACE_LEN,
    NO_WORKER_IDX, PLACE_HEADER_OFFSET, PLUGIN_INITIAL_MEMORY_PAGES, PLUGIN_MAX_MEMORY_PAGES,
};
use crate::table::{REGION_FLAG_DRAINING, REGION_FLAG_HOST_ELIGIBLE};

const VALTYPE_I32: u8 = 0x7F;
const VALTYPE_I64: u8 = 0x7E;

fn push_u32_leb(out: &mut Vec<u8>, mut val: u32) {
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

fn push_i32_leb(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_i64_leb(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let byte = (val & 0x7F) as u8;
        val >>= 7;
        let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_section(module: &mut Vec<u8>, id: u8, payload: &[u8]) {
    module.push(id);
    push_u32_leb(module, payload.len() as u32);
    module.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_u32_leb(out, name.len() as u32);
    out.extend_from_slice(name.as_bytes());
}

/// Minimal WebAssembly 1.0 function body builder with typed instruction helpers.
struct FnBuilder {
    code: Vec<u8>,
}

impl FnBuilder {
    fn new() -> Self {
        Self {
            code: Vec::with_capacity(2048),
        }
    }

    fn unreachable(&mut self) {
        self.code.push(0x00);
    }
    fn block(&mut self) {
        self.code.extend_from_slice(&[0x02, 0x40]);
    }
    fn loop_(&mut self) {
        self.code.extend_from_slice(&[0x03, 0x40]);
    }
    fn if_(&mut self) {
        self.code.extend_from_slice(&[0x04, 0x40]);
    }
    fn else_(&mut self) {
        self.code.push(0x05);
    }
    fn end(&mut self) {
        self.code.push(0x0B);
    }
    fn br(&mut self, depth: u32) {
        self.code.push(0x0C);
        push_u32_leb(&mut self.code, depth);
    }
    fn br_if(&mut self, depth: u32) {
        self.code.push(0x0D);
        push_u32_leb(&mut self.code, depth);
    }
    fn local_get(&mut self, idx: u32) {
        self.code.push(0x20);
        push_u32_leb(&mut self.code, idx);
    }
    fn local_set(&mut self, idx: u32) {
        self.code.push(0x21);
        push_u32_leb(&mut self.code, idx);
    }
    fn local_tee(&mut self, idx: u32) {
        self.code.push(0x22);
        push_u32_leb(&mut self.code, idx);
    }
    fn i32_load(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x28);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    fn i64_load(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x29);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    fn i32_store(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x36);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    fn i64_store(&mut self, align_pow2: u32, offset: u32) {
        self.code.push(0x37);
        push_u32_leb(&mut self.code, align_pow2);
        push_u32_leb(&mut self.code, offset);
    }
    fn memory_grow(&mut self) {
        self.code.extend_from_slice(&[0x40, 0x00]);
    }
    fn i32_const(&mut self, val: i32) {
        self.code.push(0x41);
        push_i32_leb(&mut self.code, val);
    }
    fn i64_const(&mut self, val: i64) {
        self.code.push(0x42);
        push_i64_leb(&mut self.code, val);
    }
    fn i32_eqz(&mut self) {
        self.code.push(0x45);
    }
    fn i32_eq(&mut self) {
        self.code.push(0x46);
    }
    fn i32_ne(&mut self) {
        self.code.push(0x47);
    }
    fn i32_lt_u(&mut self) {
        self.code.push(0x49);
    }
    fn i32_gt_u(&mut self) {
        self.code.push(0x4B);
    }
    fn i32_ge_u(&mut self) {
        self.code.push(0x4F);
    }
    fn i64_eqz(&mut self) {
        self.code.push(0x50);
    }
    fn i64_eq(&mut self) {
        self.code.push(0x51);
    }
    fn i64_lt_u(&mut self) {
        self.code.push(0x54);
    }
    fn i64_gt_s(&mut self) {
        self.code.push(0x55);
    }
    fn i64_gt_u(&mut self) {
        self.code.push(0x56);
    }
    fn i32_add(&mut self) {
        self.code.push(0x6A);
    }
    fn i32_sub(&mut self) {
        self.code.push(0x6B);
    }
    fn i32_mul(&mut self) {
        self.code.push(0x6C);
    }
    fn i32_and(&mut self) {
        self.code.push(0x71);
    }
    fn i32_shl(&mut self) {
        self.code.push(0x74);
    }
    fn i32_shr_u(&mut self) {
        self.code.push(0x76);
    }
    fn i64_add(&mut self) {
        self.code.push(0x7C);
    }
    fn i64_sub(&mut self) {
        self.code.push(0x7D);
    }
    fn i64_mul(&mut self) {
        self.code.push(0x7E);
    }
    fn i64_div_u(&mut self) {
        self.code.push(0x80);
    }
    fn i64_rem_u(&mut self) {
        self.code.push(0x82);
    }
    fn i64_and(&mut self) {
        self.code.push(0x83);
    }
    fn i64_or(&mut self) {
        self.code.push(0x84);
    }
    fn i64_xor(&mut self) {
        self.code.push(0x85);
    }
    fn i64_shl(&mut self) {
        self.code.push(0x86);
    }
    fn i64_shr_u(&mut self) {
        self.code.push(0x88);
    }
    fn i32_wrap_i64(&mut self) {
        self.code.push(0xA7);
    }
    fn i64_extend_i32_u(&mut self) {
        self.code.push(0xAD);
    }
}

/// Assemble a complete WebAssembly module exporting `"memory"` and
/// `place(requests, workers, reserved, excluded, seed, out, trace) -> i32`.
fn assemble_place_module(
    init_pages: u32,
    max_pages: Option<u32>,
    local_groups: &[(u32, u8)],
    body_instructions: &[u8],
) -> Vec<u8> {
    let mut module = Vec::with_capacity(body_instructions.len() + 128);
    // Magic + version 1
    module.extend_from_slice(b"\0asm\x01\x00\x00\x00");

    // Section 1: Type section — 1 func type: (i32, i32, i32, i32, i64, i32, i32) -> (i32)
    let type_sec = [
        1u8,  // 1 type
        0x60, // func
        7,    // 7 params
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I32,
        VALTYPE_I64,
        VALTYPE_I32,
        VALTYPE_I32,
        1, // 1 result
        VALTYPE_I32,
    ];
    push_section(&mut module, 1, &type_sec);

    // Section 3: Function section — func 0 uses type 0
    push_section(&mut module, 3, &[1, 0]);

    // Section 5: Memory section — 1 memory
    let mut mem_sec = Vec::new();
    push_u32_leb(&mut mem_sec, 1);
    if let Some(max) = max_pages {
        mem_sec.push(0x01); // has max
        push_u32_leb(&mut mem_sec, init_pages);
        push_u32_leb(&mut mem_sec, max);
    } else {
        mem_sec.push(0x00); // unbounded (host StoreLimits still enforces 4 MiB!)
        push_u32_leb(&mut mem_sec, init_pages);
    }
    push_section(&mut module, 5, &mem_sec);

    // Section 7: Export section — export "memory" (mem 0) and "place" (func 0)
    let mut exp_sec = Vec::new();
    push_u32_leb(&mut exp_sec, 2);
    push_name(&mut exp_sec, "memory");
    exp_sec.push(0x02); // memory
    push_u32_leb(&mut exp_sec, 0);
    push_name(&mut exp_sec, "place");
    exp_sec.push(0x00); // func
    push_u32_leb(&mut exp_sec, 0);
    push_section(&mut module, 7, &exp_sec);

    // Section 10: Code section — 1 function body
    let mut func_body = Vec::with_capacity(body_instructions.len() + 32);
    push_u32_leb(&mut func_body, local_groups.len() as u32);
    for &(count, ty) in local_groups {
        push_u32_leb(&mut func_body, count);
        func_body.push(ty);
    }
    func_body.extend_from_slice(body_instructions);
    func_body.push(0x0B); // function end

    let mut code_sec = Vec::with_capacity(func_body.len() + 8);
    push_u32_leb(&mut code_sec, 1);
    push_u32_leb(&mut code_sec, func_body.len() as u32);
    code_sec.extend_from_slice(&func_body);
    push_section(&mut module, 10, &code_sec);

    module
}

/// Build the compiled WebAssembly binary for the built-in `pack` placement plugin.
///
/// Bin-packs onto the fullest eligible worker matching sticky affinity (`worker > VPC > AZ > region`)
/// and job tier (`JobTier::OnDemand` excludes reclaimable; `JobTier::Spot` prefers reclaimable).
pub fn build_pack_plugin_wasm() -> Vec<u8> {
    build_policy_plugin_wasm(BuiltinPolicy::Pack)
}

/// Build the compiled WebAssembly binary for the built-in `spread` placement plugin.
///
/// Spreads onto the emptiest eligible worker matching sticky affinity (`worker > VPC > AZ > region`)
/// and job tier (`JobTier::OnDemand` excludes reclaimable; `JobTier::Spot` prefers reclaimable).
pub fn build_spread_plugin_wasm() -> Vec<u8> {
    build_policy_plugin_wasm(BuiltinPolicy::Spread)
}

/// Build a valid WebAssembly plugin implementing either `Pack` or `Spread` with exact
/// bit-for-bit parity with [`crate::filter::compute_placement_score`].
fn build_policy_plugin_wasm(policy: BuiltinPolicy) -> Vec<u8> {
    // Parameters (locals 0..=6):
    const P_REQUESTS: u32 = 0;
    const _P_WORKERS: u32 = 1;
    const P_RESERVED: u32 = 2;
    const P_EXCLUDED: u32 = 3;
    const P_SEED: u32 = 4; // i64
    const P_OUT: u32 = 5;
    const P_TRACE: u32 = 6;

    // Additional i32 locals (7..=54): 48 i32 locals
    const L_W: u32 = 7;
    const L_B: u32 = 8;
    const L_R: u32 = 9;
    const L_SAMPLE_K: u32 = 10;
    const L_TRACE_EN: u32 = 11;
    const L_COL_FREE_CPU: u32 = 12;
    const L_COL_FREE_MEM: u32 = 13;
    const L_COL_ACTIVE: u32 = 14;
    const L_COL_TOT_CPU: u32 = 15;
    const L_COL_TOT_MEM: u32 = 16;
    const L_COL_SHAPE: u32 = 17;
    const L_COL_VPC: u32 = 18;
    const L_COL_AZ: u32 = 19;
    const L_COL_RFLAGS: u32 = 20;
    const L_COL_WID: u32 = 21;

    const L_I: u32 = 22;
    const L_PTR: u32 = 23;
    const L_WI: u32 = 24;
    const L_OFF4: u32 = 25;
    const L_TMP: u32 = 26;
    const L_TMP2: u32 = 27;
    const L_PLACED: u32 = 28;

    const L_REQ_CPU: u32 = 29;
    const L_REQ_MEM: u32 = 30;
    const L_REQ_SHAPE: u32 = 31;
    const L_PREF_WI: u32 = 32;
    const L_PREF_VPC: u32 = 33;
    const L_PREF_AZ: u32 = 34;
    const L_PREF_REG: u32 = 35;
    const L_IS_SPOT: u32 = 36;
    const L_REG_PIN: u32 = 37;
    const L_EXCL_START: u32 = 38;
    const L_EXCL_END: u32 = 39;

    const L_USE_SAMPLE: u32 = 40;
    const L_TOTAL_ITERS: u32 = 41;
    const L_ITER: u32 = 42;
    const L_BEST_WI: u32 = 43;
    const L_BEST_AFF: u32 = 44;
    const L_CHECKED: u32 = 45;
    const L_REJ_FILTER: u32 = 46;
    const L_REJ_CAP: u32 = 47;
    const L_RF: u32 = 48;
    const L_RECLAIMABLE: u32 = 49;
    const L_W_FREE_CPU: u32 = 50;
    const L_W_FREE_MEM: u32 = 51;
    const L_AFF: u32 = 52;
    const L_EI: u32 = 53;
    const L_EXCL_HIT: u32 = 54;

    // Additional i64 locals (55..=64): 10 i64 locals
    const L_RNG: u32 = 55;
    const L_BEST_SCORE: u32 = 56;
    const L_BEST_WID: u32 = 57;
    const L_SCORE: u32 = 58;
    const L_WID: u32 = 59;
    const L_CPU_PPM: u32 = 60;
    const L_MEM_PPM: u32 = 61;
    const L_AVG_REM: u32 = 62;
    const L_Z: u32 = 63;
    const L_ACTIVE64: u32 = 64;

    const NUM_I32_LOCALS: u32 = 48; // 7..=54
    const NUM_I64_LOCALS: u32 = 10; // 55..=64

    let mut b = FnBuilder::new();
    let hdr = PLACE_HEADER_OFFSET as i32;

    // 1. Load PlaceHeader fields into locals.
    for &(offset, local) in &[
        (4u32, L_W),
        (8, L_B),
        (12, L_R),
        (20, L_SAMPLE_K),
        (24, L_TRACE_EN),
        (32, L_COL_FREE_CPU),
        (36, L_COL_FREE_MEM),
        (40, L_COL_ACTIVE),
        (44, L_COL_TOT_CPU),
        (48, L_COL_TOT_MEM),
        (52, L_COL_SHAPE),
        (56, L_COL_VPC),
        (60, L_COL_AZ),
        (68, L_COL_RFLAGS),
        (72, L_COL_WID),
    ] {
        b.i32_const(hdr);
        b.i32_load(2, offset);
        b.local_set(local);
    }

    // 2. Subtract unreflected reservations `0..R` from scratch worker capacity columns.
    b.i32_const(0);
    b.local_set(L_I);
    b.block();
    b.loop_();
    {
        // if i >= R { break }
        b.local_get(L_I);
        b.local_get(L_R);
        b.i32_ge_u();
        b.br_if(1);

        // ptr = $reserved + i * 16
        b.local_get(P_RESERVED);
        b.local_get(L_I);
        b.i32_const(ABI_RESERVATION_LEN as i32);
        b.i32_mul();
        b.i32_add();
        b.local_tee(L_PTR);

        // wi = reserved[i].worker_idx
        b.i32_load(2, 0);
        b.local_tee(L_WI);
        b.local_get(L_W);
        b.i32_lt_u();
        b.if_();
        {
            b.local_get(L_WI);
            b.i32_const(2);
            b.i32_shl();
            b.local_set(L_OFF4);

            // saturating_sub free_cpu[wi] -= res.cpu_millis
            b.local_get(L_COL_FREE_CPU);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.i32_load(2, 0);
            b.local_set(L_W_FREE_CPU);

            b.local_get(L_PTR);
            b.i32_load(2, 4);
            b.local_set(L_TMP2);

            b.local_get(L_TMP);
            b.local_get(L_W_FREE_CPU);
            b.local_get(L_TMP2);
            b.i32_gt_u();
            b.if_();
            {
                b.local_get(L_W_FREE_CPU);
                b.local_get(L_TMP2);
                b.i32_sub();
                b.local_set(L_W_FREE_CPU);
            }
            b.else_();
            {
                b.i32_const(0);
                b.local_set(L_W_FREE_CPU);
            }
            b.end();
            b.local_get(L_W_FREE_CPU);
            b.i32_store(2, 0);

            // saturating_sub free_mem[wi] -= res.memory_mib
            b.local_get(L_COL_FREE_MEM);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.i32_load(2, 0);
            b.local_set(L_W_FREE_MEM);

            b.local_get(L_PTR);
            b.i32_load(2, 8);
            b.local_set(L_TMP2);

            b.local_get(L_TMP);
            b.local_get(L_W_FREE_MEM);
            b.local_get(L_TMP2);
            b.i32_gt_u();
            b.if_();
            {
                b.local_get(L_W_FREE_MEM);
                b.local_get(L_TMP2);
                b.i32_sub();
                b.local_set(L_W_FREE_MEM);
            }
            b.else_();
            {
                b.i32_const(0);
                b.local_set(L_W_FREE_MEM);
            }
            b.end();
            b.local_get(L_W_FREE_MEM);
            b.i32_store(2, 0);

            // active_jobs[wi] += res.active_jobs
            b.local_get(L_COL_ACTIVE);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.local_get(L_TMP);
            b.i32_load(2, 0);
            b.local_get(L_PTR);
            b.i32_load(2, 12);
            b.i32_add();
            b.i32_store(2, 0);
        }
        b.end();

        b.local_get(L_I);
        b.i32_const(1);
        b.i32_add();
        b.local_set(L_I);
        b.br(0);
    }
    b.end();
    b.end();

    // 3. Seed PRNG (`rng = if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed }`).
    b.local_get(P_SEED);
    b.i64_eqz();
    b.if_();
    {
        b.i64_const(0x9E37_79B9_7F4A_7C15u64 as i64);
        b.local_set(L_RNG);
    }
    b.else_();
    {
        b.local_get(P_SEED);
        b.local_set(L_RNG);
    }
    b.end();

    // Determine whether to sample (`use_sample = sample_k > 0 && sample_k < W`).
    b.i32_const(0);
    b.local_set(L_USE_SAMPLE);
    b.local_get(L_SAMPLE_K);
    b.if_();
    {
        b.local_get(L_SAMPLE_K);
        b.local_get(L_W);
        b.i32_lt_u();
        b.if_();
        {
            b.i32_const(1);
            b.local_set(L_USE_SAMPLE);
        }
        b.end();
    }
    b.end();

    b.i32_const(0);
    b.local_set(L_PLACED);

    // 4. Outer loop over requests `i = 0..B`.
    b.i32_const(0);
    b.local_set(L_I);
    b.block();
    b.loop_();
    {
        b.local_get(L_I);
        b.local_get(L_B);
        b.i32_ge_u();
        b.br_if(1);

        // req_ptr = $requests + i * 40
        b.local_get(P_REQUESTS);
        b.local_get(L_I);
        b.i32_const(ABI_REQUEST_LEN as i32);
        b.i32_mul();
        b.i32_add();
        b.local_set(L_PTR);

        // Load request fields
        b.local_get(L_PTR);
        b.i32_load(2, 0);
        b.local_set(L_REQ_CPU);

        b.local_get(L_PTR);
        b.i32_load(2, 4);
        b.local_set(L_REQ_MEM);

        b.local_get(L_PTR);
        b.i32_load(2, 8);
        b.local_set(L_REQ_SHAPE);

        b.local_get(L_PTR);
        b.i32_load(2, 12);
        b.local_set(L_PREF_WI);

        b.local_get(L_PTR);
        b.i32_load(2, 16);
        b.local_set(L_PREF_VPC);

        b.local_get(L_PTR);
        b.i32_load(2, 20);
        b.local_set(L_PREF_AZ);

        // pref_region_flags
        b.local_get(L_PTR);
        b.i32_load(2, 24);
        b.local_tee(L_TMP);
        b.i32_const(0xFFFF);
        b.i32_and();
        b.local_set(L_PREF_REG);

        b.local_get(L_TMP);
        b.i32_const(16);
        b.i32_shr_u();
        b.i32_const(1);
        b.i32_and();
        b.local_set(L_IS_SPOT);

        b.local_get(L_TMP);
        b.i32_const(17);
        b.i32_shr_u();
        b.i32_const(1);
        b.i32_and();
        b.local_set(L_REG_PIN);

        // excluded slice [excl_start .. excl_end]
        b.local_get(L_PTR);
        b.i32_load(2, 28);
        b.local_tee(L_EXCL_START);
        b.local_get(L_PTR);
        b.i32_load(2, 32);
        b.i32_add();
        b.local_set(L_EXCL_END);

        // Reset per-request best trackers & counters
        b.i64_const(-1);
        b.local_set(L_BEST_SCORE);
        b.i32_const(NO_WORKER_IDX as i32);
        b.local_set(L_BEST_WI);
        b.i64_const(0);
        b.local_set(L_BEST_WID);
        b.i32_const(0);
        b.local_set(L_BEST_AFF);
        b.i32_const(0);
        b.local_set(L_CHECKED);
        b.i32_const(0);
        b.local_set(L_REJ_FILTER);
        b.i32_const(0);
        b.local_set(L_REJ_CAP);

        // total_iters = if use_sample { sample_k + (pref_wi < W ? 1 : 0) } else { W }
        b.local_get(L_USE_SAMPLE);
        b.if_();
        {
            b.local_get(L_SAMPLE_K);
            b.local_get(L_PREF_WI);
            b.local_get(L_W);
            b.i32_lt_u();
            b.i32_add();
            b.local_set(L_TOTAL_ITERS);
        }
        b.else_();
        {
            b.local_get(L_W);
            b.local_set(L_TOTAL_ITERS);
        }
        b.end();

        // 5. Inner candidate loop `iter = 0..total_iters`.
        b.i32_const(0);
        b.local_set(L_ITER);
        b.block();
        b.loop_();
        {
            b.local_get(L_ITER);
            b.local_get(L_TOTAL_ITERS);
            b.i32_ge_u();
            b.br_if(1);

            // Pick candidate worker index `wi`
            b.local_get(L_USE_SAMPLE);
            b.if_();
            {
                // If iter == 0 && pref_wi < W: sticky fast-path
                b.local_get(L_ITER);
                b.i32_eqz();
                b.local_get(L_PREF_WI);
                b.local_get(L_W);
                b.i32_lt_u();
                b.i32_and();
                b.if_();
                {
                    b.local_get(L_PREF_WI);
                    b.local_set(L_WI);
                }
                b.else_();
                {
                    // xorshift64* PRNG
                    b.local_get(L_RNG);
                    b.local_get(L_RNG);
                    b.i64_const(12);
                    b.i64_shr_u();
                    b.i64_xor();
                    b.local_tee(L_RNG);
                    b.local_get(L_RNG);
                    b.i64_const(25);
                    b.i64_shl();
                    b.i64_xor();
                    b.local_tee(L_RNG);
                    b.local_get(L_RNG);
                    b.i64_const(27);
                    b.i64_shr_u();
                    b.i64_xor();
                    b.local_tee(L_RNG);
                    b.i64_const(0x2545_F491_4F6C_DD1Du64 as i64);
                    b.i64_mul();
                    b.local_get(L_W);
                    b.i64_extend_i32_u();
                    b.i64_rem_u();
                    b.i32_wrap_i64();
                    b.local_set(L_WI);
                }
                b.end();
            }
            b.else_();
            {
                b.local_get(L_ITER);
                b.local_set(L_WI);
            }
            b.end();

            // checked += 1
            b.local_get(L_CHECKED);
            b.i32_const(1);
            b.i32_add();
            b.local_set(L_CHECKED);

            // Evaluate candidate inside a block so `br 0` jumps straight to `iter += 1`.
            b.block();
            {
                b.local_get(L_WI);
                b.i32_const(2);
                b.i32_shl();
                b.local_set(L_OFF4);

                // rf = region_flags[wi]
                b.local_get(L_COL_RFLAGS);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.local_set(L_RF);

                // Must have HOST_ELIGIBLE bit set and DRAINING bit clear
                b.local_get(L_RF);
                b.i32_const((REGION_FLAG_HOST_ELIGIBLE | REGION_FLAG_DRAINING) as i32);
                b.i32_and();
                b.i32_const(REGION_FLAG_HOST_ELIGIBLE as i32);
                b.i32_ne();
                b.if_();
                {
                    b.local_get(L_REJ_FILTER);
                    b.i32_const(1);
                    b.i32_add();
                    b.local_set(L_REJ_FILTER);
                    b.br(1); // break candidate block
                }
                b.end();

                // reclaimable = (rf >> 16) & 1
                b.local_get(L_RF);
                b.i32_const(16);
                b.i32_shr_u();
                b.i32_const(1);
                b.i32_and();
                b.local_set(L_RECLAIMABLE);

                // Strict job tier: OnDemand (is_spot == 0) excludes reclaimable
                b.local_get(L_IS_SPOT);
                b.i32_eqz();
                b.local_get(L_RECLAIMABLE);
                b.i32_and();
                b.if_();
                {
                    b.local_get(L_REJ_FILTER);
                    b.i32_const(1);
                    b.i32_add();
                    b.local_set(L_REJ_FILTER);
                    b.br(1);
                }
                b.end();

                // Region pin check
                b.local_get(L_REG_PIN);
                b.if_();
                {
                    b.local_get(L_PREF_REG);
                    b.if_();
                    {
                        b.local_get(L_RF);
                        b.i32_const(0xFFFF);
                        b.i32_and();
                        b.local_get(L_PREF_REG);
                        b.i32_ne();
                        b.if_();
                        {
                            b.local_get(L_REJ_FILTER);
                            b.i32_const(1);
                            b.i32_add();
                            b.local_set(L_REJ_FILTER);
                            b.br(3);
                        }
                        b.end();
                    }
                    b.end();
                }
                b.end();

                // Shape class match when non-zero
                b.local_get(L_REQ_SHAPE);
                b.if_();
                {
                    b.local_get(L_COL_SHAPE);
                    b.local_get(L_OFF4);
                    b.i32_add();
                    b.i32_load(2, 0);
                    b.local_get(L_REQ_SHAPE);
                    b.i32_ne();
                    b.if_();
                    {
                        b.local_get(L_REJ_FILTER);
                        b.i32_const(1);
                        b.i32_add();
                        b.local_set(L_REJ_FILTER);
                        b.br(2);
                    }
                    b.end();
                }
                b.end();

                // Refusal exclusion check `[excl_start .. excl_end]`
                b.local_get(L_EXCL_START);
                b.local_get(L_EXCL_END);
                b.i32_lt_u();
                b.if_();
                {
                    b.i32_const(0);
                    b.local_set(L_EXCL_HIT);
                    b.local_get(L_EXCL_START);
                    b.local_set(L_EI);
                    b.block();
                    b.loop_();
                    {
                        b.local_get(L_EI);
                        b.local_get(L_EXCL_END);
                        b.i32_ge_u();
                        b.br_if(1);

                        b.local_get(P_EXCLUDED);
                        b.local_get(L_EI);
                        b.i32_const(ABI_EXCLUSION_LEN as i32);
                        b.i32_mul();
                        b.i32_add();
                        b.i32_load(2, 4); // worker_idx
                        b.local_get(L_WI);
                        b.i32_eq();
                        b.if_();
                        {
                            b.i32_const(1);
                            b.local_set(L_EXCL_HIT);
                            b.br(2);
                        }
                        b.end();

                        b.local_get(L_EI);
                        b.i32_const(1);
                        b.i32_add();
                        b.local_set(L_EI);
                        b.br(0);
                    }
                    b.end();
                    b.end();

                    b.local_get(L_EXCL_HIT);
                    b.if_();
                    {
                        b.local_get(L_REJ_FILTER);
                        b.i32_const(1);
                        b.i32_add();
                        b.local_set(L_REJ_FILTER);
                        b.br(2);
                    }
                    b.end();
                }
                b.end();

                // Capacity check
                b.local_get(L_COL_FREE_CPU);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.local_tee(L_W_FREE_CPU);
                b.local_get(L_REQ_CPU);
                b.i32_lt_u();
                b.if_();
                {
                    b.local_get(L_REJ_CAP);
                    b.i32_const(1);
                    b.i32_add();
                    b.local_set(L_REJ_CAP);
                    b.br(1);
                }
                b.end();

                b.local_get(L_COL_FREE_MEM);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.local_tee(L_W_FREE_MEM);
                b.local_get(L_REQ_MEM);
                b.i32_lt_u();
                b.if_();
                {
                    b.local_get(L_REJ_CAP);
                    b.i32_const(1);
                    b.i32_add();
                    b.local_set(L_REJ_CAP);
                    b.br(1);
                }
                b.end();

                // Sticky restore affinity classification: worker(4) > VPC(3) > AZ(2) > region(1) > none(0)
                b.local_get(L_WI);
                b.local_get(L_PREF_WI);
                b.i32_eq();
                b.if_();
                {
                    b.i32_const(4);
                    b.local_set(L_AFF);
                }
                b.else_();
                {
                    b.local_get(L_PREF_VPC);
                    b.i32_const(0);
                    b.i32_ne();
                    b.local_get(L_COL_VPC);
                    b.local_get(L_OFF4);
                    b.i32_add();
                    b.i32_load(2, 0);
                    b.local_get(L_PREF_VPC);
                    b.i32_eq();
                    b.i32_and();
                    b.if_();
                    {
                        b.i32_const(3);
                        b.local_set(L_AFF);
                    }
                    b.else_();
                    {
                        b.local_get(L_PREF_AZ);
                        b.i32_const(0);
                        b.i32_ne();
                        b.local_get(L_COL_AZ);
                        b.local_get(L_OFF4);
                        b.i32_add();
                        b.i32_load(2, 0);
                        b.local_get(L_PREF_AZ);
                        b.i32_eq();
                        b.i32_and();
                        b.if_();
                        {
                            b.i32_const(2);
                            b.local_set(L_AFF);
                        }
                        b.else_();
                        {
                            b.local_get(L_PREF_REG);
                            b.i32_const(0);
                            b.i32_ne();
                            b.local_get(L_RF);
                            b.i32_const(0xFFFF);
                            b.i32_and();
                            b.local_get(L_PREF_REG);
                            b.i32_eq();
                            b.i32_and();
                            b.if_();
                            {
                                b.i32_const(1);
                                b.local_set(L_AFF);
                            }
                            b.else_();
                            {
                                b.i32_const(0);
                                b.local_set(L_AFF);
                            }
                            b.end();
                        }
                        b.end();
                    }
                    b.end();
                }
                b.end();

                // cpu_ppm = if total_cpu > 0 { ((free_cpu - req_cpu) * 1_000_000) / total_cpu } else { 0 }
                b.local_get(L_COL_TOT_CPU);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.local_tee(L_TMP);
                b.if_();
                {
                    b.local_get(L_W_FREE_CPU);
                    b.local_get(L_REQ_CPU);
                    b.i32_sub();
                    b.i64_extend_i32_u();
                    b.i64_const(1_000_000);
                    b.i64_mul();
                    b.local_get(L_TMP);
                    b.i64_extend_i32_u();
                    b.i64_div_u();
                    b.local_set(L_CPU_PPM);
                }
                b.else_();
                {
                    b.i64_const(0);
                    b.local_set(L_CPU_PPM);
                }
                b.end();

                // mem_ppm = if total_mem > 0 { ((free_mem - req_mem) * 1_000_000) / total_mem } else { 0 }
                b.local_get(L_COL_TOT_MEM);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.local_tee(L_TMP);
                b.if_();
                {
                    b.local_get(L_W_FREE_MEM);
                    b.local_get(L_REQ_MEM);
                    b.i32_sub();
                    b.i64_extend_i32_u();
                    b.i64_const(1_000_000);
                    b.i64_mul();
                    b.local_get(L_TMP);
                    b.i64_extend_i32_u();
                    b.i64_div_u();
                    b.local_set(L_MEM_PPM);
                }
                b.else_();
                {
                    b.i64_const(0);
                    b.local_set(L_MEM_PPM);
                }
                b.end();

                // avg_rem = min((cpu_ppm + mem_ppm) >> 1, 1_000_000)
                b.local_get(L_CPU_PPM);
                b.local_get(L_MEM_PPM);
                b.i64_add();
                b.i64_const(1);
                b.i64_shr_u();
                b.local_tee(L_AVG_REM);
                b.i64_const(1_000_000);
                b.i64_gt_u();
                b.if_();
                {
                    b.i64_const(1_000_000);
                    b.local_set(L_AVG_REM);
                }
                b.end();

                // active64 = min(active_jobs[wi], 65_535)
                b.local_get(L_COL_ACTIVE);
                b.local_get(L_OFF4);
                b.i32_add();
                b.i32_load(2, 0);
                b.i64_extend_i32_u();
                b.local_tee(L_ACTIVE64);
                b.i64_const(65_535);
                b.i64_gt_u();
                b.if_();
                {
                    b.i64_const(65_535);
                    b.local_set(L_ACTIVE64);
                }
                b.end();

                // Load worker_id[wi]
                b.local_get(L_COL_WID);
                b.local_get(L_WI);
                b.i32_const(3);
                b.i32_shl();
                b.i32_add();
                b.i64_load(3, 0);
                b.local_set(L_WID);

                // Compute deterministic 18-bit tie-breaker into L_Z
                b.local_get(P_SEED);
                b.i64_eqz();
                b.if_();
                {
                    b.local_get(L_WID);
                    b.i64_const(262_143);
                    b.i64_gt_u();
                    b.if_();
                    {
                        b.i64_const(0);
                        b.local_set(L_Z);
                    }
                    b.else_();
                    {
                        b.i64_const(262_143);
                        b.local_get(L_WID);
                        b.i64_sub();
                        b.local_set(L_Z);
                    }
                    b.end();
                }
                b.else_();
                {
                    // SplitMix64(seed ^ wid ^ (req_idx * 0x9E37_79B9_7F4A_7C15)) & 0x3_FFFF
                    b.local_get(P_SEED);
                    b.local_get(L_WID);
                    b.i64_xor();
                    b.local_get(L_I);
                    b.i64_extend_i32_u();
                    b.i64_const(0x9E37_79B9_7F4A_7C15u64 as i64);
                    b.i64_mul();
                    b.i64_xor();
                    b.local_tee(L_Z);

                    b.local_get(L_Z);
                    b.i64_const(30);
                    b.i64_shr_u();
                    b.i64_xor();
                    b.i64_const(0xBF58_476D_1CE4_E5B9u64 as i64);
                    b.i64_mul();
                    b.local_tee(L_Z);

                    b.local_get(L_Z);
                    b.i64_const(27);
                    b.i64_shr_u();
                    b.i64_xor();
                    b.i64_const(0x94D0_49BB_1331_11EBu64 as i64);
                    b.i64_mul();
                    b.local_tee(L_Z);

                    b.local_get(L_Z);
                    b.i64_const(31);
                    b.i64_shr_u();
                    b.i64_xor();
                    b.i64_const(0x3_FFFF);
                    b.i64_and();
                    b.local_set(L_Z);
                }
                b.end();

                // Pack score = (aff << 56) | (spot_pref << 55) | (util_primary << 34) | (active_sec << 18) | tie
                b.local_get(L_AFF);
                b.i64_extend_i32_u();
                b.i64_const(56);
                b.i64_shl();

                b.local_get(L_IS_SPOT);
                b.local_get(L_RECLAIMABLE);
                b.i32_and();
                b.i64_extend_i32_u();
                b.i64_const(55);
                b.i64_shl();
                b.i64_or();

                match policy {
                    BuiltinPolicy::Pack => {
                        // util_primary = 1_000_000 - avg_rem
                        b.i64_const(1_000_000);
                        b.local_get(L_AVG_REM);
                        b.i64_sub();
                        b.i64_const(34);
                        b.i64_shl();
                        b.i64_or();
                        // active_secondary = active64 (higher wins)
                        b.local_get(L_ACTIVE64);
                        b.i64_const(18);
                        b.i64_shl();
                        b.i64_or();
                    }
                    BuiltinPolicy::Spread => {
                        // util_primary = avg_rem
                        b.local_get(L_AVG_REM);
                        b.i64_const(34);
                        b.i64_shl();
                        b.i64_or();
                        // active_secondary = 65_535 - active64 (fewer active wins)
                        b.i64_const(65_535);
                        b.local_get(L_ACTIVE64);
                        b.i64_sub();
                        b.i64_const(18);
                        b.i64_shl();
                        b.i64_or();
                    }
                }

                b.local_get(L_Z);
                b.i64_or();
                b.local_set(L_SCORE);

                // Better if `score > best_score` OR (`score == best_score && seed == 0 && wid < best_wid`)
                b.local_get(L_SCORE);
                b.local_get(L_BEST_SCORE);
                b.i64_gt_s();
                b.if_();
                {
                    b.local_get(L_SCORE);
                    b.local_set(L_BEST_SCORE);
                    b.local_get(L_WI);
                    b.local_set(L_BEST_WI);
                    b.local_get(L_WID);
                    b.local_set(L_BEST_WID);
                    b.local_get(L_AFF);
                    b.local_set(L_BEST_AFF);
                }
                b.else_();
                {
                    b.local_get(L_SCORE);
                    b.local_get(L_BEST_SCORE);
                    b.i64_eq();
                    b.local_get(P_SEED);
                    b.i64_eqz();
                    b.i32_and();
                    b.local_get(L_WID);
                    b.local_get(L_BEST_WID);
                    b.i64_lt_u();
                    b.i32_and();
                    b.if_();
                    {
                        b.local_get(L_WI);
                        b.local_set(L_BEST_WI);
                        b.local_get(L_WID);
                        b.local_set(L_BEST_WID);
                        b.local_get(L_AFF);
                        b.local_set(L_BEST_AFF);
                    }
                    b.end();
                }
                b.end();
            }
            b.end(); // candidate block

            b.local_get(L_ITER);
            b.i32_const(1);
            b.i32_add();
            b.local_set(L_ITER);
            b.br(0);
        }
        b.end(); // inner loop
        b.end(); // inner block

        // 6. Write output and update scratch capacity in place for subsequent requests in batch.
        b.local_get(P_OUT);
        b.local_get(L_I);
        b.i32_const(ABI_OUT_LEN as i32);
        b.i32_mul();
        b.i32_add();
        b.local_set(L_PTR);

        b.local_get(L_BEST_WI);
        b.i32_const(NO_WORKER_IDX as i32);
        b.i32_ne();
        b.if_();
        {
            b.local_get(L_BEST_WI);
            b.i32_const(2);
            b.i32_shl();
            b.local_set(L_OFF4);

            // free_cpu[best_wi] -= req_cpu
            b.local_get(L_COL_FREE_CPU);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.local_get(L_TMP);
            b.i32_load(2, 0);
            b.local_get(L_REQ_CPU);
            b.i32_sub();
            b.i32_store(2, 0);

            // free_mem[best_wi] -= req_mem
            b.local_get(L_COL_FREE_MEM);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.local_get(L_TMP);
            b.i32_load(2, 0);
            b.local_get(L_REQ_MEM);
            b.i32_sub();
            b.i32_store(2, 0);

            // active_jobs[best_wi] += 1
            b.local_get(L_COL_ACTIVE);
            b.local_get(L_OFF4);
            b.i32_add();
            b.local_tee(L_TMP);
            b.local_get(L_TMP);
            b.i32_load(2, 0);
            b.i32_const(1);
            b.i32_add();
            b.i32_store(2, 0);

            // out[i] = { best_wi, status=1, best_wid }
            b.local_get(L_PTR);
            b.local_get(L_BEST_WI);
            b.i32_store(2, 0);
            b.local_get(L_PTR);
            b.i32_const(1);
            b.i32_store(2, 4);
            b.local_get(L_PTR);
            b.local_get(L_BEST_WID);
            b.i64_store(3, 8);

            b.local_get(L_PLACED);
            b.i32_const(1);
            b.i32_add();
            b.local_set(L_PLACED);
        }
        b.else_();
        {
            b.local_get(L_PTR);
            b.i32_const(NO_WORKER_IDX as i32);
            b.i32_store(2, 0);
            b.local_get(L_PTR);
            b.i32_const(0);
            b.i32_store(2, 4);
            b.local_get(L_PTR);
            b.i64_const(0);
            b.i64_store(3, 8);
        }
        b.end();

        // Write optional per-request trace
        b.local_get(L_TRACE_EN);
        b.if_();
        {
            b.local_get(P_TRACE);
            b.local_get(L_I);
            b.i32_const(ABI_TRACE_LEN as i32);
            b.i32_mul();
            b.i32_add();
            b.local_set(L_PTR);

            b.local_get(L_PTR);
            b.local_get(L_CHECKED);
            b.i32_store(2, 0);

            b.local_get(L_PTR);
            b.local_get(L_REJ_FILTER);
            b.i32_store(2, 4);

            b.local_get(L_PTR);
            b.local_get(L_REJ_CAP);
            b.i32_store(2, 8);

            b.local_get(L_PTR);
            b.local_get(L_BEST_AFF);
            b.i32_store(2, 12);

            b.local_get(L_PTR);
            b.local_get(L_BEST_SCORE);
            b.i64_store(3, 16);

            b.local_get(L_PTR);
            b.local_get(L_BEST_WI);
            b.i32_store(2, 24);

            b.local_get(L_PTR);
            b.i32_const(0);
            b.i32_store(2, 28);
        }
        b.end();

        b.local_get(L_I);
        b.i32_const(1);
        b.i32_add();
        b.local_set(L_I);
        b.br(0);
    }
    b.end();
    b.end();

    // Return placed_count
    b.local_get(L_PLACED);

    assemble_place_module(
        PLUGIN_INITIAL_MEMORY_PAGES,
        Some(PLUGIN_MAX_MEMORY_PAGES),
        &[(NUM_I32_LOCALS, VALTYPE_I32), (NUM_I64_LOCALS, VALTYPE_I64)],
        &b.code,
    )
}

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
