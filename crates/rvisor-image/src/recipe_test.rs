use std::collections::BTreeMap;

use rvisor_blob::{BlobClass, BlobId, BlobTag, HashAlgorithm};

use super::*;
use crate::build::{BuildStepKind, CopyFrom};
use crate::mounts::CacheSharing;

fn sample_blob(seed: u8) -> BlobId {
    BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        [seed; 32],
    )
}

#[test]
fn multi_stage_recipe_renders_and_compiles_plan() {
    let recipe = ImageRecipe::new()
        .with_platform(TargetPlatform::new("linux", "amd64", None))
        .with_build_arg("PROFILE", "release")
        .stage("builder", ImageBase::Oci("rust:1.85-slim".into()))
        .workdir("/src")
        .env("CARGO_TERM_COLOR", "always")
        .copy(["Cargo.toml", "Cargo.lock"], "/src/")
        .run_with_mounts(
            CommandForm::Shell("cargo build --release".into()),
            vec![
                CacheMountSpec::new("cargo-reg", "/usr/local/cargo/registry")
                    .with_sharing(CacheSharing::Locked),
                CacheMountSpec::new("uv-cache", "/root/.cache/uv"),
            ],
            vec![BindMountSpec::new("src", "/src/src")],
            vec![TmpfsMountSpec::new("/tmp/build").with_size(64 * 1024 * 1024)],
            Some("none".into()),
        )
        .stage("runtime", ImageBase::Scratch)
        .copy_from("builder", ["/src/target/release/app"], "/app")
        .user("1000:1000")
        .label("org.opencontainers.image.title", "polyglot demo")
        .entrypoint(CommandForm::Exec(vec!["/app".into()]))
        .cmd(CommandForm::Exec(vec!["--serve".into()]));

    let df_a = recipe.render_dockerfile().unwrap();
    let df_b = recipe.render_dockerfile().unwrap();
    assert_eq!(df_a, df_b, "Dockerfile rendering must be deterministic");

    let plan = recipe.compile_plan().unwrap();
    assert_eq!(plan.stages.len(), 2);
    assert_eq!(plan.stages[0].name.as_deref(), Some("builder"));
    assert_eq!(plan.stages[1].name.as_deref(), Some("runtime"));

    // Verify RUN mounts and network round-tripped cleanly.
    let run_step = &plan.stages[0].steps[3];
    match &run_step.kind {
        BuildStepKind::Run {
            mounts, network, ..
        } => {
            assert_eq!(mounts.len(), 4);
            assert_eq!(network.as_deref(), Some("none"));
        }
        other => panic!("expected Run step, got {other:?}"),
    }

    // Verify COPY --from=builder resolved to stage 0.
    let copy_from_step = &plan.stages[1].steps[0];
    assert!(matches!(
        copy_from_step.kind,
        BuildStepKind::Copy {
            from: CopyFrom::Stage(0),
            ..
        }
    ));
}

#[test]
fn referenced_bases_and_to_build_spec_resolve_all_base_kinds() {
    let ctx_blob = sample_blob(0x01);
    let pre_blob = sample_blob(0x10);
    let named_blob = sample_blob(0x20);
    let snap_id_blob = sample_blob(0x30);
    let snap_name_blob = sample_blob(0x40);

    let recipe = ImageRecipe::new()
        .stage("s_blob", ImageBase::Blob(pre_blob))
        .run_shell("echo blob")
        .stage("s_named", ImageBase::NamedImage("ubuntu-24.04".into()))
        .run_shell("echo named")
        .stage("s_snap_id", ImageBase::SnapshotId("snap-abc123".into()))
        .run_shell("echo snap-id")
        .stage("s_snap_name", ImageBase::SnapshotName("warm-py312".into()))
        .run_shell("echo snap-name")
        .stage("final", ImageBase::Stage("s_snap_name".into()))
        .copy_from("s_blob", ["/a"], "/a")
        .copy_from("s_named", ["/b"], "/b")
        .copy_from("s_snap_id", ["/c"], "/c");

    let refs = recipe.referenced_bases();
    assert_eq!(refs.len(), 4);
    assert!(refs[0].0.starts_with(RVISOR_BLOB_BASE_PREFIX));
    assert_eq!(refs[1].0, "rvisor-image://ubuntu-24.04");
    assert_eq!(refs[2].0, "rvisor-snap-id://snap-abc123");
    assert_eq!(refs[3].0, "rvisor-snap-name://warm-py312");

    // Missing resolved_bases fails closed.
    let empty = BTreeMap::new();
    assert!(matches!(
        recipe.to_build_spec(ctx_blob, &empty),
        Err(ImageError::BuildPlan(_))
    ));

    // Providing resolved bases (by raw name or full token) succeeds and pins all 4 in stage_base_blobs.
    let mut resolved = BTreeMap::new();
    resolved.insert("ubuntu-24.04".into(), named_blob);
    resolved.insert("rvisor-snap-id://snap-abc123".into(), snap_id_blob);
    resolved.insert("warm-py312".into(), snap_name_blob);

    let (df, spec) = recipe.to_build_spec(ctx_blob, &resolved).unwrap();
    assert!(df.contains("FROM rvisor-blob://"));
    assert!(df.contains("FROM rvisor-image://ubuntu-24.04 AS s_named"));
    assert_eq!(spec.stage_base_blobs.len(), 4);
    assert_eq!(spec.stage_base_blobs.get(&refs[0].0), Some(&pre_blob));
    assert_eq!(
        spec.stage_base_blobs.get("rvisor-image://ubuntu-24.04"),
        Some(&named_blob)
    );
    assert_eq!(
        spec.stage_base_blobs.get("rvisor-snap-id://snap-abc123"),
        Some(&snap_id_blob)
    );
    assert_eq!(
        spec.stage_base_blobs.get("rvisor-snap-name://warm-py312"),
        Some(&snap_name_blob)
    );
}

#[test]
fn validate_rejects_invalid_dags_and_operands() {
    // Empty recipe.
    assert!(ImageRecipe::new().validate().is_err());

    // Duplicate stage names (case-insensitive).
    let dup = ImageRecipe::new()
        .stage("Build", ImageBase::Scratch)
        .stage("build", ImageBase::Scratch);
    assert!(dup.validate().is_err());

    // Forward stage base reference.
    let fwd_base = ImageRecipe::new()
        .stage("first", ImageBase::Stage("second".into()))
        .stage("second", ImageBase::Scratch);
    assert!(fwd_base.validate().is_err());

    // Self stage base reference.
    let self_base = ImageRecipe::new().stage("loop", ImageBase::Stage("loop".into()));
    assert!(self_base.validate().is_err());

    // Forward copy_from reference.
    let fwd_copy = ImageRecipe::new()
        .stage("first", ImageBase::Scratch)
        .copy_from("second", ["/a"], "/b")
        .stage("second", ImageBase::Scratch);
    assert!(fwd_copy.validate().is_err());

    // Forward bind mount from reference.
    let fwd_bind = ImageRecipe::new()
        .stage("first", ImageBase::Scratch)
        .run_with_mounts(
            CommandForm::Shell("ls /mnt".into()),
            vec![],
            vec![BindMountSpec::new("/out", "/mnt").with_from("second")],
            vec![],
            None,
        )
        .stage("second", ImageBase::Scratch);
    assert!(fwd_bind.validate().is_err());

    // Unknown target_stage.
    let bad_target = ImageRecipe::new()
        .stage("only", ImageBase::Scratch)
        .with_target_stage("nonexistent");
    assert!(bad_target.validate().is_err());

    // Empty RUN command.
    let empty_run = ImageRecipe::new()
        .stage("only", ImageBase::Scratch)
        .run_shell("   ");
    assert!(empty_run.validate().is_err());

    // Invalid cache mount target (relative).
    let bad_mount = ImageRecipe::new()
        .stage("only", ImageBase::Scratch)
        .run_cached(
            CommandForm::Shell("echo hi".into()),
            vec![CacheMountSpec::new("c", "relative/path")],
        );
    assert!(bad_mount.validate().is_err());

    // Trailing backslash line-continuation injection in WORKDIR, USER, and RUN shell form.
    assert!(
        ImageRecipe::new()
            .stage("only", ImageBase::Scratch)
            .workdir("/app\\")
            .validate()
            .is_err()
    );
    assert!(
        ImageRecipe::new()
            .stage("only", ImageBase::Scratch)
            .user("root\\  ")
            .validate()
            .is_err()
    );
    assert!(
        ImageRecipe::new()
            .stage("only", ImageBase::Scratch)
            .run_shell("echo hi \\")
            .validate()
            .is_err()
    );

    // Leading `--` flag-smuggling in RUN shell form.
    assert!(
        ImageRecipe::new()
            .stage("only", ImageBase::Scratch)
            .run_shell("--network=host id")
            .validate()
            .is_err()
    );

    // Unvalidated platform injection in FROM --platform=.
    assert!(
        ImageRecipe::new()
            .stage("only", ImageBase::Scratch)
            .with_platform(TargetPlatform::new("linux", "amd64\nRUN id", None))
            .validate()
            .is_err()
    );
}
