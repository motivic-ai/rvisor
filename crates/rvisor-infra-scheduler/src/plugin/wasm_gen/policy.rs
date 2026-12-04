use crate::filter::BuiltinPolicy;
use crate::plugin::abi::{
    ABI_OUT_LEN, ABI_REQUEST_LEN, ABI_RESERVATION_LEN, ABI_TRACE_LEN, NO_WORKER_IDX,
    PLACE_HEADER_OFFSET, PLUGIN_INITIAL_MEMORY_PAGES, PLUGIN_MAX_MEMORY_PAGES,
};

use super::builder::{FnBuilder, VALTYPE_I32, VALTYPE_I64, assemble_place_module};
use super::policy_candidate::emit_evaluate_candidate;

// Parameters (locals 0..=6):
pub(super) const P_REQUESTS: u32 = 0;
const _P_WORKERS: u32 = 1;
pub(super) const P_RESERVED: u32 = 2;
pub(super) const P_EXCLUDED: u32 = 3;
pub(super) const P_SEED: u32 = 4; // i64
pub(super) const P_OUT: u32 = 5;
pub(super) const P_TRACE: u32 = 6;

// Additional i32 locals (7..=54): 48 i32 locals
pub(super) const L_W: u32 = 7;
pub(super) const L_B: u32 = 8;
pub(super) const L_R: u32 = 9;
pub(super) const L_SAMPLE_K: u32 = 10;
pub(super) const L_TRACE_EN: u32 = 11;
pub(super) const L_COL_FREE_CPU: u32 = 12;
pub(super) const L_COL_FREE_MEM: u32 = 13;
pub(super) const L_COL_ACTIVE: u32 = 14;
pub(super) const L_COL_TOT_CPU: u32 = 15;
pub(super) const L_COL_TOT_MEM: u32 = 16;
pub(super) const L_COL_SHAPE: u32 = 17;
pub(super) const L_COL_VPC: u32 = 18;
pub(super) const L_COL_AZ: u32 = 19;
pub(super) const L_COL_RFLAGS: u32 = 20;
pub(super) const L_COL_WID: u32 = 21;

pub(super) const L_I: u32 = 22;
pub(super) const L_PTR: u32 = 23;
pub(super) const L_WI: u32 = 24;
pub(super) const L_OFF4: u32 = 25;
pub(super) const L_TMP: u32 = 26;
pub(super) const L_TMP2: u32 = 27;
pub(super) const L_PLACED: u32 = 28;

pub(super) const L_REQ_CPU: u32 = 29;
pub(super) const L_REQ_MEM: u32 = 30;
pub(super) const L_REQ_SHAPE: u32 = 31;
pub(super) const L_PREF_WI: u32 = 32;
pub(super) const L_PREF_VPC: u32 = 33;
pub(super) const L_PREF_AZ: u32 = 34;
pub(super) const L_PREF_REG: u32 = 35;
pub(super) const L_IS_SPOT: u32 = 36;
pub(super) const L_REG_PIN: u32 = 37;
pub(super) const L_EXCL_START: u32 = 38;
pub(super) const L_EXCL_END: u32 = 39;

pub(super) const L_USE_SAMPLE: u32 = 40;
pub(super) const L_TOTAL_ITERS: u32 = 41;
pub(super) const L_ITER: u32 = 42;
pub(super) const L_BEST_WI: u32 = 43;
pub(super) const L_BEST_AFF: u32 = 44;
pub(super) const L_CHECKED: u32 = 45;
pub(super) const L_REJ_FILTER: u32 = 46;
pub(super) const L_REJ_CAP: u32 = 47;
pub(super) const L_RF: u32 = 48;
pub(super) const L_RECLAIMABLE: u32 = 49;
pub(super) const L_W_FREE_CPU: u32 = 50;
pub(super) const L_W_FREE_MEM: u32 = 51;
pub(super) const L_AFF: u32 = 52;
pub(super) const L_EI: u32 = 53;
pub(super) const L_EXCL_HIT: u32 = 54;

// Additional i64 locals (55..=64): 10 i64 locals
pub(super) const L_RNG: u32 = 55;
pub(super) const L_BEST_SCORE: u32 = 56;
pub(super) const L_BEST_WID: u32 = 57;
pub(super) const L_SCORE: u32 = 58;
pub(super) const L_WID: u32 = 59;
pub(super) const L_CPU_PPM: u32 = 60;
pub(super) const L_MEM_PPM: u32 = 61;
pub(super) const L_AVG_REM: u32 = 62;
pub(super) const L_Z: u32 = 63;
pub(super) const L_ACTIVE64: u32 = 64;

const NUM_I32_LOCALS: u32 = 48; // 7..=54
const NUM_I64_LOCALS: u32 = 10; // 55..=64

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
    emit_subtract_reservations(&mut b);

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
            emit_evaluate_candidate(&mut b, policy);

            b.local_get(L_ITER);
            b.i32_const(1);
            b.i32_add();
            b.local_set(L_ITER);
            b.br(0);
        }
        b.end(); // inner loop
        b.end(); // inner block

        // 6. Write output and update scratch capacity in place for subsequent requests in batch.
        emit_write_output_and_trace(&mut b);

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

fn emit_subtract_reservations(b: &mut FnBuilder) {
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
}

fn emit_write_output_and_trace(b: &mut FnBuilder) {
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
}
