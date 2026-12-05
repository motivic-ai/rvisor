use std::sync::Arc;

use rvisor_blob::{BlobStore, MemoryStore};
use rvisor_common::base64::encode_std;
use sha2::{Digest, Sha256};

use crate::http::HttpRequest;
use crate::oci::{
    OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE, OciRegistry, OciRegistryConfig,
    WorkspaceTokenAuthenticator, WorkspaceTokenGrant, format_sha256_digest,
};
use crate::registry::ManifestRegistry;

use super::{OciRoute, parse_http_byte_range, parse_oci_route};

fn sha256_str(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let out: [u8; 32] = h.finalize().into();
    format_sha256_digest(&out)
}

fn make_req(
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.map(str::to_owned),
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect(),
        body,
        peer_role: None,
    }
}

fn setup_oci(dir: &std::path::Path) -> OciRegistry {
    let blob_store = Arc::new(MemoryStore::new());
    let manifest_reg = Arc::new(ManifestRegistry::open(dir.join("state")).expect("open"));
    let auth = Arc::new(WorkspaceTokenAuthenticator::with_system_clock(
        [0x77u8; 32],
        300,
    ));
    auth.register_workspace_token(
        "t1-rw",
        WorkspaceTokenGrant {
            tenant_id: 1,
            workspace_id: "ws-1".into(),
            allowed_repo_prefixes: Vec::new(),
            can_pull: true,
            can_push: true,
        },
    );
    auth.register_workspace_token(
        "t1-ro",
        WorkspaceTokenGrant {
            tenant_id: 1,
            workspace_id: "ws-1-ro".into(),
            allowed_repo_prefixes: Vec::new(),
            can_pull: true,
            can_push: false,
        },
    );
    auth.register_workspace_token(
        "t2-rw",
        WorkspaceTokenGrant {
            tenant_id: 2,
            workspace_id: "ws-2".into(),
            allowed_repo_prefixes: Vec::new(),
            can_pull: true,
            can_push: true,
        },
    );
    let cfg = OciRegistryConfig::new(
        blob_store as Arc<dyn BlobStore>,
        manifest_reg,
        dir.join("staging"),
    );
    OciRegistry::new(cfg, auth).expect("oci registry")
}

#[test]
fn multi_segment_route_parsing_from_right() {
    assert!(matches!(
        parse_oci_route("/v2"),
        Some(OciRoute::VersionCheck)
    ));
    assert!(matches!(
        parse_oci_route("/v2/"),
        Some(OciRoute::VersionCheck)
    ));
    assert!(matches!(
        parse_oci_route("/v2/token"),
        Some(OciRoute::TokenExchange)
    ));
    assert!(matches!(
        parse_oci_route("/v2/acme/team/web/blobs/uploads/"),
        Some(OciRoute::BlobUploadsStart {
            repo: "acme/team/web"
        })
    ));
    assert!(matches!(
        parse_oci_route("/v2/acme/team/web/blobs/uploads/u-123"),
        Some(OciRoute::BlobUploadSession {
            repo: "acme/team/web",
            uuid: "u-123"
        })
    ));
    assert!(matches!(
        parse_oci_route("/v2/acme/team/web/blobs/sha256:abcd"),
        Some(OciRoute::Blob {
            repo: "acme/team/web",
            digest: "sha256:abcd"
        })
    ));
    assert!(matches!(
        parse_oci_route("/v2/acme/team/web/manifests/v1.0"),
        Some(OciRoute::Manifest {
            repo: "acme/team/web",
            reference: "v1.0"
        })
    ));
    assert!(matches!(
        parse_oci_route("/v2/acme/team/web/tags/list"),
        Some(OciRoute::TagsList {
            repo: "acme/team/web"
        })
    ));
}

#[test]
fn byte_range_parser_cases() {
    assert_eq!(parse_http_byte_range("bytes=0-15", 100).unwrap(), (0, 15));
    assert_eq!(
        parse_http_byte_range("bytes=90-500", 100).unwrap(),
        (90, 99)
    );
    assert_eq!(parse_http_byte_range("bytes=80-", 100).unwrap(), (80, 99));
    assert_eq!(parse_http_byte_range("bytes=-10", 100).unwrap(), (90, 99));
    assert!(parse_http_byte_range("bytes=100-110", 100).is_err());
    assert!(parse_http_byte_range("bytes=20-10", 100).is_err());
}

#[test]
fn version_check_token_exchange_monolithic_and_cross_repo_mount() {
    let dir = tempfile::tempdir().expect("tempdir");
    let oci = setup_oci(dir.path());

    // Unauthenticated /v2/ -> 401 + WWW-Authenticate + API version header.
    let resp = oci.handle_request(&make_req("GET", "/v2/", None, vec![], vec![]));
    assert_eq!(resp.status, 401);
    assert_eq!(
        resp.header(OCI_API_VERSION_HEADER),
        Some(OCI_API_VERSION_VALUE)
    );
    assert!(
        resp.header("WWW-Authenticate")
            .unwrap_or("")
            .starts_with("Bearer realm=")
    );

    // Token exchange via Basic auth.
    let basic = format!("Basic {}", encode_std(b"rvisor:t1-rw"));
    let tok_resp = oci.handle_request(&make_req(
        "GET",
        "/v2/token",
        Some("scope=repository:acme/a:pull,push"),
        vec![("Authorization", basic)],
        vec![],
    ));
    assert_eq!(tok_resp.status, 200);
    let tok_json =
        rvisor_common::json::parse_slice(&tok_resp.body, 4096).expect("parse token json");
    let bearer = match tok_json {
        rvisor_common::json::Value::Object(m) => match m.get("token") {
            Some(rvisor_common::json::Value::String(s)) => s.clone(),
            _ => panic!("missing token field"),
        },
        _ => panic!("expected object"),
    };

    // Authenticated /v2/ -> 200.
    let ok = oci.handle_request(&make_req(
        "GET",
        "/v2/",
        None,
        vec![("Authorization", format!("Bearer {bearer}"))],
        vec![],
    ));
    assert_eq!(ok.status, 200);

    // Monolithic upload to acme/a.
    let payload = b"0123456789abcdef_extra_bytes".to_vec();
    let digest = sha256_str(&payload);
    let up = oci.handle_request(&make_req(
        "POST",
        "/v2/acme/a/blobs/uploads/",
        Some(&format!("digest={digest}")),
        vec![("Authorization", format!("Bearer {bearer}"))],
        payload.clone(),
    ));
    assert_eq!(up.status, 201);
    assert_eq!(up.header("Docker-Content-Digest"), Some(digest.as_str()));

    // Range GET on acme/a.
    let range_resp = oci.handle_request(&make_req(
        "GET",
        &format!("/v2/acme/a/blobs/{digest}"),
        None,
        vec![
            ("Authorization", format!("Bearer {bearer}")),
            ("Range", "bytes=0-15".to_owned()),
        ],
        vec![],
    ));
    assert_eq!(range_resp.status, 206);
    assert_eq!(range_resp.body, &payload[..16]);
    assert_eq!(
        range_resp.header("Content-Range"),
        Some(format!("bytes 0-15/{}", payload.len()).as_str())
    );

    // Same-tenant cross-repo mount into acme/b -> 201 Created.
    let mount_ok = oci.handle_request(&make_req(
        "POST",
        "/v2/acme/b/blobs/uploads/",
        Some(&format!("mount={digest}&from=acme/a")),
        vec![("Authorization", format!("Bearer {bearer}"))],
        vec![],
    ));
    assert_eq!(mount_ok.status, 201);

    // Cross-tenant mount attempt by tenant 2 -> falls back to 202 (NOT 201) and blob remains
    // inaccessible to tenant 2.
    let mount_t2 = oci.handle_request(&make_req(
        "POST",
        "/v2/acme/b/blobs/uploads/",
        Some(&format!("mount={digest}&from=acme/a")),
        vec![("Authorization", "Bearer t2-rw".to_owned())],
        vec![],
    ));
    assert_eq!(mount_t2.status, 202);
    let get_t2 = oci.handle_request(&make_req(
        "GET",
        &format!("/v2/acme/b/blobs/{digest}"),
        None,
        vec![("Authorization", "Bearer t2-rw".to_owned())],
        vec![],
    ));
    assert_eq!(get_t2.status, 404);

    // Read-only token gets 403 DENIED on write.
    let ro_write = oci.handle_request(&make_req(
        "POST",
        "/v2/acme/a/blobs/uploads/",
        None,
        vec![("Authorization", "Bearer t1-ro".to_owned())],
        vec![],
    ));
    assert_eq!(ro_write.status, 403);

    // Invalid traversal repo name gets 400 NAME_INVALID.
    let bad_repo = oci.handle_request(&make_req(
        "GET",
        "/v2/acme/../secret/tags/list",
        None,
        vec![("Authorization", format!("Bearer {bearer}"))],
        vec![],
    ));
    assert_eq!(bad_repo.status, 400);
    assert!(
        std::str::from_utf8(&bad_repo.body)
            .unwrap()
            .contains("NAME_INVALID")
    );
}
