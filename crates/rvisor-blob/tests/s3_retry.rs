#![forbid(unsafe_code)]

//! `S3Store` retries transient failures (issue #533): connection resets and other dead
//! connections, HTTP 408/429/500/502/503/504, and HTTP 200 carrying a transient S3 `<Error>`
//! on `CopyObject`/`DeleteObjects`; everything else fails on the first attempt.
//!
//! Most tests drive `S3Store` through a scripted fault-injecting `HttpTransport` with a zero
//! base delay, so they run instantly. The last test uses a real loopback `TcpListener` and
//! `PlainHttpTransport` to prove recovery over OS sockets.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobStore, HttpRequest, HttpResponse, HttpTransport, S3Api, S3Config,
    S3RequestCounter, S3Store, hash_data,
};

// ---------------------------------------------------------------------------
// Scripted fault-injecting transport
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Outcome {
    Io(io::ErrorKind),
    Respond(u16, Vec<(&'static str, &'static str)>, &'static str),
}

struct Fault {
    /// HTTP method this fault applies to (`"*"` for any).
    method: &'static str,
    outcome: Outcome,
}

fn on(method: &'static str, outcome: Outcome) -> Fault {
    Fault { method, outcome }
}

fn io_err(kind: io::ErrorKind) -> Outcome {
    Outcome::Io(kind)
}

fn status(code: u16, body: &'static str) -> Outcome {
    Outcome::Respond(code, vec![("content-type", "application/xml")], body)
}

/// Every request is recorded. While the front of the fault script matches the request's
/// method it is popped and applied; otherwise a plausible success response is returned.
#[derive(Default)]
struct FaultTransport {
    faults: Mutex<VecDeque<Fault>>,
    /// Applied (forever) once the script is empty, instead of the success responder.
    always: Mutex<Option<Outcome>>,
    sent: Mutex<Vec<HttpRequest>>,
}

impl FaultTransport {
    fn new(faults: Vec<Fault>) -> Arc<Self> {
        Arc::new(Self {
            faults: Mutex::new(faults.into()),
            ..Self::default()
        })
    }

    fn always(outcome: Outcome) -> Arc<Self> {
        let t = Self::new(Vec::new());
        *t.always.lock().unwrap() = Some(outcome);
        t
    }

    fn sent(&self) -> Vec<HttpRequest> {
        self.sent.lock().unwrap().clone()
    }

    fn remaining_faults(&self) -> usize {
        self.faults.lock().unwrap().len()
    }
}

impl HttpTransport for FaultTransport {
    fn send(&self, req: HttpRequest) -> Result<HttpResponse, BlobError> {
        self.sent.lock().unwrap().push(req.clone());
        let scripted = {
            let mut faults = self.faults.lock().unwrap();
            match faults.front() {
                Some(f) if f.method == "*" || f.method == req.method => {
                    faults.pop_front().map(|f| f.outcome)
                }
                _ => None,
            }
        };
        let outcome = scripted.or_else(|| self.always.lock().unwrap().clone());
        match outcome {
            Some(Outcome::Io(kind)) => Err(BlobError::Io(io::Error::new(kind, "injected fault"))),
            Some(Outcome::Respond(code, headers, body)) => Ok(HttpResponse {
                status: code,
                reason: format!("Status {code}"),
                headers: headers
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
                body: body.as_bytes().to_vec(),
            }),
            None => Ok(success_response(&req)),
        }
    }
}

const OBJECT_BODY: &[u8] = b"object-bytes";

fn success_response(req: &HttpRequest) -> HttpResponse {
    let has = |name: &str| {
        req.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    };
    let query = req.target.split_once('?').map_or("", |(_, q)| q);
    let (status, headers, body): (u16, Vec<(&str, &str)>, &[u8]) = match req.method.as_str() {
        "PUT" if has("x-amz-copy-source") => (
            200,
            vec![("x-amz-version-id", "v-copy")],
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><CopyObjectResult><LastModified>2026-11-29T12:00:00.000Z</LastModified><ETag>&quot;e-copy&quot;</ETag></CopyObjectResult>",
        ),
        "PUT" => (
            200,
            vec![("etag", "\"e-put\""), ("x-amz-version-id", "v-put")],
            b"",
        ),
        "GET" if query.contains("list-type=2") => (
            200,
            vec![],
            b"<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>",
        ),
        "GET" if query.contains("versions") => (
            200,
            vec![],
            b"<ListVersionsResult><IsTruncated>false</IsTruncated></ListVersionsResult>",
        ),
        "GET" => (200, vec![], OBJECT_BODY),
        "HEAD" => (
            200,
            vec![
                ("content-length", "12"),
                ("etag", "\"e-head\""),
                ("x-amz-version-id", "v-head"),
            ],
            b"",
        ),
        "DELETE" => (204, vec![("x-amz-version-id", "v-deleted")], b""),
        "POST" => (200, vec![], b"<DeleteResult></DeleteResult>"),
        other => panic!("unexpected method {other}"),
    };
    HttpResponse {
        status,
        reason: "OK".into(),
        headers: headers
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
        body: body.to_vec(),
    }
}

/// Zero base delay: retries happen at once, so the tests are instantaneous.
fn fast_config(versioned: bool) -> S3Config {
    let mut cfg = S3Config::new(
        "http://127.0.0.1:9",
        "us-east-1",
        "retry-bkt",
        "AKIA_RETRY_TEST",
        "retry-secret",
    )
    .with_retry_base_delay(Duration::ZERO);
    cfg.versioned = versioned;
    cfg
}

fn store_with(cfg: S3Config, transport: &Arc<FaultTransport>) -> S3Store {
    S3Store::with_transport(cfg, transport.clone()).expect("store")
}

fn header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

// ---------------------------------------------------------------------------
// Transport-level resets
// ---------------------------------------------------------------------------

type Op = fn(&S3Store) -> Result<(), BlobError>;

fn op_put(s: &S3Store) -> Result<(), BlobError> {
    s.put(&hash_data(OBJECT_BODY), OBJECT_BODY).map(drop)
}
fn op_get(s: &S3Store) -> Result<(), BlobError> {
    assert_eq!(s.get(&hash_data(OBJECT_BODY))?, OBJECT_BODY);
    Ok(())
}
fn op_head(s: &S3Store) -> Result<(), BlobError> {
    assert_eq!(s.head(&hash_data(OBJECT_BODY))?.expect("present").size, 12);
    Ok(())
}
fn op_delete(s: &S3Store) -> Result<(), BlobError> {
    assert!(s.delete(&hash_data(OBJECT_BODY), None)?);
    Ok(())
}
fn op_list(s: &S3Store) -> Result<(), BlobError> {
    assert!(s.list(Some(BlobClass::Data))?.is_empty());
    Ok(())
}
fn op_copy(s: &S3Store) -> Result<(), BlobError> {
    let meta = s.copy_object("src-bkt", "d/src", &hash_data(OBJECT_BODY))?;
    let expected = if s.config().versioned {
        "v-copy"
    } else {
        "e-copy"
    };
    assert_eq!(meta.version_id.as_deref(), Some(expected));
    Ok(())
}

/// `(name, op, method faults are injected on, api retried, requests of that api on success)`.
/// `delete(id, None)` sends HEAD, DELETE, then a best-effort DELETE of the leaf-manifest
/// sidecar, so it costs one extra `DeleteObject`.
const OPS: [(&str, Op, &str, S3Api, u64); 6] = [
    ("put", op_put, "PUT", S3Api::PutObject, 1),
    ("get", op_get, "GET", S3Api::GetObject, 1),
    ("head", op_head, "HEAD", S3Api::HeadObject, 1),
    ("delete", op_delete, "DELETE", S3Api::DeleteObject, 2),
    ("list", op_list, "GET", S3Api::ListObjectsV2, 1),
    ("copy_object", op_copy, "PUT", S3Api::CopyObject, 1),
];

#[test]
fn transient_connection_errors_recover_on_every_operation() {
    let kinds = [
        io::ErrorKind::ConnectionReset,
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::ConnectionAborted,
        io::ErrorKind::NotConnected,
        io::ErrorKind::Interrupted,
    ];
    for kind in kinds {
        for (name, op, method, api, base_requests) in OPS {
            let t = FaultTransport::new(vec![on(method, io_err(kind)), on(method, io_err(kind))]);
            // Unversioned, so list() is one ListObjectsV2 page per call.
            let store = store_with(fast_config(false), &t);
            op(&store).unwrap_or_else(|e| panic!("{name} after 2x {kind:?}: {e}"));
            let counts = store.request_counter().snapshot();
            assert_eq!(t.remaining_faults(), 0, "{name}/{kind:?}: faults consumed");
            assert_eq!(counts.retries(), 2, "{name}/{kind:?}: retries");
            assert_eq!(
                counts.get(api),
                base_requests + 2,
                "{name}/{kind:?}: wire requests for {}",
                api.name()
            );
            assert_eq!(
                counts.total(),
                t.sent().len() as u64,
                "{name}/{kind:?}: the counter matches what reached the transport"
            );
        }
    }
}

#[test]
fn every_retried_attempt_is_freshly_signed_and_carries_the_whole_body() {
    let t = FaultTransport::new(vec![
        on("PUT", io_err(io::ErrorKind::ConnectionReset)),
        on("PUT", io_err(io::ErrorKind::BrokenPipe)),
    ]);
    let store = store_with(fast_config(true), &t);
    let payload = vec![0xA5u8; 64 * 1024];
    let id = hash_data(&payload);
    let meta = store.put(&id, &payload).expect("put");
    assert_eq!(meta.size, payload.len() as u64);
    assert_eq!(meta.version_id.as_deref(), Some("v-put"));

    let sent = t.sent();
    assert_eq!(sent.len(), 3);
    for req in &sent {
        assert_eq!(req.body, payload, "every attempt sends the whole body");
        assert!(header(req, "x-amz-date").is_some());
        assert!(
            header(req, "authorization").is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 ")),
            "every attempt is signed"
        );
        assert_eq!(req.target, sent[0].target);
    }
}

// ---------------------------------------------------------------------------
// Retryable HTTP responses
// ---------------------------------------------------------------------------

#[test]
fn retryable_http_statuses_recover() {
    let cases: [(u16, &str); 6] = [
        (503, "<Error><Code>SlowDown</Code></Error>"),
        (500, "<Error><Code>InternalError</Code></Error>"),
        (502, ""),
        (504, ""),
        (429, "<Error><Code>SlowDown</Code></Error>"),
        (408, "<Error><Code>RequestTimeout</Code></Error>"),
    ];
    for (code, body) in cases {
        for (name, op, method, api, base_requests) in OPS {
            let t = FaultTransport::new(vec![
                on(method, status(code, body)),
                on(method, status(code, body)),
            ]);
            let store = store_with(fast_config(false), &t);
            op(&store).unwrap_or_else(|e| panic!("{name} after 2x {code}: {e}"));
            let counts = store.request_counter().snapshot();
            assert_eq!(counts.retries(), 2, "{name}/{code}: retries");
            assert_eq!(counts.get(api), base_requests + 2, "{name}/{code}");
        }
    }
}

#[test]
fn copy_object_200_with_transient_error_body_is_retried() {
    for code in [
        "InternalError",
        "SlowDown",
        "ServiceUnavailable",
        "RequestTimeout",
    ] {
        let body: &'static str = Box::leak(
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><Code>{code}</Code><Message>We encountered an internal error.</Message></Error>"
            )
            .into_boxed_str(),
        );
        let t = FaultTransport::new(vec![
            on("PUT", status(200, body)),
            on("PUT", status(200, body)),
        ]);
        let store = store_with(fast_config(true), &t);
        op_copy(&store).unwrap_or_else(|e| panic!("copy after 2x 200 {code}: {e}"));
        let counts = store.request_counter().snapshot();
        assert_eq!(counts.retries(), 2, "{code}");
        assert_eq!(counts.get(S3Api::CopyObject), 3, "{code}");
    }
}

#[test]
fn copy_object_200_with_permanent_error_body_fails_at_once() {
    let dst = hash_data(OBJECT_BODY);
    let no_such_key =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>NoSuchKey</Code></Error>";
    let t = FaultTransport::always(status(200, no_such_key));
    let store = store_with(fast_config(true), &t);
    assert!(matches!(
        store.copy_object("src-bkt", "d/gone", &dst),
        Err(BlobError::NotFound(id)) if id == dst
    ));
    let counts = store.request_counter().snapshot();
    assert_eq!(counts.retries(), 0);
    assert_eq!(counts.get(S3Api::CopyObject), 1);

    let t = FaultTransport::always(status(200, "<Error><Code>AccessDenied</Code></Error>"));
    let store = store_with(fast_config(true), &t);
    assert!(matches!(
        store.copy_object("src-bkt", "d/src", &dst),
        Err(BlobError::HttpStatus { status: 200, .. })
    ));
    assert_eq!(store.request_counter().snapshot().retries(), 0);
    assert_eq!(t.sent().len(), 1);
}

#[test]
fn transient_200_error_body_is_not_retried_for_other_apis() {
    // A GET whose object happens to contain an S3-error-looking document is data, not an error.
    let t = FaultTransport::new(vec![on(
        "GET",
        status(200, "<Error><Code>InternalError</Code></Error>"),
    )]);
    let store = store_with(fast_config(true), &t);
    assert_eq!(
        store.get(&hash_data(OBJECT_BODY)).expect("get"),
        b"<Error><Code>InternalError</Code></Error>"
    );
    assert_eq!(store.request_counter().snapshot().retries(), 0);
}

#[test]
fn delete_objects_retries_a_whole_request_error_but_not_per_key_errors() {
    let objects = vec![("d/a".to_owned(), Some("v1".to_owned()))];

    let t = FaultTransport::new(vec![on(
        "POST",
        status(
            200,
            "<?xml version=\"1.0\"?><Error><Code>SlowDown</Code></Error>",
        ),
    )]);
    let store = store_with(fast_config(true), &t);
    store
        .delete_objects(&objects)
        .expect("delete_objects after a 200 SlowDown");
    let counts = store.request_counter().snapshot();
    assert_eq!(counts.retries(), 1);
    assert_eq!(counts.get(S3Api::DeleteObjects), 2);

    // A per-key error inside <DeleteResult> is reported, not retried.
    let t = FaultTransport::always(status(
        200,
        "<DeleteResult><Error><Key>d/a</Key><Code>InternalError</Code></Error></DeleteResult>",
    ));
    let store = store_with(fast_config(true), &t);
    assert!(matches!(
        store.delete_objects(&objects),
        Err(BlobError::HttpStatus { status: 200, .. })
    ));
    assert_eq!(store.request_counter().snapshot().retries(), 0);
    assert_eq!(t.sent().len(), 1);
}

// ---------------------------------------------------------------------------
// Fail fast
// ---------------------------------------------------------------------------

#[test]
fn permanent_errors_fail_on_the_first_attempt() {
    let statuses: [(u16, &str); 8] = [
        (400, "<Error><Code>InvalidArgument</Code></Error>"),
        (401, ""),
        (403, "<Error><Code>AccessDenied</Code></Error>"),
        (405, ""),
        (409, "<Error><Code>OperationAborted</Code></Error>"),
        (412, "<Error><Code>PreconditionFailed</Code></Error>"),
        (416, ""),
        (501, "<Error><Code>NotImplemented</Code></Error>"),
    ];
    for (code, body) in statuses {
        let t = FaultTransport::always(status(code, body));
        let store = store_with(fast_config(false), &t);
        assert!(
            matches!(
                store.get(&hash_data(OBJECT_BODY)),
                Err(BlobError::HttpStatus { status, .. }) if status == code
            ),
            "GET {code}"
        );
        assert_eq!(t.sent().len(), 1, "{code} is not retried");
        assert_eq!(store.request_counter().snapshot().retries(), 0);
    }

    // 404 maps to NotFound without a retry.
    let t = FaultTransport::always(status(404, "<Error><Code>NoSuchKey</Code></Error>"));
    let store = store_with(fast_config(false), &t);
    let id = hash_data(OBJECT_BODY);
    assert!(matches!(store.get(&id), Err(BlobError::NotFound(x)) if x == id));
    assert_eq!(t.sent().len(), 1);

    let kinds = [
        io::ErrorKind::ConnectionRefused,
        io::ErrorKind::TimedOut,
        io::ErrorKind::WouldBlock,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::Other,
    ];
    for kind in kinds {
        let t = FaultTransport::always(io_err(kind));
        let store = store_with(fast_config(false), &t);
        let err = store.get(&id).expect_err("must fail");
        assert!(
            matches!(&err, BlobError::Io(e) if e.kind() == kind),
            "{kind:?}: {err}"
        );
        assert_eq!(t.sent().len(), 1, "{kind:?} is not retried");
        assert_eq!(store.request_counter().snapshot().retries(), 0);
    }
}

#[test]
fn max_retries_zero_disables_retries() {
    let id = hash_data(OBJECT_BODY);
    let t = FaultTransport::always(status(503, "<Error><Code>SlowDown</Code></Error>"));
    let store = store_with(fast_config(false).with_max_retries(0), &t);
    assert!(matches!(
        store.get(&id),
        Err(BlobError::HttpStatus { status: 503, .. })
    ));
    assert_eq!(t.sent().len(), 1);

    let t = FaultTransport::always(io_err(io::ErrorKind::ConnectionReset));
    let store = store_with(fast_config(false).with_max_retries(0), &t);
    assert!(
        matches!(store.get(&id), Err(BlobError::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset)
    );
    assert_eq!(t.sent().len(), 1);
    assert_eq!(store.request_counter().snapshot().retries(), 0);
}

#[test]
fn exhausted_retries_return_the_last_failure() {
    let id = hash_data(OBJECT_BODY);
    let t = FaultTransport::always(status(503, "<Error><Code>SlowDown</Code></Error>"));
    let store = store_with(fast_config(false).with_max_retries(3), &t);
    let err = store.get(&id).expect_err("503 forever");
    assert!(
        matches!(&err, BlobError::HttpStatus { status: 503, message } if message.contains("SlowDown")),
        "{err}"
    );
    assert_eq!(t.sent().len(), 4, "1 + max_retries attempts");
    assert_eq!(store.request_counter().snapshot().retries(), 3);

    let t = FaultTransport::always(io_err(io::ErrorKind::ConnectionReset));
    let store = store_with(fast_config(false).with_max_retries(3), &t);
    assert!(
        matches!(store.get(&id), Err(BlobError::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset)
    );
    assert_eq!(t.sent().len(), 4);

    // Default policy: 5 retries, 6 attempts.
    let t = FaultTransport::always(io_err(io::ErrorKind::UnexpectedEof));
    let store = store_with(fast_config(false), &t);
    assert!(store.get(&id).is_err());
    assert_eq!(t.sent().len(), 6);
    assert_eq!(store.request_counter().snapshot().retries(), 5);
}

#[test]
fn a_permanent_error_after_a_transient_one_stops_retrying() {
    let id = hash_data(OBJECT_BODY);
    let t = FaultTransport::new(vec![
        on("GET", io_err(io::ErrorKind::ConnectionReset)),
        on(
            "GET",
            status(403, "<Error><Code>AccessDenied</Code></Error>"),
        ),
    ]);
    let store = store_with(fast_config(false), &t);
    assert!(matches!(
        store.get(&id),
        Err(BlobError::HttpStatus { status: 403, .. })
    ));
    assert_eq!(t.sent().len(), 2);
    assert_eq!(store.request_counter().snapshot().retries(), 1);
}

// ---------------------------------------------------------------------------
// Backoff
// ---------------------------------------------------------------------------

#[test]
fn retry_after_is_honoured_and_clamped_to_the_max_delay() {
    let id = hash_data(OBJECT_BODY);
    let slow_down = || {
        Outcome::Respond(
            503,
            vec![("retry-after", "1")],
            "<Error><Code>SlowDown</Code></Error>",
        )
    };

    // Honoured: base delay is zero, so only Retry-After can make this wait a second.
    let t = FaultTransport::new(vec![on("GET", slow_down())]);
    let store = store_with(fast_config(false), &t);
    let t0 = Instant::now();
    store.get(&id).expect("get after Retry-After");
    let waited = t0.elapsed();
    assert!(
        waited >= Duration::from_millis(950),
        "waited only {waited:?}"
    );
    let sent = t.sent();
    assert_eq!(sent.len(), 2);
    // A second passed, so the retry carries a new x-amz-date and therefore a new signature.
    assert_ne!(
        header(&sent[0], "x-amz-date"),
        header(&sent[1], "x-amz-date")
    );
    assert_ne!(
        header(&sent[0], "authorization"),
        header(&sent[1], "authorization")
    );

    // Clamped: Retry-After 1 s with a 100 ms ceiling.
    let t = FaultTransport::new(vec![on("GET", slow_down()), on("GET", slow_down())]);
    let store = store_with(
        fast_config(false).with_retry_max_delay(Duration::from_millis(100)),
        &t,
    );
    let t0 = Instant::now();
    store.get(&id).expect("get after clamped Retry-After");
    let waited = t0.elapsed();
    assert!(
        waited >= Duration::from_millis(190),
        "waited only {waited:?}"
    );
    assert!(
        waited < Duration::from_millis(1900),
        "Retry-After was not clamped: {waited:?}"
    );
    assert_eq!(store.request_counter().snapshot().retries(), 2);
}

#[test]
fn backoff_stays_under_the_cap_even_with_huge_max_retries() {
    let id = hash_data(OBJECT_BODY);
    let faults = (0..40)
        .map(|_| on("GET", io_err(io::ErrorKind::ConnectionReset)))
        .collect();
    let t = FaultTransport::new(faults);
    let store = store_with(
        fast_config(false)
            .with_max_retries(u32::MAX)
            .with_retry_base_delay(Duration::from_millis(1))
            .with_retry_max_delay(Duration::from_millis(2)),
        &t,
    );
    let t0 = Instant::now();
    store.get(&id).expect("get after 40 resets");
    // 40 backoffs of at most 2 ms each (2^39 ms uncapped would never finish).
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert_eq!(store.request_counter().snapshot().retries(), 40);
}

// ---------------------------------------------------------------------------
// Answers that a retry could change
// ---------------------------------------------------------------------------

#[test]
fn versioned_delete_whose_lost_first_attempt_removed_the_version_reports_true() {
    let id = hash_data(OBJECT_BODY);
    let gone_version = || Outcome::Respond(204, vec![], "");
    let not_found = || Outcome::Respond(404, vec![], "");

    // Without a retry, "version not there and object gone" means somebody else removed it.
    let t = FaultTransport::new(vec![on("DELETE", gone_version()), on("HEAD", not_found())]);
    let store = store_with(fast_config(true), &t);
    assert!(!store.delete(&id, Some("v1")).expect("delete"));

    // After a reset, the first attempt may have been the one that removed it.
    let t = FaultTransport::new(vec![
        on("DELETE", io_err(io::ErrorKind::ConnectionReset)),
        on("DELETE", gone_version()),
        on("HEAD", not_found()),
    ]);
    let store = store_with(fast_config(true), &t);
    assert!(store.delete(&id, Some("v1")).expect("delete after reset"));
    assert_eq!(store.request_counter().snapshot().retries(), 1);

    // If another version is now current, the data-preserving VersionMismatch still stands.
    let t = FaultTransport::new(vec![
        on("DELETE", io_err(io::ErrorKind::ConnectionReset)),
        on("DELETE", gone_version()),
    ]);
    let store = store_with(fast_config(true), &t);
    assert!(matches!(
        store.delete(&id, Some("v1")),
        Err(BlobError::VersionMismatch { actual: Some(v), .. }) if v == "v-head"
    ));

    // The retried request still names only the one version.
    for req in t.sent().iter().filter(|r| r.method == "DELETE") {
        assert!(req.target.contains("versionId=v1"), "{}", req.target);
    }
}

// ---------------------------------------------------------------------------
// Observability
// ---------------------------------------------------------------------------

#[test]
fn retry_counts_survive_since_and_add_and_a_shared_counter() {
    let counter = Arc::new(S3RequestCounter::default());
    let t = FaultTransport::new(vec![
        on("GET", io_err(io::ErrorKind::ConnectionReset)),
        on(
            "PUT",
            status(500, "<Error><Code>InternalError</Code></Error>"),
        ),
        on("PUT", status(503, "<Error><Code>SlowDown</Code></Error>")),
    ]);
    let a = store_with(fast_config(false), &t).with_request_counter(counter.clone());
    let b = store_with(fast_config(false), &t).with_request_counter(counter.clone());

    let start = counter.snapshot();
    op_get(&a).unwrap();
    let mid = counter.snapshot();
    op_put(&b).unwrap();
    let end = counter.snapshot();

    let first = mid.since(&start);
    let second = end.since(&mid);
    assert_eq!(first.retries(), 1);
    assert_eq!(first.get(S3Api::GetObject), 2);
    assert_eq!(second.retries(), 2);
    assert_eq!(second.get(S3Api::PutObject), 3);
    let both = first + second;
    assert_eq!(both, end.since(&start));
    assert_eq!(both.retries(), 3);
    assert_eq!(both.total(), 5);
}

#[test]
fn retry_policy_defaults_builders_and_redacted_debug() {
    let cfg = S3Config::new(
        "http://127.0.0.1:9",
        "us-east-1",
        "b",
        "AKIA_PUBLIC",
        "TOP_SECRET",
    );
    assert_eq!(cfg.max_retries, 5);
    assert_eq!(cfg.retry_base_delay, Duration::from_millis(50));
    assert_eq!(cfg.retry_max_delay, Duration::from_secs(2));
    let aws = S3Config::aws("us-east-1", "b", "ak", "sk");
    assert_eq!(aws.max_retries, 5);

    let mut cfg = cfg
        .with_max_retries(9)
        .with_retry_base_delay(Duration::from_millis(7))
        .with_retry_max_delay(Duration::from_millis(70));
    cfg.session_token = Some("TOP_SECRET_TOKEN".into());
    assert_eq!(
        (cfg.max_retries, cfg.retry_base_delay, cfg.retry_max_delay),
        (9, Duration::from_millis(7), Duration::from_millis(70))
    );
    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("max_retries: 9"), "{dbg}");
    assert!(dbg.contains("retry_base_delay: 7ms"), "{dbg}");
    assert!(dbg.contains("retry_max_delay: 70ms"), "{dbg}");
    assert!(!dbg.contains("TOP_SECRET"), "{dbg}");
    assert!(!dbg.contains("AKIA_PUBLIC"), "{dbg}");
}

// ---------------------------------------------------------------------------
// Real sockets: loopback server that kills the first connections
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum ConnFate {
    /// Close once the whole request has arrived, without reading it: the unread bytes make
    /// the kernel answer with RST, so the client sees a reset (or EOF).
    ResetUnread,
    /// Read the request, then close without a response: EOF before the status line.
    CloseSilently,
    /// Read the request, send headers promising more body than follows, close.
    TruncateBody,
    /// Read the request and answer 200 (the body of a GET is [`OBJECT_BODY`]).
    Serve,
}

/// Loopback HTTP server on port 0 that gives each accepted connection the next fate. Dropping
/// it stops and joins the thread.
struct FlakyServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<Vec<u8>>>>,
    thread: Option<JoinHandle<()>>,
}

impl FlakyServer {
    fn start(fates: Vec<ConnFate>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let thread = {
            let stop = stop.clone();
            let requests = requests.clone();
            thread::spawn(move || {
                let mut fates = fates.into_iter();
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    let fate = fates.next().unwrap_or(ConnFate::CloseSilently);
                    let _ = handle(conn, fate, &requests);
                }
            })
        };
        Self {
            addr,
            stop,
            requests,
            thread: Some(thread),
        }
    }

    fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn requests(&self) -> Vec<Vec<u8>> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for FlakyServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Wait (via `peek`) until a whole request — headers plus `Content-Length` body — has arrived
/// and return its length, without consuming it.
fn peek_request_len(conn: &TcpStream) -> io::Result<usize> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = conn.peek(&mut buf)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let seen = &buf[..n];
        if let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&seen[..end]).to_ascii_lowercase();
            let body_len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let total = end + 4 + body_len;
            if n >= total {
                return Ok(total);
            }
        }
        if Instant::now() > deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn handle(mut conn: TcpStream, fate: ConnFate, requests: &Mutex<Vec<Vec<u8>>>) -> io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(10)))?;
    let len = peek_request_len(&conn)?;
    if let ConnFate::ResetUnread = fate {
        // Record what arrived before dropping the socket unread so the client
        // cannot observe RST and inspect `server.requests()` before recording.
        let mut buf = vec![0u8; len];
        let n = conn.peek(&mut buf)?;
        buf.truncate(n);
        requests.lock().unwrap().push(buf);
        drop(conn);
        return Ok(());
    }
    let mut req = vec![0u8; len];
    conn.read_exact(&mut req)?;
    let is_get = req.starts_with(b"GET ");
    // Record the received request before writing the response or closing so the
    // TCP response/EOF establishes happens-before for `server.requests()`.
    requests.lock().unwrap().push(req);
    match fate {
        ConnFate::ResetUnread => unreachable!(),
        ConnFate::CloseSilently => {}
        ConnFate::TruncateBody => {
            conn.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\npartial",
            )?;
        }
        ConnFate::Serve => {
            let body: &[u8] = if is_get { OBJECT_BODY } else { b"" };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"e-real\"\r\nx-amz-version-id: v-real\r\nConnection: close\r\n\r\n",
                body.len()
            );
            conn.write_all(head.as_bytes())?;
            conn.write_all(body)?;
        }
    }
    conn.flush()?;
    let _ = conn.shutdown(std::net::Shutdown::Both);
    Ok(())
}

#[test]
fn plain_http_transport_recovers_from_killed_loopback_connections() {
    use ConnFate::*;
    let server = FlakyServer::start(vec![
        // put: reset, truncated response, success.
        ResetUnread,
        TruncateBody,
        Serve,
        // get: reset, closed before any response, success.
        ResetUnread,
        CloseSilently,
        Serve,
    ]);
    let mut cfg = S3Config::new(
        server.endpoint(),
        "us-east-1",
        "loop-bkt",
        "AKIA_LOOPBACK",
        "loopback-secret",
    )
    .with_retry_base_delay(Duration::from_millis(1))
    .with_retry_max_delay(Duration::from_millis(10));
    cfg.versioned = true;
    cfg.connect_timeout = Duration::from_secs(2);
    cfg.io_timeout = Duration::from_secs(10);
    let store = S3Store::new(cfg).expect("store");

    let payload = vec![0x5Au8; 32 * 1024];
    let id = hash_data(&payload);
    let meta = store
        .put(&id, &payload)
        .expect("put survives two killed connections");
    assert_eq!(meta.version_id.as_deref(), Some("v-real"));
    assert_eq!(meta.size, payload.len() as u64);

    assert_eq!(
        store.get(&id).expect("get survives two killed connections"),
        OBJECT_BODY
    );

    let counts = store.request_counter().snapshot();
    assert_eq!(counts.get(S3Api::PutObject), 3);
    assert_eq!(counts.get(S3Api::GetObject), 3);
    assert_eq!(counts.retries(), 4);

    // Every PUT attempt reached the server with the whole body.
    let requests = server.requests();
    assert_eq!(requests.len(), 6);
    for req in &requests[..3] {
        assert!(req.starts_with(b"PUT "));
        assert!(
            req.ends_with(&payload),
            "PUT attempt carried the whole body"
        );
    }
    for req in &requests[3..] {
        assert!(req.starts_with(b"GET "));
    }
}
