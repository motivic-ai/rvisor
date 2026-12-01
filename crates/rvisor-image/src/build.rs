//! Build context ingestion, multi-stage [`BuildPlan`] compilation, deterministic
//! [`StepCacheKey`] hashing, and GC-safe [`BuildIndex`] (`RVBI` inside
//! [`IndexKind::BuildIndex`]).

use std::borrow::{Borrow, Cow};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use rvisor_blob::{BlobId, BlobStore, IndexEnvelope, IndexKind, hash_data, hex_encode};
use sha2::{Digest as _, Sha256};

use crate::dockerfile::{
    AddInstruction, ArgDecl, CommandForm, CopyInstruction, CopySource, DockerIgnore, Dockerfile,
    Healthcheck, Heredoc, InstructionKind, KeyValue, RunInstruction, StageBase, expand_vars,
    expand_word, match_glob_path, resolve_stage_base,
};
use crate::error::ImageError;
use crate::format::{ImageConfig, ImageInodeId, InodeKind, MAX_PATH_LEN, ROOT_INODE_ID};
use crate::ingest::{IngestOptions, IngestStats, ingest_dir_filtered};
use crate::reader::ImageReader;
use crate::registry::TargetPlatform;

/// Domain separation prefix for [`compute_step_cache_key`].
pub const STEP_CACHE_KEY_DOMAIN: &[u8] = b"rvisor-build-step-v1\0";

/// Binary magic header identifying a [`BuildIndex`] payload (`"RVBI"`).
pub const BUILD_INDEX_MAGIC: [u8; 4] = *b"RVBI";

/// Current [`BuildIndex`] binary payload format version.
pub const BUILD_INDEX_VERSION: u16 = 1;

/// Minimum supported [`BuildIndex`] binary payload format version.
pub const MIN_BUILD_INDEX_VERSION: u16 = 1;

/// Fixed byte length of the [`BuildIndex`] header (`magic + version + flags + counts + reserved`).
pub const BUILD_INDEX_HEADER_LEN: usize = 24;

/// Fixed byte length of one encoded step cache entry (`32-byte key + u32 ref_index`).
pub const BUILD_STEP_ENTRY_LEN: usize = 36;

/// Maximum permitted `.dockerignore` file size (4 MiB).
const MAX_DOCKERIGNORE_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum total bytes (keys plus values) in a stage's effective `ENV` map, including
/// environment variables inherited from an earlier stage or base image (1 MiB).
pub const MAX_STAGE_ENV_BYTES: usize = 1024 * 1024;

/// Maximum number of `ENV` variables in a stage's effective environment, including
/// environment variables inherited from an earlier stage or base image.
pub const MAX_STAGE_ENV_VARS: usize = 1024;

/// Maximum total bytes (keys plus values) in a stage's in-scope `ARG` bindings, and in
/// global `ARG` bindings declared before the first `FROM` (1 MiB).
pub const MAX_STAGE_ARG_BYTES: usize = 1024 * 1024;

/// Maximum number of in-scope `ARG` bindings per stage, and global `ARG` bindings before
/// the first `FROM`.
pub const MAX_STAGE_ARGS: usize = 1024;

/// Maximum total bytes (keys plus values) across accumulated `LABEL` entries in a stage,
/// including labels inherited from an earlier stage (1 MiB).
pub const MAX_STAGE_LABEL_BYTES: usize = 1024 * 1024;

/// Maximum number of accumulated `LABEL` entries in a stage, including labels inherited
/// from an earlier stage.
pub const MAX_STAGE_LABELS: usize = 1024;

/// Maximum byte length of a stage's accumulated `WORKDIR` path (matching Linux `PATH_MAX - 1`).
pub const MAX_STAGE_WORKDIR_BYTES: usize = MAX_PATH_LEN;

/// Maximum total variable-expanded bytes retained across all instructions in a single stage (8 MiB).
pub const MAX_STAGE_EXPANDED_BYTES: usize = 8 * 1024 * 1024;

const NO_CONTEXT_REF: u32 = u32::MAX;

// ---------------------------------------------------------------------------
// Build Context Ingestion (`ingest_build_context`)
// ---------------------------------------------------------------------------

/// A host build context directory ingested into a [`BlobStore`] as an `RVIM` [`ImageIndex`].
#[derive(Clone, Debug)]
pub struct BuildContext {
    /// Content-addressed [`BlobId`] of the ingested build context `ImageIndex`.
    pub image_id: BlobId,
    /// Verified reader over the ingested build context tree.
    pub reader: ImageReader,
    /// Filesystem ingestion statistics.
    pub stats: IngestStats,
    /// Number of entries/subtrees excluded by `.dockerignore`.
    pub ignored_entries: u64,
}

/// Walk `context_dir`, apply `<context_dir>/.dockerignore` if present, and ingest the filtered
/// build context into `store` as a content-addressed `RVIM` [`ImageIndex`](crate::ImageIndex).
///
/// Host file ownership (`uid`/`gid`) is normalized to `0:0` so build context `BlobId`s and step
/// cache keys remain reproducible across machines with different local user IDs.
pub fn ingest_build_context<S: BlobStore + ?Sized>(
    store: &S,
    context_dir: &Path,
    opts: &IngestOptions,
) -> Result<BuildContext, ImageError> {
    let ignore_path = context_dir.join(".dockerignore");
    let ignore = match fs::symlink_metadata(&ignore_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(ImageError::DockerIgnore(
                    ".dockerignore must be a regular file, not a symlink or directory".into(),
                ));
            }
            if meta.len() > MAX_DOCKERIGNORE_BYTES {
                return Err(ImageError::DockerIgnore(format!(
                    ".dockerignore exceeds maximum size limit ({MAX_DOCKERIGNORE_BYTES} bytes)"
                )));
            }
            let file = File::open(&ignore_path)?;
            let mut raw = Vec::new();
            file.take(MAX_DOCKERIGNORE_BYTES + 1)
                .read_to_end(&mut raw)?;
            if raw.len() as u64 > MAX_DOCKERIGNORE_BYTES {
                return Err(ImageError::DockerIgnore(format!(
                    ".dockerignore exceeds maximum size limit ({MAX_DOCKERIGNORE_BYTES} bytes)"
                )));
            }
            let text = String::from_utf8(raw).map_err(|e| {
                ImageError::DockerIgnore(format!(".dockerignore is not valid UTF-8: {e}"))
            })?;
            DockerIgnore::parse(&text)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => DockerIgnore::empty(),
        Err(e) => return Err(ImageError::Io(e)),
    };
    ingest_build_context_with_ignore(store, context_dir, &ignore, opts)
}

/// Walk `context_dir` applying an explicit [`DockerIgnore`] matcher and ingest the build context
/// into `store` as an `RVIM` [`ImageIndex`](crate::ImageIndex), normalizing ownership to `0:0`.
pub fn ingest_build_context_with_ignore<S: BlobStore + ?Sized>(
    store: &S,
    context_dir: &Path,
    ignore: &DockerIgnore,
    opts: &IngestOptions,
) -> Result<BuildContext, ImageError> {
    let (res, ignored_entries) = ingest_dir_filtered(
        store,
        context_dir,
        ImageConfig::default(),
        Some(ignore),
        true,
        opts,
    )?;
    let reader = ImageReader::load(store, &res.image_id)?;
    Ok(BuildContext {
        image_id: res.image_id,
        reader,
        stats: res.stats,
        ignored_entries,
    })
}

// ---------------------------------------------------------------------------
// Multi-Stage Build Plan (`BuildOptions`, `BuildPlan`, `BuildStep`)
// ---------------------------------------------------------------------------

/// Options controlling compilation of a [`Dockerfile`] into a [`BuildPlan`].
#[derive(Clone, Debug, Default)]
pub struct BuildOptions {
    /// Optional target stage name (`--target <stage>`). When `None`, builds the final stage.
    pub target_stage: Option<String>,
    /// User-supplied `--build-arg KEY=VALUE` overrides.
    pub build_args: BTreeMap<String, String>,
    /// Target platform for the build (defaults to [`TargetPlatform::host_linux`]).
    pub target_platform: TargetPlatform,
}

impl BuildOptions {
    /// Target a specific named stage (`--target`).
    pub fn with_target_stage(mut self, stage: impl Into<String>) -> Self {
        self.target_stage = Some(stage.into());
        self
    }

    /// Add a `--build-arg KEY=VALUE` override.
    pub fn with_build_arg(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.build_args.insert(key.into(), value.into());
        self
    }

    /// Override the target platform.
    pub fn with_target_platform(mut self, platform: TargetPlatform) -> Self {
        self.target_platform = platform;
        self
    }
}

/// Source filesystem for a `COPY` step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CopyFrom {
    /// The build context rootfs (`ingest_build_context`).
    Context,
    /// An earlier build stage identified by its 0-based Dockerfile stage index.
    Stage(usize),
    /// An external OCI image reference (`COPY --from=alpine:3.20 ...`).
    ExternalImage(String),
}

/// Normalized, variable-expanded Dockerfile step inside a [`BuildPlan`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BuildStepKind {
    Run {
        command: CommandForm,
        mounts: Vec<String>,
        network: Option<String>,
        security: Option<String>,
        heredocs: Vec<Heredoc>,
    },
    Copy {
        from: CopyFrom,
        chown: Option<String>,
        chmod: Option<String>,
        link: bool,
        parents: bool,
        exclude: Vec<String>,
        sources: Vec<CopySource>,
        dest: String,
    },
    Add {
        chown: Option<String>,
        chmod: Option<String>,
        link: bool,
        keep_git_dir: bool,
        checksum: Option<String>,
        unpack: Option<bool>,
        exclude: Vec<String>,
        sources: Vec<CopySource>,
        dest: String,
    },
    Env(Vec<(String, String)>),
    Arg(Vec<(String, Option<String>)>),
    Workdir(String),
    User(String),
    /// `keep_cmd` is `true` when a `CMD` earlier in the same stage set the command: Docker clears
    /// only an inherited `CMD` when `ENTRYPOINT` changes.
    Entrypoint {
        command: CommandForm,
        keep_cmd: bool,
    },
    Cmd(CommandForm),
    Expose(Vec<String>),
    Label(Vec<(String, String)>),
    Volume(Vec<String>),
    Stopsignal(String),
    Shell(Vec<String>),
    Healthcheck(Healthcheck),
    Onbuild(Box<InstructionKind>),
    Maintainer(String),
}

/// Concrete build step with its complete in-scope execution state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildStep {
    /// 0-based Dockerfile stage index owning this step.
    pub stage_index: usize,
    /// 0-based step index within its stage.
    pub step_index: usize,
    /// 1-based source line number in the Dockerfile (informational; excluded from cache keys!).
    pub line: usize,
    /// Canonical normalized step operation.
    pub kind: BuildStepKind,
    /// Active normalized `WORKDIR` before this step executes. A relative (or empty) value is
    /// relative to the `WORKDIR` of the base image at the root of this stage's `FROM` chain,
    /// which is only known once that image is resolved.
    pub workdir: String,
    /// Active `USER` before this step executes.
    pub user: String,
    /// Active `SHELL` before this step executes (defaults to `["/bin/sh", "-c"]`).
    pub shell: Vec<String>,
    /// Active `ENV` bindings in scope for this step.
    pub env: BTreeMap<String, String>,
    /// Active stage `ARG` bindings in scope for this step (shadowed by `env` when keys collide).
    pub args: BTreeMap<String, String>,
}

/// Compiled plan for one reachable build stage.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildStagePlan {
    /// 0-based stage index from the source [`Dockerfile`].
    pub stage_index: usize,
    /// Optional `AS <name>` alias.
    pub name: Option<String>,
    /// Resolved target platform for this stage.
    pub platform: TargetPlatform,
    /// Resolved base image (`Scratch`, `Stage(idx)`, or `Image(ref)`).
    pub base: StageBase,
    /// Ordered concrete build steps for this stage.
    pub steps: Vec<BuildStep>,
}

/// Ordered multi-stage build plan compiled from a [`Dockerfile`] and [`BuildOptions`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuildPlan {
    /// Target platform for the build.
    pub target_platform: TargetPlatform,
    /// Original Dockerfile stage index of the requested target stage.
    pub target_stage_index: usize,
    /// Topologically ordered reachable stages required to build `target_stage_index`.
    pub stages: Vec<BuildStagePlan>,
}

impl BuildPlan {
    /// Compile a parsed [`Dockerfile`] with [`BuildOptions`] into a concrete [`BuildPlan`].
    pub fn compile(dockerfile: &Dockerfile, opts: &BuildOptions) -> Result<Self, ImageError> {
        if dockerfile.stages.is_empty() {
            return Err(ImageError::BuildPlan("Dockerfile has no stages".into()));
        }

        let escape = dockerfile.directives.escape;
        let host_platform = TargetPlatform::host_linux();
        let builtin_platform_args = make_platform_args(&opts.target_platform, &host_platform);

        // Compute resolved global ARG values (predefined platform args + global ARGs + overrides).
        let mut global_vars = builtin_platform_args.clone();
        let mut declared_global_args: BTreeMap<String, String> = BTreeMap::new();
        let mut declared_global_bytes = 0usize;
        for (arg_idx, decl) in dockerfile.global_args.iter().enumerate() {
            let val: Option<Cow<'_, str>> =
                if let Some(override_val) = opts.build_args.get(&decl.name) {
                    Some(Cow::Borrowed(override_val.as_str()))
                } else if let Some(raw_def) = &decl.raw_default {
                    Some(Cow::Owned(expand_word(raw_def, &global_vars, escape)?))
                } else {
                    None
                };
            if let Some(v) = val {
                declared_global_bytes = check_kv_limits(
                    &declared_global_args,
                    declared_global_bytes,
                    &decl.name,
                    &v,
                    &STAGE_ARG_LIMITS,
                    (None, arg_idx),
                )?;
                let owned = v.into_owned();
                declared_global_args.insert(decl.name.clone(), owned.clone());
                global_vars.insert(decl.name.clone(), owned);
            }
        }

        #[derive(Clone)]
        struct StageState {
            workdir: String,
            user: String,
            shell: Vec<String>,
            env: BTreeMap<String, String>,
            env_bytes: usize,
            label_count: usize,
            label_bytes: usize,
        }

        // Pre-validate stage indices and pre-index all stage names so invalid, self-referential,
        // or forward `COPY --from` references are rejected cleanly instead of misclassified as
        // external images or panicking on manually constructed `Dockerfile`s.
        let mut all_stage_names: HashMap<String, usize> = HashMap::new();
        for (idx, stage) in dockerfile.stages.iter().enumerate() {
            if stage.index != idx {
                return Err(ImageError::BuildPlan(format!(
                    "stage at position {idx} has mismatched stage.index {}",
                    stage.index
                )));
            }
            if let Some(name) = &stage.name {
                let lower = name.to_ascii_lowercase();
                if all_stage_names.insert(lower, idx).is_some() {
                    return Err(ImageError::BuildPlan(format!(
                        "duplicate build stage name {name:?}"
                    )));
                }
            }
        }

        // First pass: resolve each stage's name, base, platform, and concrete steps.
        let mut prior_stage_names: HashMap<String, usize> = HashMap::new();
        let mut all_stage_plans: Vec<BuildStagePlan> = Vec::with_capacity(dockerfile.stages.len());
        let mut stage_final_states: Vec<StageState> = Vec::with_capacity(dockerfile.stages.len());

        for (idx, stage) in dockerfile.stages.iter().enumerate() {
            let expanded_base = expand_vars(&stage.base_raw, &global_vars, escape)?;
            if expanded_base.trim().is_empty() {
                return Err(ImageError::BuildPlan(format!(
                    "stage {} (line {}) `FROM` expanded to empty image reference",
                    stage.index, stage.line
                )));
            }
            let base = resolve_stage_base(&expanded_base, &prior_stage_names);
            let stage_platform = match &stage.platform_raw {
                Some(raw_p) => {
                    let expanded_p = expand_vars(raw_p, &global_vars, escape)?;
                    TargetPlatform::parse(&expanded_p)?
                }
                None => opts.target_platform.clone(),
            };

            // Inherit final WORKDIR, USER, SHELL, ENV, and LABEL counters when
            // `FROM <prior_stage>` (while resetting stage-local ARGs, matching Docker/BuildKit
            // semantics).
            let StageState {
                mut workdir,
                mut user,
                mut shell,
                mut env,
                mut env_bytes,
                mut label_count,
                mut label_bytes,
            } = match base {
                StageBase::Stage(parent_idx) => {
                    if parent_idx >= idx {
                        return Err(ImageError::BuildPlan(format!(
                            "stage {idx} cannot derive from stage {parent_idx}"
                        )));
                    }
                    stage_final_states[parent_idx].clone()
                }
                StageBase::Scratch | StageBase::Image(_) => StageState {
                    workdir: String::new(),
                    user: String::new(),
                    shell: vec!["/bin/sh".to_owned(), "-c".to_owned()],
                    env: BTreeMap::new(),
                    env_bytes: 0,
                    label_count: 0,
                    label_bytes: 0,
                },
            };
            let mut stage_args: BTreeMap<String, String> = BTreeMap::new();
            let mut stage_args_bytes = 0usize;
            let mut stage_expanded_bytes = 0usize;
            let mut cmd_set = false;
            let mut steps: Vec<BuildStep> = Vec::with_capacity(stage.instructions.len());

            for (step_idx, instr) in stage.instructions.iter().enumerate() {
                let effective = effective_vars(&stage_args, &env);
                let step_workdir = workdir.clone();
                let step_user = user.clone();
                let step_shell = shell.clone();
                let step_env = env.clone();
                let step_args = stage_args.clone();

                let kind = match &instr.kind {
                    InstructionKind::Arg(decls) => {
                        let mut resolved_decls = Vec::with_capacity(decls.len());
                        for decl in decls {
                            let val: Option<Cow<'_, str>> =
                                if let Some(ov) = opts.build_args.get(&decl.name) {
                                    Some(Cow::Borrowed(ov.as_str()))
                                } else if let Some(raw_def) = &decl.raw_default {
                                    Some(Cow::Owned(expand_word(raw_def, &effective, escape)?))
                                } else if let Some(existing) = stage_args.get(&decl.name) {
                                    Some(Cow::Owned(existing.clone()))
                                } else if let Some(gv) = global_vars.get(&decl.name) {
                                    Some(Cow::Borrowed(gv.as_str()))
                                } else {
                                    builtin_platform_args
                                        .get(&decl.name)
                                        .map(|s| Cow::Borrowed(s.as_str()))
                                };
                            let owned_val = match val {
                                Some(v) => {
                                    stage_args_bytes = check_kv_limits(
                                        &stage_args,
                                        stage_args_bytes,
                                        &decl.name,
                                        &v,
                                        &STAGE_ARG_LIMITS,
                                        (Some(idx), step_idx),
                                    )?;
                                    charge_expanded_bytes(
                                        &mut stage_expanded_bytes,
                                        decl.name.len().saturating_add(v.len()),
                                        idx,
                                        step_idx,
                                    )?;
                                    let owned = v.into_owned();
                                    stage_args.insert(decl.name.clone(), owned.clone());
                                    Some(owned)
                                }
                                None => None,
                            };
                            resolved_decls.push((decl.name.clone(), owned_val));
                        }
                        BuildStepKind::Arg(resolved_decls)
                    }
                    InstructionKind::Env(kvs) => {
                        let mut resolved = Vec::with_capacity(kvs.len());
                        for kv in kvs {
                            let expanded = expand_kv_value(kv, &effective, escape)?;
                            env_bytes = check_kv_limits(
                                &env,
                                env_bytes,
                                &kv.key,
                                &expanded,
                                &STAGE_ENV_LIMITS,
                                (Some(idx), step_idx),
                            )?;
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                kv.key.len().saturating_add(expanded.len()),
                                idx,
                                step_idx,
                            )?;
                            env.insert(kv.key.clone(), expanded.clone());
                            resolved.push((kv.key.clone(), expanded));
                        }
                        BuildStepKind::Env(resolved)
                    }
                    InstructionKind::Workdir(raw) => {
                        let expanded = expand_vars(raw, &effective, escape)?;
                        let next_wd = resolve_workdir(&workdir, &expanded);
                        check_workdir_len(&next_wd, idx, step_idx)?;
                        charge_expanded_bytes(
                            &mut stage_expanded_bytes,
                            next_wd.len(),
                            idx,
                            step_idx,
                        )?;
                        workdir = next_wd.clone();
                        BuildStepKind::Workdir(next_wd)
                    }
                    InstructionKind::User(raw) => {
                        let expanded = expand_vars(raw, &effective, escape)?;
                        charge_expanded_bytes(
                            &mut stage_expanded_bytes,
                            expanded.len(),
                            idx,
                            step_idx,
                        )?;
                        user = expanded.clone();
                        BuildStepKind::User(expanded)
                    }
                    InstructionKind::Shell(arr) => {
                        shell = arr.clone();
                        BuildStepKind::Shell(arr.clone())
                    }
                    InstructionKind::Run(run) => BuildStepKind::Run {
                        command: run.command.clone(),
                        mounts: run.mounts.clone(),
                        network: run.network.clone(),
                        security: run.security.clone(),
                        heredocs: run.heredocs.clone(),
                    },
                    InstructionKind::Copy(cp) => {
                        let from = match &cp.from {
                            None => CopyFrom::Context,
                            Some(raw_from) => {
                                let expanded = expand_vars(raw_from, &effective, escape)?;
                                charge_expanded_bytes(
                                    &mut stage_expanded_bytes,
                                    expanded.len(),
                                    idx,
                                    step_idx,
                                )?;
                                resolve_copy_from(&expanded, idx, &all_stage_names)?
                            }
                        };
                        let chown = cp
                            .chown
                            .as_deref()
                            .map(|s| expand_vars(s, &effective, escape))
                            .transpose()?;
                        if let Some(ref s) = chown {
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                s.len(),
                                idx,
                                step_idx,
                            )?;
                        }
                        let chmod = cp
                            .chmod
                            .as_deref()
                            .map(|s| expand_vars(s, &effective, escape))
                            .transpose()?;
                        if let Some(ref s) = chmod {
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                s.len(),
                                idx,
                                step_idx,
                            )?;
                        }
                        let mut exclude = Vec::with_capacity(cp.exclude.len());
                        for pat in &cp.exclude {
                            let expanded = expand_vars(pat, &effective, escape)?;
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                expanded.len(),
                                idx,
                                step_idx,
                            )?;
                            exclude.push(expanded);
                        }
                        let sources = expand_copy_sources(
                            &cp.sources,
                            &effective,
                            escape,
                            &mut stage_expanded_bytes,
                            idx,
                            step_idx,
                        )?;
                        let dest = expand_vars(&cp.dest, &effective, escape)?;
                        charge_expanded_bytes(
                            &mut stage_expanded_bytes,
                            dest.len(),
                            idx,
                            step_idx,
                        )?;
                        BuildStepKind::Copy {
                            from,
                            chown,
                            chmod,
                            link: cp.link,
                            parents: cp.parents,
                            exclude,
                            sources,
                            dest,
                        }
                    }
                    InstructionKind::Add(add) => {
                        let chown = add
                            .chown
                            .as_deref()
                            .map(|s| expand_vars(s, &effective, escape))
                            .transpose()?;
                        if let Some(ref s) = chown {
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                s.len(),
                                idx,
                                step_idx,
                            )?;
                        }
                        let chmod = add
                            .chmod
                            .as_deref()
                            .map(|s| expand_vars(s, &effective, escape))
                            .transpose()?;
                        if let Some(ref s) = chmod {
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                s.len(),
                                idx,
                                step_idx,
                            )?;
                        }
                        let checksum = add
                            .checksum
                            .as_deref()
                            .map(|s| expand_vars(s, &effective, escape))
                            .transpose()?;
                        if let Some(ref s) = checksum {
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                s.len(),
                                idx,
                                step_idx,
                            )?;
                        }
                        let mut exclude = Vec::with_capacity(add.exclude.len());
                        for pat in &add.exclude {
                            let expanded = expand_vars(pat, &effective, escape)?;
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                expanded.len(),
                                idx,
                                step_idx,
                            )?;
                            exclude.push(expanded);
                        }
                        let sources = expand_copy_sources(
                            &add.sources,
                            &effective,
                            escape,
                            &mut stage_expanded_bytes,
                            idx,
                            step_idx,
                        )?;
                        let dest = expand_vars(&add.dest, &effective, escape)?;
                        charge_expanded_bytes(
                            &mut stage_expanded_bytes,
                            dest.len(),
                            idx,
                            step_idx,
                        )?;
                        BuildStepKind::Add {
                            chown,
                            chmod,
                            link: add.link,
                            keep_git_dir: add.keep_git_dir,
                            checksum,
                            unpack: add.unpack,
                            exclude,
                            sources,
                            dest,
                        }
                    }
                    InstructionKind::Entrypoint(cmd) => BuildStepKind::Entrypoint {
                        command: cmd.clone(),
                        keep_cmd: cmd_set,
                    },
                    InstructionKind::Cmd(cmd) => {
                        cmd_set = true;
                        BuildStepKind::Cmd(cmd.clone())
                    }
                    InstructionKind::Expose(ports) => {
                        let mut expanded = Vec::with_capacity(ports.len());
                        for p in ports {
                            let val = expand_vars(p, &effective, escape)?;
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                val.len(),
                                idx,
                                step_idx,
                            )?;
                            expanded.push(val);
                        }
                        BuildStepKind::Expose(expanded)
                    }
                    InstructionKind::Label(kvs) => {
                        let mut resolved = Vec::with_capacity(kvs.len());
                        for kv in kvs {
                            let expanded = expand_kv_value(kv, &effective, escape)?;
                            let next_count = label_count.saturating_add(1);
                            if next_count > MAX_STAGE_LABELS {
                                return Err(ImageError::BuildPlan(format!(
                                    "stage {idx} instruction {step_idx} LABEL: count {next_count} exceeds MAX_STAGE_LABELS ({MAX_STAGE_LABELS})"
                                )));
                            }
                            let pair_bytes = kv.key.len().saturating_add(expanded.len());
                            let next_bytes = label_bytes.saturating_add(pair_bytes);
                            if next_bytes > MAX_STAGE_LABEL_BYTES {
                                return Err(ImageError::BuildPlan(format!(
                                    "stage {idx} instruction {step_idx} LABEL: total size {next_bytes} bytes exceeds MAX_STAGE_LABEL_BYTES ({MAX_STAGE_LABEL_BYTES} bytes)"
                                )));
                            }
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                pair_bytes,
                                idx,
                                step_idx,
                            )?;
                            label_count = next_count;
                            label_bytes = next_bytes;
                            resolved.push((kv.key.clone(), expanded));
                        }
                        BuildStepKind::Label(resolved)
                    }
                    InstructionKind::Volume(vols) => {
                        let mut expanded = Vec::with_capacity(vols.len());
                        for v in vols {
                            let val = expand_vars(v, &effective, escape)?;
                            charge_expanded_bytes(
                                &mut stage_expanded_bytes,
                                val.len(),
                                idx,
                                step_idx,
                            )?;
                            expanded.push(val);
                        }
                        BuildStepKind::Volume(expanded)
                    }
                    InstructionKind::Stopsignal(sig) => {
                        let val = expand_vars(sig, &effective, escape)?;
                        charge_expanded_bytes(&mut stage_expanded_bytes, val.len(), idx, step_idx)?;
                        BuildStepKind::Stopsignal(val)
                    }
                    InstructionKind::Healthcheck(hc) => BuildStepKind::Healthcheck(hc.clone()),
                    InstructionKind::Onbuild(inner) => {
                        BuildStepKind::Onbuild(Box::new(inner.kind.clone()))
                    }
                    InstructionKind::Maintainer(m) => BuildStepKind::Maintainer(m.clone()),
                };

                steps.push(BuildStep {
                    stage_index: idx,
                    step_index: step_idx,
                    line: instr.line,
                    kind,
                    workdir: step_workdir,
                    user: step_user,
                    shell: step_shell,
                    env: step_env,
                    args: step_args,
                });
            }

            if let Some(name) = &stage.name {
                prior_stage_names.insert(name.to_ascii_lowercase(), idx);
            }
            stage_final_states.push(StageState {
                workdir,
                user,
                shell,
                env,
                env_bytes,
                label_count,
                label_bytes,
            });
            all_stage_plans.push(BuildStagePlan {
                stage_index: idx,
                name: stage.name.clone(),
                platform: stage_platform,
                base,
                steps,
            });
        }

        // Determine target stage index.
        let target_stage_index = match &opts.target_stage {
            Some(target_name) => *all_stage_names
                .get(&target_name.to_ascii_lowercase())
                .ok_or_else(|| {
                    ImageError::BuildPlan(format!(
                        "target stage {target_name:?} not found in Dockerfile"
                    ))
                })?,
            None => all_stage_plans.len() - 1,
        };

        // Prune to reachable stages needed by `target_stage_index`.
        let mut needed: BTreeSet<usize> = BTreeSet::new();
        let mut stack = vec![target_stage_index];
        while let Some(idx) = stack.pop() {
            if !needed.insert(idx) {
                continue;
            }
            let sp = &all_stage_plans[idx];
            if let StageBase::Stage(dep) = sp.base {
                stack.push(dep);
            }
            for step in &sp.steps {
                if let BuildStepKind::Copy {
                    from: CopyFrom::Stage(dep),
                    ..
                } = &step.kind
                {
                    stack.push(*dep);
                }
            }
        }

        let stages = all_stage_plans
            .into_iter()
            .filter(|s| needed.contains(&s.stage_index))
            .collect();

        Ok(Self {
            target_platform: opts.target_platform.clone(),
            target_stage_index,
            stages,
        })
    }

    /// Look up a compiled stage plan by its original 0-based Dockerfile stage index.
    pub fn stage(&self, stage_index: usize) -> Option<&BuildStagePlan> {
        self.stages.iter().find(|s| s.stage_index == stage_index)
    }

    /// Return the final target stage plan.
    pub fn target_stage(&self) -> &BuildStagePlan {
        self.stage(self.target_stage_index)
            .expect("target_stage_index is always included in BuildPlan::stages")
    }
}

fn make_platform_args(target: &TargetPlatform, host: &TargetPlatform) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("TARGETPLATFORM".into(), target.to_string());
    m.insert("TARGETOS".into(), target.os.clone());
    m.insert("TARGETARCH".into(), target.arch.clone());
    m.insert(
        "TARGETVARIANT".into(),
        target.variant.clone().unwrap_or_default(),
    );
    m.insert("BUILDPLATFORM".into(), host.to_string());
    m.insert("BUILDOS".into(), host.os.clone());
    m.insert("BUILDARCH".into(), host.arch.clone());
    m.insert(
        "BUILDVARIANT".into(),
        host.variant.clone().unwrap_or_default(),
    );
    m
}

fn effective_vars(
    stage_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut combined = stage_args.clone();
    // ENV strictly shadows ARG!
    for (k, v) in env {
        combined.insert(k.clone(), v.clone());
    }
    combined
}

fn expand_kv_value(
    kv: &KeyValue,
    vars: &BTreeMap<String, String>,
    escape: char,
) -> Result<String, ImageError> {
    match expand_word(&kv.raw_value, vars, escape) {
        Ok(val) => Ok(val),
        // Graceful fallback for legacy `ENV` values containing unmatched apostrophes.
        Err(_) => expand_vars(&kv.raw_value, vars, escape),
    }
}

struct KvLimits {
    max_entries: usize,
    max_bytes: usize,
    label: &'static str,
    count_bound: &'static str,
    bytes_bound: &'static str,
}

const STAGE_ENV_LIMITS: KvLimits = KvLimits {
    max_entries: MAX_STAGE_ENV_VARS,
    max_bytes: MAX_STAGE_ENV_BYTES,
    label: "ENV",
    count_bound: "MAX_STAGE_ENV_VARS",
    bytes_bound: "MAX_STAGE_ENV_BYTES",
};

const STAGE_ARG_LIMITS: KvLimits = KvLimits {
    max_entries: MAX_STAGE_ARGS,
    max_bytes: MAX_STAGE_ARG_BYTES,
    label: "ARG",
    count_bound: "MAX_STAGE_ARGS",
    bytes_bound: "MAX_STAGE_ARG_BYTES",
};

fn format_kv_location(stage_index: Option<usize>, step_index: usize, label: &str) -> String {
    match stage_index {
        Some(stage) => format!("stage {stage} instruction {step_index} {label}"),
        None => format!("global {label} {step_index}"),
    }
}

fn check_kv_limits<K, V>(
    map: &BTreeMap<K, V>,
    total_bytes: usize,
    key: &str,
    val: &str,
    limits: &KvLimits,
    location: (Option<usize>, usize),
) -> Result<usize, ImageError>
where
    K: Ord + Borrow<str>,
    V: AsRef<str>,
{
    let (next_count, next_bytes) = match map.get(key) {
        Some(old) => (
            map.len(),
            (total_bytes - old.as_ref().len()).saturating_add(val.len()),
        ),
        None => (
            map.len().saturating_add(1),
            total_bytes
                .saturating_add(key.len())
                .saturating_add(val.len()),
        ),
    };
    if next_count > limits.max_entries {
        let loc = format_kv_location(location.0, location.1, limits.label);
        return Err(ImageError::BuildPlan(format!(
            "{loc}: count {next_count} exceeds {} ({})",
            limits.count_bound, limits.max_entries
        )));
    }
    if next_bytes > limits.max_bytes {
        let loc = format_kv_location(location.0, location.1, limits.label);
        return Err(ImageError::BuildPlan(format!(
            "{loc}: total size {next_bytes} bytes exceeds {} ({} bytes)",
            limits.bytes_bound, limits.max_bytes
        )));
    }
    Ok(next_bytes)
}

fn charge_expanded_bytes(
    total: &mut usize,
    delta: usize,
    stage_index: usize,
    step_index: usize,
) -> Result<(), ImageError> {
    let next = total.saturating_add(delta);
    if next > MAX_STAGE_EXPANDED_BYTES {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_index} instruction {step_index}: expanded data size {next} bytes exceeds MAX_STAGE_EXPANDED_BYTES ({MAX_STAGE_EXPANDED_BYTES} bytes)"
        )));
    }
    *total = next;
    Ok(())
}

pub(crate) fn check_workdir_len(
    wd: &str,
    stage_index: usize,
    step_index: usize,
) -> Result<(), ImageError> {
    if wd.len() > MAX_STAGE_WORKDIR_BYTES {
        return Err(ImageError::BuildPlan(format!(
            "stage {stage_index} instruction {step_index} WORKDIR: path length {} bytes exceeds MAX_STAGE_WORKDIR_BYTES ({MAX_STAGE_WORKDIR_BYTES} bytes)",
            wd.len()
        )));
    }
    Ok(())
}

pub(crate) fn check_stage_config_env(
    base_env: &[String],
    additions: &[(String, String)],
    stage_index: usize,
    step_index: usize,
) -> Result<(), ImageError> {
    let mut env: BTreeMap<&str, &str> = BTreeMap::new();
    let mut bytes = 0usize;
    for item in base_env {
        let (k, v) = item.split_once('=').unwrap_or((item.as_str(), ""));
        bytes = check_kv_limits(
            &env,
            bytes,
            k,
            v,
            &STAGE_ENV_LIMITS,
            (Some(stage_index), step_index),
        )?;
        env.insert(k, v);
    }
    for (k, v) in additions {
        bytes = check_kv_limits(
            &env,
            bytes,
            k.as_str(),
            v.as_str(),
            &STAGE_ENV_LIMITS,
            (Some(stage_index), step_index),
        )?;
        env.insert(k.as_str(), v.as_str());
    }
    Ok(())
}

fn expand_copy_sources(
    sources: &[CopySource],
    vars: &BTreeMap<String, String>,
    escape: char,
    stage_expanded_bytes: &mut usize,
    stage_index: usize,
    step_index: usize,
) -> Result<Vec<CopySource>, ImageError> {
    let mut out = Vec::with_capacity(sources.len());
    for src in sources {
        match src {
            CopySource::Path(p) => {
                let expanded = expand_vars(p, vars, escape)?;
                charge_expanded_bytes(
                    stage_expanded_bytes,
                    expanded.len(),
                    stage_index,
                    step_index,
                )?;
                out.push(CopySource::Path(expanded));
            }
            CopySource::Heredoc(h) => {
                let content = if h.expand {
                    let expanded = expand_vars(&h.content, vars, escape)?;
                    charge_expanded_bytes(
                        stage_expanded_bytes,
                        expanded.len(),
                        stage_index,
                        step_index,
                    )?;
                    expanded
                } else {
                    h.content.clone()
                };
                out.push(CopySource::Heredoc(Heredoc {
                    name: h.name.clone(),
                    content,
                    chomp: h.chomp,
                    expand: h.expand,
                }));
            }
        }
    }
    Ok(out)
}

fn resolve_copy_from(
    from_val: &str,
    current_stage_idx: usize,
    all_stage_names: &HashMap<String, usize>,
) -> Result<CopyFrom, ImageError> {
    let trimmed = from_val.trim();
    if trimmed.is_empty() {
        return Err(ImageError::BuildPlan(
            "`COPY --from` cannot be empty".into(),
        ));
    }

    if let Some(&idx) = all_stage_names.get(&trimmed.to_ascii_lowercase()) {
        if idx == current_stage_idx {
            return Err(ImageError::BuildPlan(format!(
                "`COPY --from={trimmed}` cannot reference its own stage ({current_stage_idx})"
            )));
        }
        if idx > current_stage_idx {
            return Err(ImageError::BuildPlan(format!(
                "`COPY --from={trimmed}` references later stage {idx} from stage {current_stage_idx}"
            )));
        }
        return Ok(CopyFrom::Stage(idx));
    }

    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let idx: usize = trimmed.parse().map_err(|_| {
            ImageError::BuildPlan(format!(
                "`COPY --from={trimmed}` is an out-of-range numeric stage index"
            ))
        })?;
        if idx >= current_stage_idx {
            return Err(ImageError::BuildPlan(format!(
                "`COPY --from={trimmed}` stage index {idx} is invalid or not earlier than current stage {current_stage_idx}"
            )));
        }
        return Ok(CopyFrom::Stage(idx));
    }

    Ok(CopyFrom::ExternalImage(trimmed.to_owned()))
}

/// Resolve `path` against `current`; the result stays relative while both are relative.
pub(crate) fn resolve_workdir(current: &str, path: &str) -> String {
    if path.starts_with('/') || current.is_empty() {
        normalize_path(path)
    } else {
        normalize_path(&format!("{current}/{path}"))
    }
}

fn normalize_path(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if abs => {}
            _ => parts.push(seg),
        }
    }
    if abs {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

// ---------------------------------------------------------------------------
// Deterministic Step Cache Key (`StepCacheKey`, `compute_step_cache_key`)
// ---------------------------------------------------------------------------

/// 32-byte deterministic SHA-256 cache key identifying a build step's complete input set.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StepCacheKey(pub [u8; 32]);

impl StepCacheKey {
    /// Return the 64-character lowercase hex encoding of this cache key.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }
}

impl fmt::Display for StepCacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Parent filesystem state feeding into a build step.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StepParent {
    /// Empty rootfs (`FROM scratch`).
    Scratch,
    /// Pulled or locally ingested base image (`image_id` + optional OCI manifest digest).
    BaseImage {
        image_id: BlobId,
        manifest_digest: Option<String>,
    },
    /// Resulting snapshot `BlobId` of the preceding build step.
    Snapshot(BlobId),
}

/// Source `ImageReader` and backing [`BlobStore`] used to resolve matched files for `COPY`/`ADD`
/// cache keys (either the build context or a `--from=<stage|image>` rootfs).
pub struct CopySourceFs<'a, S: BlobStore + ?Sized> {
    pub reader: &'a ImageReader,
    pub store: &'a S,
}

/// Deterministically compute the [`StepCacheKey`] for `step`, hashing:
/// 1. Parent snapshot / base image `BlobId` (or `Scratch` sentinel)
/// 2. Target platform (`os`, `arch`, `variant`)
/// 3. Active `WORKDIR`, `USER`, `SHELL`, and in-scope `ENV` + `ARG` bindings
/// 4. Canonical step instruction & normalized flags (independent of Dockerfile whitespace/comments)
/// 5. For `COPY`/`ADD`: exact resolved `(dest_path, kind, mode, uid, gid, content_blob_ids /
///    symlink_target)` of every matched source file (immune to unrelated context files and
///    pack-offset shifts!)
pub fn compute_step_cache_key<S: BlobStore + ?Sized>(
    parent: &StepParent,
    platform: &TargetPlatform,
    step: &BuildStep,
    copy_source: Option<CopySourceFs<'_, S>>,
) -> Result<StepCacheKey, ImageError> {
    let mut h = Sha256::new();
    h.update(STEP_CACHE_KEY_DOMAIN);

    // 1. Parent state.
    match parent {
        StepParent::Scratch => h.update([0u8]),
        StepParent::BaseImage {
            image_id,
            manifest_digest,
        } => {
            h.update([1u8]);
            h.update(image_id.to_bytes());
            hash_opt_str(&mut h, manifest_digest.as_deref());
        }
        StepParent::Snapshot(snap_id) => {
            h.update([2u8]);
            h.update(snap_id.to_bytes());
        }
    }

    // 2. Target platform.
    hash_str(&mut h, &platform.os);
    hash_str(&mut h, &platform.arch);
    hash_opt_str(&mut h, platform.variant.as_deref());

    // 3. Active execution state (`WORKDIR`, `USER`, `SHELL`, `ENV`, in-scope `ARG`s).
    hash_str(&mut h, &step.workdir);
    hash_str(&mut h, &step.user);
    hash_str_slice(&mut h, &step.shell);
    hash_kv_map(&mut h, &step.env);
    hash_kv_map(&mut h, &step.args);

    // 4. Canonical step kind, flags, and COPY/ADD matched file inputs.
    match &step.kind {
        BuildStepKind::Run {
            command,
            mounts,
            network,
            security,
            heredocs,
        } => {
            h.update([1u8]);
            hash_command_form(&mut h, command);
            hash_str_slice(&mut h, mounts);
            hash_opt_str(&mut h, network.as_deref());
            hash_opt_str(&mut h, security.as_deref());
            hash_u32(&mut h, heredocs.len() as u32);
            for doc in heredocs {
                hash_heredoc(&mut h, doc);
            }
        }
        BuildStepKind::Copy {
            from,
            chown,
            chmod,
            link,
            parents,
            exclude,
            sources,
            dest,
        } => {
            h.update([2u8]);
            match from {
                CopyFrom::Context => h.update([0u8]),
                CopyFrom::Stage(idx) => {
                    h.update([1u8]);
                    h.update((*idx as u64).to_le_bytes());
                }
                CopyFrom::ExternalImage(img) => {
                    h.update([2u8]);
                    hash_str(&mut h, img);
                }
            }
            hash_opt_str(&mut h, chown.as_deref());
            hash_opt_str(&mut h, chmod.as_deref());
            h.update([u8::from(*link), u8::from(*parents)]);
            hash_str_slice(&mut h, exclude);
            hash_copy_or_add_inputs(
                &mut h,
                false,
                false,
                sources,
                dest,
                &step.workdir,
                *parents,
                exclude,
                None,
                copy_source,
            )?;
        }
        BuildStepKind::Add {
            chown,
            chmod,
            link,
            keep_git_dir,
            checksum,
            unpack,
            exclude,
            sources,
            dest,
        } => {
            h.update([3u8]);
            hash_opt_str(&mut h, chown.as_deref());
            hash_opt_str(&mut h, chmod.as_deref());
            h.update([u8::from(*link), u8::from(*keep_git_dir)]);
            hash_opt_str(&mut h, checksum.as_deref());
            match unpack {
                None => h.update([0u8]),
                Some(b) => h.update([1u8, u8::from(*b)]),
            }
            hash_str_slice(&mut h, exclude);
            hash_copy_or_add_inputs(
                &mut h,
                true,
                *unpack != Some(false),
                sources,
                dest,
                &step.workdir,
                false,
                exclude,
                checksum.as_deref(),
                copy_source,
            )?;
        }
        BuildStepKind::Env(kvs) => {
            h.update([4u8]);
            hash_u32(&mut h, kvs.len() as u32);
            for (k, v) in kvs {
                hash_str(&mut h, k);
                hash_str(&mut h, v);
            }
        }
        BuildStepKind::Arg(decls) => {
            h.update([5u8]);
            hash_u32(&mut h, decls.len() as u32);
            for (k, v) in decls {
                hash_str(&mut h, k);
                hash_opt_str(&mut h, v.as_deref());
            }
        }
        BuildStepKind::Workdir(wd) => {
            h.update([6u8]);
            hash_str(&mut h, wd);
        }
        BuildStepKind::User(u) => {
            h.update([7u8]);
            hash_str(&mut h, u);
        }
        BuildStepKind::Entrypoint { command, keep_cmd } => {
            h.update([8u8, u8::from(*keep_cmd)]);
            hash_command_form(&mut h, command);
        }
        BuildStepKind::Cmd(cmd) => {
            h.update([9u8]);
            hash_command_form(&mut h, cmd);
        }
        BuildStepKind::Expose(ports) => {
            h.update([10u8]);
            hash_str_slice(&mut h, ports);
        }
        BuildStepKind::Label(kvs) => {
            h.update([11u8]);
            hash_u32(&mut h, kvs.len() as u32);
            for (k, v) in kvs {
                hash_str(&mut h, k);
                hash_str(&mut h, v);
            }
        }
        BuildStepKind::Volume(vols) => {
            h.update([12u8]);
            hash_str_slice(&mut h, vols);
        }
        BuildStepKind::Stopsignal(sig) => {
            h.update([13u8]);
            hash_str(&mut h, sig);
        }
        BuildStepKind::Shell(arr) => {
            h.update([14u8]);
            hash_str_slice(&mut h, arr);
        }
        BuildStepKind::Healthcheck(hc) => {
            h.update([15u8]);
            hash_healthcheck(&mut h, hc);
        }
        BuildStepKind::Onbuild(inner) => {
            h.update([16u8]);
            hash_instruction_kind(&mut h, inner);
        }
        BuildStepKind::Maintainer(m) => {
            h.update([17u8]);
            hash_str(&mut h, m);
        }
    }

    Ok(StepCacheKey(h.finalize().into()))
}

#[derive(Clone, Debug)]
pub(crate) enum ResolvedCopyEntry {
    Source {
        ino: ImageInodeId,
        /// Named by a source itself rather than found inside a copied directory; `ADD` unpacks
        /// these when they are archives.
        named: bool,
        /// Destination of an earlier entry that is a hardlink of this one in the source.
        link_to: Option<String>,
    },
    Heredoc(Vec<u8>),
    RemoteUrl {
        url: String,
        checksum: Option<String>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedCopyPlan {
    pub abs_dest: String,
    pub dest_is_dir: bool,
    pub entries: Vec<(String, ResolvedCopyEntry)>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_copy_or_add_plan(
    is_add: bool,
    unpack: bool,
    sources: &[CopySource],
    dest: &str,
    workdir: &str,
    parents: bool,
    excludes: &[String],
    checksum: Option<&str>,
    source_reader: Option<&ImageReader>,
) -> Result<ResolvedCopyPlan, ImageError> {
    let mut dest_is_dir = dest_names_dir(dest) || sources.len() > 1;
    let abs_dest = resolve_workdir(workdir, dest);

    let mut ordered: Vec<(String, ResolvedCopyEntry)> = Vec::new();

    for src in sources {
        match src {
            CopySource::Heredoc(doc) => {
                let target = if dest_is_dir {
                    join_abs(&abs_dest, &doc.name)
                } else {
                    abs_dest.clone()
                };
                ordered.push((
                    target,
                    ResolvedCopyEntry::Heredoc(doc.content.as_bytes().to_vec()),
                ));
            }
            CopySource::Path(raw_src) => {
                if is_add
                    && (raw_src.starts_with("http://")
                        || raw_src.starts_with("https://")
                        || raw_src.starts_with("git://"))
                {
                    let target = if dest_is_dir {
                        let base_name = raw_src
                            .split('?')
                            .next()
                            .unwrap_or(raw_src)
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("download");
                        join_abs(&abs_dest, base_name)
                    } else {
                        abs_dest.clone()
                    };
                    ordered.push((
                        target,
                        ResolvedCopyEntry::RemoteUrl {
                            url: raw_src.clone(),
                            checksum: checksum.map(str::to_owned),
                        },
                    ));
                    continue;
                }

                let reader = source_reader.ok_or_else(|| {
                    ImageError::BuildPlan(format!(
                        "COPY/ADD source {raw_src:?} requires a source ImageReader"
                    ))
                })?;

                // Copying a directory's contents makes the destination a directory, even when
                // the source is empty.
                dest_is_dir |= collect_matched_inodes(
                    reader,
                    raw_src,
                    &abs_dest,
                    dest_is_dir,
                    parents,
                    excludes,
                    &mut ordered,
                )?;
            }
        }
    }

    // For `COPY` and `ADD --unpack=false`, later sources writing the same destination path
    // supersede earlier ones, so fold into a sorted `BTreeMap`. For `ADD` with archive unpacking
    // enabled, preserve source order so a named archive is never silently replaced by a later
    // source that happens to write a file with the archive's own filename.
    let mut entries: Vec<(String, ResolvedCopyEntry)> = if unpack {
        ordered
    } else {
        let mut deduped: BTreeMap<String, ResolvedCopyEntry> = BTreeMap::new();
        for (target, entry) in ordered {
            deduped.insert(target, entry);
        }
        deduped.into_iter().collect()
    };

    let mut first_dest: HashMap<ImageInodeId, &str> = HashMap::new();
    for (dest_path, entry) in &mut entries {
        let (
            ResolvedCopyEntry::Source {
                ino,
                named,
                link_to,
            },
            Some(reader),
        ) = (entry, source_reader)
        else {
            continue;
        };
        if unpack && *named {
            continue;
        }
        let inode = reader.getattr(*ino)?;
        if inode.kind.is_regular() && inode.nlink > 1 {
            match first_dest.get(ino) {
                Some(first) => *link_to = Some((*first).to_owned()),
                None => {
                    first_dest.insert(*ino, dest_path);
                }
            }
        }
    }

    Ok(ResolvedCopyPlan {
        abs_dest,
        dest_is_dir,
        entries,
    })
}

/// `true` when `dest` itself says "directory": `/`, a trailing `/`, or a final `.` / `..`.
pub(crate) fn dest_names_dir(dest: &str) -> bool {
    matches!(dest.rsplit('/').next(), Some("" | "." | ".."))
}

#[allow(clippy::too_many_arguments)]
fn hash_copy_or_add_inputs<S: BlobStore + ?Sized>(
    h: &mut Sha256,
    is_add: bool,
    unpack: bool,
    sources: &[CopySource],
    dest: &str,
    workdir: &str,
    parents: bool,
    excludes: &[String],
    checksum: Option<&str>,
    copy_source: Option<CopySourceFs<'_, S>>,
) -> Result<(), ImageError> {
    let plan = resolve_copy_or_add_plan(
        is_add,
        unpack,
        sources,
        dest,
        workdir,
        parents,
        excludes,
        checksum,
        copy_source.as_ref().map(|fs| fs.reader),
    )?;

    // Always bind the resolved destination path and directory-target flag so empty matches
    // (e.g. `COPY empty_dir/ /a/` vs `/b/`) never collide on the same StepCacheKey.
    hash_str(h, &plan.abs_dest);
    h.update([u8::from(plan.dest_is_dir)]);

    hash_u32(h, plan.entries.len() as u32);
    for (dest_path, entry) in &plan.entries {
        hash_str(h, dest_path);
        match entry {
            ResolvedCopyEntry::Heredoc(bytes) => {
                h.update([0u8]);
                hash_bytes(h, bytes);
            }
            ResolvedCopyEntry::RemoteUrl { url, checksum } => {
                h.update([1u8]);
                hash_str(h, url);
                hash_opt_str(h, checksum.as_deref());
            }
            ResolvedCopyEntry::Source {
                ino,
                named,
                link_to,
            } => {
                let src_fs = copy_source
                    .as_ref()
                    .expect("Source entry only created when copy_source is Some");
                let inode = src_fs.reader.getattr(*ino)?;
                h.update([2u8, u8::from(is_add && *named), inode.kind as u8]);
                hash_opt_str(h, link_to.as_deref());
                // Mode (with --chmod override hashed above, plus source mode).
                h.update(inode.mode.to_le_bytes());
                h.update(inode.uid.to_le_bytes());
                h.update(inode.gid.to_le_bytes());
                h.update(inode.size.to_le_bytes());
                h.update(inode.rdev_major.to_le_bytes());
                h.update(inode.rdev_minor.to_le_bytes());
                // COPY keeps source mtimes, so a cache hit must have the same ones.
                h.update(inode.mtime_sec.to_le_bytes());
                h.update(inode.mtime_nsec.to_le_bytes());
                match inode.kind {
                    InodeKind::Regular => {
                        let extents = src_fs.reader.file_extents(*ino)?;
                        hash_u32(h, extents.len() as u32);
                        for ext in extents {
                            // Canonicalize packed sub-blob extents into their standalone
                            // content-addressed BlobId so unrelated files shifting ExtentPacker
                            // offsets NEVER bust this step's cache key!
                            let canonical_blob_id = canonical_extent_blob_id(
                                src_fs.store,
                                &ext.blob_id,
                                ext.blob_offset,
                                ext.len,
                            )?;
                            h.update(ext.file_offset.to_le_bytes());
                            h.update(ext.len.to_le_bytes());
                            h.update(canonical_blob_id.to_bytes());
                        }
                    }
                    InodeKind::Symlink => {
                        let target = src_fs.reader.readlink(*ino)?;
                        hash_bytes(h, target);
                    }
                    InodeKind::Directory
                    | InodeKind::CharDevice
                    | InodeKind::BlockDevice
                    | InodeKind::Fifo => {}
                }
            }
        }
    }

    Ok(())
}

/// Return the canonical standalone [`BlobId`] committing to `[blob_offset .. blob_offset + len)`
/// inside `blob_id`: zero extra disk I/O when the extent covers the entire blob, and exact
/// slice `hash_data` when packed inside a larger [`ExtentPacker`](rvisor_blob::ExtentPacker) blob.
fn canonical_extent_blob_id<S: BlobStore + ?Sized>(
    store: &S,
    blob_id: &BlobId,
    blob_offset: u32,
    len: u32,
) -> Result<BlobId, ImageError> {
    if blob_offset == 0
        && let Some(meta) = store.head(blob_id)?
        && meta.size == u64::from(len)
    {
        return Ok(*blob_id);
    }
    let slice = store.get_range(blob_id, u64::from(blob_offset), len as usize)?;
    Ok(hash_data(&slice))
}

fn collect_matched_inodes(
    reader: &ImageReader,
    raw_src: &str,
    abs_dest: &str,
    dest_is_dir: bool,
    parents: bool,
    excludes: &[String],
    out: &mut Vec<(String, ResolvedCopyEntry)>,
) -> Result<bool, ImageError> {
    let cleaned = normalize_rel_src(raw_src)?;
    let has_glob = cleaned.contains('*') || cleaned.contains('?') || cleaned.contains('[');

    if !has_glob {
        let lookup_path = if cleaned.is_empty() {
            "/".to_owned()
        } else {
            format!("/{cleaned}")
        };
        // A source symlink is followed, as BuildKit does; links inside a copied dir stay links.
        let Some(ino) = reader.resolve_path_follow(&lookup_path, true)? else {
            return Err(ImageError::BuildPlan(format!(
                "COPY/ADD source {raw_src:?} does not exist in source image"
            )));
        };
        let inode = reader.getattr(ino)?;
        if inode.kind.is_dir() {
            let dest_base = if parents && !cleaned.is_empty() {
                join_abs(abs_dest, &cleaned)
            } else {
                abs_dest.to_owned()
            };
            let mut dir_entries = BTreeMap::new();
            walk_image_dir(
                reader,
                ino,
                &cleaned,
                &dest_base,
                excludes,
                &mut dir_entries,
            )?;
            out.extend(dir_entries);
            return Ok(true);
        } else {
            if is_excluded(&cleaned, excludes)? {
                return Ok(false);
            }
            let file_name = cleaned.rsplit('/').next().unwrap_or(&cleaned);
            let target = if parents {
                join_abs(abs_dest, &cleaned)
            } else if dest_is_dir {
                join_abs(abs_dest, file_name)
            } else {
                abs_dest.to_owned()
            };
            out.push((target, named_source(ino)));
        }
        return Ok(false);
    }

    // Glob match across the source ImageReader tree.
    let mut all_paths = Vec::new();
    enumerate_image_paths(reader, ROOT_INODE_ID, "", &mut all_paths)?;

    let mut matched: Vec<(String, ImageInodeId)> = Vec::new();
    for (rel, ino) in all_paths {
        if !match_glob_path(&cleaned, &rel)? {
            continue;
        }
        if is_excluded(&rel, excludes)? {
            continue;
        }
        matched.push((rel, ino));
    }

    if matched.is_empty() {
        return Err(ImageError::BuildPlan(format!(
            "COPY/ADD glob {raw_src:?} matched no files in source image"
        )));
    }
    if matched.len() > 1 && !dest_is_dir && !parents {
        return Err(ImageError::BuildPlan(format!(
            "COPY/ADD glob {raw_src:?} matched {} entries; destination {abs_dest:?} must be a directory (end with '/')",
            matched.len()
        )));
    }

    let mut copied_dir = false;
    for (rel, _) in matched {
        let ino = reader
            .resolve_path_follow(&format!("/{rel}"), true)?
            .ok_or_else(|| {
                ImageError::BuildPlan(format!("COPY/ADD source {rel:?} is a dangling symlink"))
            })?;
        let inode = reader.getattr(ino)?;
        if inode.kind.is_dir() {
            copied_dir = true;
            let dest_base = if parents {
                join_abs(abs_dest, &rel)
            } else {
                abs_dest.to_owned()
            };
            let mut dir_entries = BTreeMap::new();
            walk_image_dir(reader, ino, &rel, &dest_base, excludes, &mut dir_entries)?;
            out.extend(dir_entries);
        } else {
            let file_name = rel.rsplit('/').next().unwrap_or(&rel);
            let target = if parents {
                join_abs(abs_dest, &rel)
            } else if dest_is_dir {
                join_abs(abs_dest, file_name)
            } else {
                abs_dest.to_owned()
            };
            out.push((target, named_source(ino)));
        }
    }

    Ok(copied_dir)
}

fn named_source(ino: ImageInodeId) -> ResolvedCopyEntry {
    ResolvedCopyEntry::Source {
        ino,
        named: true,
        link_to: None,
    }
}

fn walk_image_dir(
    reader: &ImageReader,
    dir_ino: ImageInodeId,
    src_rel_prefix: &str,
    dest_prefix: &str,
    excludes: &[String],
    out: &mut BTreeMap<String, ResolvedCopyEntry>,
) -> Result<(), ImageError> {
    let src_skip = if src_rel_prefix.is_empty() {
        0
    } else {
        src_rel_prefix.len() + 1
    };
    walk_tree(reader, dir_ino, src_rel_prefix, |rel, ino, _| {
        if is_excluded(rel, excludes)? {
            return Ok(false);
        }
        out.insert(
            join_abs(dest_prefix, &rel[src_skip..]),
            ResolvedCopyEntry::Source {
                ino,
                named: false,
                link_to: None,
            },
        );
        Ok(true)
    })
}

fn enumerate_image_paths(
    reader: &ImageReader,
    dir_ino: ImageInodeId,
    prefix: &str,
    out: &mut Vec<(String, ImageInodeId)>,
) -> Result<(), ImageError> {
    walk_tree(reader, dir_ino, prefix, |rel, ino, _| {
        out.push((rel.to_owned(), ino));
        Ok(true)
    })
}

/// Pre-order walk of everything below `dir_ino`, iterative because contexts are untrusted.
/// `visit(rel_path, ino, kind)` returns whether to descend into a directory. Names must be UTF-8:
/// overlay paths are `String`s, and a lossy conversion could merge two names into one.
fn walk_tree(
    reader: &ImageReader,
    dir_ino: ImageInodeId,
    prefix: &str,
    mut visit: impl FnMut(&str, ImageInodeId, InodeKind) -> Result<bool, ImageError>,
) -> Result<(), ImageError> {
    let mut stack = Vec::new();
    push_children(reader, dir_ino, prefix, &mut stack)?;
    while let Some((ino, kind, rel)) = stack.pop() {
        if visit(&rel, ino, kind)? && kind.is_dir() {
            push_children(reader, ino, &rel, &mut stack)?;
        }
    }
    Ok(())
}

fn push_children(
    reader: &ImageReader,
    dir_ino: ImageInodeId,
    prefix: &str,
    stack: &mut Vec<(ImageInodeId, InodeKind, String)>,
) -> Result<(), ImageError> {
    let start = stack.len();
    for entry in reader.readdir(dir_ino)? {
        let name = std::str::from_utf8(entry.name).map_err(|_| {
            ImageError::BuildPlan(format!(
                "COPY/ADD source has a non-UTF-8 name {:?} under {prefix:?}",
                String::from_utf8_lossy(entry.name)
            ))
        })?;
        let rel = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        stack.push((entry.inode, entry.kind, rel));
    }
    stack[start..].reverse();
    Ok(())
}

fn is_excluded(rel_path: &str, excludes: &[String]) -> Result<bool, ImageError> {
    for pat in excludes {
        if match_glob_path(pat, rel_path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn normalize_rel_src(raw: &str) -> Result<String, ImageError> {
    let mut parts = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.pop().is_none() {
                return Err(ImageError::BuildPlan(format!(
                    "COPY/ADD source path {raw:?} escapes source root"
                )));
            }
            continue;
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

fn join_abs(base: &str, child: &str) -> String {
    if base == "/" {
        format!("/{child}")
    } else {
        format!("{base}/{child}")
    }
}

fn hash_u32(h: &mut Sha256, v: u32) {
    h.update(v.to_le_bytes());
}

fn hash_bytes(h: &mut Sha256, b: &[u8]) {
    h.update((b.len() as u64).to_le_bytes());
    h.update(b);
}

fn hash_str(h: &mut Sha256, s: &str) {
    hash_bytes(h, s.as_bytes());
}

fn hash_opt_str(h: &mut Sha256, s: Option<&str>) {
    match s {
        None => h.update([0u8]),
        Some(v) => {
            h.update([1u8]);
            hash_str(h, v);
        }
    }
}

fn hash_str_slice(h: &mut Sha256, items: &[String]) {
    hash_u32(h, items.len() as u32);
    for item in items {
        hash_str(h, item);
    }
}

fn hash_kv_map(h: &mut Sha256, map: &BTreeMap<String, String>) {
    hash_u32(h, map.len() as u32);
    for (k, v) in map {
        hash_str(h, k);
        hash_str(h, v);
    }
}

fn hash_command_form(h: &mut Sha256, cmd: &CommandForm) {
    match cmd {
        CommandForm::Shell(s) => {
            h.update([0u8]);
            hash_str(h, s);
        }
        CommandForm::Exec(args) => {
            h.update([1u8]);
            hash_str_slice(h, args);
        }
    }
}

fn hash_heredoc(h: &mut Sha256, doc: &Heredoc) {
    hash_str(h, &doc.name);
    h.update([u8::from(doc.chomp), u8::from(doc.expand)]);
    hash_str(h, &doc.content);
}

fn hash_healthcheck(h: &mut Sha256, hc: &Healthcheck) {
    match hc {
        Healthcheck::None => h.update([0u8]),
        Healthcheck::Cmd {
            interval,
            timeout,
            start_period,
            start_interval,
            retries,
            command,
        } => {
            h.update([1u8]);
            hash_opt_str(h, interval.as_deref());
            hash_opt_str(h, timeout.as_deref());
            hash_opt_str(h, start_period.as_deref());
            hash_opt_str(h, start_interval.as_deref());
            match retries {
                None => h.update([0u8]),
                Some(n) => {
                    h.update([1u8]);
                    h.update(n.to_le_bytes());
                }
            }
            hash_command_form(h, command);
        }
    }
}

fn hash_copy_sources(h: &mut Sha256, sources: &[CopySource]) {
    hash_u32(h, sources.len() as u32);
    for src in sources {
        match src {
            CopySource::Path(p) => {
                h.update([0u8]);
                hash_str(h, p);
            }
            CopySource::Heredoc(doc) => {
                h.update([1u8]);
                hash_heredoc(h, doc);
            }
        }
    }
}

fn hash_key_values(h: &mut Sha256, kvs: &[KeyValue]) {
    hash_u32(h, kvs.len() as u32);
    for kv in kvs {
        hash_str(h, &kv.key);
        hash_str(h, &kv.value);
        hash_str(h, &kv.raw_value);
    }
}

fn hash_arg_decls(h: &mut Sha256, decls: &[ArgDecl]) {
    hash_u32(h, decls.len() as u32);
    for d in decls {
        hash_str(h, &d.name);
        hash_opt_str(h, d.default.as_deref());
        hash_opt_str(h, d.raw_default.as_deref());
    }
}

/// Deterministic, format-stable hashing of a raw [`InstructionKind`] (used for `ONBUILD`
/// triggers so `StepCacheKey` never relies on Rust's `Debug` formatting).
fn hash_instruction_kind(h: &mut Sha256, kind: &InstructionKind) {
    match kind {
        InstructionKind::Arg(decls) => {
            h.update([1u8]);
            hash_arg_decls(h, decls);
        }
        InstructionKind::Env(kvs) => {
            h.update([2u8]);
            hash_key_values(h, kvs);
        }
        InstructionKind::Run(RunInstruction {
            command,
            mounts,
            network,
            security,
            heredocs,
        }) => {
            h.update([3u8]);
            hash_command_form(h, command);
            hash_str_slice(h, mounts);
            hash_opt_str(h, network.as_deref());
            hash_opt_str(h, security.as_deref());
            hash_u32(h, heredocs.len() as u32);
            for doc in heredocs {
                hash_heredoc(h, doc);
            }
        }
        InstructionKind::Copy(CopyInstruction {
            from,
            chown,
            chmod,
            link,
            parents,
            exclude,
            sources,
            dest,
        }) => {
            h.update([4u8]);
            hash_opt_str(h, from.as_deref());
            hash_opt_str(h, chown.as_deref());
            hash_opt_str(h, chmod.as_deref());
            h.update([u8::from(*link), u8::from(*parents)]);
            hash_str_slice(h, exclude);
            hash_copy_sources(h, sources);
            hash_str(h, dest);
        }
        InstructionKind::Add(AddInstruction {
            chown,
            chmod,
            link,
            keep_git_dir,
            checksum,
            unpack,
            exclude,
            sources,
            dest,
        }) => {
            h.update([5u8]);
            hash_opt_str(h, chown.as_deref());
            hash_opt_str(h, chmod.as_deref());
            h.update([u8::from(*link), u8::from(*keep_git_dir)]);
            hash_opt_str(h, checksum.as_deref());
            match unpack {
                None => h.update([0u8]),
                Some(b) => h.update([1u8, u8::from(*b)]),
            }
            hash_str_slice(h, exclude);
            hash_copy_sources(h, sources);
            hash_str(h, dest);
        }
        InstructionKind::Workdir(w) => {
            h.update([6u8]);
            hash_str(h, w);
        }
        InstructionKind::User(u) => {
            h.update([7u8]);
            hash_str(h, u);
        }
        InstructionKind::Entrypoint(cmd) => {
            h.update([8u8]);
            hash_command_form(h, cmd);
        }
        InstructionKind::Cmd(cmd) => {
            h.update([9u8]);
            hash_command_form(h, cmd);
        }
        InstructionKind::Expose(ports) => {
            h.update([10u8]);
            hash_str_slice(h, ports);
        }
        InstructionKind::Label(kvs) => {
            h.update([11u8]);
            hash_key_values(h, kvs);
        }
        InstructionKind::Volume(vols) => {
            h.update([12u8]);
            hash_str_slice(h, vols);
        }
        InstructionKind::Stopsignal(sig) => {
            h.update([13u8]);
            hash_str(h, sig);
        }
        InstructionKind::Shell(arr) => {
            h.update([14u8]);
            hash_str_slice(h, arr);
        }
        InstructionKind::Healthcheck(hc) => {
            h.update([15u8]);
            hash_healthcheck(h, hc);
        }
        InstructionKind::Onbuild(inner) => {
            h.update([16u8]);
            hash_instruction_kind(h, &inner.kind);
        }
        InstructionKind::Maintainer(m) => {
            h.update([17u8]);
            hash_str(h, m);
        }
    }
}

// ---------------------------------------------------------------------------
// BuildIndex Binary Codec (`RVBI`, `IndexKind::BuildIndex`)
// ---------------------------------------------------------------------------

/// Content-addressed build cache index stored inside an [`IndexEnvelope`] of kind
/// [`IndexKind::BuildIndex`] (payload magic `b"RVBI"`).
///
/// Places 100% of referenced [`BlobId`]s (`context_blob_id`, `base_image_blob_ids`, and every
/// cached step result snapshot `BlobId`) into [`IndexEnvelope::refs`] so `rvisor-infra-registry`
/// garbage collection marks all cached build artifacts from envelope headers alone.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BuildIndex {
    /// Optional build context `ImageIndex` [`BlobId`].
    pub context_blob_id: Option<BlobId>,
    /// Base image `ImageIndex` [`BlobId`]s referenced by this build.
    pub base_image_blob_ids: Vec<BlobId>,
    /// Canonical sorted map from [`StepCacheKey`] to resulting step snapshot [`BlobId`].
    pub step_snapshots: BTreeMap<StepCacheKey, BlobId>,
}

impl BuildIndex {
    /// Create an empty [`BuildIndex`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the build context `ImageIndex` blob ID.
    pub fn with_context(mut self, context_blob_id: BlobId) -> Self {
        self.context_blob_id = Some(context_blob_id);
        self
    }

    /// Record a base image `ImageIndex` blob ID (preserving insertion order, skipping duplicates).
    pub fn add_base_image(&mut self, base_image_id: BlobId) {
        if !self.base_image_blob_ids.contains(&base_image_id) {
            self.base_image_blob_ids.push(base_image_id);
        }
    }

    /// Record a cached step mapping `key -> snapshot_blob_id`.
    pub fn insert_step(&mut self, key: StepCacheKey, snapshot_blob_id: BlobId) {
        self.step_snapshots.insert(key, snapshot_blob_id);
    }

    /// Look up the cached snapshot [`BlobId`] for `key`.
    pub fn lookup(&self, key: &StepCacheKey) -> Option<BlobId> {
        self.step_snapshots.get(key).copied()
    }

    /// Return the number of cached step entries.
    pub fn len(&self) -> usize {
        self.step_snapshots.len()
    }

    /// Return `true` if there are no cached step entries.
    pub fn is_empty(&self) -> bool {
        self.step_snapshots.is_empty()
    }

    /// Encode this [`BuildIndex`] into an [`IndexEnvelope`] of kind [`IndexKind::BuildIndex`],
    /// placing every referenced [`BlobId`] into [`IndexEnvelope::refs`].
    pub fn to_envelope(&self) -> Result<IndexEnvelope, ImageError> {
        let mut refs: Vec<BlobId> = Vec::new();
        let mut ref_map: HashMap<BlobId, u32> = HashMap::new();

        let mut intern = |id: BlobId| -> Result<u32, ImageError> {
            validate_blob_ref(&id)?;
            if let Some(&idx) = ref_map.get(&id) {
                return Ok(idx);
            }
            let idx = u32::try_from(refs.len())
                .map_err(|_| ImageError::InvalidFormat("BuildIndex refs exceed u32".into()))?;
            if idx == NO_CONTEXT_REF {
                return Err(ImageError::InvalidFormat(
                    "BuildIndex ref_index collided with sentinel u32::MAX".into(),
                ));
            }
            refs.push(id);
            ref_map.insert(id, idx);
            Ok(idx)
        };

        let context_ref_idx = match self.context_blob_id {
            Some(id) => intern(id)?,
            None => NO_CONTEXT_REF,
        };

        let mut base_ref_indices = Vec::with_capacity(self.base_image_blob_ids.len());
        for &id in &self.base_image_blob_ids {
            base_ref_indices.push(intern(id)?);
        }

        let mut step_records = Vec::with_capacity(self.step_snapshots.len());
        for (&key, &snap_id) in &self.step_snapshots {
            let snap_ref = intern(snap_id)?;
            step_records.push((key, snap_ref));
        }

        let base_count = u32::try_from(base_ref_indices.len()).map_err(|_| {
            ImageError::InvalidFormat("BuildIndex base_image_count exceeds u32".into())
        })?;
        let step_count = u32::try_from(step_records.len()).map_err(|_| {
            ImageError::InvalidFormat("BuildIndex step_entry_count exceeds u32".into())
        })?;

        let total_len = BUILD_INDEX_HEADER_LEN
            .checked_add(base_ref_indices.len() * 4)
            .and_then(|n| n.checked_add(step_records.len() * BUILD_STEP_ENTRY_LEN))
            .ok_or_else(|| ImageError::InvalidFormat("BuildIndex payload size overflow".into()))?;

        let mut payload = Vec::with_capacity(total_len);
        payload.extend_from_slice(&BUILD_INDEX_MAGIC);
        payload.extend_from_slice(&BUILD_INDEX_VERSION.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes()); // flags
        payload.extend_from_slice(&context_ref_idx.to_le_bytes());
        payload.extend_from_slice(&base_count.to_le_bytes());
        payload.extend_from_slice(&step_count.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes()); // reserved

        for r in base_ref_indices {
            payload.extend_from_slice(&r.to_le_bytes());
        }
        for (key, snap_ref) in step_records {
            payload.extend_from_slice(&key.0);
            payload.extend_from_slice(&snap_ref.to_le_bytes());
        }
        debug_assert_eq!(payload.len(), total_len);

        Ok(IndexEnvelope::new(IndexKind::BuildIndex, refs, payload))
    }

    /// Decode and strictly validate a [`BuildIndex`] from an [`IndexEnvelope`].
    pub fn from_envelope(env: &IndexEnvelope) -> Result<Self, ImageError> {
        if env.kind != IndexKind::BuildIndex {
            return Err(ImageError::UnexpectedIndexKind(env.kind));
        }
        for id in &env.refs {
            validate_blob_ref(id)?;
        }

        let payload = &env.payload;
        if payload.len() < BUILD_INDEX_HEADER_LEN {
            return Err(ImageError::BufferTooShort {
                expected: BUILD_INDEX_HEADER_LEN,
                actual: payload.len(),
            });
        }

        let magic: [u8; 4] = payload[0..4].try_into().expect("4 bytes");
        if magic != BUILD_INDEX_MAGIC {
            return Err(ImageError::InvalidMagic {
                expected: BUILD_INDEX_MAGIC,
                actual: magic,
            });
        }

        let version = u16::from_le_bytes([payload[4], payload[5]]);
        if !(MIN_BUILD_INDEX_VERSION..=BUILD_INDEX_VERSION).contains(&version) {
            return Err(ImageError::UnsupportedVersion(version));
        }

        let flags = u16::from_le_bytes([payload[6], payload[7]]);
        if flags != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "build_index.flags",
                value: u32::from(flags),
            });
        }

        let context_ref_idx = u32::from_le_bytes(payload[8..12].try_into().expect("4 bytes"));
        let base_count = u32::from_le_bytes(payload[12..16].try_into().expect("4 bytes")) as usize;
        let step_count = u32::from_le_bytes(payload[16..20].try_into().expect("4 bytes")) as usize;
        let reserved = u32::from_le_bytes(payload[20..24].try_into().expect("4 bytes"));
        if reserved != 0 {
            return Err(ImageError::NonZeroReserved {
                field: "build_index.reserved",
                value: reserved,
            });
        }

        let base_bytes = base_count.checked_mul(4).ok_or_else(|| {
            ImageError::InvalidFormat("BuildIndex base_images size overflow".into())
        })?;
        let step_bytes = step_count
            .checked_mul(BUILD_STEP_ENTRY_LEN)
            .ok_or_else(|| {
                ImageError::InvalidFormat("BuildIndex step_entries size overflow".into())
            })?;
        let steps_start = BUILD_INDEX_HEADER_LEN
            .checked_add(base_bytes)
            .ok_or_else(|| ImageError::InvalidFormat("BuildIndex offset overflow".into()))?;
        let expected_total = steps_start
            .checked_add(step_bytes)
            .ok_or_else(|| ImageError::InvalidFormat("BuildIndex offset overflow".into()))?;

        if payload.len() < expected_total {
            return Err(ImageError::BufferTooShort {
                expected: expected_total,
                actual: payload.len(),
            });
        }
        if payload.len() > expected_total {
            return Err(ImageError::InvalidFormat(format!(
                "BuildIndex payload has {} trailing bytes",
                payload.len() - expected_total
            )));
        }

        let resolve_ref = |idx: u32, label: &str| -> Result<BlobId, ImageError> {
            env.refs.get(idx as usize).copied().ok_or_else(|| {
                ImageError::InvalidFormat(format!(
                    "BuildIndex {label} ref_index {idx} out of bounds (refs.len() = {})",
                    env.refs.len()
                ))
            })
        };

        let context_blob_id = if context_ref_idx == NO_CONTEXT_REF {
            None
        } else {
            Some(resolve_ref(context_ref_idx, "context_blob_id")?)
        };

        let mut base_image_blob_ids = Vec::with_capacity(base_count);
        let (base_chunks, _) = payload[BUILD_INDEX_HEADER_LEN..steps_start].as_chunks::<4>();
        for chunk in base_chunks {
            let r = u32::from_le_bytes(*chunk);
            base_image_blob_ids.push(resolve_ref(r, "base_image")?);
        }

        let mut step_snapshots = BTreeMap::new();
        let mut prev_key: Option<StepCacheKey> = None;
        let (step_chunks, _) =
            payload[steps_start..expected_total].as_chunks::<BUILD_STEP_ENTRY_LEN>();
        for rec in step_chunks {
            let key = StepCacheKey(rec[0..32].try_into().expect("32 bytes"));
            if let Some(prev) = prev_key
                && prev >= key
            {
                return Err(ImageError::InvalidFormat(
                    "BuildIndex step entries are not strictly sorted by StepCacheKey".into(),
                ));
            }
            prev_key = Some(key);
            let snap_ref = u32::from_le_bytes(rec[32..36].try_into().expect("4 bytes"));
            let snap_id = resolve_ref(snap_ref, "step_snapshot")?;
            step_snapshots.insert(key, snap_id);
        }

        Ok(Self {
            context_blob_id,
            base_image_blob_ids,
            step_snapshots,
        })
    }

    /// Encode and persist this [`BuildIndex`] into `store`, returning its content-addressed
    /// [`BlobId`].
    pub fn store<S: BlobStore + ?Sized>(&self, store: &S) -> Result<BlobId, ImageError> {
        let env = self.to_envelope()?;
        let (id, _) = store.put_index(&env)?;
        Ok(id)
    }

    /// Fetch, hash-verify, decode, and validate a [`BuildIndex`] from `store`.
    pub fn load<S: BlobStore + ?Sized>(store: &S, id: &BlobId) -> Result<Self, ImageError> {
        let env = store.get_index(id)?;
        Self::from_envelope(&env)
    }
}

fn validate_blob_ref(id: &BlobId) -> Result<(), ImageError> {
    if id.is_zero() {
        return Err(ImageError::InvalidFormat(
            "BuildIndex contains zero BlobId reference".into(),
        ));
    }
    let _alg = id
        .tag
        .algorithm()
        .map_err(|e| ImageError::InvalidFormat(format!("BuildIndex ref has invalid tag: {e}")))?;
    Ok(())
}
