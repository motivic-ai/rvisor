use crate::filter::BuiltinPolicy;
use crate::plugin::abi::ABI_EXCLUSION_LEN;
use crate::table::{REGION_FLAG_DRAINING, REGION_FLAG_HOST_ELIGIBLE};

use super::builder::FnBuilder;
use super::policy::{
    L_ACTIVE64, L_AFF, L_AVG_REM, L_BEST_AFF, L_BEST_SCORE, L_BEST_WI, L_BEST_WID, L_COL_ACTIVE,
    L_COL_AZ, L_COL_FREE_CPU, L_COL_FREE_MEM, L_COL_RFLAGS, L_COL_SHAPE, L_COL_TOT_CPU,
    L_COL_TOT_MEM, L_COL_VPC, L_COL_WID, L_CPU_PPM, L_EI, L_EXCL_END, L_EXCL_HIT, L_EXCL_START,
    L_I, L_IS_SPOT, L_MEM_PPM, L_OFF4, L_PREF_AZ, L_PREF_REG, L_PREF_VPC, L_PREF_WI, L_RECLAIMABLE,
    L_REG_PIN, L_REJ_CAP, L_REJ_FILTER, L_REQ_CPU, L_REQ_MEM, L_REQ_SHAPE, L_RF, L_SCORE, L_TMP,
    L_W_FREE_CPU, L_W_FREE_MEM, L_WI, L_WID, L_Z, P_EXCLUDED, P_SEED,
};

pub(super) fn emit_evaluate_candidate(b: &mut FnBuilder, policy: BuiltinPolicy) {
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
}
