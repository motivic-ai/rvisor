use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rvisor_blob::{BlobId, LocalDirStore};
use rvisor_image::{ImageConfig, ImageError, ImageOverlay, IngestOptions, ingest_dir};
use rvisor_worker::{
    ImageBuildConfig, ImageBuildError, ImageBuildJobRunner, StepNetwork, StepSandboxExit,
};

use crate::harness::{
    FakeStepSandbox, TempDir, build_base_image, commit_sandbox_overlay, make_spec_for_dockerfile,
    test_job_id,
};

#[test]
fn step_sandbox_refuses_unsupported_run_features_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-refusals");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|req, store| {
            let img = commit_sandbox_overlay(store, req.image, &ImageOverlay::new())?;
            Ok(StepSandboxExit {
                status: 0,
                image: Some(img),
                output_tail: String::new(),
            })
        }),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let cases: &[(&str, &str, &str)] = &[
        (
            "mount",
            "FROM base:test\nRUN --mount=type=cache,target=/var/cache echo hi\n",
            "--mount",
        ),
        (
            "network-host",
            "FROM base:test\nRUN --network=host echo hi\n",
            "--network=host",
        ),
        (
            "network-HOST",
            "FROM base:test\nRUN --network=HOST echo hi\n",
            "--network=HOST",
        ),
        (
            "network-bridge",
            "FROM base:test\nRUN --network=bridge echo hi\n",
            "--network=bridge",
        ),
        (
            "security-insecure",
            "FROM base:test\nRUN --security=insecure echo hi\n",
            "--security=insecure",
        ),
        (
            "security-INSECURE",
            "FROM base:test\nRUN --security=INSECURE echo hi\n",
            "--security=INSECURE",
        ),
        (
            "security-privileged",
            "FROM base:test\nRUN --security=privileged echo hi\n",
            "--security=privileged",
        ),
        (
            "heredoc",
            "FROM base:test\nRUN <<EOF\necho hi\nEOF\n",
            "heredoc",
        ),
        (
            "user-uid",
            "FROM base:test\nUSER 1000\nRUN echo hi\n",
            "1000",
        ),
        (
            "user-name",
            "FROM base:test\nUSER nobody\nRUN echo hi\n",
            "nobody",
        ),
        (
            "user-root-nonroot-group",
            "FROM base:test\nUSER root:1000\nRUN echo hi\n",
            "root:1000",
        ),
        (
            "user-nonroot-root-group",
            "FROM base:test\nUSER 1000:0\nRUN echo hi\n",
            "1000:0",
        ),
        (
            "user-trailing-colon",
            "FROM base:test\nUSER root:\nRUN echo hi\n",
            "root:",
        ),
        ("empty-exec", "FROM base:test\nRUN []\n", "empty exec-form"),
    ];

    for (i, (label, df, expected_substr)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, base_id);
        let err = runner
            .execute_job(
                test_job_id(110 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains("step "),
            "case {label}: error must name stage and step: {msg}"
        );
        assert!(
            msg.contains(expected_substr),
            "case {label}: expected {expected_substr:?} in {msg:?}"
        );
    }

    assert!(
        sandbox.requests().is_empty(),
        "sandbox must never be invoked for refused RUN steps"
    );
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);

    // Allowed flags: absent, `--network=default`, `--network=none`, `--security=sandbox`.
    let ok_spec = make_spec_for_dockerfile(
        &shared,
        &tmp.path().join("allowed"),
        concat!(
            "FROM base:test\n",
            "USER root:root\n",
            "RUN echo absent-net\n",
            "RUN --network=default echo default-net\n",
            "RUN --network=none --security=sandbox echo none-net\n",
        ),
        base_id,
    );
    runner
        .execute_job(test_job_id(150), ok_spec, Arc::new(AtomicBool::new(false)))
        .expect("allowed flags and root user must succeed");
    let reqs = sandbox.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].network, StepNetwork::Default);
    assert_eq!(reqs[1].network, StepNetwork::Default);
    assert_eq!(reqs[2].network, StepNetwork::None);
}

#[test]
fn step_sandbox_refuses_invalid_env_entries_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-invalid-env");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());

    let empty_key_base_dir = tmp.path().join("empty-key-base");
    fs::create_dir_all(&empty_key_base_dir).expect("mkdir empty-key-base");
    let empty_key_base_id = ingest_dir(
        shared.as_ref(),
        &empty_key_base_dir,
        ImageConfig {
            env: vec!["=from-base".into()],
            ..ImageConfig::default()
        },
        &IngestOptions::default(),
    )
    .expect("ingest empty-key base")
    .image_id;

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called for invalid env")),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let cases: &[(&str, BlobId, &str, &str)] = &[
        (
            "eq-in-key",
            base_id,
            "FROM base:test\nENV A=real\nENV \"A=B\"=evil\nRUN echo hi\n",
            "\"A=B\"",
        ),
        (
            "nul-in-key",
            base_id,
            "FROM base:test\nENV \"BAD\0KEY\"=val\nRUN echo hi\n",
            "\"BAD\\0KEY\"",
        ),
        (
            "nul-in-val",
            base_id,
            "FROM base:test\nENV BAD_VAL=\"foo\0bar\"\nRUN echo hi\n",
            "\"BAD_VAL\"",
        ),
        (
            "empty-key",
            empty_key_base_id,
            "FROM base:test\nRUN echo hi\n",
            "\"\"",
        ),
    ];

    for (i, (label, stage_base, df, expected_key)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, *stage_base);
        let err = runner
            .execute_job(
                test_job_id(160 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains("step "),
            "case {label}: error must name stage and step: {msg}"
        );
        assert!(
            msg.contains(expected_key),
            "case {label}: error must name offending key {expected_key}: {msg}"
        );
    }

    assert!(sandbox.requests().is_empty());
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);
}

#[test]
fn step_sandbox_refuses_unlaunchable_arguments_without_calling_sandbox() {
    let tmp = TempDir::new("sandbox-bad-args");
    let shared = Arc::new(LocalDirStore::open(tmp.path().join("shared")).expect("open shared"));
    let base_id = build_base_image(&shared, tmp.path());
    let base_with_workdir = |label: &str, working_dir: String| {
        let dir = tmp.path().join(label);
        fs::create_dir_all(&dir).expect("mkdir base");
        ingest_dir(
            shared.as_ref(),
            &dir,
            ImageConfig {
                working_dir,
                ..ImageConfig::default()
            },
            &IngestOptions::default(),
        )
        .expect("ingest base with workdir")
        .image_id
    };
    let nul_cwd_base = base_with_workdir("nul-cwd-base", "/work\0dir".into());
    let long_cwd_base = base_with_workdir("long-cwd-base", format!("/{}", "w".repeat(4095)));

    let sandbox = Arc::new(FakeStepSandbox::new(
        shared.clone(),
        Box::new(|_, _| panic!("sandbox must not be called for unlaunchable arguments")),
    ));
    let runner = ImageBuildJobRunner::new(shared.clone(), ImageBuildConfig::default())
        .with_step_sandbox(sandbox.clone());

    let big = "x".repeat(128 * 1024);
    let many_env: String = (0..1025).map(|i| format!("ENV V{i}=1\n")).collect();
    let many_args: String = (0..1025)
        .map(|i| format!("\"a{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let near_limit = "y".repeat(120 * 1024);
    let total_env: String = (0..8).map(|i| format!("ENV T{i}={near_limit}\n")).collect();
    let cases: Vec<(&str, BlobId, String, &str)> = vec![
        (
            "exec-nul",
            base_id,
            "FROM base:test\nRUN [\"/bin/echo\", \"a\\u0000b\"]\n".into(),
            "argument 1 contains NUL",
        ),
        (
            "shell-nul",
            base_id,
            "FROM base:test\nSHELL [\"/bin/sh\\u0000\", \"-c\"]\nRUN echo hi\n".into(),
            "argument 0 contains NUL",
        ),
        (
            "exec-empty-program",
            base_id,
            "FROM base:test\nRUN [\"\"]\n".into(),
            "empty program name",
        ),
        (
            "shell-empty-program",
            base_id,
            "FROM base:test\nSHELL [\"\", \"-c\"]\nRUN echo hi\n".into(),
            "empty program name",
        ),
        (
            "cwd-nul",
            nul_cwd_base,
            "FROM base:test\nRUN echo hi\n".into(),
            "invalid working directory",
        ),
        (
            "cwd-long",
            long_cwd_base,
            "FROM base:test\nRUN echo hi\n".into(),
            "path length 4096 bytes exceeds MAX_STAGE_WORKDIR_BYTES",
        ),
        (
            "env-entry-long",
            base_id,
            format!("FROM base:test\nENV BIG={big}\nRUN echo hi\n"),
            "environment variable \"BIG\" is 131076 bytes",
        ),
        (
            "script-long",
            base_id,
            format!("FROM base:test\nRUN : {big}\n"),
            "argument 2 is 131074 bytes",
        ),
        (
            "env-count",
            base_id,
            format!("FROM base:test\n{many_env}RUN echo hi\n"),
            "MAX_STAGE_ENV_VARS",
        ),
        (
            "argv-count",
            base_id,
            format!("FROM base:test\nRUN [{many_args}]\n"),
            "has 1025 arguments, more than 1024",
        ),
        (
            "total-bytes",
            base_id,
            format!("FROM base:test\n{total_env}RUN : {near_limit}\n"),
            "bytes together, more than 1048576",
        ),
    ];

    for (i, (label, stage_base, df, expected)) in cases.iter().enumerate() {
        let spec_id = make_spec_for_dockerfile(&shared, &tmp.path().join(label), df, *stage_base);
        let err = runner
            .execute_job(
                test_job_id(180 + i as u64),
                spec_id,
                Arc::new(AtomicBool::new(false)),
            )
            .expect_err(&format!("case {label} must be refused"));
        let msg = match err {
            ImageBuildError::Execution(ImageError::BuildPlan(m)) => m,
            other => panic!("case {label}: expected Execution(BuildPlan), got {other:?}"),
        };
        assert!(
            msg.contains("stage 0") && msg.contains(expected),
            "case {label}: expected {expected:?} in {:?}",
            &msg[..msg.len().min(300)]
        );
    }

    assert!(sandbox.requests().is_empty());
    assert_eq!(runner.stats().failed, cases.len() as u64);
    assert_eq!(runner.stats().succeeded, 0);
}
