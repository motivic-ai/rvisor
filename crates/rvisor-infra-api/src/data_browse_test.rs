use super::*;
use crate::http::HttpRequest;

fn make_get(path: &str, query: Option<&str>) -> HttpRequest {
    HttpRequest {
        method: "GET".to_owned(),
        path: path.to_owned(),
        query: query.map(str::to_owned),
        headers: Vec::new(),
        body: Vec::new(),
        keep_alive: false,
    }
}

#[test]
fn authorize_browse_namespace_blocks_reserved_for_everyone_including_admin() {
    for ns in [
        "rvisor.control",
        "rvisor.billing",
        "rvisor.secrets",
        "rvisor.anything",
    ] {
        for auth in [
            AuthIdentity::Admin,
            AuthIdentity::Unauthenticated,
            AuthIdentity::Tenant(1),
        ] {
            let err = authorize_browse_namespace(auth, ns).unwrap_err();
            assert_eq!(err.status, 403, "expected 403 for {auth:?} on {ns}");
        }
    }
}

#[test]
fn authorize_browse_namespace_enforces_tenant_prefix_boundaries() {
    let auth = AuthIdentity::Tenant(42);
    assert!(authorize_browse_namespace(auth, "tenant-42").is_ok());
    assert!(authorize_browse_namespace(auth, "tenant-42/app").is_ok());
    assert!(authorize_browse_namespace(auth, "tenant-42.staging").is_ok());

    for denied in [
        "tenant-4",
        "tenant-420",
        "tenant-42-other",
        "tenant-42_other",
        "tenant-43",
        "tenant-43/app",
        "default",
        "rvisor.control",
    ] {
        let err = authorize_browse_namespace(auth, denied).unwrap_err();
        assert_eq!(err.status, 403, "expected 403 for tenant-42 on {denied}");
    }

    assert!(authorize_browse_namespace(AuthIdentity::Admin, "tenant-42").is_ok());
    assert!(authorize_browse_namespace(AuthIdentity::Admin, "custom-ns").is_ok());
    assert_eq!(
        authorize_browse_namespace(AuthIdentity::Admin, "")
            .unwrap_err()
            .status,
        400
    );
}

#[test]
fn parse_limit_and_preview_bytes_validate_and_clamp() {
    assert_eq!(
        parse_limit(&make_get("/v1/data/objects", None)).unwrap(),
        200
    );
    assert_eq!(
        parse_limit(&make_get("/v1/data/objects", Some("limit=50"))).unwrap(),
        50
    );
    assert_eq!(
        parse_limit(&make_get("/v1/data/objects", Some("limit=9999"))).unwrap(),
        200
    );
    assert_eq!(
        parse_limit(&make_get("/v1/data/objects", Some("limit=0")))
            .unwrap_err()
            .status,
        400
    );
    assert_eq!(
        parse_limit(&make_get("/v1/data/objects", Some("limit=abc")))
            .unwrap_err()
            .status,
        400
    );

    assert_eq!(
        parse_preview_bytes(&make_get("/v1/data/dicts/a/b", None)).unwrap(),
        256
    );
    assert_eq!(
        parse_preview_bytes(&make_get("/v1/data/dicts/a/b", Some("preview_bytes=0"))).unwrap(),
        0
    );
    assert_eq!(
        parse_preview_bytes(&make_get("/v1/data/dicts/a/b", Some("preview_bytes=99999"))).unwrap(),
        4096
    );
    assert_eq!(
        parse_preview_bytes(&make_get("/v1/data/dicts/a/b", Some("preview_bytes=-1")))
            .unwrap_err()
            .status,
        400
    );
}

#[test]
fn parse_object_kind_accepts_all_eight_and_rejects_unknown() {
    for (s, expected) in [
        ("ring", ObjectKind::Ring),
        ("queue", ObjectKind::Queue),
        ("dict", ObjectKind::Dict),
        ("counter", ObjectKind::Counter),
        ("lock", ObjectKind::Lock),
        ("rlock", ObjectKind::RLock),
        ("rwlock", ObjectKind::RWLock),
        ("future", ObjectKind::Future),
    ] {
        let parsed = parse_object_kind(s).unwrap();
        assert_eq!(parsed, expected);
        assert_eq!(object_kind_str(parsed), s);
    }
    assert_eq!(parse_object_kind("table").unwrap_err().status, 400);
    assert_eq!(parse_object_kind("").unwrap_err().status, 400);
}

#[test]
fn map_control_store_error_preserves_http_status_codes() {
    assert_eq!(
        map_control_store_error(ControlStoreError::NotFound("missing".into())).status,
        404
    );
    assert_eq!(
        map_control_store_error(ControlStoreError::KindMismatch("wrong kind".into())).status,
        409
    );
    assert_eq!(
        map_control_store_error(ControlStoreError::InvalidArgument("bad".into())).status,
        400
    );
    assert_eq!(
        map_control_store_error(ControlStoreError::Unauthorized("denied".into())).status,
        403
    );
    assert_eq!(
        map_control_store_error(ControlStoreError::Unavailable("down".into())).status,
        503
    );
}
