#![forbid(unsafe_code)]

//! `POST /v1/sandboxes` with `image`, `command`, `env` and `tty`: the API composes the
//! `ColdBootSpec`, writes it to its blob store and creates the job with its digest.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, BlobTag, BucketMountSpec, ColdBootSpec,
    HashAlgorithm, LocalDirStore, SecretRefSpec, VolumeMountSpec,
};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MAX_INLINE_SPEC_BYTES, SpecStore, TenantQuotaMode,
    TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, LeaderTerm};

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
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
    post_idem(addr, "", "", body)
}

fn post_as(addr: SocketAddr, key: &str, body: &str) -> Resp {
    post_idem(addr, key, "", body)
}

fn post_idem(addr: SocketAddr, key: &str, idem_key: &str, body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth = if key.is_empty() {
        String::new()
    } else {
        format!("Authorization: Bearer {key}\r\n")
    };
    let idem = if idem_key.is_empty() {
        String::new()
    } else {
        format!("Idempotency-Key: {idem_key}\r\n")
    };
    let req = format!(
        "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\n{auth}{idem}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    spec_id_bytes(unhex32(digest_hex))
}

fn spec_id_bytes(digest: [u8; 32]) -> BlobId {
    BlobId {
        tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        digest,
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
    _dir: tempfile::TempDir,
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
        let dir = temp_dir("rvisor-api-inline-spec");
        let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob dir"));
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

    fn internal_addr(&self) -> SocketAddr {
        self.api.internal_addr()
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
        r#"{"image":"ubuntu","command":["/bin/bash","-l"],"env":{"TERM":"xterm","LANG":"C.UTF-8"},"tty":true}"#,
    );
    assert_eq!(r.status, 201, "{}", r.body);
    let job = r.field("job_id").unwrap().to_owned();
    assert_eq!(
        r.field("spec_digest"),
        None,
        "public view omits spec_digest: {}",
        r.body
    );
    let digest = stack.recorded_spec(&job);
    assert_ne!(digest, [0u8; 32], "log record holds composed spec digest");

    let spec = stack
        .store
        .get_cold_boot_spec(&spec_id_bytes(digest))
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
    assert_eq!(g.field("job_id"), Some(job.as_str()));
    assert_eq!(
        g.field("spec_digest"),
        None,
        "public GET view omits spec_digest: {}",
        g.body
    );
}

#[test]
fn a_function_revision_takes_what_its_replicas_run_as_a_sandbox_create_does() {
    let stack = Stack::start_with_key(true, Some(ADMIN_KEY));
    let addr = stack.addr();
    let internal = stack.internal_addr();
    // Every `spec_digest` in an internal functions listing: current and draining revisions.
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
        r#"{"name":"add","image":"ubuntu","command":["python3","-m","rvisor.replica"],"env":{"B":"2","A":"1"}}"#,
    );
    assert_eq!(created.status, 201, "{}", created.body);
    assert_eq!(created.field("image"), Some("ubuntu"));
    assert_eq!(
        created.field("spec_digest"),
        None,
        "public function view omits spec_digest: {}",
        created.body
    );
    let listed1 = send(internal, "GET", "/internal/v1/functions", "");
    assert_eq!(listed1.status, 200, "{}", listed1.body);
    let first = digests(&listed1)[0].clone();
    assert_eq!(
        spec_at(&first),
        ColdBootSpec {
            image: stack.image,
            argv: vec!["python3".into(), "-m".into(), "rvisor.replica".into()],
            env: vec![
                "A=1".into(),
                "B=2".into(),
                "RVISOR_FUNCTION_QUEUE=fn/add/rev/1".into(),
            ],
            tty: false,
            options: Default::default(),
        }
    );

    let patched = send(
        addr,
        "PATCH",
        "/v1/functions/add",
        r#"{"image":"ubuntu","command":["python3","-m","rvisor.replica"],"env":{"A":"3"}}"#,
    );
    assert_eq!(patched.status, 200, "{}", patched.body);
    assert_eq!(patched.field("spec_digest"), None, "{}", patched.body);
    let listed2 = send(internal, "GET", "/internal/v1/functions", "");
    assert_eq!(listed2.status, 200, "{}", listed2.body);
    let second = digests(&listed2)
        .into_iter()
        .find(|d| *d != first)
        .expect("the new revision has a spec of its own");
    assert_eq!(
        spec_at(&second).env,
        vec![
            "A=3".to_owned(),
            "RVISOR_FUNCTION_QUEUE=fn/add/rev/2".to_owned(),
        ]
    );

    let blobs = index_blobs(&stack.store);
    for (method, path, body, status, error) in [
        (
            "POST",
            "/v1/functions",
            r#"{"name":"both","image":"ubuntu","command":["x"],"spec_digest":"00"}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"legacy-argv","image":"ubuntu","argv":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"caller-queue","queue_object_id":9,"image":"ubuntu","command":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"no-command","image":"ubuntu","env":{"A":"1"}}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"no-image","command":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"unknown","image":"nope","command":["x"]}"#,
            400,
            "unknown_image",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"command":["x"]}"#,
            400,
            "invalid_request",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"spec_digest":null,"image":"ubuntu","command":["unique-null-patch"]}"#,
            400,
            "invalid_request",
        ),
        (
            "PATCH",
            "/v1/functions/add",
            r#"{"queue_object_id":14,"image":"ubuntu","command":["unique-patch-queue"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"bad-tier","image":"ubuntu","command":["unique-bad-tier"],"tier":"general"}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"bad-bounds","image":"ubuntu","command":["unique-bad-bounds"],"min_replicas":2,"max_replicas":1}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"","image":"ubuntu","command":["unique-bad-name"]}"#,
            400,
            "invalid_request",
        ),
        (
            "POST",
            "/v1/functions",
            r#"{"name":"add","image":"ubuntu","command":["unique-dup-pool"]}"#,
            409,
            "already_exists",
        ),
        (
            "PATCH",
            "/v1/functions/does-not-exist",
            r#"{"image":"ubuntu","command":["unique-missing-pool"]}"#,
            404,
            "not_found",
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
    let after_pub = send(addr, "GET", "/v1/functions/add", "");
    assert_eq!(after_pub.status, 200, "{}", after_pub.body);
    assert_eq!(after_pub.field("spec_digest"), None, "{}", after_pub.body);
    let after = send(internal, "GET", "/internal/v1/functions", "");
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
        &format!(r#"{{"name":"raw-id","image":"{raw_id}","command":["unique-tenant-raw"]}}"#),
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
        r#"{"name":"add","image":"ubuntu","command":["x"]}"#,
    );
    assert_eq!(
        (r.status, r.error()),
        (501, Some("inline_spec_unavailable")),
        "{}",
        r.body
    );
}

#[test]
fn inline_create_by_raw_id_and_empty_command_means_the_entrypoint() {
    let stack = Stack::start(true);
    let r = post(
        stack.addr(),
        &format!(r#"{{"image":"{}","command":[]}}"#, stack.image_hex()),
    );
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.field("spec_digest"), None, "{}", r.body);
    let digest = stack.recorded_spec(r.field("job_id").unwrap());
    let spec = stack
        .store
        .get_cold_boot_spec(&spec_id_bytes(digest))
        .unwrap();
    assert_eq!(spec.image, stack.image);
    assert!(spec.argv.is_empty() && spec.env.is_empty() && !spec.tty);

    let by_alias = post(stack.addr(), r#"{"image":"ubuntu","tty":false}"#);
    assert_eq!(by_alias.status, 201, "{}", by_alias.body);
    assert_eq!(by_alias.field("spec_digest"), None, "{}", by_alias.body);
    assert_eq!(
        stack.recorded_spec(by_alias.field("job_id").unwrap()),
        digest
    );
}

#[test]
fn form_body_is_rejected_on_json_only_public_api() {
    let stack = Stack::start(true);
    let r = post(
        stack.addr(),
        "image=ubuntu\ncommand=[\"/bin/sh\",\"-c\",\"true\"]\nenv={\"A\":\"1\"}\ntty=true\n",
    );
    assert_eq!(r.status, 400, "{}", r.body);
    assert_eq!(r.error(), Some("invalid_request"));
    assert!(stack.log.list_jobs().is_empty());
    assert!(stack.store.list(Some(BlobClass::Index)).unwrap().is_empty());
}

#[test]
fn image_alone_is_a_label_and_resolves_nothing() {
    for with_store in [false, true] {
        let stack = Stack::start(with_store);
        let digest = "ab".repeat(32);
        let rejected = post(
            stack.addr(),
            &format!(r#"{{"image":"no-such-alias","spec_digest":"{digest}"}}"#),
        );
        assert_eq!(rejected.status, 400, "{}", rejected.body);
        assert_eq!(rejected.error(), Some("invalid_request"));
        let bare = post(stack.addr(), r#"{"image":"alpine:3.20"}"#);
        assert_eq!(bare.status, 201, "{}", bare.body);
        assert_eq!(bare.field("spec_digest"), None);
        assert_eq!(
            stack.recorded_spec(bare.field("job_id").unwrap()),
            [0u8; 32]
        );
    }
}

#[test]
fn retry_of_the_same_inline_request_is_the_same_job_and_a_different_one_conflicts() {
    let stack = Stack::start(true);
    let key1 = "inline-idem-key-1";
    let body = r#"{"image":"ubuntu","command":["/bin/bash"],"tty":true}"#;
    let first = post_idem(stack.addr(), "", key1, body);
    assert_eq!(first.status, 201, "{}", first.body);
    let job1 = first.field("job_id").unwrap().to_owned();
    let spec1 = stack.recorded_spec(&job1);

    let again = post_idem(stack.addr(), "", key1, body);
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.field("job_id"), Some(job1.as_str()));
    assert_eq!(stack.recorded_spec(&job1), spec1);

    let other = r#"{"image":"ubuntu","command":["/bin/sh"],"tty":true}"#;
    let conflict = post_idem(stack.addr(), "", key1, other);
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert_eq!(conflict.error(), Some("request_id_conflict"));

    // Legacy `request_id` in body is rejected.
    let legacy = post(
        stack.addr(),
        r#"{"request_id":"00112233445566778899aabbccddeeff","image":"ubuntu","command":["/bin/bash"]}"#,
    );
    assert_eq!(legacy.status, 400, "{}", legacy.body);
    assert_eq!(legacy.error(), Some("invalid_request"));

    let key2 = "inline-idem-key-2";
    let c1 = r#"{"image":"ubuntu","command":["/bin/sh"]}"#;
    let c2 = r#"{"image":"ubuntu","command":["/bin/ls"]}"#;
    assert_eq!(post_idem(stack.addr(), "", key2, c1).status, 201);
    assert_eq!(post_idem(stack.addr(), "", key2, c1).status, 200);
    let cmd_conflict = post_idem(stack.addr(), "", key2, c2);
    assert_eq!(cmd_conflict.status, 409, "{}", cmd_conflict.body);
    assert_eq!(cmd_conflict.error(), Some("request_id_conflict"));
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
            r#"{"image":"ubuntu","argv":["/bin/sh"]}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"request_id":"00112233445566778899aabbccddeeff","image":"ubuntu","command":[]}"#
                .into(),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ubuntu","command":[],"spec_digest":"{digest}"}}"#),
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
        (r#"{"command":["/bin/sh"]}"#.into(), "invalid_request"),
        (
            format!(r#"{{"image":"{digest}","command":[]}}"#),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ff{digest}","command":[]}}"#),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"{}","command":[]}}"#, &id[..65]),
            "unknown_image",
        ),
        (r#"{"image":"debian","command":[]}"#.into(), "unknown_image"),
        (
            r#"{"image":"ubuntu","command":"/bin/sh"}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","command":[""]}"#.into(),
            "invalid_request",
        ),
        (
            r#"{"image":"ubuntu","command":["/bin/sh\u0000"]}"#.into(),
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
            format!(r#"{{"image":"ubuntu","command":[{}]}}"#, too_many.join(",")),
            "invalid_request",
        ),
        (
            format!(r#"{{"image":"ubuntu","command":["{big}","y"]}}"#),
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
        r#"{"image":"debian","command":[]}"#.to_owned(),
        r#"{"image":"gone","command":[]}"#.to_owned(),
        format!(r#"{{"image":"{}","command":[]}}"#, hex(&missing.to_bytes())),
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
        r#"{"image":"ubuntu","command":["/bin/bash"],"tty":true}"#,
    );
    assert_eq!(r.status, 501, "{}", r.body);
    assert_eq!(r.error(), Some("inline_spec_unavailable"));
    assert!(stack.log.list_jobs().is_empty());
}

#[test]
fn inline_fields_never_make_a_bare_job() {
    let body = r#"{"runtime":"bare","image":"ubuntu","command":["/bin/sh"]}"#;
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
    let idem = "rate-limit-idem-1";
    let first = post_idem(
        stack.addr(),
        &key,
        idem,
        r#"{"image":"ubuntu","command":["/bin/sh"]}"#,
    );
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(index_blobs(&stack.store), 1);

    let fresh = post_idem(
        stack.addr(),
        &key,
        "rate-limit-idem-fresh",
        r#"{"image":"ubuntu","command":["/bin/ls"]}"#,
    );
    assert_eq!(fresh.status, 429, "{}", fresh.body);
    assert_eq!(
        index_blobs(&stack.store),
        1,
        "a rate-limited create wrote a spec"
    );

    let filler = "x".repeat(60 * 1024);
    for i in 0..40 {
        let r = post_idem(
            stack.addr(),
            &key,
            idem,
            &format!(r#"{{"image":"ubuntu","command":["/bin/sh","{i}{filler}"]}}"#),
        );
        assert_eq!(r.status, 409, "{}", r.body);
        assert_eq!(r.error(), Some("request_id_conflict"));
    }
    let same = post_idem(
        stack.addr(),
        &key,
        idem,
        r#"{"image":"ubuntu","command":["/bin/sh"]}"#,
    );
    assert_eq!(same.status, 200, "{}", same.body);
    assert_eq!(index_blobs(&stack.store), 1, "a 409 wrote a spec");

    assert_eq!(stack.log.list_jobs().len(), 1);
}

#[test]
fn a_tenant_names_images_by_alias_and_the_admin_by_raw_id() {
    let (tenants, key) = tenant_registry(TierQuota::unlimited());
    let stack = Stack::build(true, Some("admin-key"), Some(tenants), None);
    let raw = format!(r#"{{"image":"{}","command":[]}}"#, stack.image_hex());

    let tenant_raw = post_as(stack.addr(), &key, &raw);
    assert_eq!(tenant_raw.status, 400, "{}", tenant_raw.body);
    assert_eq!(tenant_raw.error(), Some("invalid_request"));
    let (missing, _) = rvisor_blob::MemoryStore::new()
        .put_data(b"never stored here")
        .unwrap();
    let tenant_missing_raw = post_as(
        stack.addr(),
        &key,
        &format!(r#"{{"image":"{}","command":[]}}"#, hex(&missing.to_bytes())),
    );
    assert_eq!(
        (tenant_missing_raw.status, &tenant_missing_raw.body),
        (tenant_raw.status, &tenant_raw.body),
        "a tenant learns nothing about a raw id"
    );
    let tenant_alias = post_as(stack.addr(), &key, r#"{"image":"ubuntu","command":[]}"#);
    assert_eq!(tenant_alias.status, 201, "{}", tenant_alias.body);

    let admin_raw = post_as(stack.addr(), "admin-key", &raw);
    assert_eq!(admin_raw.status, 201, "{}", admin_raw.body);
    let answers: Vec<(u16, String)> = [
        r#"{"image":"debian","command":[]}"#.to_owned(),
        r#"{"image":"gone","command":[]}"#.to_owned(),
        format!(r#"{{"image":"{}","command":[]}}"#, hex(&missing.to_bytes())),
    ]
    .iter()
    .map(|b| {
        let r = post_as(stack.addr(), "admin-key", b);
        (r.status, r.body)
    })
    .collect();
    assert_eq!(answers[0].0, 400);
    assert!(answers.iter().all(|a| a == &answers[0]), "{answers:?}");
    let tenant_unknown = post_as(stack.addr(), &key, r#"{"image":"debian","command":[]}"#);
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
    let dir = temp_dir("rvisor-api-inline-ro");
    let real = Arc::new(LocalDirStore::open(dir.path()).unwrap());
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
        r#"{"image":"ubuntu","command":["/bin/sh"]}"#,
    );
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.error(), Some("spec_store_unavailable"));
    assert!(stack.log.list_jobs().is_empty());

    let next = post_as(stack.addr(), &key, r#"{"image":"alpine:3.20"}"#);
    assert_eq!(
        next.status, 201,
        "the 503 kept its quota slot: {}",
        next.body
    );
}

#[test]
fn a_torn_spec_file_is_rewritten() {
    let stack = Stack::start(true);
    let body = r#"{"image":"ubuntu","command":["/bin/bash"],"tty":true}"#;
    let first = post(stack.addr(), body);
    assert_eq!(first.status, 201, "{}", first.body);
    let id = spec_id_bytes(stack.recorded_spec(first.field("job_id").unwrap()));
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
    let dir = temp_dir("rvisor-api-inline-cli");
    let blobs = dir.path().join("blobs");
    let store = LocalDirStore::open(&blobs).unwrap();
    let (image, _) = store.put_data(b"image bytes").unwrap();
    let addr_file = dir.path().join("api.addr");
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .args(["--listen", "127.0.0.1:0", "--state-dir"])
        .arg(dir.path().join("state"))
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
        r#"{"image":"ubuntu","command":["/bin/bash"],"tty":true}"#,
    );
    assert_eq!(r.status, 201, "{}", r.body);
    assert_eq!(r.field("spec_digest"), None, "{}", r.body);
    let specs = store.list(Some(BlobClass::Index)).unwrap();
    assert_eq!(specs.len(), 1, "expected one composed spec blob");
    let spec = store.get_cold_boot_spec(&specs[0].0).unwrap();
    assert_eq!(spec.image, image);
    assert!(spec.tty);

    let refused = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
        .args(["--listen", "127.0.0.1:0", "--state-dir"])
        .arg(dir.path().join("state2"))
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

#[test]
fn create_sandbox_wires_cold_boot_options_without_plaintext_secrets() {
    let stack = Stack::start(true);
    let body = r#"{
        "image": "ubuntu",
        "command": ["/bin/sh", "-c", "id"],
        "env": {"APP_ENV": "prod"},
        "tty": false,
        "cwd": "/workspace/app",
        "user": "1000:1000",
        "export_root": true,
        "volume_mounts": [
            {"volume_id": 42, "path": "/mnt/vol-rw", "read_only": false},
            {"volume_id": 7, "path": "/mnt/vol-ro", "read_only": true}
        ],
        "secret_refs": [
            {"name": "OPENAI_API_KEY", "env_var": "OPENAI_API_KEY", "allowed_hosts": ["api.openai.com"]}
        ],
        "env_secrets": ["DB_PASSWORD"],
        "bucket_mounts": [
            {
                "mount_path": "/data",
                "uri": "s3://ml-weights/llama",
                "secret_name": "aws-ro",
                "read_only": true,
                "region": "us-east-1"
            }
        ]
    }"#;

    let r = post(stack.addr(), body);
    assert_eq!(r.status, 201, "{}", r.body);
    let job_id = r.field("job_id").expect("job_id");
    let spec_digest = stack.recorded_spec(job_id);
    assert_ne!(spec_digest, [0u8; 32]);

    let spec_id = spec_id_bytes(spec_digest);
    let raw_bytes = stack.store.get(&spec_id).expect("raw spec bytes");
    let raw_text = String::from_utf8_lossy(&raw_bytes);
    assert!(!raw_text.contains("sk-plaintext"));

    let decoded = stack
        .store
        .get_cold_boot_spec(&spec_id)
        .expect("decode ColdBootSpec");
    assert_eq!(decoded.image, stack.image);
    assert_eq!(decoded.options.cwd.as_deref(), Some("/workspace/app"));
    assert_eq!(decoded.options.user.as_deref(), Some("1000:1000"));
    assert!(decoded.options.export_root);
    assert_eq!(
        decoded.options.volume_mounts,
        vec![
            VolumeMountSpec {
                volume_id: 42,
                path: "/mnt/vol-rw".into(),
                read_only: false,
            },
            VolumeMountSpec {
                volume_id: 7,
                path: "/mnt/vol-ro".into(),
                read_only: true,
            },
        ]
    );
    assert_eq!(
        decoded.options.secret_refs,
        vec![
            SecretRefSpec {
                name: "OPENAI_API_KEY".into(),
                env_var: Some("OPENAI_API_KEY".into()),
                allowed_hosts: vec!["api.openai.com".into()],
            },
            SecretRefSpec {
                name: "DB_PASSWORD".into(),
                env_var: Some("DB_PASSWORD".into()),
                allowed_hosts: Vec::new(),
            },
        ]
    );
    assert_eq!(
        decoded.options.bucket_mounts,
        vec![BucketMountSpec {
            mount_path: "/data".into(),
            uri: "s3://ml-weights/llama".into(),
            read_only: true,
            secret_name: Some("aws-ro".into()),
            endpoint: None,
            region: Some("us-east-1".into()),
        }]
    );

    // Inline plaintext secret values are strictly rejected with 400.
    let bad_secret = post(
        stack.addr(),
        r#"{"image":"ubuntu","secret_refs":[{"name":"OPENAI_API_KEY","value":"sk-plaintext"}]}"#,
    );
    assert_eq!(bad_secret.status, 400, "{}", bad_secret.body);
    assert_eq!(bad_secret.error(), Some("invalid_request"));
}
