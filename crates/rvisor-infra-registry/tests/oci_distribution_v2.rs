#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use rvisor_blob::{BlobStore, LocalDirStore, hash_data, parse_key};
use rvisor_common::base64::encode_std;
use rvisor_common::json::{Value as JsonValue, parse_slice as parse_json_slice};
use rvisor_image::ImageReader;
use rvisor_infra_registry::oci::ingest::MEDIA_TYPE_OCI_MANIFEST;
use rvisor_infra_registry::oci::routes::{X_RVISOR_IMAGE_BLOB_HEADER, X_RVISOR_NAMED_IMAGE_HEADER};
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource,
    ManifestRegistry, ManualClock, OCI_API_VERSION_HEADER, OCI_API_VERSION_VALUE, OciRegistry,
    OciRegistryConfig, RegistryHttpServer, RegistryHttpServerHandle, SystemClock,
    WorkspaceTokenAuthenticator, WorkspaceTokenGrant, format_sha256_digest, oci_named_image_name,
};
use sha2::{Digest, Sha256};

struct RawHttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawHttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_str(&self) -> &str {
        std::str::from_utf8(&self.body).expect("UTF-8 body")
    }
}

fn send_http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawHttpResponse {
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n");
    let has_content_length = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    let has_chunked = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_content_length && !has_chunked && !body.is_empty() {
        raw.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    raw.push_str("Connection: close\r\n\r\n");
    let mut bytes = raw.into_bytes();
    bytes.extend_from_slice(body);
    send_raw_http(addr, &bytes)
}

fn send_chunked_http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    chunks: &[&[u8]],
) -> RawHttpResponse {
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str("Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n");
    let mut bytes = raw.into_bytes();
    for chunk in chunks {
        bytes.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        bytes.extend_from_slice(chunk);
        bytes.extend_from_slice(b"\r\n");
    }
    bytes.extend_from_slice(b"0\r\n\r\n");
    send_raw_http(addr, &bytes)
}

fn send_raw_http(addr: SocketAddr, wire: &[u8]) -> RawHttpResponse {
    let mut stream = TcpStream::connect(addr).expect("connect to test registry server");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .expect("write timeout");
    stream.write_all(wire).expect("write request");
    stream.flush().expect("flush request");

    let mut resp_bytes = Vec::new();
    stream.read_to_end(&mut resp_bytes).expect("read response");

    let header_end = resp_bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header terminator");
    let header_str = std::str::from_utf8(&resp_bytes[..header_end]).expect("UTF-8 headers");
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse::<u16>()
        .expect("numeric status");

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let body = resp_bytes[header_end + 4..].to_vec();
    RawHttpResponse {
        status,
        headers,
        body,
    }
}

fn sha256_str(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    let out: [u8; 32] = h.finalize().into();
    format_sha256_digest(&out)
}

/// Build a valid POSIX ustar archive from `(path, content)` regular-file pairs.
fn build_tar_archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = Vec::new();
    for &(path, content) in files {
        let mut hdr = [0u8; 512];
        let name_bytes = path.as_bytes();
        hdr[..name_bytes.len()].copy_from_slice(name_bytes);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", content.len());
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].copy_from_slice(b"        ");
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let checksum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
        let cksum_str = format!("{checksum:06o}\0 ");
        hdr[148..156].copy_from_slice(cksum_str.as_bytes());

        tar.extend_from_slice(&hdr);
        tar.extend_from_slice(content);
        let pad = (512 - (content.len() % 512)) % 512;
        tar.resize(tar.len() + pad, 0);
    }
    tar.resize(tar.len() + 1024, 0);
    tar
}

/// Wrap `data` in a valid RFC 1952 gzip stream using RFC 1951 uncompressed DEFLATE stored blocks.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    // RFC 1952 header: ID1, ID2, CM=8(deflate), FLG=0, MTIME=0, XFL=0, OS=255.
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);

    if data.is_empty() {
        out.push(0x01);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0xffffu16.to_le_bytes());
    } else {
        let mut offset = 0usize;
        while offset < data.len() {
            let chunk_len = (data.len() - offset).min(65_535);
            let is_final = offset + chunk_len == data.len();
            out.push(if is_final { 0x01 } else { 0x00 });
            let len16 = chunk_len as u16;
            out.extend_from_slice(&len16.to_le_bytes());
            out.extend_from_slice(&(!len16).to_le_bytes());
            out.extend_from_slice(&data[offset..offset + chunk_len]);
            offset += chunk_len;
        }
    }

    let crc = crc32_ieee(data);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

struct TestHarness {
    _tmp: tempfile::TempDir,
    blob_store: Arc<LocalDirStore>,
    manifest_registry: Arc<ManifestRegistry>,
    oci: Arc<OciRegistry>,
    server: RegistryHttpServerHandle,
}

impl TestHarness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let blob_store =
            Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open blob store"));
        let manifest_registry =
            Arc::new(ManifestRegistry::open(tmp.path().join("state")).expect("open registry"));

        let auth = Arc::new(WorkspaceTokenAuthenticator::with_system_clock(
            [0x5au8; 32],
            600,
        ));
        auth.register_workspace_token(
            "t1-rw-token",
            WorkspaceTokenGrant {
                tenant_id: 101,
                workspace_id: "ws-t1-rw".into(),
                allowed_repo_prefixes: Vec::new(),
                can_pull: true,
                can_push: true,
            },
        );
        auth.register_workspace_token(
            "t1-ro-token",
            WorkspaceTokenGrant {
                tenant_id: 101,
                workspace_id: "ws-t1-ro".into(),
                allowed_repo_prefixes: Vec::new(),
                can_pull: true,
                can_push: false,
            },
        );
        auth.register_workspace_token(
            "t2-rw-token",
            WorkspaceTokenGrant {
                tenant_id: 202,
                workspace_id: "ws-t2-rw".into(),
                allowed_repo_prefixes: Vec::new(),
                can_pull: true,
                can_push: true,
            },
        );
        auth.register_workspace_token(
            "t1-team-a-token",
            WorkspaceTokenGrant {
                tenant_id: 101,
                workspace_id: "ws-t1-team-a".into(),
                allowed_repo_prefixes: vec!["team-a".into()],
                can_pull: true,
                can_push: true,
            },
        );
        auth.register_workspace_token(
            "t1-team-b-token",
            WorkspaceTokenGrant {
                tenant_id: 101,
                workspace_id: "ws-t1-team-b".into(),
                allowed_repo_prefixes: vec!["team-b".into()],
                can_pull: true,
                can_push: true,
            },
        );

        let mut cfg = OciRegistryConfig::new(
            Arc::clone(&blob_store) as Arc<dyn BlobStore>,
            Arc::clone(&manifest_registry),
            tmp.path().join("oci-staging"),
        );
        cfg.disk_cache_dir = Some(tmp.path().join("oci-disk-cache"));
        let oci = Arc::new(OciRegistry::new(cfg, auth).expect("create oci registry"));

        let gc = Arc::new(
            GarbageCollector::new(
                GcConfig::default(),
                Arc::clone(&manifest_registry),
                Arc::clone(&blob_store) as Arc<dyn BlobStore>,
                Arc::new(InMemoryLiveRootSource::default()),
                Arc::new(InMemoryVolumeRootSource::default()),
                Arc::new(SystemClock),
            )
            .expect("create gc"),
        );

        let server = RegistryHttpServer::bind("127.0.0.1:0", Arc::clone(&manifest_registry), gc)
            .expect("bind server")
            .with_oci(Arc::clone(&oci))
            .spawn_until_stopped()
            .expect("spawn server");

        Self {
            _tmp: tmp,
            blob_store,
            manifest_registry,
            oci,
            server,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.server.local_addr()
    }
}

fn exchange_token(addr: SocketAddr, workspace_token: &str, scope: &str) -> String {
    let basic = format!(
        "Basic {}",
        encode_std(format!("rvisor:{workspace_token}").as_bytes())
    );
    let resp = send_http(
        addr,
        "GET",
        &format!("/v2/token?scope={scope}"),
        &[("Authorization", &basic)],
        b"",
    );
    assert_eq!(
        resp.status,
        200,
        "token exchange failed: {}",
        resp.body_str()
    );
    let parsed = parse_json_slice(&resp.body, 8192).expect("parse token response");
    match parsed {
        JsonValue::Object(obj) => match obj.get("token") {
            Some(JsonValue::String(tok)) => tok.clone(),
            _ => panic!("token field missing in response"),
        },
        _ => panic!("expected JSON object"),
    }
}

#[test]
fn full_chunked_push_pull_ingest_and_named_registry_binding() {
    let harness = TestHarness::new();
    let addr = harness.addr();

    // 1. Unauthenticated GET /v2/ -> 401 challenge with WWW-Authenticate.
    let unauth = send_http(addr, "GET", "/v2/", &[], b"");
    assert_eq!(unauth.status, 401);
    assert_eq!(
        unauth.header(OCI_API_VERSION_HEADER),
        Some(OCI_API_VERSION_VALUE)
    );
    assert!(
        unauth
            .header("WWW-Authenticate")
            .unwrap_or("")
            .contains("Bearer realm=\"/v2/token\"")
    );

    // 2. Exchange workspace token via /v2/token -> authenticated GET /v2/ returns 200.
    let bearer = exchange_token(addr, "t1-rw-token", "repository:acme/team/web:pull,push");
    let auth_header = format!("Bearer {bearer}");
    let ping = send_http(addr, "GET", "/v2/", &[("Authorization", &auth_header)], b"");
    assert_eq!(ping.status, 200);
    assert_eq!(
        ping.header(OCI_API_VERSION_HEADER),
        Some(OCI_API_VERSION_VALUE)
    );

    // 3. Monolithic config blob upload.
    let config_json = br#"{"architecture":"amd64","os":"linux","config":{"Entrypoint":["/usr/bin/env"],"Cmd":["web","--port=8080"],"Env":["APP_ENV=prod"],"WorkingDir":"/srv/web","User":"1000:1000"}}"#;
    let config_digest = sha256_str(config_json);
    let cfg_up = send_http(
        addr,
        "POST",
        &format!("/v2/acme/team/web/blobs/uploads/?digest={config_digest}"),
        &[("Authorization", &auth_header)],
        config_json,
    );
    assert_eq!(cfg_up.status, 201, "config upload: {}", cfg_up.body_str());
    assert_eq!(
        cfg_up.header("Docker-Content-Digest"),
        Some(config_digest.as_str())
    );

    // 4. 3-chunk gzipped OCI tar layer upload:
    //    POST -> PATCH (Transfer-Encoding: chunked) -> PATCH (Content-Range) -> PUT (?digest=).
    let raw_tar = build_tar_archive(&[
        ("srv/web/index.html", b"<h1>Hello rvisor OCI</h1>\n"),
        ("etc/app.conf", b"mode=fast\n"),
    ]);
    let layer_gz = gzip_stored(&raw_tar);
    let layer_digest = sha256_str(&layer_gz);
    let split1 = layer_gz.len() / 3;
    let split2 = (layer_gz.len() * 2) / 3;
    let chunk1 = &layer_gz[..split1];
    let chunk2 = &layer_gz[split1..split2];
    let chunk3 = &layer_gz[split2..];

    let start = send_http(
        addr,
        "POST",
        "/v2/acme/team/web/blobs/uploads/",
        &[("Authorization", &auth_header)],
        b"",
    );
    assert_eq!(start.status, 202);
    let upload_loc = start
        .header("Location")
        .expect("upload Location header")
        .to_owned();
    assert!(start.header("Docker-Upload-UUID").is_some());

    // Chunk 1 via Transfer-Encoding: chunked (split across two HTTP chunks on the wire).
    let c1_mid = chunk1.len() / 2;
    let patch1 = send_chunked_http(
        addr,
        "PATCH",
        &upload_loc,
        &[("Authorization", &auth_header)],
        &[&chunk1[..c1_mid], &chunk1[c1_mid..]],
    );
    assert_eq!(patch1.status, 202, "patch1: {}", patch1.body_str());
    assert_eq!(
        patch1.header("Range"),
        Some(format!("0-{}", chunk1.len() - 1).as_str())
    );

    // Chunk 2 via explicit Content-Range.
    let cr2 = format!("{}-{}", split1, split2 - 1);
    let patch2 = send_http(
        addr,
        "PATCH",
        &upload_loc,
        &[("Authorization", &auth_header), ("Content-Range", &cr2)],
        chunk2,
    );
    assert_eq!(patch2.status, 202, "patch2: {}", patch2.body_str());
    assert_eq!(
        patch2.header("Range"),
        Some(format!("0-{}", split2 - 1).as_str())
    );

    // Chunk 3 via PUT ?digest=...
    let cr3 = format!("{}-{}", split2, layer_gz.len() - 1);
    let put_final = send_http(
        addr,
        "PUT",
        &format!("{upload_loc}?digest={layer_digest}"),
        &[("Authorization", &auth_header), ("Content-Range", &cr3)],
        chunk3,
    );
    assert_eq!(put_final.status, 201, "put final: {}", put_final.body_str());
    assert_eq!(
        put_final.header("Docker-Content-Digest"),
        Some(layer_digest.as_str())
    );
    assert_eq!(harness.oci.active_upload_count(), 0);

    // 5. HEAD / GET / Range GET on the uploaded layer blob.
    let head_blob = send_http(
        addr,
        "HEAD",
        &format!("/v2/acme/team/web/blobs/{layer_digest}"),
        &[("Authorization", &auth_header)],
        b"",
    );
    assert_eq!(head_blob.status, 200);
    assert_eq!(
        head_blob.header("Content-Length"),
        Some(layer_gz.len().to_string().as_str())
    );
    assert!(head_blob.body.is_empty());

    let get_blob = send_http(
        addr,
        "GET",
        &format!("/v2/acme/team/web/blobs/{layer_digest}"),
        &[("Authorization", &auth_header)],
        b"",
    );
    assert_eq!(get_blob.status, 200);
    assert_eq!(get_blob.body, layer_gz);

    let range_blob = send_http(
        addr,
        "GET",
        &format!("/v2/acme/team/web/blobs/{layer_digest}"),
        &[("Authorization", &auth_header), ("Range", "bytes=0-15")],
        b"",
    );
    assert_eq!(range_blob.status, 206);
    assert_eq!(range_blob.body, &layer_gz[..16]);
    assert_eq!(
        range_blob.header("Content-Range"),
        Some(format!("bytes 0-15/{}", layer_gz.len()).as_str())
    );

    // 6. PUT manifest -> ingests into rvisor-blob + binds named_registry tag.
    let manifest_json = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{config_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar+gzip\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        config_json.len(),
        layer_gz.len(),
    );
    let put_manifest = send_http(
        addr,
        "PUT",
        "/v2/acme/team/web/manifests/v1.0",
        &[
            ("Authorization", &auth_header),
            ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
        ],
        manifest_json.as_bytes(),
    );
    assert_eq!(
        put_manifest.status,
        201,
        "put manifest: {}",
        put_manifest.body_str()
    );
    let image_blob_key = put_manifest
        .header(X_RVISOR_IMAGE_BLOB_HEADER)
        .expect("X-Rvisor-Image-Blob header")
        .to_owned();
    let bound_name = put_manifest
        .header(X_RVISOR_NAMED_IMAGE_HEADER)
        .expect("X-Rvisor-Named-Image header")
        .to_owned();
    assert_eq!(bound_name, oci_named_image_name("acme/team/web", "v1.0"));

    // 7. ImageReader verifies exact files + ImageConfig.
    let image_id = parse_key(&image_blob_key).expect("parse image blob id");
    let reader = ImageReader::load(harness.blob_store.as_ref(), &image_id).expect("load image");
    assert_eq!(reader.config().entrypoint, vec!["/usr/bin/env".to_owned()]);
    assert_eq!(
        reader.config().cmd,
        vec!["web".to_owned(), "--port=8080".to_owned()]
    );
    assert_eq!(reader.config().env, vec!["APP_ENV=prod".to_owned()]);
    assert_eq!(reader.config().working_dir, "/srv/web");
    assert_eq!(reader.config().user, "1000:1000");

    let index_ino = reader
        .resolve_path("/srv/web/index.html")
        .expect("resolve index.html")
        .expect("index.html exists");
    assert_eq!(
        reader
            .read_file(harness.blob_store.as_ref(), index_ino)
            .expect("read index.html"),
        b"<h1>Hello rvisor OCI</h1>\n"
    );
    let conf_ino = reader
        .resolve_path("/etc/app.conf")
        .expect("resolve app.conf")
        .expect("app.conf exists");
    assert_eq!(
        reader
            .read_file(harness.blob_store.as_ref(), conf_ino)
            .expect("read app.conf"),
        b"mode=fast\n"
    );

    // 8. GET /v1/images/<bound_name>?tenant_id=101 verifies named_registry binding.
    let named_resp = send_http(
        addr,
        "GET",
        &format!("/v1/images/{bound_name}?tenant_id=101"),
        &[],
        b"",
    );
    assert_eq!(
        named_resp.status,
        200,
        "GET /v1/images failed: {}",
        named_resp.body_str()
    );
    assert!(named_resp.body_str().contains(&image_blob_key));

    // 9. GET /v2/acme/team/web/tags/list returns ["v1.0"].
    let tags_resp = send_http(
        addr,
        "GET",
        "/v2/acme/team/web/tags/list",
        &[("Authorization", &auth_header)],
        b"",
    );
    assert_eq!(tags_resp.status, 200);
    assert_eq!(
        tags_resp.body_str().trim(),
        r#"{"name":"acme/team/web","tags":["v1.0"]}"#
    );
}

#[test]
fn lazy_erofs_and_ext4_disk_cache() {
    let harness = TestHarness::new();
    let addr = harness.addr();
    let auth_header = "Bearer t1-rw-token";

    let cfg = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["/bin/sh"]}}"#;
    let cfg_digest = sha256_str(cfg);
    let layer = gzip_stored(&build_tar_archive(&[(
        "bin/hello",
        b"#!/bin/sh\necho hi\n",
    )]));
    let layer_digest = sha256_str(&layer);

    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/disk/blobs/uploads/?digest={cfg_digest}"),
            &[("Authorization", auth_header)],
            cfg,
        )
        .status,
        201
    );
    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/disk/blobs/uploads/?digest={layer_digest}"),
            &[("Authorization", auth_header)],
            &layer,
        )
        .status,
        201
    );

    let manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar+gzip\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        cfg.len(),
        layer.len(),
    );
    assert_eq!(
        send_http(
            addr,
            "PUT",
            "/v2/acme/disk/manifests/latest",
            &[
                ("Authorization", auth_header),
                ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
            ],
            manifest.as_bytes(),
        )
        .status,
        201
    );

    // First EROFS call builds; second hits cache with identical path and file length.
    let lower1 = harness
        .oci
        .ensure_erofs_lower(101, "acme/disk", "latest")
        .expect("erofs build");
    assert!(lower1.built);
    let size1 = lower1.file.metadata().expect("meta1").len();

    let lower2 = harness
        .oci
        .ensure_erofs_lower(101, "acme/disk", "latest")
        .expect("erofs hit");
    assert!(!lower2.built);
    assert_eq!(lower1.path, lower2.path);
    assert_eq!(lower2.file.metadata().expect("meta2").len(), size1);

    // Lazy ext4 disk build + cache hit.
    let disk_bytes = 4 * 1024 * 1024;
    let ext4_1 = harness
        .oci
        .ensure_ext4_disk(101, "acme/disk", "latest", disk_bytes)
        .expect("ext4 build");
    let ext4_2 = harness
        .oci
        .ensure_ext4_disk(101, "acme/disk", "latest", disk_bytes)
        .expect("ext4 cache hit");
    assert_eq!(ext4_1, ext4_2);
    assert_eq!(
        std::fs::metadata(&ext4_1).expect("ext4 meta").len(),
        disk_bytes
    );
}

#[test]
fn auth_tenant_isolation_cross_repo_mount_and_error_codes() {
    let harness = TestHarness::new();
    let addr = harness.addr();
    let t1_rw = "Bearer t1-rw-token";
    let t1_ro = "Bearer t1-ro-token";
    let t2_rw = "Bearer t2-rw-token";

    // Upload a blob + manifest under tenant 1 in repo acme/src.
    let cfg = br#"{"architecture":"amd64","os":"linux","config":{}}"#;
    let cfg_digest = sha256_str(cfg);
    let layer = build_tar_archive(&[("secret.txt", b"tenant-1-only")]);
    let layer_digest = sha256_str(&layer);

    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/src/blobs/uploads/?digest={cfg_digest}"),
            &[("Authorization", t1_rw)],
            cfg,
        )
        .status,
        201
    );
    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/src/blobs/uploads/?digest={layer_digest}"),
            &[("Authorization", t1_rw)],
            &layer,
        )
        .status,
        201
    );
    let manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        cfg.len(),
        layer.len(),
    );
    assert_eq!(
        send_http(
            addr,
            "PUT",
            "/v2/acme/src/manifests/v1",
            &[
                ("Authorization", t1_rw),
                ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
            ],
            manifest.as_bytes(),
        )
        .status,
        201
    );

    // Tenant 2 is blocked from tenant 1's blobs, mount, manifests, and tags.
    assert_eq!(
        send_http(
            addr,
            "GET",
            &format!("/v2/acme/src/blobs/{layer_digest}"),
            &[("Authorization", t2_rw)],
            b"",
        )
        .status,
        404
    );
    let t2_mount = send_http(
        addr,
        "POST",
        &format!("/v2/acme/dst/blobs/uploads/?mount={layer_digest}&from=acme/src"),
        &[("Authorization", t2_rw)],
        b"",
    );
    assert_eq!(t2_mount.status, 202, "cross-tenant mount must not succeed");
    assert_eq!(
        send_http(
            addr,
            "GET",
            &format!("/v2/acme/dst/blobs/{layer_digest}"),
            &[("Authorization", t2_rw)],
            b"",
        )
        .status,
        404
    );
    assert_eq!(
        send_http(
            addr,
            "GET",
            "/v2/acme/src/manifests/v1",
            &[("Authorization", t2_rw)],
            b"",
        )
        .status,
        404
    );
    let t2_tags = send_http(
        addr,
        "GET",
        "/v2/acme/src/tags/list",
        &[("Authorization", t2_rw)],
        b"",
    );
    assert_eq!(t2_tags.status, 200);
    assert_eq!(
        t2_tags.body_str().trim(),
        r#"{"name":"acme/src","tags":[]}"#
    );

    // Same-tenant cross-repo mount succeeds with 201 and exposes blob in acme/dst.
    let t1_mount = send_http(
        addr,
        "POST",
        &format!("/v2/acme/dst/blobs/uploads/?mount={layer_digest}&from=acme/src"),
        &[("Authorization", t1_rw)],
        b"",
    );
    assert_eq!(t1_mount.status, 201);
    assert_eq!(
        send_http(
            addr,
            "GET",
            &format!("/v2/acme/dst/blobs/{layer_digest}"),
            &[("Authorization", t1_rw)],
            b"",
        )
        .body,
        layer
    );

    // Read-only token gets 403 DENIED on writes.
    let ro_resp = send_http(
        addr,
        "POST",
        "/v2/acme/src/blobs/uploads/",
        &[("Authorization", t1_ro)],
        b"",
    );
    assert_eq!(ro_resp.status, 403);
    assert!(ro_resp.body_str().contains("DENIED"));

    // Missing / bad token gets 401 UNAUTHORIZED + WWW-Authenticate.
    let bad_tok = send_http(
        addr,
        "GET",
        "/v2/acme/src/tags/list",
        &[("Authorization", "Bearer bogus-token")],
        b"",
    );
    assert_eq!(bad_tok.status, 401);
    assert!(bad_tok.body_str().contains("UNAUTHORIZED"));
    assert!(bad_tok.header("WWW-Authenticate").is_some());

    // Bad digest gets 400 DIGEST_INVALID.
    let wrong_digest = sha256_str(b"not-this-payload");
    let bad_digest = send_http(
        addr,
        "POST",
        &format!("/v2/acme/src/blobs/uploads/?digest={wrong_digest}"),
        &[("Authorization", t1_rw)],
        b"actual-payload",
    );
    assert_eq!(bad_digest.status, 400);
    assert!(bad_digest.body_str().contains("DIGEST_INVALID"));

    // Bad Content-Range gets 416.
    let sess = send_http(
        addr,
        "POST",
        "/v2/acme/src/blobs/uploads/",
        &[("Authorization", t1_rw)],
        b"",
    );
    assert_eq!(sess.status, 202);
    let sess_loc = sess.header("Location").expect("Location").to_owned();
    let bad_range = send_http(
        addr,
        "PATCH",
        &sess_loc,
        &[("Authorization", t1_rw), ("Content-Range", "10-15")],
        b"abcdef",
    );
    assert_eq!(bad_range.status, 416);

    // Invalid / traversal repo name gets 400 NAME_INVALID.
    let bad_repo = send_http(
        addr,
        "GET",
        "/v2/acme/../escape/tags/list",
        &[("Authorization", t1_rw)],
        b"",
    );
    assert_eq!(bad_repo.status, 400);
    assert!(bad_repo.body_str().contains("NAME_INVALID"));
}

#[test]
fn gc_rooting_retains_ingested_image_and_oci_blobs() {
    let harness = TestHarness::new();
    let addr = harness.addr();
    let auth_header = "Bearer t1-rw-token";

    let cfg = br#"{"architecture":"amd64","os":"linux","config":{"Cmd":["/app/run"]}}"#;
    let cfg_digest = sha256_str(cfg);
    let layer = gzip_stored(&build_tar_archive(&[
        ("app/run", b"#!/bin/sh\necho rooted\n"),
        ("app/data.bin", &[0xabu8; 4096]),
    ]));
    let layer_digest = sha256_str(&layer);

    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/rooted/blobs/uploads/?digest={cfg_digest}"),
            &[("Authorization", auth_header)],
            cfg,
        )
        .status,
        201
    );
    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/acme/rooted/blobs/uploads/?digest={layer_digest}"),
            &[("Authorization", auth_header)],
            &layer,
        )
        .status,
        201
    );
    let manifest = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar+gzip\",\"digest\":\"{layer_digest}\",\"size\":{}}}]}}",
        cfg.len(),
        layer.len(),
    );
    let put_resp = send_http(
        addr,
        "PUT",
        "/v2/acme/rooted/manifests/v1",
        &[
            ("Authorization", auth_header),
            ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
        ],
        manifest.as_bytes(),
    );
    assert_eq!(put_resp.status, 201);
    let image_id = parse_key(
        put_resp
            .header(X_RVISOR_IMAGE_BLOB_HEADER)
            .expect("image blob header"),
    )
    .expect("parse image_id");

    // Advance GC clock well past the default grace period so any unrooted blob would be swept.
    let future_clock = Arc::new(ManualClock::new(u64::MAX / 2));
    let gc = GarbageCollector::new(
        GcConfig::default(),
        Arc::clone(&harness.manifest_registry),
        Arc::clone(&harness.blob_store) as Arc<dyn BlobStore>,
        Arc::clone(&harness.oci) as Arc<dyn LiveRootSource>,
        Arc::new(InMemoryVolumeRootSource::default()),
        future_clock,
    )
    .expect("gc");

    let report = gc.collect().expect("gc collect");
    assert_eq!(
        report.deleted_count, 0,
        "no rooted OCI/image blobs may be swept"
    );
    assert!(report.dangling_refs.is_empty());
    assert!(report.marked_count >= 4);

    // Verify the ingested ImageReader still reads cleanly after GC.
    let reader = ImageReader::load(harness.blob_store.as_ref(), &image_id).expect("image intact");
    let ino = reader
        .resolve_path("/app/run")
        .expect("resolve")
        .expect("file exists");
    assert_eq!(
        reader
            .read_file(harness.blob_store.as_ref(), ino)
            .expect("read"),
        b"#!/bin/sh\necho rooted\n"
    );

    // Also verify GC actually sweeps an unrooted orphan blob while keeping OCI/image blobs.
    let orphan_id = hash_data(b"orphan-unrooted-blob");
    harness
        .blob_store
        .put(&orphan_id, b"orphan-unrooted-blob")
        .expect("put orphan");
    let report2 = gc.collect().expect("second gc collect");
    assert_eq!(report2.deleted_count, 1);
    assert!(harness.blob_store.head(&orphan_id).expect("head").is_none());
    assert!(harness.blob_store.head(&image_id).expect("head").is_some());
}

#[test]
fn manifest_rejects_unmounted_blobs_from_other_repo_in_same_tenant() {
    let harness = TestHarness::new();
    let addr = harness.addr();
    let team_a = "Bearer t1-team-a-token";
    let team_b = "Bearer t1-team-b-token";
    let t1_all = "Bearer t1-rw-token";

    // Team B uploads config + secret layer strictly into `team-b/secret`.
    let cfg = br#"{"architecture":"amd64","os":"linux","config":{}}"#;
    let cfg_digest = sha256_str(cfg);
    let secret_layer = gzip_stored(&build_tar_archive(&[("secret.txt", b"top-secret\n")]));
    let secret_layer_digest = sha256_str(&secret_layer);

    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/team-b/secret/blobs/uploads/?digest={cfg_digest}"),
            &[("Authorization", team_b)],
            cfg,
        )
        .status,
        201
    );
    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/team-b/secret/blobs/uploads/?digest={secret_layer_digest}"),
            &[("Authorization", team_b)],
            &secret_layer,
        )
        .status,
        201
    );

    // Team A uploads its own config to `team-a/app`, then tries to smuggle Team B's secret layer
    // (or config) via a manifest PUT in `team-a/app` without an authorized mount.
    let manifest_steal = format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{MEDIA_TYPE_OCI_MANIFEST}\",\"config\":{{\"mediaType\":\"application/vnd.oci.image.config.v1+json\",\"digest\":\"{cfg_digest}\",\"size\":{}}},\"layers\":[{{\"mediaType\":\"application/vnd.oci.image.layer.v1.tar+gzip\",\"digest\":\"{secret_layer_digest}\",\"size\":{}}}]}}",
        cfg.len(),
        secret_layer.len(),
    );

    // 1. Neither config nor layer exists in `team-a/app` -> MUST fail with 400 MANIFEST_BLOB_UNKNOWN.
    let steal_resp1 = send_http(
        addr,
        "PUT",
        "/v2/team-a/app/manifests/v1",
        &[
            ("Authorization", team_a),
            ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
        ],
        manifest_steal.as_bytes(),
    );
    assert_eq!(steal_resp1.status, 400);
    assert!(
        String::from_utf8_lossy(&steal_resp1.body).contains("MANIFEST_BLOB_UNKNOWN"),
        "expected MANIFEST_BLOB_UNKNOWN when config is only in team-b/secret, got: {}",
        String::from_utf8_lossy(&steal_resp1.body)
    );

    // 2. Upload config to `team-a/app`, still missing layer in `team-a/app` -> MUST still fail.
    assert_eq!(
        send_http(
            addr,
            "POST",
            &format!("/v2/team-a/app/blobs/uploads/?digest={cfg_digest}"),
            &[("Authorization", team_a)],
            cfg,
        )
        .status,
        201
    );
    let steal_resp2 = send_http(
        addr,
        "PUT",
        "/v2/team-a/app/manifests/v1",
        &[
            ("Authorization", team_a),
            ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
        ],
        manifest_steal.as_bytes(),
    );
    assert_eq!(steal_resp2.status, 400);
    assert!(
        String::from_utf8_lossy(&steal_resp2.body).contains("MANIFEST_BLOB_UNKNOWN"),
        "expected MANIFEST_BLOB_UNKNOWN when layer is only in team-b/secret, got: {}",
        String::from_utf8_lossy(&steal_resp2.body)
    );

    // 3. Team A also cannot cross-repo mount from `team-b/secret` (falls back to 202 upload session).
    let denied_mount = send_http(
        addr,
        "POST",
        &format!("/v2/team-a/app/blobs/uploads/?mount={secret_layer_digest}&from=team-b/secret"),
        &[("Authorization", team_a)],
        b"",
    );
    assert_eq!(denied_mount.status, 202);

    // 4. Once a token authorized for both repos explicitly mounts the layer into `team-a/app`,
    //    Team A's manifest PUT succeeds with 201 Created.
    let ok_mount = send_http(
        addr,
        "POST",
        &format!("/v2/team-a/app/blobs/uploads/?mount={secret_layer_digest}&from=team-b/secret"),
        &[("Authorization", t1_all)],
        b"",
    );
    assert_eq!(ok_mount.status, 201);

    let ok_put = send_http(
        addr,
        "PUT",
        "/v2/team-a/app/manifests/v1",
        &[
            ("Authorization", team_a),
            ("Content-Type", MEDIA_TYPE_OCI_MANIFEST),
        ],
        manifest_steal.as_bytes(),
    );
    assert_eq!(ok_put.status, 201);
}
