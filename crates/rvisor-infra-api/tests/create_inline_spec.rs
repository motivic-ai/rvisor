#![forbid(unsafe_code)]

//! `POST /v1/sandboxes` with `image`, `argv`, `env` and `tty` instead of `spec_digest`: the API
//! composes the `ColdBootSpec`, writes it to its blob store and creates the job with its digest.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, BlobTag, ColdBootSpec, HashAlgorithm,
    LocalDirStore,
};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MAX_INLINE_SPEC_BYTES, SpecStore, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, LeaderTerm};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Resp {
    status: u16,
    body: String,
}

impl Resp {
    fn field(&self, key: &str) -> Option<&str> {
        let needle = format!("\"{key}\":\"");
        let start = self.body.find(&needle)? + needle.len();
        let len = self.body[start..].find('"')?;
        Some(&self.body[start..start + len])
    }

    fn error(&self) -> Option<&str> {
        self.field("error")
    }
}

fn post(addr: SocketAddr, body: &str) -> Resp {
    post_as(addr, "", body)
}

fn post_as(addr: SocketAddr, key: &str, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth = if key.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {key}\r\n")
    };
    let req = format!(
        "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\n{auth}Accept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    read_response(stream)
}

const ADMIN_KEY: &str = "inline-spec-admin";

fn send_as(addr: SocketAddr, key: &str, method: &str, path: &str, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    read_response(stream)
}

fn send(addr: SocketAddr, method: &str, path: &str, body: &str) -> Resp {
    send_as(addr, ADMIN_KEY, method, path, body)
}

fn get(addr: SocketAddr, path: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("write request");
    read_response(stream)
}

fn read_response(stream: TcpStream) -> Resp {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("status line");
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line {line:?}"));
    let mut len = 0usize;
    loop {
        line.clear();
        reader.read_line(&mut line).expect("header line");
        let h = line.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().expect("content-length");
        }
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).expect("body");
    Resp {
        status,
        body: String::from_utf8(body).expect("utf-8 body"),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex32(s: &str) -> [u8; 32] {
    assert_eq!(s.len(), 64, "{s}");
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap();
    }
    out
}

fn spec_id(digest_hex: &str) -> BlobId {
    BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest: unhex32(digest_hex),
    }
}

fn parse_job_id(s: &str) -> JobId {
    s.parse::<JobId>().expect("job id text")
}

struct Stack {
    api: ApiServer,
    log: SharedShardLog,
    store: Arc<LocalDirStore>,
    image: BlobId,
    _dir: TempDir,
}

impl Stack {
    fn start(with_store: bool) -> Self {
        Self::start_with_key(with_store, None)
    }

    fn start_with_key(with_store: bool, admin_key: Option<&str>) -> Self {
        Self::build(with_store, admin_key, None, None)
    }

    fn build(
        with_store: bool,
        admin_key: Option<&str>,
        tenants: Option<TenantRegistry>,
        spec_backend: Option<Arc<dyn BlobStore>>,
    ) -> Self {
        let dir = TempDir::new("rvisor-api-inline-spec");
        let store = Arc::new(LocalDirStore::open(dir.0.join("blobs")).expect("open blob dir"));
        let (image, _) = store.put_data(b"\x7fELF not really").expect("put image");
        let (missing, _) = rvisor_blob::MemoryStore::new()
            .put_data(b"never stored here")
            .unwrap();
        let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let mut cfg = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(admin_key.map(str::to_owned));
        if let Some(tenants) = tenants {
            cfg = cfg.with_tenants(tenants);
        }
        if with_store {
            let backend = spec_backend.unwrap_or_else(|| store.clone());
            let specs = SpecStore::new(backend)
                .with_image_alias("ubuntu", image)
                .unwrap()
                .with_image_alias("gone", missing)
                .unwrap();
            cfg = cfg.with_spec_store(specs);
        }
        Self {
            api: ApiServer::start(cfg).expect("start api"),
            log,
            store,
            image,
            _dir: dir,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.api.local_addr()
    }

    fn image_hex(&self) -> String {
        hex(&self.image.to_bytes())
    }

    fn recorded_spec(&self, job: &str) -> [u8; 32] {
        let st = self.log.query_job(parse_job_id(job));
        st.create_request.expect("create record").spec_digest
    }
}

#[test]
fn inline_create_by_alias_writes_the_spec_and_creates_with_its_digest() {
    let stack = Stack::start(true);
    let r = post(
        stack.addr(),
        r#"{"image":"ubuntu","argv":["/bin/bash","-l"],"env":{"TERM":"xterm","LANG":"C.UTF-8"},"tty":true}"#,
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let job = r.field("job_id").unwrap().to_owned();
    let digest = r
        .field("spec_digest")
        .expect("spec_digest in view")
        .to_owned();
    assert_eq!(stack.recorded_spec(&job), unhex32(&digest));

    let spec = stack
        .store
        .get_cold_boot_spec(&spec_id(&digest))
        .expect("spec in the blob dir");
    assert_eq!(
        spec,
        ColdBootSpec {
            image: stack.image,
            argv: vec!["/bin/bash".into(), "-l".into()],
            env: vec!["LANG=C.UTF-8".into(), "TERM=xterm".into()],
            tty: true,
            options: Default::default(),
        }
    );

    let g = get(stack.addr(), &format!("/v1/sandboxes/{job}"));
    assert_eq!(g.status, 200, "{}", g.body);
    assert_eq!(g.field("spec_digest"), Some(digest.as_str()));
}

#[test]
fn a_function_revision_takes_what_its_replicas_run_as_a_sandbox_create_does() {
    let stack = Stack::start_with_key(true, Some(ADMIN_KEY));
    let addr = stack.addr();
    // Every `spec_digest` in a response: the pool's and each retained revision's.
    let digests = |r: &Resp| -> Vec<String> {
        r.body
            .split("\"spec_digest\":\"")
            .skip(1)
            .map(|rest| rest[..64].to_owned())
            .collect()
    };
    let spec_at = |digest: &str| {
        stack
            .store
            .get_cold_boot_spec(&spec_id(digest))
            .expect("spec in the blob dir")
    };

    let created = send(
        addr,
        "POST",
        "/v1/functions",
        r#"{"name":"add","queue_object_id":7,"image":"ubuntu","argv":["python3","-m","rvisor.replica"],"env":{"B":"2","A":"1"}}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    let first = digests(&created)[0].clone();
    assert_eq!(
        spec_at(&first),
        ColdBootSpec {
            image: stack.image,
            argv: vec!["python3".into(), "-m".into(), "rvisor.replica".into()],
            env: vec!["A=1".into(), "B=2".into()],
            tty: false,
            options: Default::default(),
        }
    );
    assert_eq!(created.field("image"), Some("ubuntu"));

    let patched = send(
        addr,
        "PATCH",
        "/v1/functions/add",
        r#"{"queue_object_id":8,"image":"ubuntu","argv":["python3","-m","rvisor.replica"],"env":{"A":"3"}}"#,
    );
    assert_eq!(patched.status, 200, "{}", patched.body);
    let second = digests(&patched)
        .into_iter()
        .find(|d| *d != first)
        .expect("the new revision has a spec of its own");
    assert_eq!(spec_at(&second).env, vec!["A=3".to_owned()]);

    let blobs = index_blobs(&stack.store);
    for (method, path, body, status, error) in [
        (
            "POST",
            "/v1/functions",
            r#"{"name":"both","queue_object_id":9,"image":"ubuntu","argv":["x"],"spec_digest":"00"}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"no-argv","queue_object_id":9,"image":"ubuntu","env":{"A":"1"}}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"no-image","queue_object_id":9,"argv":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"unknown","queue_object_id":9,"image":"nope","argv":["x"]}"#,
            400,
            "unknown_image",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"queue_object_id":10,"argv":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"queue_object_id":10,"spec_digest":null,"image":"ubuntu","argv":["unique-null-patch"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"bad-tier","queue_object_id":11,"image":"ubuntu","argv":["unique-bad-tier"],"tier":"general"}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"bad-bounds","queue_object_id":11,"image":"ubuntu","argv":["unique-bad-bounds"],"min_replicas":2,"max_replicas":1}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"","queue_object_id":12,"image":"ubuntu","argv":["unique-bad-name"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"add","queue_object_id":13,"image":"ubuntu","argv":["unique-dup-pool"]}"#,
            409,
            "already_exists",
        ),
        (
            "PATCH",
            "/v1/functions/does-not-exist",
            r#"{"queue_object_id":14,"image":"ubuntu","argv":["unique-missing-pool"]}"#,
            404,
            "not_found",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"image":"ubuntu","argv":["unique-no-new-queue"]}"#,
            400,
            "invalid_request",
        ),
    ] {
        let r = send(addr, method, path, body);
        assert_eq!(
            (r.status, r.error()),
            (status, Some(error)),
            "{body}: {}",
            r.body
        );
    }
    assert_eq!(
        index_blobs(&stack.store),
        blobs,
        "a refused request stored a spec"
    );
    let after = send(addr, "GET", "/v1/functions/add", "");
    assert!(digests(&after).contains(&second), "{}", after.body);

    // Tenant key cannot pass a raw 66-hex blob id as `image` on POST /v1/functions.
    let (tenants, tenant_key) = tenant_registry(TierQuota::new(100, 10, 1 << 20));
    let tenant_stack = Stack::build(true, Some(ADMIN_KEY), Some(tenants), None);
    let raw_id = tenant_stack.image_hex();
    let tenant_raw = send_as(
        tenant_stack.addr(),
        &tenant_key,
        "POST",
        "/v1/functions",
        &format!(
            r#"{{"name":"raw-id","queue_object_id":15,"image":"{raw_id}","argv":["unique-tenant-raw"]}}"#
        ),
    );
    assert_eq!(
        (tenant_raw.status, tenant_raw.error()),
        (400, Some("invalid_request")),
        "{}",
        tenant_raw.body
    );
    assert!(tenant_raw.body.contains("alias"), "{}", tenant_raw.body);
    assert_eq!(
        index_blobs(&tenant_stack.store),
        0,
        "refused tenant raw-id create stored a spec"
    );

    let bare = Stack::start_with_key(false, Some(ADMIN_KEY));
    let r = send(
        bare.addr(),
        "POST",
        "/v1/functions",
        r#"{"name":"add","queue_object_id":7,"image":"ubuntu","argv":["x"]}"#,
    );
    assert_eq!(
        (r.status, r.error()),
        (501, Some("inline_spec_unavailable")),
        "{}",
        r.body
    );
}

#[test]
fn inline_create_by_raw_id_and_empty_argv_means_the_entrypoint() {
    let stack = Stack::start(true);
    let r = post(
        stack.addr(),
        &format!(r#"{{"image":"{}","argv":[]}}"#, stack.image_hex()),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let digest = r.field("spec_digest").unwrap();
    let spec = stack.store.get_cold_boot_spec(&spec_id(digest)).unwrap();
    assert_eq!(spec.image, stack.image);
    assert!(spec.argv.is_empty() && spec.env.is_empty() && !spec.tty);

    let by_alias = post(stack.addr(), r#"{"image":"ubuntu","tty":false}"#);
    assert_eq!(by_alias.status, 201, "{}", by_alias.body);
    assert_eq!(by_alias.field("spec_digest"), Some(digest));
}

#[test]
fn form_body_takes_the_same_fields() {
    let stack = Stack::start(true);
    let r = post(
        stack.addr(),
        "image=ubuntu\nargv=[\"/bin/sh\",\"-c\",\"true\"]\nenv={\"A\":\"1\"}\ntty=true\n",
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let spec = stack
        .store
        .get_cold_boot_spec(&spec_id(r.field("spec_digest").unwrap()))
        .unwrap();
    assert_eq!(spec.argv, ["/bin/sh", "-c", "true"]);
    assert_eq!(spec.env, ["A=1"]);
    assert!(spec.tty);
}

#[test]
fn image_alone_is_a_label_and_resolves_nothing() {
    for with_store in [false, true] {
        let stack = Stack::start(with_store);
        let digest = "ab".repeat(32);
        let r = post(
            stack.addr(),
            &format!(r#"{{"image":"no-such-alias","spec_digest":"{digest}"}}"#),
        );
        assert_eq!(r.status, 201, "{}", r.body);
        assert_eq!(r.field("spec_digest"), Some(digest.as_str()));
        let bare = post(stack.addr(), r#"{"image":"alpine:3.20"}"#);
        assert_eq!(bare.status, 201, "{}", bare.body);
        assert_eq!(bare.field("spec_digest"), None);
    }
}

#[test]
fn retry_of_the_same_inline_request_is_the_same_job_and_a_different_one_conflicts() {
    let stack = Stack::start(true);
    let rid = "00112233445566778899aabbccddeeff";
    let body =
        format!(r#"{{"request_id":"{rid}","image":"ubuntu","argv":["/bin/bash"],"tty":true}}"#);
    let first = post(stack.addr(), &body);
    assert_eq!(first.status, 201, "{}", first.body);
    let again = post(stack.addr(), &body);
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.field("job_id"), first.field("job_id"));
    assert_eq!(again.field("spec_digest"), first.field("spec_digest"));

    let other =
        format!(r#"{{"request_id":"{rid}","image":"ubuntu","argv":["/bin/sh"],"tty":true}}"#);
    let conflict = post(stack.addr(), &other);
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert_eq!(conflict.error(), Some("request_id_conflict"));

    let as_digest = format!(
        r#"{{"request_id":"{rid}","spec_digest":"{}"}}"#,
        first.field("spec_digest").unwrap()
    );
    let same_by_digest = post(stack.addr(), &as_digest);
    assert_eq!(same_by_digest.status, 200, "{}", same_by_digest.body);
    assert_eq!(same_by_digest.field("job_id"), first.field("job_id"));

    let rid2 = "ffeeddccbbaa99887766554433221100";
    let d1 = format!(
        r#"{{"request_id":"{rid2}","spec_digest":"{}"}}"#,
        "11".repeat(32)
    );
    let d2 = format!(
        r#"{{"request_id":"{rid2}","spec_digest":"{}"}}"#,
        "22".repeat(32)
    );
    assert_eq!(post(stack.addr(), &d1).status, 201);
    assert_eq!(post(stack.addr(), &d1).status, 200);
    let digest_conflict = post(stack.addr(), &d2);
    assert_eq!(digest_conflict.status, 409, "{}", digest_conflict.body);
    assert_eq!(digest_conflict.error(), Some("request_id_conflict"));
    assert_eq!(stack.log.list_jobs().len(), 2);
}

#[test]
fn refusals() {
    let stack = Stack::start(true);
    let id = stack.image_hex();
    let digest = "ab".repeat(32);
    let too_many: Vec<String> = (0..=256).map(|i| format!("\"a{i}\"")).collect();
    let big = "x".repeat(MAX_INLINE_SPEC_BYTES);
    let cases: Vec<(String, &str)> = vec![
        (
            format!(r#"{{"image":"ubuntu","argv":[],"spec_digest":"{digest}"}}"#),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ubuntu","tty":true,"manifest_digest":"{digest}"}}"#),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","env":{},"mode":"resume","job_id":"job-0000000000000001"}"#.into(),
            "invalid_request",
        ),
        (r#"{"argv":["/bin/sh"]}"#.into(), "invalid_request"),
        (
            format!(r#"{{"image":"{digest}","argv":[]}}"#),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ff{digest}","argv":[]}}"#),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"{}","argv":[]}}"#, &id[..65]),
            "unknown_image",
        ),
        (r#"{"image":"debian","argv":[]}"#.into(), "unknown_image"),
        (
            r#"{"image":"ubuntu","argv":"/bin/sh"}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","argv":[""]}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","argv":["/bin/sh\u0000"]}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","env":{"A=B":"1"}}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","env":{"A":"\u0000"}}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","env":["A=1"]}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","tty":"yes"}"#.into(),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ubuntu","argv":[{}]}}"#, too_many.join(",")),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ubuntu","argv":["{big}","y"]}}"#),
            "invalid_request",
        ),
    ];
    for (body, code) in &cases {
        let r = post(stack.addr(), body);
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert_eq!(r.error(), Some(*code), "{body}: {}", r.body);
    }
    assert!(stack.log.list_jobs().is_empty());
    assert!(
        stack.store.list(Some(BlobClass::Index)).unwrap().is_empty(),
        "a refused create writes no spec"
    );
}

#[test]
fn an_alias_tells_nothing_a_raw_id_does_not() {
    let stack = Stack::start(true);
    let (missing, _) = rvisor_blob::MemoryStore::new()
        .put_data(b"never stored here")
        .unwrap();
    let bodies = [
        r#"{"image":"debian","argv":[]}"#.to_owned(),
        r#"{"image":"gone","argv":[]}"#.to_owned(),
        format!(r#"{{"image":"{}","argv":[]}}"#, hex(&missing.to_bytes())),
    ];
    let answers: Vec<(u16, String)> = bodies
        .iter()
        .map(|b| {
            let r = post(stack.addr(), b);
            (r.status, r.body)
        })
        .collect();
    assert_eq!(answers[0].0, 400);
    assert!(answers.iter().all(|a| a == &answers[0]), "{answers:?}");
}

#[test]
fn without_a_blob_store_inline_fields_are_refused() {
    let stack = Stack::start(false);
    let r = post(
        stack.addr(),
        r#"{"image":"ubuntu","argv":["/bin/bash"],"tty":true}"#,
    );
    assert_eq!(r.status, 501, "{}", r.body);
    assert_eq!(r.error(), Some("inline_spec_unavailable"));
    assert!(stack.log.list_jobs().is_empty());
}

#[test]
fn inline_fields_never_make_a_bare_job() {
    let body = r#"{"runtime":"bare","image":"ubuntu","argv":["/bin/sh"]}"#;
    let open = Stack::start(true);
    let r = post(open.addr(), body);
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(r.error(), Some("forbidden_runtime"));

    let keyed = Stack::start_with_key(true, Some("admin-key"));
    let r = post_as(keyed.addr(), "admin-key", body);
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("spec_digest"), "{}", r.body);
    assert!(open.log.list_jobs().is_empty() && keyed.log.list_jobs().is_empty());
}

const TENANT: u64 = 7;

fn tenant_registry(quota: TierQuota) -> (TenantRegistry, String) {
    let tenants = TenantRegistry::new();
    let mut record = TenantRecord::new(TENANT, "inline", TenantQuotaMode::HomeShard);
    record.on_demand = quota;
    tenants.create_tenant(record).unwrap();
    let key = tenants
        .issue_api_key(TENANT, "inline")
        .unwrap()
        .plaintext_key;
    (tenants, key)
}

fn index_blobs(store: &LocalDirStore) -> usize {
    store.list(Some(BlobClass::Index)).unwrap().len()
}

#[test]
fn a_known_request_id_cannot_write_specs_past_the_rate_limit() {
    let (tenants, key) = tenant_registry(TierQuota::new(100, 1, 1 << 20).with_burst(1));
    let stack = Stack::build(true, Some("admin-key"), Some(tenants), None);
    let rid = "0123456789abcdef0123456789abcdef";
    let first = post_as(
        stack.addr(),
        &key,
        &format!(r#"{{"request_id":"{rid}","image":"ubuntu","argv":["/bin/sh"]}}"#),
    );
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(index_blobs(&stack.store), 1);

    let fresh = post_as(
        stack.addr(),
        &key,
        r#"{"request_id":"ffffffffffffffffffffffffffffffff","image":"ubuntu","argv":["/bin/ls"]}"#,
    );
    assert_eq!(fresh.status, 429, "{}", fresh.body);
    assert_eq!(
        index_blobs(&stack.store),
        1,
        "a rate-limited create wrote a spec"
    );

    let filler = "x".repeat(60 * 1024);
    for i in 0..40 {
        let r = post_as(
            stack.addr(),
            &key,
            &format!(
                r#"{{"request_id":"{rid}","image":"ubuntu","argv":["/bin/sh","{i}{filler}"]}}"#
            ),
        );
        assert_eq!(r.status, 409, "{}", r.body);
        assert_eq!(r.error(), Some("request_id_conflict"));
    }
    let same = post_as(
        stack.addr(),
        &key,
        &format!(r#"{{"request_id":"{rid}","image":"ubuntu","argv":["/bin/sh"]}}"#),
    );
    assert_eq!(same.status, 200, "{}", same.body);
    assert_eq!(index_blobs(&stack.store), 1, "a 409 wrote a spec");

    assert_eq!(stack.log.list_jobs().len(), 1);
}

#[test]
fn a_tenant_names_images_by_alias_and_the_admin_by_raw_id() {
    let (tenants, key) = tenant_registry(TierQuota::unlimited());
    let stack = Stack::build(true, Some("admin-key"), Some(tenants), None);
    let raw = format!(r#"{{"image":"{}","argv":[]}}"#, stack.image_hex());

    let tenant_raw = post_as(stack.addr(), &key, &raw);
    assert_eq!(tenant_raw.status, 400, "{}", tenant_raw.body);
    assert_eq!(tenant_raw.error(), Some("invalid_request"));
    let (missing, _) = rvisor_blob::MemoryStore::new()
        .put_data(b"never stored here")
        .unwrap();
    let tenant_missing_raw = post_as(
        stack.addr(),
        &key,
        &format!(r#"{{"image":"{}","argv":[]}}"#, hex(&missing.to_bytes())),
    );
    assert_eq!(
        (tenant_missing_raw.status, &tenant_missing_raw.body),
        (tenant_raw.status, &tenant_raw.body),
        "a tenant learns nothing about a raw id"
    );
    let tenant_alias = post_as(stack.addr(), &key, r#"{"image":"ubuntu","argv":[]}"#);
    assert_eq!(tenant_alias.status, 201, "{}", tenant_alias.body);

    let admin_raw = post_as(stack.addr(), "admin-key", &raw);
    assert_eq!(admin_raw.status, 201, "{}", admin_raw.body);
    let answers: Vec<(u16, String)> = [
        r#"{"image":"debian","argv":[]}"#.to_owned(),
        r#"{"image":"gone","argv":[]}"#.to_owned(),
        format!(r#"{{"image":"{}","argv":[]}}"#, hex(&missing.to_bytes())),
    ]
    .iter()
    .map(|b| {
        let r = post_as(stack.addr(), "admin-key", b);
        (r.status, r.body)
    })
    .collect();
    assert_eq!(answers[0].0, 400);
    assert!(answers.iter().all(|a| a == &answers[0]), "{answers:?}");
    let tenant_unknown = post_as(stack.addr(), &key, r#"{"image":"debian","argv":[]}"#);
    assert_eq!((tenant_unknown.status, tenant_unknown.body), answers[0]);
    assert_eq!(stack.log.list_jobs().len(), 2);
}

/// Reads from a real store, refuses every write.
struct ReadOnlyStore(Arc<LocalDirStore>);

impl BlobStore for ReadOnlyStore {
    fn put(&self, _: &BlobId, _: &[u8]) -> Result<BlobMeta, BlobError> {
        Err(BlobError::Io(std::io::Error::other("disk full")))
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.0.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.0.get_range(id, offset, len)
    }
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.0.head(id)
    }
    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.0.delete(id, expected_version)
    }
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.0.list(class)
    }
}

#[test]
fn a_store_failure_is_a_503_and_releases_the_quota() {
    let (tenants, key) = tenant_registry(TierQuota::new(1, 100, 1 << 20));
    let dir = TempDir::new("rvisor-api-inline-ro");
    let real = Arc::new(LocalDirStore::open(&dir.0).unwrap());
    let stack = Stack::build(
        true,
        Some("admin-key"),
        Some(tenants),
        Some(Arc::new(ReadOnlyStore(real.clone()))),
    );
    real.put_data(b"\x7fELF not really").unwrap();

    let r = post_as(
        stack.addr(),
        &key,
        r#"{"image":"ubuntu","argv":["/bin/sh"]}"#,
    );
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.error(), Some("spec_store_unavailable"));
    assert!(stack.log.list_jobs().is_empty());

    let next = post_as(
        stack.addr(),
        &key,
        &format!(r#"{{"spec_digest":"{}"}}"#, "ab".repeat(32)),
    );
    assert_eq!(
        next.status, 201,
        "the 503 kept its quota slot: {}",
        next.body
    );
}

#[test]
fn a_torn_spec_file_is_rewritten() {
    let stack = Stack::start(true);
    let body = r#"{"image":"ubuntu","argv":["/bin/bash"],"tty":true}"#;
    let first = post(stack.addr(), body);
    assert_eq!(first.status, 201, "{}", first.body);
    let id = spec_id(first.field("spec_digest").unwrap());
    let good = stack.store.get(&id).unwrap();
    stack.store.put(&id, &good[..good.len() / 2]).unwrap();

    let again = post(stack.addr(), body);
    assert_eq!(again.status, 201, "{}", again.body);
    assert_eq!(stack.store.get(&id).unwrap(), good);
}

#[test]
fn env_entry_count_is_bounded() {
    let stack = Stack::start(true);
    let env: Vec<String> = (0..=256).map(|i| format!("\"K{i}\":\"v\"")).collect();
    let r = post(
        stack.addr(),
        &format!(r#"{{"image":"ubuntu","env":{{{}}}}}"#, env.join(",")),
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert!(r.body.contains("`env` has 257 entries"), "{}", r.body);
}

fn wait_for_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(addr) = s.trim().parse()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("{} was not written in time", path.display());
}

#[test]
fn cli_blob_dir_and_image_alias() {
    let dir = TempDir::new("rvisor-api-inline-cli");
    let blobs = dir.0.join("blobs");
    let store = LocalDirStore::open(&blobs).unwrap();
    let (image, _) = store.put_data(b"image bytes").unwrap();
    let addr_file = dir.0.join("api.addr");
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .args(["--listen", "127.0.0.1:0", "--state-dir"])
        .arg(dir.0.join("state"))
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--blob-dir")
        .arg(&blobs)
        .arg("--image-alias")
        .arg(format!("ubuntu={}", hex(&image.to_bytes())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let _child = ChildGuard(child);
    let addr = wait_for_addr_file(&addr_file);

    let r = post(
        addr,
        r#"{"image":"ubuntu","argv":["/bin/bash"],"tty":true}"#,
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let spec = store
        .get_cold_boot_spec(&spec_id(r.field("spec_digest").unwrap()))
        .unwrap();
    assert_eq!(spec.image, image);
    assert!(spec.tty);

    let refused = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .args(["--listen", "127.0.0.1:0", "--state-dir"])
        .arg(dir.0.join("state2"))
        .arg("--image-alias")
        .arg(format!("ubuntu={}", hex(&image.to_bytes())))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-infra-api");
    let mut refused = ChildGuard(refused);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = refused.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "--image-alias without --blob-dir was not refused"
        );
        thread::sleep(Duration::from_millis(15));
    };
    let mut stderr = String::new();
    refused
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("--blob-dir"), "{stderr}");
}
