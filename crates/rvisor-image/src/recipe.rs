//! Language-agnostic programmatic multi-stage image DAG builder ([`ImageRecipe`]).
//!
//! Provides a universal, structured API over `rvisor-image`'s layer DAG primitives (`FROM`,
//! `COPY`, `COPY --from`, `RUN` with typed cache/bind/tmpfs mounts, `ENV`, `WORKDIR`, `USER`,
//! `ENTRYPOINT`, `CMD`, `LABEL`) that validates DAG invariants, emits canonical deterministic
//! Dockerfiles, compiles directly into [`BuildPlan`], and produces [`ImageBuildSpec`] payloads
//! with resolved `stage_base_blobs`.

use std::collections::{BTreeMap, HashMap, HashSet};

use rvisor_blob::{BlobId, format_blob_id_hex};
use rvisor_common::json::{self, Value};

use crate::build::{BuildOptions, BuildPlan};
use crate::dockerfile::{CommandForm, Dockerfile};
use crate::error::ImageError;
use crate::mounts::{BindMountSpec, CacheMountSpec, TmpfsMountSpec};
use crate::registry::TargetPlatform;
use crate::spec::ImageBuildSpec;

/// Prefix for pre-ingested `RVIM` blob base tokens in rendered Dockerfiles.
pub const RVISOR_BLOB_BASE_PREFIX: &str = "rvisor-blob://";
/// Prefix for control-plane named image base tokens in rendered Dockerfiles.
pub const RVISOR_IMAGE_BASE_PREFIX: &str = "rvisor-image://";
/// Prefix for snapshot-ID base tokens in rendered Dockerfiles.
pub const RVISOR_SNAP_ID_BASE_PREFIX: &str = "rvisor-snap-id://";
/// Prefix for named-snapshot base tokens in rendered Dockerfiles.
pub const RVISOR_SNAP_NAME_BASE_PREFIX: &str = "rvisor-snap-name://";

/// Base filesystem source for an [`ImageStage`].
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ImageBase {
    /// Empty root filesystem (`FROM scratch`).
    Scratch,
    /// Remote or pre-pinned OCI image reference (e.g. `docker.io/library/alpine:3.20`).
    Oci(String),
    /// Pre-ingested content-addressed `RVIM` [`BlobId`].
    Blob(BlobId),
    /// Logical named image managed by the control plane (e.g. `ubuntu-latest`).
    NamedImage(String),
    /// Explicit snapshot identifier.
    SnapshotId(String),
    /// Logical named snapshot.
    SnapshotName(String),
    /// Inherit from an earlier named stage in the same [`ImageRecipe`].
    Stage(String),
}

impl ImageBase {
    /// Return the deterministic `FROM` token emitted when rendering a Dockerfile.
    pub fn from_token(&self) -> String {
        match self {
            Self::Scratch => "scratch".to_owned(),
            Self::Oci(r) => r.clone(),
            Self::Blob(id) => format!("{RVISOR_BLOB_BASE_PREFIX}{}", format_blob_id_hex(id)),
            Self::NamedImage(name) => format!("{RVISOR_IMAGE_BASE_PREFIX}{name}"),
            Self::SnapshotId(id) => format!("{RVISOR_SNAP_ID_BASE_PREFIX}{id}"),
            Self::SnapshotName(name) => format!("{RVISOR_SNAP_NAME_BASE_PREFIX}{name}"),
            Self::Stage(name) => name.clone(),
        }
    }
}

/// Universal layer DAG step inside an [`ImageStage`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecipeStep {
    /// Copy paths from the build context into the stage filesystem.
    Copy {
        sources: Vec<String>,
        dest: String,
        chown: Option<String>,
        chmod: Option<String>,
    },
    /// Copy paths from an earlier named stage into the current stage filesystem.
    CopyFrom {
        stage: String,
        sources: Vec<String>,
        dest: String,
        chown: Option<String>,
        chmod: Option<String>,
    },
    /// Execute a command inside the stage rootfs with optional typed mounts and network mode.
    Run {
        command: CommandForm,
        caches: Vec<CacheMountSpec>,
        binds: Vec<BindMountSpec>,
        tmpfs: Vec<TmpfsMountSpec>,
        network: Option<String>,
    },
    /// Set environment variables (`ENV`).
    Env(Vec<(String, String)>),
    /// Set the working directory (`WORKDIR`).
    Workdir(String),
    /// Set the active user (`USER`).
    User(String),
    /// Configure the container entrypoint (`ENTRYPOINT`).
    Entrypoint(CommandForm),
    /// Configure the default command (`CMD`).
    Cmd(CommandForm),
    /// Attach OCI image metadata labels (`LABEL`).
    Label(Vec<(String, String)>),
}

/// Single named stage in a multi-stage [`ImageRecipe`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ImageStage {
    /// Stage alias (`AS <name>`).
    pub name: String,
    /// Base image or earlier stage.
    pub base: ImageBase,
    /// Optional per-stage platform override (`FROM --platform=...`).
    pub platform: Option<TargetPlatform>,
    /// Ordered layer DAG steps for this stage.
    pub steps: Vec<RecipeStep>,
}

/// Fluent, language-agnostic multi-stage image DAG builder.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ImageRecipe {
    /// Ordered build stages.
    pub stages: Vec<ImageStage>,
    /// Optional target stage name (`--target <stage>`).
    pub target_stage: Option<String>,
    /// Default target platform for the build.
    pub platform: TargetPlatform,
    /// `--build-arg KEY=VALUE` overrides forwarded to [`BuildOptions`] / [`ImageBuildSpec`].
    pub build_args: BTreeMap<String, String>,
}

impl ImageRecipe {
    /// Create an empty [`ImageRecipe`] targeting [`TargetPlatform::host_linux`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Start a new named stage derived from `base`. Subsequent step builder methods append to
    /// this stage until another stage is added.
    pub fn stage(mut self, name: impl Into<String>, base: ImageBase) -> Self {
        self.stages.push(ImageStage {
            name: name.into(),
            base,
            platform: None,
            steps: Vec::new(),
        });
        self
    }

    /// Start a new named stage derived from `base` with an explicit `--platform` override.
    pub fn stage_for_platform(
        mut self,
        name: impl Into<String>,
        base: ImageBase,
        platform: TargetPlatform,
    ) -> Self {
        let canonical = TargetPlatform::new(platform.os, platform.arch, platform.variant);
        self.stages.push(ImageStage {
            name: name.into(),
            base,
            platform: Some(canonical),
            steps: Vec::new(),
        });
        self
    }

    /// Append a [`RecipeStep`] to the current (most recently added) stage.
    pub fn step(mut self, step: RecipeStep) -> Self {
        if let Some(stage) = self.stages.last_mut() {
            stage.steps.push(step);
        } else {
            // Preserve the step in an unnamed stage so `validate()` surfaces a clear error
            // rather than panicking.
            self.stages.push(ImageStage {
                name: String::new(),
                base: ImageBase::Scratch,
                platform: None,
                steps: vec![step],
            });
        }
        self
    }

    /// Append a `COPY` step from the build context.
    pub fn copy<I, S>(self, sources: I, dest: impl Into<String>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.copy_with_opts(sources, dest, None, None)
    }

    /// Append a `COPY` step from the build context with optional `--chown` and `--chmod`.
    pub fn copy_with_opts<I, S>(
        self,
        sources: I,
        dest: impl Into<String>,
        chown: Option<String>,
        chmod: Option<String>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.step(RecipeStep::Copy {
            sources: sources.into_iter().map(Into::into).collect(),
            dest: dest.into(),
            chown,
            chmod,
        })
    }

    /// Append a `COPY --from=<stage>` step from an earlier named stage.
    pub fn copy_from<I, S>(
        self,
        stage: impl Into<String>,
        sources: I,
        dest: impl Into<String>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.copy_from_with_opts(stage, sources, dest, None, None)
    }

    /// Append a `COPY --from=<stage>` step with optional `--chown` and `--chmod`.
    pub fn copy_from_with_opts<I, S>(
        self,
        stage: impl Into<String>,
        sources: I,
        dest: impl Into<String>,
        chown: Option<String>,
        chmod: Option<String>,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.step(RecipeStep::CopyFrom {
            stage: stage.into(),
            sources: sources.into_iter().map(Into::into).collect(),
            dest: dest.into(),
            chown,
            chmod,
        })
    }

    /// Append a shell-form `RUN` step.
    pub fn run_shell(self, command: impl Into<String>) -> Self {
        self.step(RecipeStep::Run {
            command: CommandForm::Shell(command.into()),
            caches: Vec::new(),
            binds: Vec::new(),
            tmpfs: Vec::new(),
            network: None,
        })
    }

    /// Append an exec-form `RUN [...]` step.
    pub fn run_exec<I, S>(self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.step(RecipeStep::Run {
            command: CommandForm::Exec(args.into_iter().map(Into::into).collect()),
            caches: Vec::new(),
            binds: Vec::new(),
            tmpfs: Vec::new(),
            network: None,
        })
    }

    /// Append a `RUN` step with typed `type=cache` mounts.
    pub fn run_cached(self, command: CommandForm, caches: Vec<CacheMountSpec>) -> Self {
        self.step(RecipeStep::Run {
            command,
            caches,
            binds: Vec::new(),
            tmpfs: Vec::new(),
            network: None,
        })
    }

    /// Append a `RUN` step with full typed cache, bind, and tmpfs mounts and optional network mode.
    pub fn run_with_mounts(
        self,
        command: CommandForm,
        caches: Vec<CacheMountSpec>,
        binds: Vec<BindMountSpec>,
        tmpfs: Vec<TmpfsMountSpec>,
        network: Option<String>,
    ) -> Self {
        self.step(RecipeStep::Run {
            command,
            caches,
            binds,
            tmpfs,
            network,
        })
    }

    /// Append an `ENV` step setting a single variable.
    pub fn env(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.step(RecipeStep::Env(vec![(key.into(), value.into())]))
    }

    /// Append an `ENV` step setting multiple variables.
    pub fn envs<I, K, V>(self, kvs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.step(RecipeStep::Env(
            kvs.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        ))
    }

    /// Append a `WORKDIR` step.
    pub fn workdir(self, path: impl Into<String>) -> Self {
        self.step(RecipeStep::Workdir(path.into()))
    }

    /// Append a `USER` step.
    pub fn user(self, user: impl Into<String>) -> Self {
        self.step(RecipeStep::User(user.into()))
    }

    /// Append an `ENTRYPOINT` step.
    pub fn entrypoint(self, command: CommandForm) -> Self {
        self.step(RecipeStep::Entrypoint(command))
    }

    /// Append a `CMD` step.
    pub fn cmd(self, command: CommandForm) -> Self {
        self.step(RecipeStep::Cmd(command))
    }

    /// Append a `LABEL` step setting a single label.
    pub fn label(self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.step(RecipeStep::Label(vec![(key.into(), value.into())]))
    }

    /// Append a `LABEL` step setting multiple labels.
    pub fn labels<I, K, V>(self, kvs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.step(RecipeStep::Label(
            kvs.into_iter().map(|(k, v)| (k.into(), v.into())).collect(),
        ))
    }

    /// Select a specific target stage (`--target`).
    pub fn with_target_stage(mut self, stage: impl Into<String>) -> Self {
        self.target_stage = Some(stage.into());
        self
    }

    /// Set the target platform (`os/arch[/variant]`).
    pub fn with_platform(mut self, platform: TargetPlatform) -> Self {
        self.platform = TargetPlatform::new(platform.os, platform.arch, platform.variant);
        self
    }

    /// Add a `--build-arg KEY=VALUE` override.
    pub fn with_build_arg(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.build_args.insert(key.into(), value.into());
        self
    }

    /// Validate all stages, DAG dependencies, mount specifications, and step operands.
    pub fn validate(&self) -> Result<(), ImageError> {
        if self.stages.is_empty() {
            return Err(ImageError::BuildPlan(
                "ImageRecipe must contain at least one stage".into(),
            ));
        }

        // First pass: validate stage names and check uniqueness.
        let mut all_stages: HashMap<String, usize> = HashMap::with_capacity(self.stages.len());
        for (idx, stage) in self.stages.iter().enumerate() {
            if !is_valid_stage_name(&stage.name) {
                return Err(ImageError::BuildPlan(format!(
                    "stage {idx} has invalid stage name {:?}",
                    stage.name
                )));
            }
            let lower = stage.name.to_ascii_lowercase();
            if all_stages.insert(lower, idx).is_some() {
                return Err(ImageError::BuildPlan(format!(
                    "duplicate stage name {:?} in ImageRecipe",
                    stage.name
                )));
            }
        }

        if let Some(ref target) = self.target_stage
            && !all_stages.contains_key(&target.to_ascii_lowercase())
        {
            return Err(ImageError::BuildPlan(format!(
                "target stage {target:?} not found in ImageRecipe"
            )));
        }

        validate_platform(&self.platform, "recipe platform")?;

        // Second pass: validate bases, forward/cyclic refs, and every step.
        let mut prior_stages: HashMap<String, usize> = HashMap::with_capacity(self.stages.len());
        for (idx, stage) in self.stages.iter().enumerate() {
            if let Some(ref plat) = stage.platform {
                validate_platform(plat, &format!("stage {idx} platform"))?;
            }
            validate_base(&stage.base, idx, &stage.name, &prior_stages, &all_stages)?;
            for (step_idx, step) in stage.steps.iter().enumerate() {
                validate_step(step, idx, step_idx, &prior_stages, &all_stages)?;
            }
            prior_stages.insert(stage.name.to_ascii_lowercase(), idx);
        }

        Ok(())
    }

    /// Return deduplicated `(from_token, ImageBase)` pairs for every external base referenced by
    /// stages in this recipe (excluding `Scratch` and internal `Stage` references).
    pub fn referenced_bases(&self) -> Vec<(String, ImageBase)> {
        let mut seen: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        for stage in &self.stages {
            match &stage.base {
                ImageBase::Scratch | ImageBase::Stage(_) => {}
                other => {
                    let token = other.from_token();
                    if seen.insert(token.clone()) {
                        out.push((token, other.clone()));
                    }
                }
            }
        }
        out
    }

    /// Validate this recipe and emit a deterministic, canonical Dockerfile that round-trips
    /// cleanly through [`Dockerfile::parse`] and [`BuildPlan::compile`].
    pub fn render_dockerfile(&self) -> Result<String, ImageError> {
        self.validate()?;

        let mut out = String::new();
        for (idx, stage) in self.stages.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str("FROM ");
            if let Some(ref plat) = stage.platform {
                out.push_str("--platform=");
                out.push_str(&plat.to_string());
                out.push(' ');
            }
            out.push_str(&stage.base.from_token());
            out.push_str(" AS ");
            out.push_str(&stage.name);
            out.push('\n');

            for step in &stage.steps {
                render_step(&mut out, step);
            }
        }
        Ok(out)
    }

    /// Validate, render, parse, and compile this recipe directly into a [`BuildPlan`].
    pub fn compile_plan(&self) -> Result<BuildPlan, ImageError> {
        let df_text = self.render_dockerfile()?;
        let dockerfile = Dockerfile::parse(&df_text)?;
        let opts = BuildOptions {
            target_stage: self.target_stage.clone(),
            build_args: self.build_args.clone(),
            target_platform: self.platform.clone(),
        };
        BuildPlan::compile(&dockerfile, &opts)
    }

    /// Render the recipe Dockerfile and assemble an [`ImageBuildSpec`] with `stage_base_blobs`
    /// populated from `ImageBase::Blob` entries and `resolved_bases`.
    ///
    /// All non-OCI, non-`Scratch`, non-`Stage`, non-`Blob` bases (`NamedImage`, `SnapshotId`,
    /// `SnapshotName`) must be present in `resolved_bases` (keyed by either their canonical
    /// `from_token()` or their raw name/id). OCI bases may optionally be pre-pinned in
    /// `resolved_bases`.
    pub fn to_build_spec(
        &self,
        context_blob: BlobId,
        resolved_bases: &BTreeMap<String, BlobId>,
    ) -> Result<(String, ImageBuildSpec), ImageError> {
        let dockerfile_text = self.render_dockerfile()?;
        let mut spec =
            ImageBuildSpec::new(context_blob).with_target_platform(self.platform.clone());
        if let Some(ref target) = self.target_stage {
            spec = spec.with_target_stage(target.clone());
        }
        for (k, v) in &self.build_args {
            spec = spec.with_build_arg(k.clone(), v.clone());
        }

        for (token, base) in self.referenced_bases() {
            match base {
                ImageBase::Blob(id) => {
                    spec = spec.with_stage_base_blob(token, id);
                }
                ImageBase::NamedImage(name) => {
                    let id = resolved_bases
                        .get(&token)
                        .or_else(|| resolved_bases.get(&name))
                        .copied()
                        .ok_or_else(|| {
                            ImageError::BuildPlan(format!(
                                "unresolved NamedImage base {name:?} (expected key {token:?} or {name:?} in resolved_bases)"
                            ))
                        })?;
                    spec = spec.with_stage_base_blob(token, id);
                }
                ImageBase::SnapshotId(snap_id) => {
                    let id = resolved_bases
                        .get(&token)
                        .or_else(|| resolved_bases.get(&snap_id))
                        .copied()
                        .ok_or_else(|| {
                            ImageError::BuildPlan(format!(
                                "unresolved SnapshotId base {snap_id:?} (expected key {token:?} or {snap_id:?} in resolved_bases)"
                            ))
                        })?;
                    spec = spec.with_stage_base_blob(token, id);
                }
                ImageBase::SnapshotName(snap_name) => {
                    let id = resolved_bases
                        .get(&token)
                        .or_else(|| resolved_bases.get(&snap_name))
                        .copied()
                        .ok_or_else(|| {
                            ImageError::BuildPlan(format!(
                                "unresolved SnapshotName base {snap_name:?} (expected key {token:?} or {snap_name:?} in resolved_bases)"
                            ))
                        })?;
                    spec = spec.with_stage_base_blob(token, id);
                }
                ImageBase::Oci(oci_ref) => {
                    if let Some(&id) = resolved_bases
                        .get(&token)
                        .or_else(|| resolved_bases.get(&oci_ref))
                    {
                        spec = spec.with_stage_base_blob(token, id);
                    }
                }
                ImageBase::Scratch | ImageBase::Stage(_) => {}
            }
        }

        Ok((dockerfile_text, spec))
    }
}

fn validate_base(
    base: &ImageBase,
    stage_idx: usize,
    stage_name: &str,
    prior_stages: &HashMap<String, usize>,
    all_stages: &HashMap<String, usize>,
) -> Result<(), ImageError> {
    match base {
        ImageBase::Scratch => Ok(()),
        ImageBase::Oci(r) => validate_base_token(r, "Oci", stage_name),
        ImageBase::Blob(id) => {
            if id.is_zero() {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_name:?} has zero BlobId base"
                )));
            }
            let _alg = id.tag.algorithm().map_err(|e| {
                ImageError::BuildPlan(format!(
                    "stage {stage_name:?} BlobId base has invalid tag: {e}"
                ))
            })?;
            Ok(())
        }
        ImageBase::NamedImage(s) => validate_base_token(s, "NamedImage", stage_name),
        ImageBase::SnapshotId(s) => validate_base_token(s, "SnapshotId", stage_name),
        ImageBase::SnapshotName(s) => validate_base_token(s, "SnapshotName", stage_name),
        ImageBase::Stage(parent) => {
            let lower = parent.to_ascii_lowercase();
            if prior_stages.contains_key(&lower) {
                return Ok(());
            }
            if let Some(&target_idx) = all_stages.get(&lower) {
                if target_idx == stage_idx {
                    return Err(ImageError::BuildPlan(format!(
                        "stage {stage_name:?} cannot derive from itself"
                    )));
                }
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_name:?} cannot derive from later stage {parent:?} (forward/cyclic reference)"
                )));
            }
            Err(ImageError::BuildPlan(format!(
                "stage {stage_name:?} references unknown base stage {parent:?}"
            )))
        }
    }
}

fn validate_base_token(val: &str, kind: &str, stage_name: &str) -> Result<(), ImageError> {
    if val.is_empty()
        || val
            .bytes()
            .any(|b| b == 0 || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_name:?} has invalid {kind} base {val:?}"
        )));
    }
    Ok(())
}

fn validate_step(
    step: &RecipeStep,
    stage_idx: usize,
    step_idx: usize,
    prior_stages: &HashMap<String, usize>,
    all_stages: &HashMap<String, usize>,
) -> Result<(), ImageError> {
    match step {
        RecipeStep::Copy {
            sources,
            dest,
            chown,
            chmod,
        } => validate_copy_operands(
            sources,
            dest,
            chown.as_deref(),
            chmod.as_deref(),
            stage_idx,
            step_idx,
        ),
        RecipeStep::CopyFrom {
            stage,
            sources,
            dest,
            chown,
            chmod,
        } => {
            let lower = stage.to_ascii_lowercase();
            if !prior_stages.contains_key(&lower) {
                if let Some(&target_idx) = all_stages.get(&lower) {
                    if target_idx == stage_idx {
                        return Err(ImageError::BuildPlan(format!(
                            "stage {stage_idx} step {step_idx} COPY --from={stage:?} cannot reference its own stage"
                        )));
                    }
                    return Err(ImageError::BuildPlan(format!(
                        "stage {stage_idx} step {step_idx} COPY --from={stage:?} references later stage {target_idx}"
                    )));
                }
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} COPY --from={stage:?} references unknown stage"
                )));
            }
            validate_copy_operands(
                sources,
                dest,
                chown.as_deref(),
                chmod.as_deref(),
                stage_idx,
                step_idx,
            )
        }
        RecipeStep::Run {
            command,
            caches,
            binds,
            tmpfs,
            network,
        } => {
            validate_command(command, "RUN", stage_idx, step_idx)?;
            for c in caches {
                c.validate()?;
                if let Some(ref from) = c.from {
                    validate_mount_from_stage(from, stage_idx, step_idx, all_stages)?;
                }
            }
            for b in binds {
                b.validate()?;
                if let Some(ref from) = b.from {
                    validate_mount_from_stage(from, stage_idx, step_idx, all_stages)?;
                }
            }
            for t in tmpfs {
                t.validate()?;
            }
            if let Some(net) = network {
                validate_flag_token(net, "RUN --network", stage_idx, step_idx)?;
            }
            Ok(())
        }
        RecipeStep::Env(kvs) => validate_kvs(kvs, "ENV", stage_idx, step_idx),
        RecipeStep::Label(kvs) => validate_kvs(kvs, "LABEL", stage_idx, step_idx),
        RecipeStep::Workdir(wd) => {
            validate_single_line_non_empty(wd, "WORKDIR", stage_idx, step_idx)
        }
        RecipeStep::User(u) => validate_single_line_non_empty(u, "USER", stage_idx, step_idx),
        RecipeStep::Entrypoint(cmd) => validate_command(cmd, "ENTRYPOINT", stage_idx, step_idx),
        RecipeStep::Cmd(cmd) => validate_command(cmd, "CMD", stage_idx, step_idx),
    }
}

fn validate_mount_from_stage(
    from: &str,
    stage_idx: usize,
    step_idx: usize,
    all_stages: &HashMap<String, usize>,
) -> Result<(), ImageError> {
    if let Some(&target_idx) = all_stages.get(&from.to_ascii_lowercase())
        && target_idx >= stage_idx
    {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} mount from={from:?} cannot reference current or later stage {target_idx}"
        )));
    }
    Ok(())
}

fn validate_copy_operands(
    sources: &[String],
    dest: &str,
    chown: Option<&str>,
    chmod: Option<&str>,
    stage_idx: usize,
    step_idx: usize,
) -> Result<(), ImageError> {
    if sources.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} COPY requires at least one source path"
        )));
    }
    for src in sources {
        validate_single_line_non_empty(src, "COPY source", stage_idx, step_idx)?;
    }
    validate_single_line_non_empty(dest, "COPY dest", stage_idx, step_idx)?;
    if let Some(c) = chown {
        validate_flag_token(c, "COPY --chown", stage_idx, step_idx)?;
    }
    if let Some(c) = chmod {
        validate_flag_token(c, "COPY --chmod", stage_idx, step_idx)?;
    }
    Ok(())
}

fn validate_command(
    cmd: &CommandForm,
    label: &str,
    stage_idx: usize,
    step_idx: usize,
) -> Result<(), ImageError> {
    match cmd {
        CommandForm::Shell(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} {label} shell command cannot be empty"
                )));
            }
            if s.bytes().any(|b| b == 0 || b.is_ascii_control()) {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} {label} shell command must not contain NUL or control characters"
                )));
            }
            if s.trim_end_matches([' ', '\t']).ends_with('\\') {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} {label} shell command must not end with trailing backslash"
                )));
            }
            if label == "RUN" && trimmed.starts_with("--") {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} RUN shell command must not start with `--` (use exec form instead)"
                )));
            }
            Ok(())
        }
        CommandForm::Exec(args) => {
            if args.is_empty() {
                return Err(ImageError::BuildPlan(format!(
                    "stage {stage_idx} step {step_idx} {label} exec command cannot be empty"
                )));
            }
            for arg in args {
                if arg.as_bytes().contains(&0) {
                    return Err(ImageError::BuildPlan(format!(
                        "stage {stage_idx} step {step_idx} {label} exec argument must not contain NUL bytes"
                    )));
                }
            }
            Ok(())
        }
    }
}

fn validate_kvs(
    kvs: &[(String, String)],
    label: &str,
    stage_idx: usize,
    step_idx: usize,
) -> Result<(), ImageError> {
    if kvs.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} {label} requires at least one key-value pair"
        )));
    }
    for (k, v) in kvs {
        if k.is_empty()
            || k.bytes()
                .any(|b| b == 0 || b == b'=' || b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ImageError::BuildPlan(format!(
                "stage {stage_idx} step {step_idx} {label} has invalid key {k:?}"
            )));
        }
        if v.as_bytes()
            .iter()
            .any(|&b| b == 0 || b == b'\n' || b == b'\r')
        {
            return Err(ImageError::BuildPlan(format!(
                "stage {stage_idx} step {step_idx} {label} value for {k:?} must not contain NUL or raw newlines"
            )));
        }
    }
    Ok(())
}

fn validate_single_line_non_empty(
    val: &str,
    label: &str,
    stage_idx: usize,
    step_idx: usize,
) -> Result<(), ImageError> {
    if val.trim().is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} {label} cannot be empty"
        )));
    }
    if val.bytes().any(|b| b == 0 || b.is_ascii_control()) {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} {label} {val:?} must not contain NUL or control characters"
        )));
    }
    if val.trim_end_matches([' ', '\t']).ends_with('\\') {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} {label} {val:?} must not end with trailing backslash"
        )));
    }
    Ok(())
}

fn validate_platform(plat: &TargetPlatform, label: &str) -> Result<(), ImageError> {
    let check_part = |part: &str, field: &str| -> Result<(), ImageError> {
        if part.is_empty()
            || part
                .bytes()
                .any(|b| b == 0 || b == b'/' || b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(ImageError::BuildPlan(format!(
                "{label} {field} {part:?} must be non-empty without `/`, whitespace, or control bytes"
            )));
        }
        Ok(())
    };
    check_part(&plat.os, "os")?;
    check_part(&plat.arch, "arch")?;
    if let Some(ref variant) = plat.variant {
        check_part(variant, "variant")?;
    }
    Ok(())
}

fn validate_flag_token(
    val: &str,
    label: &str,
    stage_idx: usize,
    step_idx: usize,
) -> Result<(), ImageError> {
    if val.is_empty()
        || val
            .bytes()
            .any(|b| b == 0 || b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_idx} step {step_idx} {label} has invalid value {val:?}"
        )));
    }
    Ok(())
}

fn is_valid_stage_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn render_step(out: &mut String, step: &RecipeStep) {
    match step {
        RecipeStep::Copy {
            sources,
            dest,
            chown,
            chmod,
        } => {
            render_copy(out, None, sources, dest, chown.as_deref(), chmod.as_deref());
        }
        RecipeStep::CopyFrom {
            stage,
            sources,
            dest,
            chown,
            chmod,
        } => {
            render_copy(
                out,
                Some(stage.as_str()),
                sources,
                dest,
                chown.as_deref(),
                chmod.as_deref(),
            );
        }
        RecipeStep::Run {
            command,
            caches,
            binds,
            tmpfs,
            network,
        } => {
            out.push_str("RUN ");
            for c in caches {
                out.push_str(&c.to_mount_flag());
                out.push(' ');
            }
            for b in binds {
                out.push_str(&b.to_mount_flag());
                out.push(' ');
            }
            for t in tmpfs {
                out.push_str(&t.to_mount_flag());
                out.push(' ');
            }
            if let Some(net) = network {
                out.push_str("--network=");
                out.push_str(net);
                out.push(' ');
            }
            render_command(out, command);
            out.push('\n');
        }
        RecipeStep::Env(kvs) => {
            out.push_str("ENV");
            for (k, v) in kvs {
                out.push(' ');
                out.push_str(k);
                out.push('=');
                out.push_str(&quote_dockerfile_value(v));
            }
            out.push('\n');
        }
        RecipeStep::Workdir(wd) => {
            out.push_str("WORKDIR ");
            out.push_str(wd);
            out.push('\n');
        }
        RecipeStep::User(u) => {
            out.push_str("USER ");
            out.push_str(u);
            out.push('\n');
        }
        RecipeStep::Entrypoint(cmd) => {
            out.push_str("ENTRYPOINT ");
            render_command(out, cmd);
            out.push('\n');
        }
        RecipeStep::Cmd(cmd) => {
            out.push_str("CMD ");
            render_command(out, cmd);
            out.push('\n');
        }
        RecipeStep::Label(kvs) => {
            out.push_str("LABEL");
            for (k, v) in kvs {
                out.push(' ');
                out.push_str(k);
                out.push('=');
                out.push_str(&quote_dockerfile_value(v));
            }
            out.push('\n');
        }
    }
}

fn render_copy(
    out: &mut String,
    from: Option<&str>,
    sources: &[String],
    dest: &str,
    chown: Option<&str>,
    chmod: Option<&str>,
) {
    out.push_str("COPY ");
    if let Some(stage) = from {
        out.push_str("--from=");
        out.push_str(stage);
        out.push(' ');
    }
    if let Some(c) = chown {
        out.push_str("--chown=");
        out.push_str(c);
        out.push(' ');
    }
    if let Some(c) = chmod {
        out.push_str("--chmod=");
        out.push_str(c);
        out.push(' ');
    }
    let mut items: Vec<Value> = Vec::with_capacity(sources.len() + 1);
    for s in sources {
        items.push(Value::String(s.clone()));
    }
    items.push(Value::String(dest.to_owned()));
    out.push_str(&json::to_string(&Value::Array(items)));
    out.push('\n');
}

fn render_command(out: &mut String, cmd: &CommandForm) {
    match cmd {
        CommandForm::Shell(s) => out.push_str(s),
        CommandForm::Exec(args) => {
            let items: Vec<Value> = args.iter().map(|a| Value::String(a.clone())).collect();
            out.push_str(&json::to_string(&Value::Array(items)));
        }
    }
}

fn quote_dockerfile_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 2);
    out.push('"');
    for ch in val.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
#[path = "recipe_test.rs"]
mod tests;
