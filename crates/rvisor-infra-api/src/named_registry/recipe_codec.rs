//! JSON codec and tenant-scoped base resolution for `ImageRecipe` payloads
//! submitted on `POST /v1/image-builds`.

use std::collections::{BTreeMap, HashSet};

use rvisor_blob::{BlobClass, BlobId};
use rvisor_image::{
    BindMountSpec, CacheMountSpec, CacheSharing, CommandForm, ImageBase, ImageOverlay, ImageReader,
    ImageRecipe, ImageStage, IngestOptions, OverlayNodeMeta, RVISOR_BLOB_BASE_PREFIX,
    RVISOR_IMAGE_BASE_PREFIX, RVISOR_SNAP_ID_BASE_PREFIX, RVISOR_SNAP_NAME_BASE_PREFIX, RecipeStep,
    TargetPlatform, TmpfsMountSpec, apply_overlay_to_image,
};
use rvisor_protocol::ProjectId;

use crate::http::HttpResponse;
use crate::image_builds::blob_store_unavailable;
use crate::json::{JsonObject, JsonValue};
use crate::routes::{ApiState, get_non_null};
use crate::spec::{SpecStore, parse_blob_id_hex};

use super::json_codec::index_blob_from_digest;

const MAX_RECIPE_STAGES: usize = 64;
const MAX_RECIPE_STEPS_PER_STAGE: usize = 256;
const MAX_RECIPE_BUILD_ARGS: usize = 4096;
const MAX_RECIPE_BUILD_ARG_LEN: usize = 4096;

const ALLOWED_RECIPE_KEYS: &[&str] = &["stages", "target_stage", "platform", "build_args"];
const ALLOWED_STAGE_KEYS: &[&str] = &["name", "base", "platform", "steps"];

fn reject_unknown_keys(obj: &JsonObject, allowed: &[&str], context: &str) -> Result<(), String> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(format!("unknown field `{context}.{key}`"));
        }
    }
    Ok(())
}
const ALLOWED_CACHE_MOUNT_KEYS: &[&str] = &[
    "id",
    "target",
    "sharing",
    "readonly",
    "read_only",
    "uid",
    "gid",
    "mode",
    "from",
    "from_stage",
    "source",
];
const ALLOWED_BIND_MOUNT_KEYS: &[&str] =
    &["target", "source", "from", "from_stage", "rw", "read_write"];
const ALLOWED_TMPFS_MOUNT_KEYS: &[&str] = &["target", "size"];

/// Parsed `ImageRecipe` from a `POST /v1/image-builds` `"recipe"` JSON object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ParsedRecipe {
    pub(crate) recipe: ImageRecipe,
    pub(crate) has_explicit_platform: bool,
}

/// Output of compiling a [`ParsedRecipe`] for a tenant against `state.named_registry` and
/// materializing its rendered Dockerfile into the build context blob.
#[derive(Clone, Debug)]
pub(crate) struct CompiledRecipeBuild {
    pub(crate) context_blob: BlobId,
    pub(crate) stage_base_blobs: BTreeMap<String, BlobId>,
    pub(crate) target_stage: Option<String>,
    pub(crate) build_args: BTreeMap<String, String>,
    pub(crate) platform: Option<TargetPlatform>,
}

/// Parse a `"recipe"` JSON value into a validated [`ParsedRecipe`].
pub(crate) fn parse_recipe_json(val: &JsonValue) -> Result<ParsedRecipe, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "`recipe` must be a JSON object".to_owned())?;
    for key in obj.keys() {
        if !ALLOWED_RECIPE_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown field `recipe.{key}`"));
        }
    }

    let stages_val = get_non_null(obj, "stages")
        .ok_or_else(|| "`recipe.stages` is required".to_owned())?
        .as_array()
        .ok_or_else(|| "`recipe.stages` must be an array".to_owned())?;
    if stages_val.is_empty() {
        return Err("`recipe.stages` must contain at least one stage".to_owned());
    }
    if stages_val.len() > MAX_RECIPE_STAGES {
        return Err(format!(
            "`recipe.stages` has {} entries, more than {MAX_RECIPE_STAGES}",
            stages_val.len()
        ));
    }

    let mut recipe = ImageRecipe::new();
    let mut prior_stage_names: HashSet<String> = HashSet::new();

    for (idx, stage_val) in stages_val.iter().enumerate() {
        let stage = parse_stage(stage_val, idx, &prior_stage_names)?;
        prior_stage_names.insert(stage.name.to_ascii_lowercase());
        recipe.stages.push(stage);
    }

    if let Some(target_val) = get_non_null(obj, "target_stage") {
        let target = target_val
            .as_str()
            .ok_or_else(|| "`recipe.target_stage` must be a string".to_owned())?;
        recipe = recipe.with_target_stage(target);
    }

    let has_explicit_platform = if let Some(plat_val) = get_non_null(obj, "platform") {
        let plat = parse_recipe_platform(plat_val, "recipe.platform")?;
        recipe = recipe.with_platform(plat);
        true
    } else {
        false
    };

    if let Some(args_val) = get_non_null(obj, "build_args") {
        let map = args_val
            .as_object()
            .ok_or_else(|| "`recipe.build_args` must be a JSON object of strings".to_owned())?;
        if map.len() > MAX_RECIPE_BUILD_ARGS {
            return Err(format!(
                "`recipe.build_args` has {} entries, more than {MAX_RECIPE_BUILD_ARGS}",
                map.len()
            ));
        }
        for (k, v) in map {
            if k.is_empty()
                || k.len() > MAX_RECIPE_BUILD_ARG_LEN
                || k.contains('\0')
                || k.contains('=')
            {
                return Err(format!(
                    "`recipe.build_args` key `{k}` must be non-empty, <= {MAX_RECIPE_BUILD_ARG_LEN} bytes, and contain no `=` or NUL bytes"
                ));
            }
            let s = v
                .as_str()
                .ok_or_else(|| format!("`recipe.build_args.{k}` must be a string"))?;
            if s.len() > MAX_RECIPE_BUILD_ARG_LEN || s.contains('\0') {
                return Err(format!(
                    "`recipe.build_args.{k}` must be <= {MAX_RECIPE_BUILD_ARG_LEN} bytes without NUL bytes"
                ));
            }
            recipe = recipe.with_build_arg(k.clone(), s.to_owned());
        }
    }

    recipe
        .validate()
        .map_err(|err| format!("invalid `recipe`: {err}"))?;

    Ok(ParsedRecipe {
        recipe,
        has_explicit_platform,
    })
}

/// Resolve all tenant-scoped `NamedImage`, `SnapshotName`, and `SnapshotId` bases in `parsed`
/// against `state.named_registry` and `state.snapshots`, render the canonical Dockerfile, and
/// materialize it into `specs.blob_store()` (overlaying on `uploaded_context` when present).
pub(crate) fn compile_recipe_for_build(
    parsed: &ParsedRecipe,
    tenant_id: ProjectId,
    raw_id_allowed: bool,
    dockerfile_path: &str,
    uploaded_context: Option<BlobId>,
    specs: &SpecStore,
    state: &ApiState,
) -> Result<CompiledRecipeBuild, HttpResponse> {
    let mut resolved_bases = BTreeMap::new();
    let now_ms = state.now_unix_ms();
    let registry = state.named_registry.registry();

    for (token, base) in parsed.recipe.referenced_bases() {
        match base {
            ImageBase::NamedImage(name) => {
                let Some(entry) = registry.get_named_image(tenant_id, &name) else {
                    return Err(HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "named_image_not_found",
                        &format!("named image `{name}` not found"),
                    ));
                };
                resolved_bases.insert(token, entry.image_blob);
            }
            ImageBase::SnapshotName(name) => {
                let Some(entry) = registry
                    .get_named_snapshot(tenant_id, &name)
                    .filter(|e| !e.is_expired(now_ms))
                else {
                    return Err(HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "named_snapshot_not_found",
                        &format!("named snapshot `{name}` not found"),
                    ));
                };
                resolved_bases.insert(token, entry.manifest);
            }
            ImageBase::SnapshotId(snap_id) => {
                let resolved = state
                    .snapshots
                    .resolve(tenant_id, &snap_id)
                    .map(index_blob_from_digest)
                    .or_else(|| {
                        registry
                            .list_named_snapshots(tenant_id)
                            .into_iter()
                            .find(|e| {
                                !e.is_expired(now_ms)
                                    && e.snapshot_id.as_deref() == Some(snap_id.as_str())
                            })
                            .map(|e| e.manifest)
                    });
                let Some(blob_id) = resolved else {
                    return Err(HttpResponse::error(
                        true,
                        404,
                        "Not Found",
                        "snapshot_not_found",
                        &format!("snapshot `{snap_id}` not found"),
                    ));
                };
                resolved_bases.insert(token, blob_id);
            }
            ImageBase::Blob(blob_id) => {
                if !raw_id_allowed {
                    return Err(HttpResponse::error(
                        true,
                        400,
                        "Bad Request",
                        "invalid_request",
                        "a tenant key cannot reference raw blob IDs in `recipe` stages; use a named image",
                    ));
                }
                resolved_bases.insert(token, blob_id);
            }
            ImageBase::Oci(oci_ref) => {
                if let Some(alias_blob) = specs.resolve_alias(&oci_ref) {
                    resolved_bases.insert(token, alias_blob);
                }
            }
            ImageBase::Scratch | ImageBase::Stage(_) => {}
        }
    }

    // Use a non-zero placeholder index BlobId when rendering the Dockerfile and building
    // `stage_base_blobs`; we replace `context_blob` with the materialized RVIM below.
    let placeholder_context = uploaded_context.unwrap_or_else(|| index_blob_from_digest([1u8; 32]));
    let (dockerfile_text, spec) = parsed
        .recipe
        .to_build_spec(placeholder_context, &resolved_bases)
        .map_err(|err| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                &format!("failed to compile image recipe: {err}"),
            )
        })?;

    let final_context_blob = materialize_recipe_context(
        specs,
        uploaded_context,
        dockerfile_path,
        dockerfile_text.as_bytes(),
    )?;

    Ok(CompiledRecipeBuild {
        context_blob: final_context_blob,
        stage_base_blobs: spec.stage_base_blobs,
        target_stage: parsed.recipe.target_stage.clone(),
        build_args: parsed.recipe.build_args.clone(),
        platform: parsed
            .has_explicit_platform
            .then(|| parsed.recipe.platform.clone()),
    })
}

fn materialize_recipe_context(
    specs: &SpecStore,
    uploaded_context: Option<BlobId>,
    dockerfile_path: &str,
    dockerfile_bytes: &[u8],
) -> Result<BlobId, HttpResponse> {
    let store = specs.blob_store();
    let base_reader = match uploaded_context {
        Some(blob_id) => Some(ImageReader::load(store.as_ref(), &blob_id).map_err(
            |err| match err {
                rvisor_image::ImageError::Blob(b) => blob_store_unavailable(&b),
                other => HttpResponse::error(
                    true,
                    400,
                    "Bad Request",
                    "invalid_request",
                    &format!("failed to read uploaded build context: {other}"),
                ),
            },
        )?),
        None => None,
    };

    let mut overlay = ImageOverlay::new();
    // Create any missing parent directories for nested `dockerfile_path` (e.g. `docker/Dockerfile`).
    if let Some((parent, _)) = dockerfile_path.rsplit_once('/') {
        let mut prefix = String::new();
        for seg in parent.split('/') {
            prefix.push('/');
            prefix.push_str(seg);
            let _ = overlay.mkdir(&prefix, OverlayNodeMeta::default_dir());
        }
    }
    let abs_path = format!("/{dockerfile_path}");
    overlay
        .write_file(&abs_path, dockerfile_bytes.to_vec())
        .map_err(|err| {
            HttpResponse::error(
                true,
                400,
                "Bad Request",
                "invalid_request",
                &format!("invalid `dockerfile_path`: {err}"),
            )
        })?;

    let committed = apply_overlay_to_image(
        store.as_ref(),
        base_reader.as_ref(),
        &overlay,
        &IngestOptions::default(),
    )
    .map_err(|err| match err {
        rvisor_image::ImageError::Blob(b) => blob_store_unavailable(&b),
        other => HttpResponse::error(
            true,
            500,
            "Internal Server Error",
            "recipe_context_failed",
            &format!("failed to materialize recipe Dockerfile into context: {other}"),
        ),
    })?;

    Ok(committed.image_id)
}

fn parse_stage(
    val: &JsonValue,
    idx: usize,
    prior_stages: &HashSet<String>,
) -> Result<ImageStage, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| format!("`recipe.stages[{idx}]` must be a JSON object"))?;
    for key in obj.keys() {
        if !ALLOWED_STAGE_KEYS.contains(&key.as_str()) {
            return Err(format!("unknown field `recipe.stages[{idx}].{key}`"));
        }
    }

    let name = get_non_null(obj, "name")
        .ok_or_else(|| format!("`recipe.stages[{idx}].name` is required"))?
        .as_str()
        .ok_or_else(|| format!("`recipe.stages[{idx}].name` must be a string"))?
        .to_owned();

    let base_val = get_non_null(obj, "base")
        .ok_or_else(|| format!("`recipe.stages[{idx}].base` is required"))?;
    let base = parse_stage_base(base_val, idx, prior_stages)?;

    let platform = match get_non_null(obj, "platform") {
        Some(pv) => Some(parse_recipe_platform(
            pv,
            &format!("recipe.stages[{idx}].platform"),
        )?),
        None => None,
    };

    let mut steps = Vec::new();
    if let Some(steps_val) = get_non_null(obj, "steps") {
        let arr = steps_val
            .as_array()
            .ok_or_else(|| format!("`recipe.stages[{idx}].steps` must be an array"))?;
        if arr.len() > MAX_RECIPE_STEPS_PER_STAGE {
            return Err(format!(
                "`recipe.stages[{idx}].steps` has {} entries, more than {MAX_RECIPE_STEPS_PER_STAGE}",
                arr.len()
            ));
        }
        for (step_idx, step_val) in arr.iter().enumerate() {
            steps.push(parse_step(step_val, idx, step_idx)?);
        }
    }

    Ok(ImageStage {
        name,
        base,
        platform,
        steps,
    })
}

fn parse_stage_base(
    val: &JsonValue,
    idx: usize,
    prior_stages: &HashSet<String>,
) -> Result<ImageBase, String> {
    let field = format!("recipe.stages[{idx}].base");
    if let Some(s) = val.as_str() {
        return parse_stage_base_string(s, &field, prior_stages);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| format!("`{field}` must be a string or JSON object"))?;

    if let Some(kind_val) = get_non_null(obj, "kind").or_else(|| get_non_null(obj, "type")) {
        let kind = kind_val
            .as_str()
            .ok_or_else(|| format!("`{field}.kind` must be a string"))?;
        return match kind {
            "scratch" => {
                reject_unknown_keys(obj, &["kind", "type"], &field)?;
                Ok(ImageBase::Scratch)
            }
            "oci" => {
                reject_unknown_keys(obj, &["kind", "type", "ref", "oci", "value"], &field)?;
                let r = get_non_null(obj, "ref")
                    .or_else(|| get_non_null(obj, "oci"))
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.ref` must be a string"))?;
                Ok(ImageBase::Oci(r.to_owned()))
            }
            "blob" => {
                reject_unknown_keys(obj, &["kind", "type", "blob", "value"], &field)?;
                let raw = get_non_null(obj, "blob")
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.blob` must be a 66-hex blob ID string"))?;
                Ok(ImageBase::Blob(parse_recipe_blob_id(raw, &field)?))
            }
            "named_image" => {
                reject_unknown_keys(
                    obj,
                    &["kind", "type", "name", "named_image", "value"],
                    &field,
                )?;
                let name = get_non_null(obj, "name")
                    .or_else(|| get_non_null(obj, "named_image"))
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.name` must be a string"))?;
                Ok(ImageBase::NamedImage(name.to_owned()))
            }
            "snapshot_name" => {
                reject_unknown_keys(
                    obj,
                    &["kind", "type", "name", "snapshot_name", "value"],
                    &field,
                )?;
                let name = get_non_null(obj, "name")
                    .or_else(|| get_non_null(obj, "snapshot_name"))
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.name` must be a string"))?;
                Ok(ImageBase::SnapshotName(name.to_owned()))
            }
            "snapshot_id" => {
                reject_unknown_keys(obj, &["kind", "type", "id", "snapshot_id", "value"], &field)?;
                let id = get_non_null(obj, "id")
                    .or_else(|| get_non_null(obj, "snapshot_id"))
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.id` must be a string"))?;
                Ok(ImageBase::SnapshotId(id.to_owned()))
            }
            "stage" => {
                reject_unknown_keys(obj, &["kind", "type", "name", "stage", "value"], &field)?;
                let name = get_non_null(obj, "name")
                    .or_else(|| get_non_null(obj, "stage"))
                    .or_else(|| get_non_null(obj, "value"))
                    .and_then(JsonValue::as_str)
                    .ok_or_else(|| format!("`{field}.name` must be a string"))?;
                Ok(ImageBase::Stage(name.to_owned()))
            }
            other => Err(format!("unsupported `{field}.kind` `{other}`")),
        };
    }

    // Single-key shorthand object form: `{"named_image": "ubuntu-dev"}`, `{"scratch": true}`, etc.
    if obj.len() != 1 {
        return Err(format!(
            "`{field}` object must specify `kind` or a single base key (`scratch`, `oci`, `blob`, `named_image`, `snapshot_name`, `snapshot_id`, `stage`)"
        ));
    }
    let (key, value) = obj.iter().next().expect("len == 1");
    match key.as_str() {
        "scratch" => {
            if value.as_bool() == Some(true) || value.is_null() {
                Ok(ImageBase::Scratch)
            } else {
                Err(format!("`{field}.scratch` must be `true`"))
            }
        }
        "oci" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.oci` must be a string"))?;
            Ok(ImageBase::Oci(s.to_owned()))
        }
        "blob" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.blob` must be a 66-hex blob ID string"))?;
            Ok(ImageBase::Blob(parse_recipe_blob_id(s, &field)?))
        }
        "named_image" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.named_image` must be a string"))?;
            Ok(ImageBase::NamedImage(s.to_owned()))
        }
        "snapshot_name" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.snapshot_name` must be a string"))?;
            Ok(ImageBase::SnapshotName(s.to_owned()))
        }
        "snapshot_id" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.snapshot_id` must be a string"))?;
            Ok(ImageBase::SnapshotId(s.to_owned()))
        }
        "stage" => {
            let s = value
                .as_str()
                .ok_or_else(|| format!("`{field}.stage` must be a string"))?;
            Ok(ImageBase::Stage(s.to_owned()))
        }
        other => Err(format!("unsupported `{field}` key `{other}`")),
    }
}

fn parse_stage_base_string(
    raw: &str,
    field: &str,
    prior_stages: &HashSet<String>,
) -> Result<ImageBase, String> {
    if raw.eq_ignore_ascii_case("scratch") {
        return Ok(ImageBase::Scratch);
    }
    if let Some(hex) = raw.strip_prefix(RVISOR_BLOB_BASE_PREFIX) {
        return Ok(ImageBase::Blob(parse_recipe_blob_id(hex, field)?));
    }
    if let Some(name) = raw.strip_prefix(RVISOR_IMAGE_BASE_PREFIX) {
        return Ok(ImageBase::NamedImage(name.to_owned()));
    }
    if let Some(id) = raw.strip_prefix(RVISOR_SNAP_ID_BASE_PREFIX) {
        return Ok(ImageBase::SnapshotId(id.to_owned()));
    }
    if let Some(name) = raw.strip_prefix(RVISOR_SNAP_NAME_BASE_PREFIX) {
        return Ok(ImageBase::SnapshotName(name.to_owned()));
    }
    if prior_stages.contains(&raw.to_ascii_lowercase()) {
        return Ok(ImageBase::Stage(raw.to_owned()));
    }
    Ok(ImageBase::Oci(raw.to_owned()))
}

fn parse_recipe_blob_id(raw: &str, field: &str) -> Result<BlobId, String> {
    let blob = parse_blob_id_hex(raw)
        .ok_or_else(|| format!("`{field}` blob ID must be 66 hex digits (tag byte + digest)"))?;
    if blob.is_zero() || blob.tag.class() != BlobClass::Index {
        return Err(format!("`{field}` blob ID must be a non-zero index blob"));
    }
    Ok(blob)
}

fn parse_step(val: &JsonValue, stage_idx: usize, step_idx: usize) -> Result<RecipeStep, String> {
    let prefix = format!("recipe.stages[{stage_idx}].steps[{step_idx}]");
    let obj = val
        .as_object()
        .ok_or_else(|| format!("`{prefix}` must be a JSON object"))?;
    let kind = get_non_null(obj, "kind")
        .or_else(|| get_non_null(obj, "type"))
        .and_then(JsonValue::as_str)
        .ok_or_else(|| format!("`{prefix}.kind` must be a string"))?;

    match kind {
        "copy" => {
            reject_unknown_keys(
                obj,
                &[
                    "kind", "type", "sources", "source", "dest", "chown", "chmod",
                ],
                &prefix,
            )?;
            let sources = parse_string_or_array(obj, "sources", "source", &prefix)?;
            let dest = require_str(obj, "dest", &prefix)?;
            let chown = opt_str(obj, "chown", &prefix)?;
            let chmod = opt_str(obj, "chmod", &prefix)?;
            Ok(RecipeStep::Copy {
                sources,
                dest,
                chown,
                chmod,
            })
        }
        "copy_from" => {
            reject_unknown_keys(
                obj,
                &[
                    "kind", "type", "stage", "from", "sources", "source", "dest", "chown", "chmod",
                ],
                &prefix,
            )?;
            let stage = get_non_null(obj, "stage")
                .or_else(|| get_non_null(obj, "from"))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("`{prefix}.stage` must be a string"))?
                .to_owned();
            let sources = parse_string_or_array(obj, "sources", "source", &prefix)?;
            let dest = require_str(obj, "dest", &prefix)?;
            let chown = opt_str(obj, "chown", &prefix)?;
            let chmod = opt_str(obj, "chmod", &prefix)?;
            Ok(RecipeStep::CopyFrom {
                stage,
                sources,
                dest,
                chown,
                chmod,
            })
        }
        "run" => {
            reject_unknown_keys(
                obj,
                &[
                    "kind", "type", "command", "cmd", "caches", "binds", "tmpfs", "network",
                ],
                &prefix,
            )?;
            let cmd_val = get_non_null(obj, "command")
                .or_else(|| get_non_null(obj, "cmd"))
                .ok_or_else(|| format!("`{prefix}.command` is required"))?;
            let command = parse_command_form(cmd_val, &format!("{prefix}.command"))?;
            let caches = match get_non_null(obj, "caches") {
                Some(v) => parse_cache_mounts(v, &format!("{prefix}.caches"))?,
                None => Vec::new(),
            };
            let binds = match get_non_null(obj, "binds") {
                Some(v) => parse_bind_mounts(v, &format!("{prefix}.binds"))?,
                None => Vec::new(),
            };
            let tmpfs = match get_non_null(obj, "tmpfs") {
                Some(v) => parse_tmpfs_mounts(v, &format!("{prefix}.tmpfs"))?,
                None => Vec::new(),
            };
            let network = opt_str(obj, "network", &prefix)?;
            Ok(RecipeStep::Run {
                command,
                caches,
                binds,
                tmpfs,
                network,
            })
        }
        "env" => {
            reject_unknown_keys(
                obj,
                &["kind", "type", "vars", "values", "key", "value"],
                &prefix,
            )?;
            let pairs = parse_kv_step(obj, "vars", "values", &prefix)?;
            Ok(RecipeStep::Env(pairs))
        }
        "workdir" => {
            reject_unknown_keys(obj, &["kind", "type", "path"], &prefix)?;
            let path = require_str(obj, "path", &prefix)?;
            Ok(RecipeStep::Workdir(path))
        }
        "user" => {
            reject_unknown_keys(obj, &["kind", "type", "user", "spec"], &prefix)?;
            let user = get_non_null(obj, "user")
                .or_else(|| get_non_null(obj, "spec"))
                .and_then(JsonValue::as_str)
                .ok_or_else(|| format!("`{prefix}.user` must be a string"))?
                .to_owned();
            Ok(RecipeStep::User(user))
        }
        "entrypoint" => {
            reject_unknown_keys(obj, &["kind", "type", "argv", "command"], &prefix)?;
            let cmd_val = get_non_null(obj, "argv")
                .or_else(|| get_non_null(obj, "command"))
                .ok_or_else(|| format!("`{prefix}.argv` is required"))?;
            Ok(RecipeStep::Entrypoint(parse_command_form(
                cmd_val,
                &format!("{prefix}.argv"),
            )?))
        }
        "cmd" => {
            reject_unknown_keys(obj, &["kind", "type", "argv", "command"], &prefix)?;
            let cmd_val = get_non_null(obj, "argv")
                .or_else(|| get_non_null(obj, "command"))
                .ok_or_else(|| format!("`{prefix}.argv` is required"))?;
            Ok(RecipeStep::Cmd(parse_command_form(
                cmd_val,
                &format!("{prefix}.argv"),
            )?))
        }
        "label" => {
            reject_unknown_keys(
                obj,
                &["kind", "type", "labels", "values", "key", "value"],
                &prefix,
            )?;
            let pairs = parse_kv_step(obj, "labels", "values", &prefix)?;
            Ok(RecipeStep::Label(pairs))
        }
        "expose" => {
            reject_unknown_keys(obj, &["kind", "type", "ports", "port"], &prefix)?;
            let ports = parse_expose_ports(obj, &prefix)?;
            Ok(RecipeStep::Label(vec![(
                "rvisor.expose".to_owned(),
                ports.join(","),
            )]))
        }
        other => Err(format!("unsupported step kind `{other}` at `{prefix}`")),
    }
}

fn parse_command_form(val: &JsonValue, field: &str) -> Result<CommandForm, String> {
    if let Some(s) = val.as_str() {
        return Ok(CommandForm::Shell(s.to_owned()));
    }
    if let Some(arr) = val.as_array() {
        let mut args = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let s = item
                .as_str()
                .ok_or_else(|| format!("`{field}[{i}]` must be a string"))?;
            args.push(s.to_owned());
        }
        return Ok(CommandForm::Exec(args));
    }
    Err(format!(
        "`{field}` must be a shell string or an array of strings"
    ))
}

fn parse_cache_mounts(val: &JsonValue, field: &str) -> Result<Vec<CacheMountSpec>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let item_field = format!("{field}[{i}]");
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`{item_field}` must be a JSON object"))?;
        for key in obj.keys() {
            if !ALLOWED_CACHE_MOUNT_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown field `{item_field}.{key}`"));
            }
        }
        let target = require_str(obj, "target", &item_field)?;
        let id = opt_str(obj, "id", &item_field)?.unwrap_or_else(|| target.clone());
        let mut spec = CacheMountSpec::new(id, target);
        if let Some(sh) = opt_str(obj, "sharing", &item_field)? {
            let sharing = CacheSharing::parse(&sh).map_err(|e| format!("{item_field}: {e}"))?;
            spec = spec.with_sharing(sharing);
        }
        if let Some(ro_val) =
            get_non_null(obj, "readonly").or_else(|| get_non_null(obj, "read_only"))
        {
            let ro = ro_val
                .as_bool()
                .ok_or_else(|| format!("`{item_field}.readonly` must be a boolean"))?;
            spec = spec.with_read_only(ro);
        }
        if let Some(uid_val) = get_non_null(obj, "uid") {
            let uid = parse_u32_field(uid_val, &format!("{item_field}.uid"))?;
            spec = spec.with_uid(uid);
        }
        if let Some(gid_val) = get_non_null(obj, "gid") {
            let gid = parse_u32_field(gid_val, &format!("{item_field}.gid"))?;
            spec = spec.with_gid(gid);
        }
        if let Some(mode_val) = get_non_null(obj, "mode") {
            let mode = parse_octal_mode(mode_val, &format!("{item_field}.mode"))?;
            spec = spec.with_mode(mode);
        }
        let from = match opt_str(obj, "from", &item_field)? {
            Some(v) => Some(v),
            None => opt_str(obj, "from_stage", &item_field)?,
        };
        if let Some(from) = from {
            spec = spec.with_from(from);
        }
        if let Some(source) = opt_str(obj, "source", &item_field)? {
            spec = spec.with_source(source);
        }
        out.push(spec);
    }
    Ok(out)
}

fn parse_bind_mounts(val: &JsonValue, field: &str) -> Result<Vec<BindMountSpec>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let item_field = format!("{field}[{i}]");
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`{item_field}` must be a JSON object"))?;
        for key in obj.keys() {
            if !ALLOWED_BIND_MOUNT_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown field `{item_field}.{key}`"));
            }
        }
        let target = require_str(obj, "target", &item_field)?;
        let source = opt_str(obj, "source", &item_field)?.unwrap_or_else(|| "/".to_owned());
        let mut spec = BindMountSpec::new(source, target);
        let from = match opt_str(obj, "from", &item_field)? {
            Some(v) => Some(v),
            None => opt_str(obj, "from_stage", &item_field)?,
        };
        if let Some(from) = from {
            spec = spec.with_from(from);
        }
        if let Some(rw_val) = get_non_null(obj, "rw").or_else(|| get_non_null(obj, "read_write")) {
            let rw = rw_val
                .as_bool()
                .ok_or_else(|| format!("`{item_field}.rw` must be a boolean"))?;
            spec = spec.with_read_write(rw);
        }
        out.push(spec);
    }
    Ok(out)
}

fn parse_tmpfs_mounts(val: &JsonValue, field: &str) -> Result<Vec<TmpfsMountSpec>, String> {
    let arr = val
        .as_array()
        .ok_or_else(|| format!("`{field}` must be an array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let item_field = format!("{field}[{i}]");
        let obj = item
            .as_object()
            .ok_or_else(|| format!("`{item_field}` must be a JSON object"))?;
        for key in obj.keys() {
            if !ALLOWED_TMPFS_MOUNT_KEYS.contains(&key.as_str()) {
                return Err(format!("unknown field `{item_field}.{key}`"));
            }
        }
        let target = require_str(obj, "target", &item_field)?;
        let mut spec = TmpfsMountSpec::new(target);
        if let Some(size_val) = get_non_null(obj, "size") {
            let bytes = parse_byte_size(size_val, &format!("{item_field}.size"))?;
            spec = spec.with_size(bytes);
        }
        out.push(spec);
    }
    Ok(out)
}

fn parse_recipe_platform(val: &JsonValue, field: &str) -> Result<TargetPlatform, String> {
    if let Some(s) = val.as_str() {
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() != 2 && parts.len() != 3 {
            return Err(format!(
                "`{field}` `{s}` must be in `os/arch[/variant]` format"
            ));
        }
        let os = parts[0].trim().to_ascii_lowercase();
        let arch = canonicalize_arch(parts[1].trim(), field)?;
        let variant = parts.get(2).map(|v| (*v).to_owned());
        if os != "linux" {
            return Err(format!("unsupported `{field}` OS `{os}`: expected `linux`"));
        }
        return Ok(TargetPlatform::new(os, arch, variant));
    }
    let obj = val
        .as_object()
        .ok_or_else(|| format!("`{field}` must be a string or JSON object"))?;
    reject_unknown_keys(obj, &["os", "architecture", "arch", "variant"], field)?;
    let default = TargetPlatform::host_linux();
    let os = match get_non_null(obj, "os") {
        Some(v) => v
            .as_str()
            .ok_or_else(|| format!("`{field}.os` must be a string"))?
            .trim()
            .to_ascii_lowercase(),
        None => default.os,
    };
    if os != "linux" {
        return Err(format!("unsupported `{field}.os` `{os}`: expected `linux`"));
    }
    let arch_raw = match get_non_null(obj, "architecture").or_else(|| get_non_null(obj, "arch")) {
        Some(v) => v
            .as_str()
            .ok_or_else(|| format!("`{field}.architecture` must be a string"))?
            .trim()
            .to_owned(),
        None => default.arch,
    };
    let arch = canonicalize_arch(&arch_raw, field)?;
    let variant = match get_non_null(obj, "variant") {
        Some(v) => {
            let s = v
                .as_str()
                .ok_or_else(|| format!("`{field}.variant` must be a string"))?;
            if s.is_empty() {
                None
            } else {
                Some(s.to_owned())
            }
        }
        None => None,
    };
    Ok(TargetPlatform::new(os, arch, variant))
}

fn canonicalize_arch(raw: &str, field: &str) -> Result<&'static str, String> {
    match raw.to_ascii_lowercase().as_str() {
        "amd64" | "x86_64" => Ok("amd64"),
        "arm64" | "aarch64" => Ok("arm64"),
        other => Err(format!(
            "unsupported `{field}` architecture `{other}`: expected `amd64`, `x86_64`, `arm64`, or `aarch64`"
        )),
    }
}

fn parse_string_or_array(
    obj: &JsonObject,
    plural: &str,
    singular: &str,
    prefix: &str,
) -> Result<Vec<String>, String> {
    if let Some(arr_val) = get_non_null(obj, plural) {
        let arr = arr_val
            .as_array()
            .ok_or_else(|| format!("`{prefix}.{plural}` must be an array of strings"))?;
        let mut out = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            let s = item
                .as_str()
                .ok_or_else(|| format!("`{prefix}.{plural}[{i}]` must be a string"))?;
            out.push(s.to_owned());
        }
        return Ok(out);
    }
    if let Some(single) = get_non_null(obj, singular) {
        let s = single
            .as_str()
            .ok_or_else(|| format!("`{prefix}.{singular}` must be a string"))?;
        return Ok(vec![s.to_owned()]);
    }
    Err(format!("`{prefix}.{plural}` is required"))
}

fn parse_kv_step(
    obj: &JsonObject,
    map_key_a: &str,
    map_key_b: &str,
    prefix: &str,
) -> Result<Vec<(String, String)>, String> {
    if let Some(map_val) = get_non_null(obj, map_key_a).or_else(|| get_non_null(obj, map_key_b)) {
        let map = map_val
            .as_object()
            .ok_or_else(|| format!("`{prefix}.{map_key_a}` must be a JSON object of strings"))?;
        let mut out = Vec::with_capacity(map.len());
        for (k, v) in map {
            let s = v
                .as_str()
                .ok_or_else(|| format!("`{prefix}.{map_key_a}.{k}` must be a string"))?;
            out.push((k.clone(), s.to_owned()));
        }
        return Ok(out);
    }
    let key = require_str(obj, "key", prefix)?;
    let value = require_str(obj, "value", prefix)?;
    Ok(vec![(key, value)])
}

fn parse_expose_ports(obj: &JsonObject, prefix: &str) -> Result<Vec<String>, String> {
    if let Some(ports_val) = get_non_null(obj, "ports") {
        let arr = ports_val
            .as_array()
            .ok_or_else(|| format!("`{prefix}.ports` must be an array"))?;
        if arr.is_empty() {
            return Err(format!("`{prefix}.ports` must not be empty"));
        }
        let mut out = Vec::with_capacity(arr.len());
        for (i, item) in arr.iter().enumerate() {
            out.push(parse_one_port(item, &format!("{prefix}.ports[{i}]"))?);
        }
        return Ok(out);
    }
    let port_val =
        get_non_null(obj, "port").ok_or_else(|| format!("`{prefix}.port` is required"))?;
    Ok(vec![parse_one_port(port_val, &format!("{prefix}.port"))?])
}

fn parse_one_port(val: &JsonValue, field: &str) -> Result<String, String> {
    if let Some(p) = val.as_u64() {
        if !(1..=65535).contains(&p) {
            return Err(format!("`{field}` must be in 1..=65535"));
        }
        return Ok(p.to_string());
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.contains('\0') || trimmed.contains('\n') {
            return Err(format!("`{field}` must be a non-empty port specification"));
        }
        return Ok(trimmed.to_owned());
    }
    Err(format!("`{field}` must be a port number or string"))
}

fn parse_u32_field(val: &JsonValue, field: &str) -> Result<u32, String> {
    let raw = val
        .as_u64()
        .ok_or_else(|| format!("`{field}` must be an unsigned 32-bit integer"))?;
    u32::try_from(raw).map_err(|_| format!("`{field}` exceeds u32::MAX"))
}

fn parse_octal_mode(val: &JsonValue, field: &str) -> Result<u32, String> {
    let mode = if let Some(n) = val.as_u64() {
        u32::try_from(n).map_err(|_| format!("`{field}` out of range"))?
    } else if let Some(s) = val.as_str() {
        if s.is_empty() || !s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Err(format!("`{field}` must be an octal mode string"));
        }
        u32::from_str_radix(s, 8).map_err(|_| format!("`{field}` out of range"))?
    } else {
        return Err(format!("`{field}` must be an integer or octal mode string"));
    };
    if mode > 0o7777 {
        return Err(format!("`{field}` exceeds maximum 0o7777"));
    }
    Ok(mode)
}

fn parse_byte_size(val: &JsonValue, field: &str) -> Result<u64, String> {
    if let Some(n) = val.as_u64() {
        return Ok(n);
    }
    let Some(s) = val.as_str() else {
        return Err(format!(
            "`{field}` must be an unsigned integer or byte size string"
        ));
    };
    let trimmed = s.trim();
    let digit_end = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_end == 0 {
        return Err(format!("invalid byte size `{s}` for `{field}`"));
    }
    let num: u64 = trimmed[..digit_end]
        .parse()
        .map_err(|_| format!("invalid byte size `{s}` for `{field}`"))?;
    let mult: u64 = match trimmed[digit_end..].to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        other => {
            return Err(format!(
                "unsupported byte size suffix `{other}` for `{field}`"
            ));
        }
    };
    num.checked_mul(mult)
        .ok_or_else(|| format!("byte size `{s}` overflows u64 for `{field}`"))
}

fn require_str(obj: &JsonObject, key: &str, prefix: &str) -> Result<String, String> {
    get_non_null(obj, key)
        .and_then(JsonValue::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("`{prefix}.{key}` must be a string"))
}

fn opt_str(obj: &JsonObject, key: &str, prefix: &str) -> Result<Option<String>, String> {
    match get_non_null(obj, key) {
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| format!("`{prefix}.{key}` must be a string")),
        None => Ok(None),
    }
}
