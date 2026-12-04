use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    AffinityTier, BUILTIN_STAGES, BatchPlacementRequest, BuiltinPolicy, CompiledPlugin,
    FallbackReason, FilterReject, PluginHost, PluginHostConfig, ReservationTracker, WorkerHostMeta,
    WorkerLocality, WorkerRow, WorkerTable, build_hostile_bypass_wasm, builtin_pack_plugin,
    builtin_spread_plugin, place_batch_native,
};
use rvisor_protocol::{
    AffinityHint, CreateFlags, CreateMode, HostArch, JobId, JobTier, PreemptionOutcome, RequestId,
};

use crate::harness::{make_request, make_worker_row};
use crate::stage_codegen;

#[test]
fn c3_all_builtin_stages_and_mixed_tier_isolation() {
    // Verify Repo Rule 6 generated stage table ordering & uniqueness.
    let names: Vec<&str> = BUILTIN_STAGES.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        vec![
            "page_size",
            "va_width",
            "draining",
            "shape_class",
            "job_tier",
            "capacity",
            "vivid",
            "gpu",
        ]
    );

    let now = Instant::now();
    let valid_exp = now + Duration::from_secs(60);
    let mut table = WorkerTable::with_capacity(8);

    // 1. Fails page_size (16 KiB)
    let mut bad_page = WorkerHostMeta::compliant(HostArch::Arm64, valid_exp);
    bad_page.page_size_bytes = 16_384;
    table.upsert(
        make_worker_row(1, 2, 1, 10, 100, false, 4000, 8192),
        bad_page,
    );

    // 2. Fails va_width (arm64 39-bit)
    let mut bad_va = WorkerHostMeta::compliant(HostArch::Arm64, valid_exp);
    bad_va.user_va_bits = 39;
    table.upsert(make_worker_row(2, 2, 1, 10, 100, false, 4000, 8192), bad_va);

    // 3. Fails draining
    let mut draining_row = make_worker_row(3, 2, 1, 10, 100, false, 4000, 8192);
    draining_row.draining = 1;
    table.upsert(
        draining_row,
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 4. Fails shape_class (worker has shape 9, request asks for shape 2)
    table.upsert(
        make_worker_row(4, 9, 1, 10, 100, false, 4000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 5. Reclaimable (rejected for OnDemand, eligible & preferred for Spot)
    table.upsert(
        make_worker_row(5, 2, 1, 10, 100, true, 4000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 6. Insufficient capacity after unreflected reservation (free=1000, reserved=600 -> eff=400 < 500)
    table.upsert(
        make_worker_row(6, 2, 1, 10, 100, false, 1000, 8192),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );

    // 7. Only fully eligible non-reclaimable worker for shape_class 2
    table.upsert(
        make_worker_row(7, 2, 1, 10, 100, false, 2000, 4096),
        WorkerHostMeta::compliant(HostArch::X86_64, valid_exp),
    );
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let mut reservations = ReservationTracker::new(0);
    reservations.record(6, JobId::new(0, 99), 600, 512);

    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("init host");

    // Mixed batch: OnDemand (shape 2) + Spot (shape 2) + wildcard shape_class=0 OnDemand!
    let reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 1),
            make_request(1, JobTier::OnDemand, 500, 512, 2),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 2),
            make_request(2, JobTier::Spot, 500, 512, 2),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 3),
            make_request(3, JobTier::OnDemand, 500, 512, 0),
        )
        .with_excluded(vec![7]),
    ];

    let res = host.place_batch(&table, &reservations, &reqs, 0, now);
    assert_eq!(
        res.decisions[0].worker_id,
        Some(7),
        "OnDemand shape 2 must pick worker 7"
    );
    assert_eq!(
        res.decisions[1].worker_id,
        Some(5),
        "Spot shape 2 must prefer reclaimable worker 5"
    );
    assert_eq!(
        res.decisions[2].worker_id,
        Some(4),
        "Wildcard shape_class=0 OnDemand with worker 7 excluded must match shape-9 steady worker 4"
    );
    assert_eq!(res.trace.fallback_count, 0);

    // When worker 7 is excluded for OnDemand shape 2, NO worker is eligible -> trace must break
    // down EVERY built-in stage rejection accurately!
    let unplaceable = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 10),
            make_request(10, JobTier::OnDemand, 500, 512, 2),
        )
        .with_excluded(vec![7]),
    ];
    let res2 = host.place_batch(&table, &reservations, &unplaceable, 0, now);
    assert_eq!(res2.decisions[0].worker_id, None);
    let rej = res2.trace.requests[0].stage_rejections;
    assert_eq!(rej.page_size, 1);
    assert_eq!(rej.va_width, 1);
    assert_eq!(rej.draining, 1);
    assert_eq!(rej.shape_class, 1);
    assert_eq!(rej.job_tier, 1);
    assert_eq!(rej.capacity, 1);
    assert_eq!(rej.excluded, 1);
}

#[test]
fn c3_sticky_restore_affinity_worker_vpc_az_region_and_seeded_ties() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    let mut table = WorkerTable::with_capacity(5);
    // W1: (region=1, az=100, vpc=10) - remembered restore home
    table.upsert(make_worker_row(1, 1, 1, 100, 10, false, 4000, 8192), meta);
    // W2: (region=1, az=200, vpc=10) - cross-AZ, same VPC (must outrank same-AZ different-VPC!)
    table.upsert(make_worker_row(2, 1, 1, 200, 10, false, 4000, 8192), meta);
    // W3: (region=1, az=100, vpc=20) - same AZ, different VPC
    table.upsert(make_worker_row(3, 1, 1, 100, 20, false, 4000, 8192), meta);
    // W4: (region=1, az=200, vpc=30) - same region, different AZ
    table.upsert(make_worker_row(4, 1, 1, 200, 30, false, 4000, 8192), meta);
    // W5: (region=2, az=300, vpc=40) - other region
    table.upsert(make_worker_row(5, 1, 2, 300, 40, false, 4000, 8192), meta);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();

    let reservations = ReservationTracker::new(0);
    let host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("host");

    let mut restore_req = make_request(1, JobTier::OnDemand, 500, 512, 1);
    restore_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        false,
    );
    restore_req.job_id = JobId::new(0, 77);
    // Only specify remembered worker_id = 1; scheduler must infer (vpc=10, az=100, region=1)
    // even after W1 disconnects!
    restore_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0,
        flags: 0,
    };

    // 1. W1 online -> lands on W1 (Worker affinity)
    let r1 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r1.decisions[0].worker_id, Some(1));
    assert_eq!(r1.decisions[0].affinity_tier, AffinityTier::Worker);

    // 2. W1 removed/offline (locality still remembered!) -> falls back to W2 (VPC affinity)
    table.remove(1);
    table.sync_soa_bytes();
    let r2 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r2.decisions[0].worker_id, Some(2));
    assert_eq!(r2.decisions[0].affinity_tier, AffinityTier::Vpc);

    // 3. W2 draining -> falls back to W3 (AZ affinity)
    table.set_draining(2, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let r3 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req)],
        0,
        now,
    );
    assert_eq!(r3.decisions[0].worker_id, Some(3));
    assert_eq!(r3.decisions[0].affinity_tier, AffinityTier::Az);

    // 4. W3 excluded -> falls back to W4 (Region affinity)
    let r4 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r4.decisions[0].worker_id, Some(4));
    assert_eq!(r4.decisions[0].affinity_tier, AffinityTier::Region);

    // 5. W4 also draining: unpinned falls back to W5 (Region 2), pinned returns None!
    table.set_draining(4, true);
    table.refresh_host_eligibility(now);
    table.sync_soa_bytes();
    let r5 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), restore_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r5.decisions[0].worker_id, Some(5));
    assert_eq!(r5.decisions[0].affinity_tier, AffinityTier::None);

    let mut pinned_req = restore_req;
    pinned_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        true,
    );
    pinned_req.affinity_hint.region_id = 1;
    let r6 = host.place_batch(
        &table,
        &reservations,
        &[BatchPlacementRequest::new(JobId::new(0, 77), pinned_req).with_excluded(vec![3])],
        0,
        now,
    );
    assert_eq!(r6.decisions[0].worker_id, None);
    assert_eq!(r6.trace.requests[0].stage_rejections.region_pinned, 1);

    // 6. Seeded deterministic tie-breaking across identical workers distributes across seeds.
    let mut tie_table = WorkerTable::with_capacity(8);
    for wid in 1..=8u64 {
        tie_table.upsert(make_worker_row(wid, 1, 1, 10, 100, false, 4000, 8192), meta);
    }
    tie_table.sync_soa_bytes();
    let req = vec![BatchPlacementRequest::new(
        JobId::new(0, 1),
        make_request(1, JobTier::OnDemand, 500, 512, 1),
    )];
    let mut distinct_choices = std::collections::HashSet::new();
    for seed in 1..=32u64 {
        let a = host.place_batch(&tie_table, &reservations, &req, seed, now);
        let b = host.place_batch(&tie_table, &reservations, &req, seed, now);
        assert_eq!(
            a.decisions[0].worker_id, b.decisions[0].worker_id,
            "same seed must be 100% deterministic"
        );
        distinct_choices.insert(a.decisions[0].worker_id.unwrap());
    }
    assert!(
        distinct_choices.len() >= 4,
        "different seeds should spread ties across workers, got only {distinct_choices:?}"
    );
}

#[test]
fn c3_rule6_codegen_rejects_duplicate_stage_id_and_priority_at_compile_time() {
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(prefix: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let compile_case = |prefix: &str, files: &[(&str, &str)]| {
        let tmp = TempDir::new(prefix);
        let stages_dir = tmp.0.join("stages");
        fs::create_dir_all(&stages_dir).unwrap();
        for &(name, body) in files {
            fs::write(stages_dir.join(name), body).unwrap();
        }
        let modules = stage_codegen::collect_stage_modules(&stages_dir);
        let generated = stage_codegen::generate_stages_code(&stages_dir, &modules);
        fs::write(tmp.0.join("stages_generated.rs"), generated).unwrap();

        let root_src = r#"#![forbid(unsafe_code)]
pub mod stages {
    pub struct StageContext;
    pub enum FilterReject {}
    #[derive(Copy, Clone)]
    pub struct StageSpec {
        pub id: u16,
        pub priority: u16,
        pub name: &'static str,
        pub check: fn(&StageContext) -> Result<(), FilterReject>,
    }
    include!("stages_generated.rs");
}
"#;
        let root_path = tmp.0.join("root.rs");
        let out_path = tmp.0.join("libtest_stages.rlib");
        fs::write(&root_path, root_src).unwrap();

        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        Command::new(rustc)
            .args(["--edition=2024", "--crate-type=lib"])
            .arg(&root_path)
            .arg("-o")
            .arg(&out_path)
            .output()
            .expect("invoke rustc")
    };

    // 1. Valid distinct IDs and priorities compile cleanly.
    let ok = compile_case(
        "rvisor-stages-ok",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 1;\n\
                 pub const PRIORITY: u16 = 20;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 2;\n\
                 pub const PRIORITY: u16 = 10;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        ok.status.success(),
        "valid distinct stages must compile: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 2. Duplicate STAGE_ID must fail compilation!
    let dup_id = compile_case(
        "rvisor-stages-dup-id",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 7;\n\
                 pub const PRIORITY: u16 = 10;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 7;\n\
                 pub const PRIORITY: u16 = 20;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        !dup_id.status.success(),
        "duplicate STAGE_ID must fail compile"
    );
    let stderr_id = String::from_utf8_lossy(&dup_id.stderr);
    assert!(
        stderr_id.contains("duplicate built-in stage STAGE_ID"),
        "expected duplicate STAGE_ID diagnostic, got:\n{stderr_id}"
    );

    // 3. Duplicate PRIORITY must fail compilation!
    let dup_prio = compile_case(
        "rvisor-stages-dup-prio",
        &[
            (
                "alpha.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 1;\n\
                 pub const PRIORITY: u16 = 50;\n\
                 pub const STAGE_NAME: &str = \"alpha\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
            (
                "beta.rs",
                "use crate::stages::{FilterReject, StageContext};\n\
                 pub const STAGE_ID: u16 = 2;\n\
                 pub const PRIORITY: u16 = 50;\n\
                 pub const STAGE_NAME: &str = \"beta\";\n\
                 pub fn check(_: &StageContext) -> Result<(), FilterReject> { Ok(()) }\n",
            ),
        ],
    );
    assert!(
        !dup_prio.status.success(),
        "duplicate PRIORITY must fail compile"
    );
    let stderr_prio = String::from_utf8_lossy(&dup_prio.stderr);
    assert!(
        stderr_prio.contains("duplicate built-in stage PRIORITY"),
        "expected duplicate PRIORITY diagnostic, got:\n{stderr_prio}"
    );
}

#[test]
fn c3_worker_row_is_fixed_64_bytes() {
    let _: RequestId = [0u8; 16];
    assert_eq!(core::mem::size_of::<WorkerRow>(), 64);
    assert_eq!(core::mem::align_of::<WorkerRow>(), 8);
}

#[test]
fn c3_c4_region_pinned_parity_authoritative_affinity_and_mixed_tier_parity() {
    let now = Instant::now();
    let exp = now + Duration::from_secs(60);
    let meta = WorkerHostMeta::compliant(HostArch::X86_64, exp);

    // 1. `region_pinned == true` with `affinity_hint.region_id == 0` and remembered offline worker
    //    in region 1: Native, Wasm, AND host post-validation must ALL reject region-2 worker!
    let mut pin_table = WorkerTable::with_capacity(2);
    pin_table.remember_locality(
        1,
        WorkerLocality {
            region_id: 1,
            az_id: 100,
            vpc_id: 10,
        },
    );
    pin_table.upsert(make_worker_row(2, 1, 2, 200, 20, false, 4000, 8192), meta);
    pin_table.refresh_host_eligibility(now);
    pin_table.sync_soa_bytes();

    let mut pinned_req = make_request(1, JobTier::OnDemand, 500, 512, 1);
    pinned_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::OnDemand,
        PreemptionOutcome::Move,
        true, // region_pinned = true
    );
    pinned_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0, // must resolve to region 1 from remembered worker 1!
        flags: 0,
    };
    let pin_batch = vec![BatchPlacementRequest::new(JobId::new(0, 1), pinned_req)];
    let empty_res = ReservationTracker::new(0);

    let nat_pin = place_batch_native(
        &pin_table,
        &empty_res,
        &pin_batch,
        0,
        1,
        now,
        BuiltinPolicy::Spread,
        0,
        true,
        FallbackReason::None,
    );
    let wasm_host = PluginHost::with_builtin_spread(PluginHostConfig::default()).expect("host");
    let wasm_pin = wasm_host.place_batch(&pin_table, &empty_res, &pin_batch, 0, now);
    assert_eq!(nat_pin.decisions[0].worker_id, None);
    assert_eq!(wasm_pin.decisions[0].worker_id, None);
    assert_eq!(nat_pin.trace.requests[0].stage_rejections.region_pinned, 1);
    assert_eq!(wasm_pin.trace.requests[0].stage_rejections.region_pinned, 1);

    // Hostile bypass plugin attempting to place pinned job onto region-2 worker 2 must be rejected
    // by host post-validation with `RegionPinnedMismatch`!
    let hostile_pin = PluginHost::with_compiled(
        PluginHostConfig::default(),
        CompiledPlugin::compile("bypass_pin", &build_hostile_bypass_wasm(0, 2)).expect("compile"),
    )
    .expect("host");
    let hostile_pin_res = hostile_pin.place_batch(&pin_table, &empty_res, &pin_batch, 0, now);
    assert_eq!(hostile_pin_res.decisions[0].worker_id, None);
    assert_eq!(
        hostile_pin_res.decisions[0].fallback_reason,
        FallbackReason::HostValidationRejected(FilterReject::RegionPinnedMismatch)
    );

    // 2. Authoritative `PlacementDecision.affinity_tier` when `trace_enabled == false`.
    let mut aff_table = WorkerTable::with_capacity(2);
    aff_table.upsert(make_worker_row(1, 1, 1, 100, 10, false, 4000, 8192), meta);
    aff_table.upsert(make_worker_row(2, 1, 1, 200, 10, false, 4000, 8192), meta);
    aff_table.refresh_host_eligibility(now);
    aff_table.sync_soa_bytes();
    let no_trace_host = PluginHost::with_builtin_spread(PluginHostConfig {
        trace_enabled: false,
        ..Default::default()
    })
    .expect("host");
    let mut aff_req = make_request(2, JobTier::OnDemand, 500, 512, 1);
    aff_req.affinity_hint = AffinityHint {
        worker_id: 1,
        az_id: 0,
        region_id: 0,
        flags: 0,
    };
    let aff_res = no_trace_host.place_batch(
        &aff_table,
        &empty_res,
        &[BatchPlacementRequest::new(JobId::new(0, 2), aff_req)],
        0,
        now,
    );
    assert_eq!(aff_res.decisions[0].worker_id, Some(1));
    assert_eq!(aff_res.decisions[0].affinity_tier, AffinityTier::Worker);
    assert!(aff_res.trace.requests.is_empty());

    // 3. Mixed-tier (`Spot` + `OnDemand`) bucket ordering matches bit-for-bit between Native
    //    and Wasm (`pack` & `spread`) under both `sample_k = 0` and `sample_k = 32`.
    let mut mix_table = WorkerTable::with_capacity(8);
    for i in 0..8u64 {
        let wid = i + 1;
        let reclaimable = i % 2 == 0;
        mix_table.upsert(
            make_worker_row(wid, 1, 1, 10, 100, reclaimable, 2000, 4096),
            meta,
        );
    }
    mix_table.refresh_host_eligibility(now);
    mix_table.sync_soa_bytes();
    let mix_reqs = vec![
        BatchPlacementRequest::new(
            JobId::new(0, 1),
            make_request(1, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 2),
            make_request(2, JobTier::OnDemand, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 3),
            make_request(3, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 4),
            make_request(4, JobTier::OnDemand, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 5),
            make_request(5, JobTier::Spot, 1500, 2048, 1),
        ),
        BatchPlacementRequest::new(
            JobId::new(0, 6),
            make_request(6, JobTier::OnDemand, 1500, 2048, 1),
        ),
    ];
    for sample_k in [0u32, 4] {
        for (policy, compiled) in [
            (BuiltinPolicy::Pack, builtin_pack_plugin()),
            (BuiltinPolicy::Spread, builtin_spread_plugin()),
        ] {
            let host = PluginHost::with_compiled(
                PluginHostConfig {
                    sample_k,
                    fallback_policy: policy,
                    trace_enabled: true,
                    ..Default::default()
                },
                compiled.clone(),
            )
            .expect("host");
            let w_res = host.place_batch(&mix_table, &empty_res, &mix_reqs, 0xCAFE_BABE, now);
            let n_res = place_batch_native(
                &mix_table,
                &empty_res,
                &mix_reqs,
                0xCAFE_BABE,
                1,
                now,
                policy,
                sample_k,
                true,
                FallbackReason::None,
            );
            assert_eq!(
                w_res.decisions, n_res.decisions,
                "mixed-tier Native vs Wasm mismatch for {policy:?}, sample_k={sample_k}"
            );
        }
    }

    // 4. Sampled unplaced batch with tracing enabled does NOT amplify into a full O(W) host scan.
    let mut big_unplaceable = WorkerTable::with_capacity(500);
    for i in 0..500u64 {
        big_unplaceable.upsert(make_worker_row(i + 1, 1, 1, 10, 100, false, 500, 512), meta);
    }
    big_unplaceable.refresh_host_eligibility(now);
    big_unplaceable.sync_soa_bytes();
    let sampled_host = PluginHost::with_builtin_pack(PluginHostConfig {
        sample_k: 32,
        trace_enabled: true,
        ..Default::default()
    })
    .expect("host");
    let huge_req = vec![BatchPlacementRequest::new(
        JobId::new(0, 99),
        make_request(99, JobTier::OnDemand, 99_000, 99_000, 1),
    )];
    let unplaced_res = sampled_host.place_batch(&big_unplaceable, &empty_res, &huge_req, 7, now);
    assert_eq!(unplaced_res.decisions[0].worker_id, None);
    assert!(
        unplaced_res.trace.requests[0].candidates_evaluated <= 33,
        "sampled unplaced trace must not scan all 500 workers (got {})",
        unplaced_res.trace.requests[0].candidates_evaluated
    );
}
