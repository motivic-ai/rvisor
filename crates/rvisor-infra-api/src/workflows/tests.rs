use super::model::MAX_SMALL_TOKEN_LEN;
use super::validate::job_runtime_to_str;
use super::validate::{
    job_tier_to_str, parse_workflow_runtime, parse_workflow_tier, validate_description,
    validate_idempotency_key, validate_output_digest, validate_step_error, validate_step_key,
    validate_workflow_name,
};
use super::*;
use rvisor_protocol::{JobId, JobRuntime, JobTier};

fn sample_input(name: &str) -> CreateWorkflowInput {
    CreateWorkflowInput {
        name: name.to_owned(),
        description: Some("sample workflow".to_owned()),
        entry_function: Some("fn-entry".to_owned()),
        steps: vec!["step-1".to_owned(), "step-2".to_owned()],
        max_retries: 3,
        timeout_ms: 60_000,
        enabled: true,
        tier: JobTier::Spot,
        runtime: JobRuntime::Rvisor,
    }
}

#[test]
fn name_and_key_validation_bounds() {
    assert!(validate_workflow_name("a").is_ok());
    assert!(validate_workflow_name(&"a".repeat(63)).is_ok());
    assert!(validate_workflow_name("").is_err());
    assert!(validate_workflow_name(&"a".repeat(64)).is_err());
    assert!(validate_workflow_name("-leading").is_err());
    assert!(validate_workflow_name("trailing-").is_err());
    assert!(validate_workflow_name("Upper").is_err());
    assert!(validate_workflow_name("has_underscore").is_err());
    assert!(validate_workflow_name(" padded ").is_err());

    assert!(validate_step_key("step.1:init_ok-2").is_ok());
    assert!(validate_step_key("").is_err());
    assert!(validate_step_key(&"k".repeat(129)).is_err());
    assert!(validate_step_key("bad/slash").is_err());
    assert!(validate_step_key("bad space").is_err());

    assert!(validate_idempotency_key("idem-key-123").is_ok());
    assert!(validate_idempotency_key("").is_err());
    assert!(validate_idempotency_key(&"i".repeat(129)).is_err());
    assert!(validate_idempotency_key("has space").is_err());

    assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN)).is_ok());
    assert!(validate_description(&"d".repeat(MAX_DESCRIPTION_LEN + 1)).is_err());
    assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN)).is_ok());
    assert!(validate_step_error(&"e".repeat(MAX_STEP_ERROR_LEN + 1)).is_err());

    assert!(validate_output_digest(&"a".repeat(64)).is_ok());
    assert!(validate_output_digest(&"A".repeat(64)).is_ok());
    assert!(validate_output_digest(&"a".repeat(63)).is_err());
    assert!(validate_output_digest(&"g".repeat(64)).is_err());
}

#[test]
fn tier_and_runtime_round_trip_refuses_vivid_workflows() {
    for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
        let s = job_tier_to_str(tier);
        assert_eq!(parse_workflow_tier(s).unwrap(), tier);
    }
    assert!(parse_workflow_tier("invalid").is_err());
    assert!(parse_workflow_tier(&"x".repeat(MAX_SMALL_TOKEN_LEN + 1)).is_err());

    for rt in [JobRuntime::Rvisor, JobRuntime::Bare] {
        let s = job_runtime_to_str(rt);
        assert_eq!(parse_workflow_runtime(s).unwrap(), rt);
    }
    assert!(parse_workflow_runtime("vm").is_err());
    let refusal = parse_workflow_runtime("vivid").unwrap_err();
    assert!(refusal.contains("`vivid` runs sandboxes only"), "{refusal}");
}

#[test]
fn workflow_store_refuses_vivid_on_create_and_patch() {
    let store = WorkflowStore::new();
    let mut input = sample_input("example");
    input.runtime = JobRuntime::Vivid;
    let refusal = store.create_workflow(1, input, 1).unwrap_err();
    assert!(
        matches!(refusal, WorkflowError::InvalidInput(msg) if msg.contains("`vivid` runs sandboxes only"))
    );
    let original = store
        .create_workflow(1, sample_input("example"), 2)
        .unwrap();
    let patch = PatchWorkflowInput {
        enabled: Some(false),
        runtime: Some(JobRuntime::Vivid),
        ..Default::default()
    };
    let refusal = store.patch_workflow(1, "example", patch, 3).unwrap_err();
    assert!(
        matches!(refusal, WorkflowError::InvalidInput(msg) if msg.contains("`vivid` runs sandboxes only"))
    );
    assert_eq!(store.get_workflow(1, "example"), Some(original));
}

#[test]
fn store_step_monotonicity_idempotency_and_terminal_guard() {
    let store = WorkflowStore::new();
    store
        .create_workflow(10, sample_input("etl"), 1_000)
        .expect("create");

    let (run, created) = store
        .start_run(10, "etl", Some("req-1".to_owned()), 1_001)
        .expect("start");
    assert!(created);
    let (replay, created_again) = store
        .start_run(10, "etl", Some("req-1".to_owned()), 1_002)
        .expect("replay");
    assert!(!created_again);
    assert_eq!(run.run_id, replay.run_id);

    let digest = "ab".repeat(32);

    // Pending -> Running -> Succeeded on attempt 1
    store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Pending,
                output_digest: None,
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_010,
        )
        .expect("pending");

    store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Running,
                output_digest: None,
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_011,
        )
        .expect("running");

    let (run_after_succeed, step) = store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: Some(digest.to_ascii_uppercase()),
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_012,
        )
        .expect("succeeded");
    assert_eq!(step.output_digest.as_deref(), Some(digest.as_str()));
    assert_eq!(run_after_succeed.updated_at_unix_ms, 1_012);

    // Exact idempotent replay succeeds without bumping run.updated_at_unix_ms.
    let (run_after_replay, replay_step) = store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: Some(digest.clone()),
                error: None,
                attempt: Some(1),
                complete_run: None,
                job_id: None,
            },
            1_013,
        )
        .expect("idempotent replay");
    assert_eq!(replay_step, step);
    assert_eq!(run_after_replay.updated_at_unix_ms, 1_012);

    // Conflicting digest on same attempt rejected with Conflict.
    let conflict = store.record_step(
        10,
        "etl",
        &run.run_id,
        "fetch",
        StepCheckpointInput {
            status: WorkflowStepStatus::Succeeded,
            output_digest: Some("cd".repeat(32)),
            error: None,
            attempt: Some(1),
            complete_run: None,
            job_id: None,
        },
        1_014,
    );
    assert!(matches!(conflict, Err(WorkflowError::Conflict { .. })));

    // Higher attempt succeeds, then lower attempt is rejected as stale.
    store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "fetch",
            StepCheckpointInput {
                status: WorkflowStepStatus::Failed,
                output_digest: None,
                error: Some("transient".to_owned()),
                attempt: Some(2),
                complete_run: None,
                job_id: None,
            },
            1_015,
        )
        .expect("attempt 2");

    let stale = store.record_step(
        10,
        "etl",
        &run.run_id,
        "fetch",
        StepCheckpointInput {
            status: WorkflowStepStatus::Succeeded,
            output_digest: None,
            error: None,
            attempt: Some(1),
            complete_run: None,
            job_id: None,
        },
        1_016,
    );
    assert!(matches!(
        stale,
        Err(WorkflowError::Conflict {
            code: "stale_step_attempt",
            ..
        })
    ));

    // Complete the run via complete_run, then verify further step mutation is refused.
    let (done_run, _) = store
        .record_step(
            10,
            "etl",
            &run.run_id,
            "load",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: Some(digest),
                error: None,
                attempt: Some(1),
                complete_run: Some(WorkflowRunStatus::Succeeded),
                job_id: None,
            },
            1_020,
        )
        .expect("complete run");
    assert_eq!(done_run.status, WorkflowRunStatus::Succeeded);
    assert_eq!(done_run.completed_at_unix_ms, Some(1_020));

    let after_done = store.record_step(
        10,
        "etl",
        &run.run_id,
        "extra",
        StepCheckpointInput {
            status: WorkflowStepStatus::Pending,
            output_digest: None,
            error: None,
            attempt: Some(1),
            complete_run: None,
            job_id: None,
        },
        1_021,
    );
    assert!(matches!(
        after_done,
        Err(WorkflowError::Conflict {
            code: "run_terminal",
            ..
        })
    ));
}

#[test]
fn runs_and_steps_carry_the_jobs_that_drove_them() {
    let store = WorkflowStore::new();
    store
        .create_workflow(10, sample_input("etl"), 1_000)
        .expect("create");
    let (run, _) = store.start_run(10, "etl", None, 1_001).expect("start");
    assert_eq!((run.runner_job_id, run.runner_attempt), (None, 0));
    let run_id = run.run_id.as_str();
    let (a, b) = (JobId::new(0, 7), JobId::new(0, 9));
    let conflict = |res: Result<WorkflowRun, WorkflowError>| match res {
        Err(WorkflowError::Conflict { code, .. }) => code,
        other => panic!("expected a conflict, got {other:?}"),
    };

    // A first claim, its repeat, and a second job at the same attempt.
    let claimed = store.claim_runner(10, "etl", run_id, a, 1, 1_002).unwrap();
    assert_eq!(
        (
            claimed.runner_job_id,
            claimed.runner_attempt,
            claimed.updated_at_unix_ms
        ),
        (Some(a), 1, 1_002)
    );
    assert_eq!(
        store.claim_runner(10, "etl", run_id, a, 1, 1_003).unwrap(),
        claimed
    );
    assert_eq!(
        conflict(store.claim_runner(10, "etl", run_id, b, 1, 1_003)),
        "runner_conflict"
    );
    assert!(matches!(
        store.claim_runner(10, "etl", run_id, b, 0, 1_003),
        Err(WorkflowError::InvalidInput(_))
    ));
    let missing_run =
        rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_WF_RUN, 999_999);
    assert!(matches!(
        store.claim_runner(10, "etl", &missing_run, b, 1, 1_003),
        Err(WorkflowError::NotFound(_))
    ));
    assert!(matches!(
        store.claim_runner(10, "etl", "run-missing", b, 1, 1_003),
        Err(WorkflowError::InvalidInput(_))
    ));

    // A takeover, after which the first runner's claim is stale.
    let taken = store.claim_runner(10, "etl", run_id, b, 2, 1_004).unwrap();
    assert_eq!((taken.runner_job_id, taken.runner_attempt), (Some(b), 2));
    assert_eq!(
        conflict(store.claim_runner(10, "etl", run_id, a, 1, 1_005)),
        "stale_runner_attempt"
    );

    let record = |status, attempt, job_id, complete_run| {
        store
            .record_step(
                10,
                "etl",
                run_id,
                "fetch",
                StepCheckpointInput {
                    status,
                    output_digest: None,
                    error: None,
                    attempt: Some(attempt),
                    complete_run,
                    job_id,
                },
                1_010,
            )
            .map(|(run, step)| (run, step.job_id))
    };
    use WorkflowStepStatus::{Running, Succeeded};
    // The job that starts an attempt is recorded; a later write without one keeps it.
    assert_eq!(record(Running, 1, Some(a), None).unwrap().1, Some(a));
    assert_eq!(record(Succeeded, 1, None, None).unwrap().1, Some(a));
    // The first commit wins: the same result from another job replays and changes nothing.
    assert_eq!(record(Succeeded, 1, Some(b), None).unwrap().1, Some(a));
    // A new attempt belongs to whoever made it, or to nobody named.
    assert_eq!(record(Running, 2, Some(b), None).unwrap().1, Some(b));
    assert_eq!(record(Running, 3, None, None).unwrap().1, None);

    let (done, _) = record(Succeeded, 3, Some(b), Some(WorkflowRunStatus::Succeeded)).unwrap();
    assert_eq!(done.steps["fetch"].job_id, Some(b));
    assert_eq!((done.runner_job_id, done.runner_attempt), (Some(b), 2));
    assert_eq!(
        conflict(store.claim_runner(10, "etl", run_id, b, 3, 1_020)),
        "run_terminal"
    );
}

#[test]
fn store_enforces_quotas() {
    let store = WorkflowStore::new();
    for i in 0..MAX_WORKFLOWS_PER_TENANT {
        store
            .create_workflow(1, sample_input(&format!("wf-{i}")), 100)
            .expect("within workflow quota");
    }
    let over_wf = store.create_workflow(1, sample_input("wf-overflow"), 100);
    assert!(matches!(over_wf, Err(WorkflowError::QuotaExceeded(_))));

    // Tenant 2 has its own independent quota.
    store
        .create_workflow(2, sample_input("wf-0"), 100)
        .expect("tenant 2 quota independent");

    for _ in 0..MAX_RUNS_PER_WORKFLOW {
        store
            .start_run(2, "wf-0", None, 100)
            .expect("within run quota");
    }
    let over_run = store.start_run(2, "wf-0", None, 100);
    assert!(matches!(over_run, Err(WorkflowError::QuotaExceeded(_))));

    let (run, _) = store.start_run(1, "wf-0", None, 100).expect("run");
    for i in 0..MAX_STEPS_PER_RUN {
        store
            .record_step(
                1,
                "wf-0",
                &run.run_id,
                &format!("step-{i}"),
                StepCheckpointInput {
                    status: WorkflowStepStatus::Succeeded,
                    output_digest: None,
                    error: None,
                    attempt: Some(1),
                    complete_run: None,
                    job_id: None,
                },
                100,
            )
            .expect("within step quota");
    }
    let over_step = store.record_step(
        1,
        "wf-0",
        &run.run_id,
        "step-overflow",
        StepCheckpointInput {
            status: WorkflowStepStatus::Succeeded,
            output_digest: None,
            error: None,
            attempt: Some(1),
            complete_run: None,
            job_id: None,
        },
        100,
    );
    assert!(matches!(over_step, Err(WorkflowError::QuotaExceeded(_))));
}

#[test]
fn store_generations_isolate_idempotency_quota_and_bound_history() {
    let store = WorkflowStore::new();
    let def1 = store
        .create_workflow(1, sample_input("recreated"), 100)
        .expect("create gen 1");
    let (r1, created1) = store
        .start_run(1, "recreated", Some("same-idem".to_owned()), 101)
        .expect("start gen 1");
    assert!(created1);
    assert_eq!(r1.workflow_generation, def1.generation);

    let cancelled = store
        .delete_workflow(1, "recreated", 102)
        .expect("delete gen 1");
    assert_eq!(cancelled, 1);

    // Deleted workflow still lists historical runs while no active definition exists.
    let hist = store.list_runs(1, "recreated").expect("historical list");
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].run_id, r1.run_id);
    assert_eq!(hist[0].status, WorkflowRunStatus::Cancelled);

    // Recreate with same name -> new generation, zero leakage, fresh idempotency key.
    let def2 = store
        .create_workflow(1, sample_input("recreated"), 103)
        .expect("create gen 2");
    assert!(def2.generation > def1.generation);
    assert!(store.list_runs(1, "recreated").unwrap().is_empty());

    let (r2, created2) = store
        .start_run(1, "recreated", Some("same-idem".to_owned()), 104)
        .expect("start gen 2");
    assert!(created2);
    assert_ne!(r2.run_id, r1.run_id);
    assert_eq!(r2.workflow_generation, def2.generation);
    assert_eq!(r2.status, WorkflowRunStatus::Running);

    // Old run remains queryable individually by run_id.
    let old = store
        .get_run(1, "recreated", &r1.run_id)
        .expect("get old run");
    assert_eq!(old.status, WorkflowRunStatus::Cancelled);

    // Repeated delete+recreate with full run batches bounds historical archive cleanly.
    for cycle in 0..6 {
        let base = 200 + cycle * 10_000;
        if cycle > 0 {
            store
                .create_workflow(1, sample_input("recreated"), base)
                .expect("recreate");
        }
        let existing = store.list_runs(1, "recreated").unwrap().len();
        for i in existing..MAX_RUNS_PER_WORKFLOW {
            store
                .start_run(1, "recreated", None, base + i as u64 + 1)
                .expect("within active generation quota");
        }
        assert!(matches!(
            store.start_run(1, "recreated", None, base + 5_000),
            Err(WorkflowError::QuotaExceeded(_))
        ));
        store
            .delete_workflow(1, "recreated", base + 6_000)
            .expect("delete");
    }
    let retained = store.list_runs(1, "recreated").expect("retained history");
    assert_eq!(retained.len(), MAX_HISTORICAL_RUNS_PER_WORKFLOW);
}

#[test]
fn opaque_ids_and_public_json_strip_internal_step_fields() {
    let store = WorkflowStore::new();
    let def = store
        .create_workflow(1, sample_input("opaque-wf"), 100)
        .expect("create");
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_WF, &def.id).is_ok(),
        "expected wf-* id, got {}",
        def.id
    );
    let (run, _) = store.start_run(1, "opaque-wf", None, 101).expect("start");
    assert!(
        rvisor_common::id::validate_opaque_id(rvisor_common::id::ID_PREFIX_WF_RUN, &run.run_id)
            .is_ok(),
        "expected wf-run-* id, got {}",
        run.run_id
    );
    let (run, _) = store
        .record_step(
            1,
            "opaque-wf",
            &run.run_id,
            "step-1",
            StepCheckpointInput {
                status: WorkflowStepStatus::Succeeded,
                output_digest: Some("ab".repeat(32)),
                error: None,
                attempt: Some(2),
                complete_run: None,
                job_id: None,
            },
            102,
        )
        .expect("record step");
    let def_json = super::json_codec::workflow_def_to_json(&def);
    assert_eq!(
        def_json
            .as_object()
            .unwrap()
            .get("id")
            .and_then(crate::json::JsonValue::as_str),
        Some(def.id.as_str())
    );
    let run_json = super::json_codec::workflow_run_to_json(&run);
    let steps = run_json
        .as_object()
        .unwrap()
        .get("steps")
        .and_then(crate::json::JsonValue::as_array)
        .unwrap();
    let step_obj = steps[0].as_object().unwrap();
    assert!(!step_obj.contains_key("attempt"));
    assert!(!step_obj.contains_key("output_digest"));
}
