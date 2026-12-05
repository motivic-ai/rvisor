use std::collections::BTreeMap;
use std::sync::Arc;

use rvisor_blob::{hash_data, hash_index};
use rvisor_common::id::{ID_PREFIX_IMAGE, ID_PREFIX_SNAP, validate_opaque_id};
use rvisor_image::{CacheSharing, ImageBase, RecipeStep};
use rvisor_infra_registry::{ManifestRegistry, ManualClock, NamedImageEntry, NamedSnapshotEntry};

use crate::json::parse_json;
use crate::spec::format_blob_id_hex;

use super::NamedRegistryHandle;
use super::json_codec::{
    ImageRefInput, META_LABEL_DESCRIPTION, META_LABEL_SOURCE_JOB_ID, SnapshotExpiryInput,
    SnapshotRefInput, parse_put_named_image, parse_put_named_snapshot, render_named_image,
    render_named_snapshot, validate_named_object_name,
};
use super::recipe_codec::parse_recipe_json;

#[test]
fn validates_named_object_names() {
    assert!(validate_named_object_name("ubuntu-dev", "image").is_ok());
    assert!(validate_named_object_name("v1.2_rc-0", "snapshot").is_ok());

    assert!(validate_named_object_name("", "image").is_err());
    assert!(validate_named_object_name("-leading-dash", "image").is_err());
    assert!(validate_named_object_name(".hidden", "image").is_err());
    assert!(validate_named_object_name("bad..name", "image").is_err());
    assert!(validate_named_object_name("bad/slash", "image").is_err());
    assert!(validate_named_object_name("bad space", "image").is_err());
    assert!(validate_named_object_name(&"a".repeat(129), "image").is_err());
}

#[test]
fn parses_and_validates_put_named_image() {
    let idx = hash_index(b"image-index-a");
    let hex = format_blob_id_hex(&idx);
    let body = parse_json(&format!(
        r#"{{"image_blob":"{hex}","description":"Ubuntu 24.04 dev","labels":{{"env":"dev","team":"ml"}}}}"#
    ))
    .unwrap();
    let parsed = parse_put_named_image(body.as_object().unwrap()).unwrap();
    assert_eq!(parsed.image_ref, ImageRefInput::Blob(idx));
    assert_eq!(parsed.description.as_deref(), Some("Ubuntu 24.04 dev"));
    assert_eq!(parsed.labels.get("env").map(String::as_str), Some("dev"));
    assert_eq!(parsed.labels.get("team").map(String::as_str), Some("ml"));

    // Data blobs are rejected (must be index blobs).
    let data = hash_data(b"not-an-index");
    let data_hex = format_blob_id_hex(&data);
    let bad = parse_json(&format!(r#"{{"image_blob":"{data_hex}"}}"#)).unwrap();
    assert!(parse_put_named_image(bad.as_object().unwrap()).is_err());

    // Specifying both image_id and image_blob is rejected.
    let both = parse_json(&format!(r#"{{"image_id":"{hex}","image_blob":"{hex}"}}"#)).unwrap();
    assert!(parse_put_named_image(both.as_object().unwrap()).is_err());

    // Missing both is rejected.
    let empty = parse_json(r#"{}"#).unwrap();
    assert!(parse_put_named_image(empty.as_object().unwrap()).is_err());

    // Unknown field is rejected.
    let unknown = parse_json(&format!(r#"{{"image_blob":"{hex}","bogus":1}}"#)).unwrap();
    assert!(parse_put_named_image(unknown.as_object().unwrap()).is_err());

    // Reserved metadata label key is rejected.
    let reserved = parse_json(&format!(
        r#"{{"image_blob":"{hex}","labels":{{"{META_LABEL_DESCRIPTION}":"nope"}}}}"#
    ))
    .unwrap();
    assert!(parse_put_named_image(reserved.as_object().unwrap()).is_err());
}

#[test]
fn parses_and_validates_put_named_snapshot() {
    let manifest = hash_index(b"snap-manifest-a");
    let hex = format_blob_id_hex(&manifest);
    let body = parse_json(&format!(
        r#"{{"manifest_blob":"{hex}","ttl_ms":60000,"description":"Warm vLLM","labels":{{"model":"llama3"}}}}"#
    ))
    .unwrap();
    let parsed = parse_put_named_snapshot(body.as_object().unwrap()).unwrap();
    assert_eq!(parsed.snapshot_ref, SnapshotRefInput::Blob(manifest));
    assert_eq!(parsed.expiry, Some(SnapshotExpiryInput::TtlMs(60_000)));
    assert_eq!(parsed.description.as_deref(), Some("Warm vLLM"));
    assert_eq!(
        parsed.labels.get("model").map(String::as_str),
        Some("llama3")
    );

    // Reject both ttl_ms and expires_unix_ms.
    let conflict = parse_json(&format!(
        r#"{{"manifest_blob":"{hex}","ttl_ms":1000,"expires_unix_ms":99999}}"#
    ))
    .unwrap();
    assert!(parse_put_named_snapshot(conflict.as_object().unwrap()).is_err());

    // Reject zero ttl_ms.
    let zero_ttl = parse_json(&format!(r#"{{"manifest_blob":"{hex}","ttl_ms":0}}"#)).unwrap();
    assert!(parse_put_named_snapshot(zero_ttl.as_object().unwrap()).is_err());
}

#[test]
fn renders_named_image_and_snapshot_with_opaque_ids_and_clean_labels() {
    let img_blob = hash_index(b"render-image");
    let mut labels = BTreeMap::new();
    labels.insert("tier".to_owned(), "gpu".to_owned());
    let img_entry = NamedImageEntry {
        tenant_id: 7,
        name: "ubuntu-dev".to_owned(),
        image_blob: img_blob,
        created_unix_ms: 1000,
        updated_unix_ms: 2000,
        description: Some("Dev base".to_owned()),
        labels: labels.clone(),
    };
    let rendered = render_named_image(&img_entry);
    let obj = rendered.as_object().unwrap();
    assert_eq!(obj.get("name").and_then(|v| v.as_str()), Some("ubuntu-dev"));
    let img_id = obj.get("image_id").and_then(|v| v.as_str()).unwrap();
    assert!(validate_opaque_id(ID_PREFIX_IMAGE, img_id).is_ok());
    assert_eq!(
        obj.get("description").and_then(|v| v.as_str()),
        Some("Dev base")
    );
    assert_eq!(
        obj.get("created_at_unix_ms").and_then(|v| v.as_u64()),
        Some(1000)
    );
    assert_eq!(
        obj.get("updated_at_unix_ms").and_then(|v| v.as_u64()),
        Some(2000)
    );

    let snap_blob = hash_index(b"render-snap");
    let mut snap_labels = labels;
    snap_labels.insert(
        META_LABEL_DESCRIPTION.to_owned(),
        "Warm checkpoint".to_owned(),
    );
    snap_labels.insert(META_LABEL_SOURCE_JOB_ID.to_owned(), "job-abc".to_owned());
    let snap_entry = NamedSnapshotEntry {
        tenant_id: 7,
        name: "warm-vllm".to_owned(),
        manifest: snap_blob,
        snapshot_id: None,
        created_unix_ms: 3000,
        updated_unix_ms: 4000,
        expires_unix_ms: Some(9000),
        labels: snap_labels,
    };
    let rendered_snap = render_named_snapshot(&snap_entry);
    let sobj = rendered_snap.as_object().unwrap();
    let sid = sobj.get("snapshot_id").and_then(|v| v.as_str()).unwrap();
    assert!(validate_opaque_id(ID_PREFIX_SNAP, sid).is_ok());
    assert_eq!(
        sobj.get("description").and_then(|v| v.as_str()),
        Some("Warm checkpoint")
    );
    assert_eq!(
        sobj.get("source_job_id").and_then(|v| v.as_str()),
        Some("job-abc")
    );
    assert_eq!(
        sobj.get("expires_at_unix_ms").and_then(|v| v.as_u64()),
        Some(9000)
    );
    let rendered_labels = sobj.get("labels").and_then(|v| v.as_object()).unwrap();
    assert_eq!(rendered_labels.len(), 1);
    assert_eq!(
        rendered_labels.get("tier").and_then(|v| v.as_str()),
        Some("gpu")
    );
}

#[test]
fn registry_handle_isolates_tenants_and_tracks_expiry() {
    let clock = Arc::new(ManualClock::new(10_000));
    let reg = Arc::new(ManifestRegistry::in_memory(clock.clone()));
    let handle = NamedRegistryHandle::new(reg);

    let blob_a = hash_index(b"tenant-a-snap");
    handle
        .registry()
        .put_named_snapshot(NamedSnapshotEntry {
            tenant_id: 1,
            name: "warm".to_owned(),
            manifest: blob_a,
            snapshot_id: None,
            created_unix_ms: 0,
            updated_unix_ms: 0,
            expires_unix_ms: Some(15_000),
            labels: BTreeMap::new(),
        })
        .unwrap();

    // Tenant 2 cannot see Tenant 1's snapshot.
    assert!(handle.registry().get_named_snapshot(2, "warm").is_none());

    let entry = handle.registry().get_named_snapshot(1, "warm").unwrap();
    assert!(!entry.is_expired(14_999));
    assert!(entry.is_expired(15_000));
}

#[test]
fn parses_multistage_recipe_with_mounts_and_resolves_to_build_spec() {
    let raw = parse_json(
        r#"{
            "platform": "linux/amd64",
            "target_stage": "runtime",
            "build_args": {"PY_VER": "3.12"},
            "stages": [
                {
                    "name": "builder",
                    "base": {"named_image": "ubuntu-dev"},
                    "steps": [
                        {"kind": "workdir", "path": "/app"},
                        {"kind": "env", "vars": {"PIP_DISABLE_PIP_VERSION_CHECK": "1"}},
                        {"kind": "copy", "sources": ["requirements.txt"], "dest": "/app/"},
                        {
                            "kind": "run",
                            "command": "pip install -r requirements.txt",
                            "caches": [{"id": "pip-cache", "target": "/root/.cache/pip", "sharing": "locked"}],
                            "binds": [{"source": "wheels", "target": "/mnt/wheels"}],
                            "tmpfs": [{"target": "/tmp/build", "size": "64m"}]
                        }
                    ]
                },
                {
                    "name": "runtime",
                    "base": "scratch",
                    "steps": [
                        {"kind": "copy_from", "stage": "builder", "sources": ["/app"], "dest": "/app"},
                        {"kind": "user", "user": "1000:1000"},
                        {"kind": "expose", "port": 8080},
                        {"kind": "entrypoint", "argv": ["/app/server"]},
                        {"kind": "cmd", "argv": ["--port", "8080"]},
                        {"kind": "label", "key": "org.opencontainers.image.title", "value": "demo"}
                    ]
                }
            ]
        }"#,
    )
    .unwrap();

    let parsed = parse_recipe_json(&raw).unwrap();
    assert!(parsed.has_explicit_platform);
    assert_eq!(parsed.recipe.stages.len(), 2);
    assert_eq!(
        parsed.recipe.stages[0].base,
        ImageBase::NamedImage("ubuntu-dev".to_owned())
    );
    assert_eq!(parsed.recipe.stages[1].base, ImageBase::Scratch);
    match &parsed.recipe.stages[0].steps[3] {
        RecipeStep::Run {
            caches,
            binds,
            tmpfs,
            ..
        } => {
            assert_eq!(caches.len(), 1);
            assert_eq!(caches[0].id, "pip-cache");
            assert_eq!(caches[0].sharing, CacheSharing::Locked);
            assert_eq!(binds.len(), 1);
            assert_eq!(tmpfs.len(), 1);
            assert_eq!(tmpfs[0].size, Some(64 * 1024 * 1024));
        }
        other => panic!("expected Run step, got {other:?}"),
    }

    let img_blob = hash_index(b"ubuntu-dev-blob");
    let ctx_blob = hash_index(b"ctx-blob");
    let mut resolved = BTreeMap::new();
    resolved.insert("rvisor-image://ubuntu-dev".to_owned(), img_blob);
    let (df, spec) = parsed.recipe.to_build_spec(ctx_blob, &resolved).unwrap();
    assert!(df.contains("FROM rvisor-image://ubuntu-dev AS builder"));
    assert!(df.contains("--mount=type=cache,id=pip-cache,target=/root/.cache/pip,sharing=locked"));
    assert!(df.contains("FROM scratch AS runtime"));
    assert_eq!(
        spec.stage_base_blobs.get("rvisor-image://ubuntu-dev"),
        Some(&img_blob)
    );
}

#[test]
fn rejects_invalid_recipe_payloads() {
    // Empty stages.
    let empty = parse_json(r#"{"stages":[]}"#).unwrap();
    assert!(parse_recipe_json(&empty).is_err());

    // Forward stage reference.
    let fwd = parse_json(
        r#"{
            "stages": [
                {"name": "a", "base": {"stage": "b"}},
                {"name": "b", "base": "scratch"}
            ]
        }"#,
    )
    .unwrap();
    assert!(parse_recipe_json(&fwd).is_err());

    // Unknown top-level field.
    let unknown = parse_json(r#"{"stages":[{"name":"a","base":"scratch"}],"extra":true}"#).unwrap();
    assert!(parse_recipe_json(&unknown).is_err());

    // Unknown field in stage base, step, and platform objects.
    let unknown_base =
        parse_json(r#"{"stages":[{"name":"a","base":{"kind":"scratch","extra":1}}]}"#).unwrap();
    assert!(parse_recipe_json(&unknown_base).is_err());

    let unknown_step = parse_json(
        r#"{"stages":[{"name":"a","base":"scratch","steps":[{"kind":"workdir","path":"/app","bogus":1}]}]}"#,
    )
    .unwrap();
    assert!(parse_recipe_json(&unknown_step).is_err());

    let unknown_plat = parse_json(
        r#"{"platform":{"os":"linux","arch":"amd64","extra":"x"},"stages":[{"name":"a","base":"scratch"}]}"#,
    )
    .unwrap();
    assert!(parse_recipe_json(&unknown_plat).is_err());

    // Invalid recipe.build_args key (`=` or empty).
    let bad_arg =
        parse_json(r#"{"build_args":{"BAD=KEY":"1"},"stages":[{"name":"a","base":"scratch"}]}"#)
            .unwrap();
    assert!(parse_recipe_json(&bad_arg).is_err());

    // Excessive stage count rejected.
    let many_stages: String = (0..65)
        .map(|i| format!(r#"{{"name":"s{i}","base":"scratch"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let too_many = parse_json(&format!(r#"{{"stages":[{many_stages}]}}"#)).unwrap();
    assert!(parse_recipe_json(&too_many).is_err());
}
