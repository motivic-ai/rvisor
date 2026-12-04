use std::sync::Arc;

use rvisor_infra_ami::BinaryVersion;
use rvisor_infra_scheduler::{
    BuiltinPlacementFallback, GpuAffinityScarcityHook, Hook, HookChain, HookVerdict,
    PlacementHardGuardrail, WorkerHardwareIndex,
};
use rvisor_protocol::{GpuSlotClass, JobId};

use crate::harness::{
    burst_ctx, gpu_constraints, gpu_worker_ledger, gpu_worker_meta, h100_mig_1g10gb, h100_whole,
    h100_with_driver, h100_with_memory,
};

fn assert_exact_class_pair(
    free_pairs: [(u16, u16); 2],
    slot_a: impl Fn(u16) -> GpuSlotClass,
    slot_b: impl Fn(u16) -> GpuSlotClass,
    base_seq: u64,
) {
    let v10 = BinaryVersion::new(10).unwrap();
    for (w1_free, w2_free) in free_pairs {
        let w1 = gpu_worker_ledger(1, Some("nvidia-h100"), w1_free, 32_768, false);
        let w2 = gpu_worker_ledger(2, Some("nvidia-h100"), w2_free, 32_768, false);
        let s1 = slot_a(w1_free);
        let s2 = slot_b(w2_free);

        let mut index = WorkerHardwareIndex::new();
        index.insert(
            1,
            gpu_worker_meta(
                v10,
                1,
                Some("nvidia-h100"),
                w1_free,
                vec![s1.clone()],
                false,
            ),
        );
        index.insert(
            2,
            gpu_worker_meta(
                v10,
                1,
                Some("nvidia-h100"),
                w2_free,
                vec![s2.clone()],
                false,
            ),
        );

        let chain = HookChain::new(
            vec![Arc::new(GpuAffinityScarcityHook::new(
                Arc::new(index),
                false,
            ))],
            Arc::new(BuiltinPlacementFallback::default()),
            Arc::new(PlacementHardGuardrail),
        );

        let req_b = gpu_constraints(Some("nvidia-h100"), 2, Some(s2.class.clone()));
        let req_a = gpu_constraints(Some("nvidia-h100"), 2, Some(s1.class.clone()));
        let req_b_no_kind = gpu_constraints(None, 2, Some(s2.class.clone()));
        let req_kind = gpu_constraints(Some("nvidia-h100"), 2, None);

        for workers in [vec![w1.clone(), w2.clone()], vec![w2.clone(), w1.clone()]] {
            let out_b = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq), req_b.clone(), workers.clone()),
                0,
            );
            assert_eq!(out_b.action, Some(2));
            assert_eq!(out_b.matched_hook_index, Some(0));

            let out_a = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq + 1), req_a.clone(), workers.clone()),
                0,
            );
            assert_eq!(out_a.action, Some(1));

            let out_no_kind = chain.evaluate(
                &burst_ctx(
                    JobId::new(1, base_seq + 2),
                    req_b_no_kind.clone(),
                    workers.clone(),
                ),
                0,
            );
            assert_eq!(out_no_kind.action, Some(2));

            let expected_tightest = if w1_free < w2_free { 1 } else { 2 };
            let out_kind = chain.evaluate(
                &burst_ctx(JobId::new(1, base_seq + 3), req_kind.clone(), workers),
                0,
            );
            assert_eq!(out_kind.action, Some(expected_tightest));
        }
    }
}

#[test]
fn gpu_hook_exact_class_picks_matching_worker_for_driver_memory_and_mig() {
    assert_exact_class_pair(
        [(2, 8), (8, 2)],
        |n| h100_with_driver("570.124.06", n),
        |n| h100_with_driver("580.105.08", n),
        1,
    );
    assert_exact_class_pair(
        [(2, 6), (6, 2)],
        |n| h100_with_memory(40_960, n),
        |n| h100_with_memory(81_920, n),
        10,
    );
    assert_exact_class_pair([(2, 6), (6, 2)], h100_whole, h100_mig_1g10gb, 20);
}

#[test]
fn gpu_hook_exact_class_rejects_unadvertised_short_count_and_legacy_workers() {
    let v10 = BinaryVersion::new(10).unwrap();

    // Worker 1: legacy worker (no advertised gpu_classes, matching gpu_kind, 4 free GPUs).
    let w_legacy = gpu_worker_ledger(1, Some("nvidia-h100"), 4, 32_768, false);
    // Worker 2: 4 total/free GPUs, but only 1 slot of target class + 3 slots of another class.
    let w_short = gpu_worker_ledger(2, Some("nvidia-h100"), 4, 32_768, false);
    // Worker 3: 8 free GPUs of a different driver class.
    let w_other = gpu_worker_ledger(3, Some("nvidia-h100"), 8, 32_768, false);
    // Worker 4: legacy worker whose profile says H100 while index meta says L4.
    let w_meta_mismatch = gpu_worker_ledger(4, Some("nvidia-h100"), 4, 32_768, false);

    let target_class = h100_with_driver("580.105.08", 1).class;
    let other_slot = h100_with_driver("570.124.06", 3);

    let mut index = WorkerHardwareIndex::new();
    index.insert(
        1,
        gpu_worker_meta(v10, 1, Some("nvidia-h100"), 4, Vec::new(), false),
    );
    index.insert(
        2,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            4,
            vec![h100_with_driver("580.105.08", 1), other_slot],
            false,
        ),
    );
    index.insert(
        3,
        gpu_worker_meta(
            v10,
            1,
            Some("nvidia-h100"),
            8,
            vec![h100_with_driver("570.124.06", 8)],
            false,
        ),
    );
    index.insert(
        4,
        gpu_worker_meta(v10, 1, Some("nvidia-l4"), 4, Vec::new(), false),
    );

    let hook = Arc::new(GpuAffinityScarcityHook::new(Arc::new(index), false));
    let chain = HookChain::new(
        vec![hook.clone()],
        Arc::new(BuiltinPlacementFallback::default()),
        Arc::new(PlacementHardGuardrail),
    );

    // 1. No worker advertises the requested exact class at all -> Action(None), no fallback.
    let mut unseen_class = target_class.clone();
    unseen_class.driver_version = "590.00.00".into();
    let req_unseen = gpu_constraints(Some("nvidia-h100"), 1, Some(unseen_class));
    let ctx_unseen = burst_ctx(
        JobId::new(1, 30),
        req_unseen,
        vec![w_legacy.clone(), w_short.clone(), w_other.clone()],
    );
    assert_eq!(hook.evaluate(&ctx_unseen), HookVerdict::Action(None));
    let out_unseen = chain.evaluate(&ctx_unseen, 0);
    assert_eq!(out_unseen.action, None);
    assert_eq!(out_unseen.matched_hook_index, Some(0));
    assert!(!out_unseen.used_terminal_fallback);

    // 2. Worker 2 has 4 total GPUs (1 of exact class + 3 of another) -> not a candidate for count=2.
    let req_2 = gpu_constraints(Some("nvidia-h100"), 2, Some(target_class.clone()));
    let out_short = chain.evaluate(
        &burst_ctx(JobId::new(1, 31), req_2, vec![w_short.clone()]),
        0,
    );
    assert_eq!(out_short.action, None);
    assert_eq!(out_short.matched_hook_index, Some(0));
    // Same worker IS a candidate when count=1.
    let req_1 = gpu_constraints(Some("nvidia-h100"), 1, Some(target_class.clone()));
    let out_1 = chain.evaluate(
        &burst_ctx(JobId::new(1, 32), req_1.clone(), vec![w_short]),
        0,
    );
    assert_eq!(out_1.action, Some(2));

    // 3. Legacy worker (empty gpu_classes, matching gpu_kind) is rejected when exact class is set,
    //    and remains a candidate when exact class is unset.
    let out_legacy_exact = chain.evaluate(
        &burst_ctx(JobId::new(1, 33), req_1, vec![w_legacy.clone()]),
        0,
    );
    assert_eq!(out_legacy_exact.action, None);
    assert_eq!(out_legacy_exact.matched_hook_index, Some(0));

    let req_kind_only = gpu_constraints(Some("nvidia-h100"), 2, None);
    let out_legacy_kind = chain.evaluate(
        &burst_ctx(JobId::new(1, 34), req_kind_only.clone(), vec![w_legacy]),
        0,
    );
    assert_eq!(out_legacy_kind.action, Some(1));
    assert_eq!(out_legacy_kind.matched_hook_index, Some(0));

    // Legacy worker whose index meta disagrees on gpu_kind is rejected on the kind-only path.
    let out_meta_mismatch = chain.evaluate(
        &burst_ctx(JobId::new(1, 35), req_kind_only, vec![w_meta_mismatch]),
        0,
    );
    assert_eq!(out_meta_mismatch.action, None);
    assert_eq!(out_meta_mismatch.matched_hook_index, Some(0));
}
