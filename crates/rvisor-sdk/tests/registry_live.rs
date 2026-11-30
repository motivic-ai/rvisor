#![forbid(unsafe_code)]

//! Unit and live integration tests for `rvisor_sdk::registry::RegistryClient`.
//!
//! Live tests spawn a real `rvisor-infra-registry` subprocess on `127.0.0.1:0`
//! and skip cleanly when `rvisor-infra-registry` has not been built in this target profile.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_sdk::json::parse_json;
use rvisor_sdk::registry::{
    BuildEntry, BuildListResponse, ClearBaseImageResponse, CreateFamilyResponse,
    DeleteBuildResponse, DeleteProfileResponse, DeleteSnapshotResponse, DeleteTemplateResponse,
    DropFamilySnapshotResponse, FamilyGcReport, FamilyListResponse, FamilySnapshotLease, GcReport,
    ProfileHint, PublishTemplateRequest, RegisterBuildRequest, RegisterFamilySnapshotRequest,
    RegisterSnapshotRequest, RegistrySnapshot, RetireTemplateEpochResponse, TemplateEntry,
    TemplateResolution, validate_segment,
};
use rvisor_sdk::{ClientConfig, Error, RegistryClient};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-sdk-registry-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct LiveRegistry {
    child: Child,
    url: String,
    blob_dir: PathBuf,
    _dir: TempDir,
}

impl Drop for LiveRegistry {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn registry_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-registry");
    bin.is_file().then_some(bin)
}

fn start_registry(label: &str) -> Option<LiveRegistry> {
    let Some(bin) = registry_bin() else {
        eprintln!(
            "skipping live registry test: build `rvisor-infra-registry` first \
             (cargo build --bin rvisor-infra-registry)"
        );
        return None;
    };
    let dir = TempDir::new(label);
    let blob_dir = dir.0.join("blobs");
    let state_dir = dir.0.join("state");
    let addr_file = dir.0.join("registry.addr");
    fs::create_dir_all(&blob_dir).unwrap();
    fs::create_dir_all(&state_dir).unwrap();

    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--blob-dir")
        .arg(&blob_dir)
        .arg("--state-dir")
        .arg(&state_dir)
        .arg("--addr-file")
        .arg(&addr_file)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut reg = LiveRegistry {
        child: cmd.spawn().expect("spawn rvisor-infra-registry"),
        url: String::new(),
        blob_dir,
        _dir: dir,
    };

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(contents) = fs::read_to_string(&addr_file) {
            let trimmed = contents.trim();
            if !trimmed.is_empty() {
                reg.url = format!("http://{trimmed}");
                return Some(reg);
            }
        }
        if let Ok(Some(status)) = reg.child.try_wait() {
            panic!("rvisor-infra-registry exited early with status {status}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for rvisor-infra-registry addr file"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn seed_data_blob(blob_dir: &Path, byte_fill: u8) -> String {
    let hex = format!("{byte_fill:02x}").repeat(32);
    let rel = format!("d/{hex}");
    let full = blob_dir.join(&rel);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    fs::write(&full, format!("blob-payload-{byte_fill}")).unwrap();
    rel
}

fn seed_index_blob(blob_dir: &Path, byte_fill: u8) -> String {
    let hex = format!("{byte_fill:02x}").repeat(32);
    let rel = format!("i/{hex}");
    let full = blob_dir.join(&rel);
    fs::create_dir_all(full.parent().unwrap()).unwrap();
    // Minimal RVIX v1 WorkingSetList (kind=7) envelope with 0 refs and 0 flags.
    let mut bytes = Vec::with_capacity(16);
    bytes.extend_from_slice(b"RVIX");
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&7u16.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes());
    fs::write(&full, &bytes).unwrap();
    rel
}

// ---------------------------------------------------------------------------
// Unit tests: validation, JSON parsing, error mapping
// ---------------------------------------------------------------------------

#[test]
fn segment_validation_rejects_invalid_and_accepts_valid() {
    for good in ["ubuntu-24.04", "snap_01", "v1.2.3", "a~b"] {
        assert_eq!(validate_segment(good, "name").unwrap(), good);
    }
    for bad in [
        "", ".", "..", "a/b", "a\\b", "a?b=1", "a#frag", "a b", " lead", "trail ", "a\nb", "a\0b",
        "a%2fb", "a&b",
    ] {
        let err = validate_segment(bad, "name").unwrap_err();
        assert!(
            matches!(err, Error::InvalidInput(_)),
            "expected InvalidInput for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn client_side_validation_before_network() {
    let client = RegistryClient::new("http://127.0.0.1:1").unwrap();

    assert!(matches!(
        client.get_template("../etc"),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.get_snapshot("bad/id"),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.clear_family_base_image(0),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.drop_family_snapshot(
            0,
            "d/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.drop_family_snapshot(1, "../escape"),
        Err(Error::InvalidInput(_))
    ));
    let invalid_unpinned = RegisterFamilySnapshotRequest {
        snapshot_id: "d/".to_owned() + &"11".repeat(32),
        pinned: false,
        ttl_ms: None,
        added_delta_bytes: 0,
    };
    assert!(matches!(
        client.register_family_snapshot(1, &invalid_unpinned),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.resolve_template_epoch_range("py3", 5, 2),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.publish_template(
            "py3",
            &PublishTemplateRequest::new("i/".to_owned() + &"11".repeat(32)).with_min_build(""),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.register_build(
            "v1",
            &RegisterBuildRequest::new("i/".to_owned() + &"11".repeat(32), 4, 2),
        ),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.get_build("../v1"),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.set_build_active("bad/ver", false),
        Err(Error::InvalidInput(_))
    ));
    assert!(matches!(
        client.delete_build(""),
        Err(Error::InvalidInput(_))
    ));
}

#[test]
fn json_parsing_roundtrips_all_registry_schemas() {
    let tmpl = TemplateEntry::from_json_value(
        &parse_json(
            r#"{"name":"py3","current_manifest":"d/11","schema_epoch":2,"pinned_manifests":[{"schema_epoch":1,"manifest":"d/00"}],"shape_class":4,"min_build":"0.2.0"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(tmpl.name, "py3");
    assert_eq!(tmpl.schema_epoch, 2);
    assert_eq!(tmpl.pinned_manifests.len(), 1);
    assert_eq!(tmpl.shape_class, Some(4));
    assert_eq!(tmpl.min_build.as_deref(), Some("0.2.0"));

    let res = TemplateResolution::from_json_value(
        &parse_json(r#"{"name":"py3","schema_epoch":1,"manifest":"d/00"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(res.manifest, "d/00");
    assert_eq!(res.shape_class, None);

    let del_t = DeleteTemplateResponse::from_json_value(
        &parse_json(r#"{"deleted":true,"name":"py3"}"#).unwrap(),
    )
    .unwrap();
    assert!(del_t.deleted);

    let ret_t = RetireTemplateEpochResponse::from_json_value(
        &parse_json(r#"{"retired":true,"name":"py3","schema_epoch":1}"#).unwrap(),
    )
    .unwrap();
    assert!(ret_t.retired);

    let bld = BuildEntry::from_json_value(
        &parse_json(
            r#"{"build_version":"0.2.0","build_index":"i/aa","min_schema_epoch":1,"max_schema_epoch":3,"active":true}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(bld.build_version, "0.2.0");
    assert_eq!(bld.min_schema_epoch, 1);
    assert_eq!(bld.max_schema_epoch, 3);
    assert!(bld.active);

    let blist = BuildListResponse::from_json_value(
        &parse_json(
            r#"{"builds":[{"build_version":"0.2.0","build_index":"i/aa","min_schema_epoch":1,"max_schema_epoch":3,"active":false}]}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(blist.builds.len(), 1);
    assert!(!blist.builds[0].active);

    let del_b = DeleteBuildResponse::from_json_value(
        &parse_json(r#"{"deleted":true,"build_version":"0.2.0"}"#).unwrap(),
    )
    .unwrap();
    assert!(del_b.deleted);
    assert_eq!(del_b.build_version, "0.2.0");
    assert_eq!(ret_t.schema_epoch, 1);

    let snap = RegistrySnapshot::from_json_value(
        &parse_json(
            r#"{"snapshot_id":"s1","tenant_id":7,"manifest":"d/22","created_unix_ms":1000,"expires_unix_ms":null}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(snap.tenant_id, 7);
    assert_eq!(snap.expires_unix_ms, None);

    let del_s = DeleteSnapshotResponse::from_json_value(
        &parse_json(r#"{"deleted":true,"snapshot_id":"s1"}"#).unwrap(),
    )
    .unwrap();
    assert!(del_s.deleted);

    let cf = CreateFamilyResponse::from_json_value(
        &parse_json(r#"{"family_id":3,"base_image":"d/33"}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(cf.family_id, 3);
    assert_eq!(cf.base_image.as_deref(), Some("d/33"));

    let fl = FamilyListResponse::from_json_value(
        &parse_json(
            r#"{"count":1,"families":[{"family_id":3,"base_image":null,"live_snapshot_count":2,"total_written_bytes":100,"dead_snapshot_bytes":20,"created_unix_ms":500,"earliest_death_ms":600,"last_death_ms":700}]}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fl.count, 1);
    assert_eq!(fl.families[0].earliest_death_ms, Some(600));

    let lease = FamilySnapshotLease::from_json_value(
        &parse_json(
            r#"{"family_id":3,"snapshot_id":"d/44","pinned":true,"pin_count":1,"lease_expires_ms":0,"added_delta_bytes":4096}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert!(lease.pinned);
    assert_eq!(lease.added_delta_bytes, 4096);

    let drop_s = DropFamilySnapshotResponse::from_json_value(
        &parse_json(r#"{"dropped":true,"family_id":3,"snapshot_id":"d/44"}"#).unwrap(),
    )
    .unwrap();
    assert!(drop_s.dropped);

    let clear_b = ClearBaseImageResponse::from_json_value(
        &parse_json(r#"{"family_id":3,"base_image":null}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(clear_b.base_image, None);

    let prof = ProfileHint::from_json_value(
        &parse_json(
            r#"{"target_blob":"d/55","workload_key":"api","tenant_id":9,"profile_blob_id":"d/66","hot_set_hint_blob_id":"d/77","generation":2,"lease_expires_ms":9999}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(prof.hot_set_hint_blob_id.as_deref(), Some("d/77"));
    assert_eq!(prof.generation, 2);

    let del_p = DeleteProfileResponse::from_json_value(&parse_json(r#"{"removed":true}"#).unwrap())
        .unwrap();
    assert!(del_p.removed);

    let gc = GcReport::from_json_value(
        &parse_json(
            r#"{"mark_start_ms":1,"root_count":2,"marked_count":3,"scanned_count":4,"deleted_count":5,"deleted_bytes":6,"skipped_fresh_count":7,"skipped_reserved_count":8,"skipped_version_race_count":9,"dangling_ref_count":0}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(gc.deleted_bytes, 6);

    let fgc = FamilyGcReport::from_json_value(
        &parse_json(
            r#"{"dead_families_purged":1,"live_families_swept":2,"blobs_deleted":3,"bytes_deleted":4,"blobs_condemned_to_staging":5,"bytes_condemned_to_staging":6,"metadata_bytes_read":7,"index_blobs_read":8,"max_reclaim_lag_ms":9,"failed_families":[{"family_id":10,"error":"boom"}]}"#,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fgc.failed_families.len(), 1);
    assert_eq!(fgc.failed_families[0].family_id, 10);
    assert_eq!(fgc.failed_families[0].error, "boom");
}

#[test]
fn error_mapping_handles_404_409_501() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        for (status, reason, body) in [
            (404, "Not Found", r#"{"error":"template not found"}"#),
            (409, "Conflict", r#"{"error":"blob not uploaded"}"#),
            (501, "Not Implemented", r#"{"error":"not implemented"}"#),
        ] {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });

    let client = RegistryClient::from_config(
        ClientConfig::new(format!("http://{addr}")).with_keep_alive(false),
    )
    .unwrap();

    let err404 = client.get_template("missing").unwrap_err();
    assert!(err404.is_not_found(), "got {err404:?}");

    let err409 = client.create_family(None).unwrap_err();
    assert_eq!(err409.status_code(), Some(409));

    let err501 = client.run_gc().unwrap_err();
    assert!(err501.is_not_implemented(), "got {err501:?}");

    server.join().unwrap();
}

// ---------------------------------------------------------------------------
// Live integration test against real `rvisor-infra-registry`
// ---------------------------------------------------------------------------

#[test]
fn live_registry_end_to_end_lifecycle() {
    let Some(reg) = start_registry("e2e") else {
        return;
    };
    let client = RegistryClient::new(&reg.url).unwrap();
    assert_eq!(client.base_url(), reg.url);

    // 1. Health check
    assert_eq!(client.healthz().unwrap(), "ok");

    // Seed real index & data blobs in the registry's local blob store.
    let blob_t0 = seed_index_blob(&reg.blob_dir, 0x11);
    let blob_t1 = seed_index_blob(&reg.blob_dir, 0x22);
    let blob_t2 = seed_index_blob(&reg.blob_dir, 0x2a);
    let blob_t_pin = seed_index_blob(&reg.blob_dir, 0x2b);
    let blob_b1 = seed_index_blob(&reg.blob_dir, 0x2c);
    let blob_b2 = seed_index_blob(&reg.blob_dir, 0x2d);
    let blob_snap = seed_data_blob(&reg.blob_dir, 0x33);
    let blob_base = seed_data_blob(&reg.blob_dir, 0x44);
    let blob_fam_pinned = seed_data_blob(&reg.blob_dir, 0x55);
    let blob_fam_leased = seed_data_blob(&reg.blob_dir, 0x66);
    let blob_prof = seed_index_blob(&reg.blob_dir, 0x77);
    let blob_hot = seed_index_blob(&reg.blob_dir, 0x88);

    // 2. Templates: publish -> upgrade -> pin -> get -> resolve exact & range -> retire -> delete
    let pub0 = client
        .publish_template(
            "python-base",
            &PublishTemplateRequest::new(&blob_t0)
                .with_schema_epoch(1)
                .with_shape_class(2)
                .with_min_build("0.1.0"),
        )
        .unwrap();
    assert_eq!(pub0.name, "python-base");
    assert_eq!(pub0.current_manifest, blob_t0);
    assert_eq!(pub0.schema_epoch, 1);
    assert_eq!(pub0.shape_class, Some(2));
    assert_eq!(pub0.min_build.as_deref(), Some("0.1.0"));

    let pub1 = client
        .upgrade_template(
            "python-base",
            &PublishTemplateRequest::new(&blob_t1)
                .with_schema_epoch(2)
                .with_shape_class(2)
                .with_min_build("0.2.0"),
        )
        .unwrap();
    assert_eq!(pub1.current_manifest, blob_t1);
    assert_eq!(pub1.schema_epoch, 2);
    assert_eq!(pub1.pinned_manifests.len(), 1);
    assert_eq!(pub1.pinned_manifests[0].schema_epoch, 1);
    assert_eq!(pub1.pinned_manifests[0].manifest, blob_t0);

    let pub2 = client
        .upgrade_template(
            "python-base",
            &PublishTemplateRequest::new(&blob_t2)
                .with_schema_epoch(4)
                .with_shape_class(2)
                .with_min_build("0.4.0"),
        )
        .unwrap();
    assert_eq!(pub2.current_manifest, blob_t2);
    assert_eq!(pub2.schema_epoch, 4);

    let pinned = client
        .pin_template_manifest(
            "python-base",
            &PublishTemplateRequest::new(&blob_t_pin)
                .with_schema_epoch(3)
                .with_shape_class(2)
                .with_min_build("0.3.0"),
        )
        .unwrap();
    assert_eq!(pinned.current_manifest, blob_t2);
    assert_eq!(pinned.schema_epoch, 4);
    assert_eq!(pinned.pinned_manifests.len(), 3);

    let fetched_tmpl = client.get_template("python-base").unwrap();
    assert_eq!(fetched_tmpl, pinned);

    let resolved_old = client.resolve_template("python-base", 1).unwrap();
    assert_eq!(resolved_old.manifest, blob_t0);
    assert_eq!(resolved_old.schema_epoch, 1);
    assert_eq!(resolved_old.min_build.as_deref(), Some("0.1.0"));

    let resolved_range = client
        .resolve_template_epoch_range("python-base", 1, 3)
        .unwrap();
    assert_eq!(resolved_range.schema_epoch, 3);
    assert_eq!(resolved_range.manifest, blob_t_pin);
    assert_eq!(resolved_range.min_build.as_deref(), Some("0.3.0"));

    let retired = client.retire_template_epoch("python-base", 1).unwrap();
    assert!(retired.retired);
    assert_eq!(retired.schema_epoch, 1);
    assert!(
        client
            .resolve_template("python-base", 1)
            .unwrap_err()
            .is_not_found()
    );

    let deleted_tmpl = client.delete_template("python-base").unwrap();
    assert!(deleted_tmpl.deleted);
    assert_eq!(deleted_tmpl.name, "python-base");
    assert!(
        client
            .get_template("python-base")
            .unwrap_err()
            .is_not_found()
    );

    // 2b. Warden builds (M8 U6): register -> get -> list -> set_active -> delete
    let b1 = client
        .register_build("v1", &RegisterBuildRequest::new(&blob_b1, 1, 2))
        .unwrap();
    assert_eq!(b1.build_version, "v1");
    assert_eq!(b1.build_index, blob_b1);
    assert_eq!(b1.min_schema_epoch, 1);
    assert_eq!(b1.max_schema_epoch, 2);
    assert!(b1.active);

    let b2 = client
        .register_build(
            "v2",
            &RegisterBuildRequest::new(&blob_b2, 2, 4).with_active(false),
        )
        .unwrap();
    assert!(!b2.active);
    assert_eq!(client.get_build("v2").unwrap(), b2);

    let builds = client.list_builds().unwrap();
    assert_eq!(builds.builds.len(), 2);

    let b2_active = client.set_build_active("v2", true).unwrap();
    assert!(b2_active.active);

    let del_b1 = client.delete_build("v1").unwrap();
    assert!(del_b1.deleted);
    assert_eq!(del_b1.build_version, "v1");
    assert!(client.get_build("v1").unwrap_err().is_not_found());
    let del_b2 = client.delete_build("v2").unwrap();
    assert!(del_b2.deleted);

    // 3. Retained snapshots: register -> get -> delete
    let snap = client
        .register_snapshot(
            "snap-01",
            &RegisterSnapshotRequest::new(&blob_snap)
                .with_tenant_id(42)
                .with_created_unix_ms(1_700_000_000_000)
                .with_expires_unix_ms(1_900_000_000_000),
        )
        .unwrap();
    assert_eq!(snap.snapshot_id, "snap-01");
    assert_eq!(snap.tenant_id, 42);
    assert_eq!(snap.manifest, blob_snap);
    assert_eq!(snap.expires_unix_ms, Some(1_900_000_000_000));

    let fetched_snap = client.get_snapshot("snap-01").unwrap();
    assert_eq!(fetched_snap, snap);

    let deleted_snap = client.delete_snapshot("snap-01").unwrap();
    assert!(deleted_snap.deleted);
    assert!(client.get_snapshot("snap-01").unwrap_err().is_not_found());

    // 4. Families: create -> list -> register pinned & leased -> drop -> clear base_image
    let fam = client.create_family(Some(&blob_base)).unwrap();
    assert!(fam.family_id >= 1);
    assert_eq!(fam.base_image.as_deref(), Some(blob_base.as_str()));

    let pinned_lease = client
        .register_family_snapshot(
            fam.family_id,
            &RegisterFamilySnapshotRequest::pinned(&blob_fam_pinned).with_added_delta_bytes(4096),
        )
        .unwrap();
    assert_eq!(pinned_lease.family_id, Some(fam.family_id));
    assert_eq!(pinned_lease.snapshot_id, blob_fam_pinned);
    assert!(pinned_lease.pinned);
    assert_eq!(pinned_lease.pin_count, 1);
    assert_eq!(pinned_lease.added_delta_bytes, 4096);

    let leased = client
        .register_family_snapshot(
            fam.family_id,
            &RegisterFamilySnapshotRequest::leased(&blob_fam_leased, 60_000)
                .with_added_delta_bytes(2048),
        )
        .unwrap();
    assert!(!leased.pinned);
    assert_eq!(leased.snapshot_id, blob_fam_leased);

    let list = client.list_families().unwrap();
    assert_eq!(list.count, 1);
    assert_eq!(list.families.len(), 1);
    assert_eq!(list.families[0].family_id, fam.family_id);
    assert_eq!(list.families[0].live_snapshot_count, 2);

    let dropped = client
        .drop_family_snapshot(fam.family_id, &blob_fam_pinned)
        .unwrap();
    assert!(dropped.dropped);
    assert_eq!(dropped.family_id, fam.family_id);
    assert_eq!(dropped.snapshot_id, blob_fam_pinned);

    // Base image is still present in blob_dir, so clearing it returns 409 Conflict.
    let conflict = client.clear_family_base_image(fam.family_id).unwrap_err();
    assert_eq!(conflict.status_code(), Some(409));

    // Once the base blob is lost from the store, clear_family_base_image succeeds.
    fs::remove_file(reg.blob_dir.join(&blob_base)).unwrap();
    let cleared = client.clear_family_base_image(fam.family_id).unwrap();
    assert_eq!(cleared.family_id, fam.family_id);
    assert_eq!(cleared.base_image, None);

    // 5. Working-set prefetch profiles: put -> get -> delete
    let put_req = rvisor_sdk::registry::PutProfileRequest::new(
        &blob_fam_leased,
        "web/app:v1",
        99,
        &blob_prof,
        60_000,
    )
    .with_hot_set_hint_blob_id(&blob_hot)
    .with_generation(3);

    let hint = client.put_profile(&put_req).unwrap();
    assert_eq!(hint.target_blob, blob_fam_leased);
    assert_eq!(hint.workload_key, "web/app:v1");
    assert_eq!(hint.tenant_id, 99);
    assert_eq!(hint.profile_blob_id, blob_prof);
    assert_eq!(
        hint.hot_set_hint_blob_id.as_deref(),
        Some(blob_hot.as_str())
    );
    assert_eq!(hint.generation, 3);

    let fetched_hint = client
        .get_profile(&blob_fam_leased, "web/app:v1", 99)
        .unwrap();
    assert_eq!(fetched_hint, hint);

    // Tenant isolation: different tenant_id -> 404.
    assert!(
        client
            .get_profile(&blob_fam_leased, "web/app:v1", 100)
            .unwrap_err()
            .is_not_found()
    );

    let removed_hint = client
        .delete_profile(&blob_fam_leased, "web/app:v1", 99)
        .unwrap();
    assert!(removed_hint.removed);
    assert!(
        client
            .get_profile(&blob_fam_leased, "web/app:v1", 99)
            .unwrap_err()
            .is_not_found()
    );

    // 6. Garbage collection: run_gc & run_family_gc
    let gc_report = client.run_gc().unwrap();
    assert_eq!(gc_report.dangling_ref_count, 0);
    assert!(gc_report.mark_start_ms > 0);

    let fam_gc_report = client.run_family_gc().unwrap();
    assert!(fam_gc_report.failed_families.is_empty());
}
