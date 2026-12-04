use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobClass, BlobId, BlobStore, IndexKind, LocalDirStore, hash_index};
use rvisor_image::{BuildIndex, ImageError, ImageOverlay};
use rvisor_protocol::ExitReason;
use rvisor_worker::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, ImageBuildStats, StepSandboxError,
    StepSandboxExit,
};

use crate::harness::{
    FakeStepSandbox, MultiStageDeadArtifactRunner, TempDir, build_base_image,
    commit_sandbox_overlay, make_spec_for_dockerfile, test_job_id,
};

fn wait_until_deadline(deadline: Instant, max_wait: Duration) {
    let target = deadline.min(Instant::now() + max_wait);
    while let Some(rem) = target.checked_duration_since(Instant::now()) {
        std::thread::sleep(rem);
    }
    assert!(
        Instant::now() >= deadline,
        "bounded wait did not reach deadline"
    );
}

fn build_index_ids_in_store(store: &LocalDirStore) -> HashSet<BlobId> {
    store
        .list(Some(BlobClass::Index))
        .expect("list index blobs")
        .into_iter()
        .filter_map(|(id, _)| {
            let env = store.get_index(&id).ok()?;
            (env.kind == IndexKind::BuildIndex).then_some(id)
        })
        .collect()
}

#[test]
fn step_sandbox_error_mapping_nonzero_missing_image_and_err() {
    let tmp = TempDir::new("sandbox-errors");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN fail-me\n",
        base_id,
    );

    // 1. Non-zero exit status carries stage, step, status, and output_tail.
    let nonzero_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 42,
                image: None,
                output_tail: "fatal: missing header.h".into(),
            })
        }),
    ));
    let runner_nonzero = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(nonzero_sandbox);
    let err = runner_nonzero
        .execute_job(test_job_id(200), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero status must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0"), "missing stage in {msg:?}");
    assert!(msg.contains("step 0"), "missing step in {msg:?}");
    assert!(msg.contains("42"), "missing status in {msg:?}");
    assert!(
        msg.contains("fatal: missing header.h"),
        "missing output tail in {msg:?}"
    );
    assert_eq!(runner_nonzero.stats().failed, 1);
    assert_eq!(runner_nonzero.stats().succeeded, 0);

    // 1b. Empty output_tail on non-zero status must not leave a trailing ": ".
    let nonzero_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 7,
                image: None,
                output_tail: String::new(),
            })
        }),
    ));
    let runner_nonzero_empty =
        ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
            .with_step_sandbox(nonzero_empty_sandbox);
    let err = runner_nonzero_empty
        .execute_job(test_job_id(203), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero status with empty tail must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");
    assert!(msg.contains("status 7"), "missing status in {msg:?}");

    // 2. Status 0 without an exported image fails with stage, step, and detail (and no trailing ": " when empty).
    let no_image_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 0,
                image: None,
                output_tail: "export skipped".into(),
            })
        }),
    ));
    let runner_no_img = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(no_image_sandbox);
    let err = runner_no_img
        .execute_job(test_job_id(201), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("status 0 without image must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0") && msg.contains("step 0"));
    assert!(msg.contains("export skipped"), "missing tail in {msg:?}");
    assert_eq!(runner_no_img.stats().failed, 1);

    let no_image_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Ok(StepSandboxExit {
                status: 0,
                image: None,
                output_tail: String::new(),
            })
        }),
    ));
    let runner_no_img_empty = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(no_image_empty_sandbox);
    let err = runner_no_img_empty
        .execute_job(test_job_id(204), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("status 0 without image and empty tail must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");

    // 3. Sandbox Err(Failed(message)) fails with stage, step, and message (and no trailing ": " when empty).
    let err_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| {
            Err(StepSandboxError::Failed(
                "warden launch failed: ENOMEM".into(),
            ))
        }),
    ));
    let runner_err = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(err_sandbox);
    let err = runner_err
        .execute_job(test_job_id(202), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("sandbox Err must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("stage 0") && msg.contains("step 0"));
    assert!(
        msg.contains("warden launch failed: ENOMEM"),
        "missing error message in {msg:?}"
    );
    assert_eq!(runner_err.stats().failed, 1);

    let err_empty_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| Err(StepSandboxError::Failed(String::new()))),
    ));
    let runner_err_empty = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(err_empty_sandbox);
    let err = runner_err_empty
        .execute_job(test_job_id(205), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("sandbox Failed with empty message must fail");
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(!msg.ends_with(": "), "trailing colon in {msg:?}");

    // 4. Status 0 with absent image id, non-RVIM ids (data blob, BuildIndex), and non-zero status
    //    with Some(valid_image) must all fail without caching anything for the step.
    let (data_blob_id, _) = shared
        .put_data(b"not-an-rvim-image")
        .expect("put data blob");
    let mut bi = BuildIndex::new();
    bi.add_base_image(base_id);
    let build_index_id = bi.store(shared.as_ref()).expect("store BuildIndex");
    let missing_id = hash_index(b"absent-exported-rvim");
    let valid_image = commit_sandbox_overlay(shared.as_ref(), base_id, &ImageOverlay::new())
        .expect("commit valid image");

    let invalid_exit_cases: &[(&str, StepSandboxExit)] = &[
        (
            "absent-image",
            StepSandboxExit {
                status: 0,
                image: Some(missing_id),
                output_tail: String::new(),
            },
        ),
        (
            "data-blob-id",
            StepSandboxExit {
                status: 0,
                image: Some(data_blob_id),
                output_tail: String::new(),
            },
        ),
        (
            "build-index-id",
            StepSandboxExit {
                status: 0,
                image: Some(build_index_id),
                output_tail: String::new(),
            },
        ),
        (
            "nonzero-with-valid-image",
            StepSandboxExit {
                status: 9,
                image: Some(valid_image),
                output_tail: "ignored image".into(),
            },
        ),
    ];

    let build_indices_before = build_index_ids_in_store(&shared);
    for (i, (label, exit)) in invalid_exit_cases.iter().enumerate() {
        let exit_clone = exit.clone();
        let bad_sandbox = Arc::new(FakeStepSandbox::new(
            shared.clone(),
            Box::new(move |_, _| Ok(exit_clone.clone())),
        ));
        let bad_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
            .with_step_sandbox(bad_sandbox);
        let err = bad_runner
            .execute_job(
                test_job_id(210 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must fail"));
        assert!(
            matches!(err, ImageBuildError::Execution(_)),
            "case {label}: expected Execution error, got {err:?}"
        );
        if *label == "nonzero-with-valid-image" {
            let msg = match err {
                ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
                other => panic!("case {label}: expected BuildPlan error, got {other:?}"),
            };
            assert!(msg.contains("status 9") && msg.contains("ignored image"));
        }
        assert_eq!(bad_runner.stats().failed, 1);
        assert_eq!(bad_runner.stats().succeeded, 0);
        assert_eq!(
            build_index_ids_in_store(&shared),
            build_indices_before,
            "case {label}: failing step must not persist any BuildIndex or receipt"
        );
    }
}

#[test]
fn step_sandbox_cancel_during_step_and_precedence() {
    let tmp = TempDir::new("sandbox-cancel");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN long-task\n",
        base_id,
    );

    // 1. Sandbox returning StepSandboxError::Cancelled yields ImageBuildError::Cancelled even
    //    without the external flag being flipped by the fake.
    let cancel_err_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| Err(StepSandboxError::Cancelled)),
    ));
    let cancel_err_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(cancel_err_sandbox.clone());
    let err = cancel_err_runner
        .execute_job(test_job_id(400), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("Cancelled sandbox error must return Cancelled");
    assert!(matches!(err, ImageBuildError::Cancelled));
    assert_eq!(err.exit_reason(), ExitReason::Killed);
    assert_eq!(cancel_err_sandbox.requests().len(), 1);
    assert_eq!(
        cancel_err_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 0,
            cancelled: 1,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );

    // 2. Cancel flag set during a step while sandbox returns Failed also maps to Cancelled.
    let cancel_flag_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            req.cancel.store(true, Ordering::Release);
            Err(StepSandboxError::Failed(
                "stopped because cancel was set".into(),
            ))
        }),
    ));
    let cancel_flag_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(cancel_flag_sandbox.clone());
    let err = cancel_flag_runner
        .execute_job(test_job_id(401), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("cancelled step must return Cancelled");
    assert!(matches!(err, ImageBuildError::Cancelled));
    assert_eq!(cancel_flag_sandbox.requests().len(), 1);
    assert_eq!(
        cancel_flag_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 0,
            cancelled: 1,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );

    // 3. Explicit `with_step_runner` keeps precedence over `with_step_sandbox`.
    let unused_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called when with_step_runner is set")),
    ));
    let explicit_runner = Arc::new(MultiStageDeadArtifactRunner { fail_on_run: false });
    let both_runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(unused_sandbox.clone())
        .with_step_runner(explicit_runner);
    both_runner
        .execute_job(test_job_id(402), spec_id, Arc::new(AtomicBool::new(false)))
        .expect("explicit StepRunner should take precedence");
    assert!(unused_sandbox.requests().is_empty());
}

#[test]
fn step_sandbox_timeout_during_step() {
    let tmp = TempDir::new("sandbox-timeout");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN long-task\n",
        base_id,
    );

    let timeout_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            let deadline = req.deadline.expect("deadline must be passed to sandbox");
            wait_until_deadline(deadline, Duration::from_secs(5));
            Err(StepSandboxError::TimedOut)
        }),
    ));
    let timeout_runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_timeout(Duration::from_secs(2)),
    )
    .with_step_sandbox(timeout_sandbox.clone());

    let err = timeout_runner
        .execute_job(test_job_id(403), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("timeout during step must return TimedOut");
    assert_eq!(
        timeout_sandbox.requests().len(),
        1,
        "sandbox must have been invoked once"
    );
    assert!(matches!(err, ImageBuildError::TimedOut { .. }));
    assert_eq!(err.exit_reason(), ExitReason::Killed);
    assert_eq!(
        timeout_runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 1,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}

#[test]
fn step_sandbox_nonzero_exit_after_deadline_returns_execution() {
    let tmp = TempDir::new("sandbox-nonzero-after-deadline");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let spec_id = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("ctx"),
        "FROM base:test\nRUN fail-after-deadline\n",
        base_id,
    );

    let late_fail_sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, _| {
            let deadline = req.deadline.expect("deadline must be passed to sandbox");
            wait_until_deadline(deadline, Duration::from_secs(5));
            Ok(StepSandboxExit {
                status: 42,
                image: None,
                output_tail: "failed after deadline".into(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(
        shared.clone(),
        ImageBuildConfig::default().with_timeout(Duration::from_secs(2)),
    )
    .with_step_sandbox(late_fail_sandbox.clone());

    let err = runner
        .execute_job(test_job_id(404), spec_id, Arc::new(AtomicBool::new(false)))
        .expect_err("non-zero exit after deadline must fail with Execution");
    assert_eq!(
        late_fail_sandbox.requests().len(),
        1,
        "sandbox must have been invoked once"
    );
    assert_eq!(err.exit_reason(), ExitReason::Failed);
    let msg = match err {
        ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
        other => panic!("expected Execution(BuildPlan), got {other:?}"),
    };
    assert!(msg.contains("42"), "missing exit status in {msg:?}");
    assert!(
        msg.contains("failed after deadline"),
        "missing output tail in {msg:?}"
    );
    assert_eq!(
        runner.stats(),
        ImageBuildStats {
            succeeded: 0,
            failed: 1,
            cancelled: 0,
            total_cache_hits: 0,
            total_cache_misses: 0,
        }
    );
}
