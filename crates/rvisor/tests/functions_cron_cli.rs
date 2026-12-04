#![forbid(unsafe_code)]

//! CLI integration tests for `rvisor function` and `rvisor cron` subcommands
//! against an in-process mock HTTP/1.1 server and (when built) live `rvisor-infra-api`.

use rvisor::json::{JsonObject, JsonValue, parse_json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

fn tempdir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-cli-fn-cron-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_cli_with_internal(
    url: &str,
    internal_url: Option<&str>,
    api_key: Option<&str>,
    args: &[&str],
) -> Output {
    let mut cmd = Command::new(rvisor_bin());
    cmd.env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_INTERNAL_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .arg("--url")
        .arg(url);
    if let Some(iurl) = internal_url {
        cmd.arg("--internal-url").arg(iurl);
    }
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    cmd.args(args);
    cmd.output().expect("execute rvisor CLI")
}

fn run_cli(url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    run_cli_with_internal(url, None, api_key, args)
}

#[derive(Clone)]
struct MockFnRev {
    revision: u64,
    queue_object_id: u64,
    image: Option<String>,
    spec_digest: Option<String>,
    created_at_unix_ms: u64,
}

#[derive(Clone)]
struct MockFnEntry {
    record: JsonObject,
    highest_revision: u64,
    revisions: BTreeMap<u64, MockFnRev>,
}

impl MockFnEntry {
    fn current_rev(&self) -> u64 {
        self.record
            .get("revision")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1)
    }

    fn public_json(&self) -> JsonValue {
        let mut obj = self.record.clone();
        obj.remove("queue_object_id");
        obj.remove("cpu_millis");
        obj.remove("memory_mib");
        let cur = self.current_rev();
        let revs = self
            .revisions
            .values()
            .map(|r| {
                let mut o = JsonObject::new();
                o.insert("revision".into(), JsonValue::from(r.revision));
                if let Some(ref img) = r.image {
                    o.insert("image".into(), JsonValue::from(img.as_str()));
                }
                if let Some(ref dig) = r.spec_digest {
                    o.insert("spec_digest".into(), JsonValue::from(dig.as_str()));
                }
                o.insert(
                    "created_at_unix_ms".into(),
                    JsonValue::from(r.created_at_unix_ms),
                );
                o.insert("current".into(), JsonValue::from(r.revision == cur));
                JsonValue::Object(o)
            })
            .collect();
        obj.insert("revisions".into(), JsonValue::Array(revs));
        JsonValue::Object(obj)
    }

    fn internal_rows(&self) -> Vec<JsonValue> {
        let cur = self.current_rev();
        let make_row = |r: &MockFnRev| {
            let mut row = self.record.clone();
            row.insert("revision".into(), JsonValue::from(r.revision));
            row.insert("queue_object_id".into(), JsonValue::from(r.queue_object_id));
            let vcpus = row.get("vcpus").and_then(JsonValue::as_f64).unwrap_or(1.0);
            let ram_mib = row
                .get("ram_mib")
                .and_then(JsonValue::as_u64)
                .unwrap_or(512);
            row.insert(
                "cpu_millis".into(),
                JsonValue::from((vcpus * 1000.0).round() as u64),
            );
            row.insert("memory_mib".into(), JsonValue::from(ram_mib));
            match &r.image {
                Some(img) => {
                    row.insert("image".into(), JsonValue::from(img.as_str()));
                }
                None => {
                    row.remove("image");
                }
            }
            match &r.spec_digest {
                Some(dig) => {
                    row.insert("spec_digest".into(), JsonValue::from(dig.as_str()));
                }
                None => {
                    row.remove("spec_digest");
                }
            }
            if r.revision != cur {
                row.insert("min_replicas".into(), JsonValue::from(0u64));
                row.insert("buffer_replicas".into(), JsonValue::from(0u64));
            }
            row.insert("shape_class".into(), JsonValue::from(0u64));
            row.insert("current".into(), JsonValue::from(r.revision == cur));
            JsonValue::Object(row)
        };
        let mut rows = Vec::with_capacity(self.revisions.len());
        if let Some(cur_rev) = self.revisions.get(&cur) {
            rows.push(make_row(cur_rev));
        }
        for r in self.revisions.values() {
            if r.revision != cur {
                rows.push(make_row(r));
            }
        }
        rows
    }

    fn status_json(&self, name: &str) -> JsonValue {
        let cur = self.current_rev();
        let revs = self
            .revisions
            .values()
            .map(|r| {
                let mut o = JsonObject::new();
                o.insert("revision".into(), JsonValue::from(r.revision));
                o.insert("current".into(), JsonValue::from(r.revision == cur));
                o.insert("desired".into(), JsonValue::from(0u64));
                o.insert("starting".into(), JsonValue::from(0u64));
                o.insert("ready".into(), JsonValue::from(0u64));
                o.insert("stopping".into(), JsonValue::from(0u64));
                o.insert("queued".into(), JsonValue::Null);
                o.insert("in_flight".into(), JsonValue::Null);
                o.insert("oldest_queued_age_ms".into(), JsonValue::Null);
                o.insert("sampled_at_unix_ms".into(), JsonValue::Null);
                JsonValue::Object(o)
            })
            .collect();
        let mut out = JsonObject::new();
        out.insert("name".into(), JsonValue::from(name));
        out.insert("revisions".into(), JsonValue::Array(revs));
        JsonValue::Object(out)
    }
}

struct MockState {
    functions: BTreeMap<String, MockFnEntry>,
    triggers: BTreeMap<String, JsonObject>,
    next_fn_id: u64,
    next_schedule_id: u64,
}

struct MockServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let state = Arc::new(Mutex::new(MockState {
            functions: BTreeMap::new(),
            triggers: BTreeMap::new(),
            next_fn_id: 1,
            next_schedule_id: 1,
        }));

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_conn(&mut stream, &state);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(stream: &mut std::net::TcpStream, state: &Arc<Mutex<MockState>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_target = parts[1];
    let path = raw_target.split('?').next().unwrap_or(raw_target);

    let mut content_len = 0usize;
    loop {
        let mut hdr = String::new();
        if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
            break;
        }
        let line = hdr.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body_bytes = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut body_bytes);
    }
    let body_str = String::from_utf8_lossy(&body_bytes);

    let (status, reason, resp_json) = route_mock(method, path, &body_str, state);
    let resp_body = resp_json.to_json_string();
    let http = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(http.as_bytes());
}

fn route_mock(
    method: &str,
    path: &str,
    body: &str,
    state: &Arc<Mutex<MockState>>,
) -> (u16, &'static str, JsonValue) {
    let mut st = state.lock().unwrap();

    if path == "/v1/functions" && method == "POST" {
        let req = parse_json(body).unwrap();
        let obj = req.as_object().unwrap();
        let name = obj.get("name").unwrap().as_str().unwrap().to_owned();
        if st.functions.contains_key(&name) {
            return err_json(409, "Conflict", "already_exists", "duplicate");
        }
        let tc = obj
            .get("target_concurrency")
            .and_then(JsonValue::as_u64)
            .unwrap_or(1);
        let mc = obj
            .get("max_concurrency")
            .and_then(JsonValue::as_u64)
            .unwrap_or(tc);
        let fn_seq = st.next_fn_id;
        st.next_fn_id += 1;
        let fn_id =
            rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_FUNC, fn_seq);
        let qid = 100 + fn_seq;
        let image = obj
            .get("image")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);
        let spec_digest = obj
            .get("spec_digest")
            .and_then(JsonValue::as_str)
            .map(ToOwned::to_owned);

        let mut rec = JsonObject::new();
        rec.insert("id".into(), JsonValue::from(fn_id.as_str()));
        rec.insert("name".into(), JsonValue::from(name.as_str()));
        rec.insert(
            "tenant_id".into(),
            JsonValue::from(
                obj.get("tenant_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1),
            ),
        );
        rec.insert("revision".into(), JsonValue::from(1u64));
        if let Some(ref img) = image {
            rec.insert("image".into(), JsonValue::from(img.as_str()));
        }
        if let Some(ref dig) = spec_digest {
            rec.insert("spec_digest".into(), JsonValue::from(dig.as_str()));
        }
        rec.insert("queue_object_id".into(), JsonValue::from(qid));
        rec.insert(
            "vcpus".into(),
            obj.get("vcpus")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(1.0f64)),
        );
        rec.insert(
            "ram_mib".into(),
            obj.get("ram_mib")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(512u64)),
        );
        rec.insert(
            "tier".into(),
            obj.get("tier")
                .cloned()
                .unwrap_or_else(|| JsonValue::from("spot")),
        );
        rec.insert(
            "runtime".into(),
            obj.get("runtime")
                .cloned()
                .unwrap_or_else(|| JsonValue::from("rvisor")),
        );
        rec.insert("target_concurrency".into(), JsonValue::from(tc));
        rec.insert("max_concurrency".into(), JsonValue::from(mc));
        rec.insert(
            "min_replicas".into(),
            obj.get("min_replicas")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(0u64)),
        );
        rec.insert(
            "max_replicas".into(),
            obj.get("max_replicas")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(16u64)),
        );
        rec.insert(
            "buffer_replicas".into(),
            obj.get("buffer_replicas")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(0u64)),
        );
        rec.insert(
            "scaleup_window_ms".into(),
            obj.get("scaleup_window_ms")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(0u64)),
        );
        rec.insert(
            "scaledown_window_ms".into(),
            obj.get("scaledown_window_ms")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(60000u64)),
        );
        rec.insert(
            "stale_after_ms".into(),
            obj.get("stale_after_ms")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(10000u64)),
        );
        if let Some(v) = obj.get("queue_age_target_ms") {
            rec.insert("queue_age_target_ms".into(), v.clone());
        }
        rec.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        rec.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        let mut revisions = BTreeMap::new();
        revisions.insert(
            1,
            MockFnRev {
                revision: 1,
                queue_object_id: qid,
                image,
                spec_digest,
                created_at_unix_ms: 1700000000000,
            },
        );
        let entry = MockFnEntry {
            record: rec,
            highest_revision: 1,
            revisions,
        };
        let out = entry.public_json();
        st.functions.insert(name, entry);
        return (201, "Created", out);
    }

    if path == "/v1/functions" && method == "GET" {
        let items = st
            .functions
            .values()
            .map(MockFnEntry::public_json)
            .collect();
        let mut out = JsonObject::new();
        out.insert("functions".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(out));
    }

    if path == "/internal/v1/functions" && method == "GET" {
        let mut items = Vec::new();
        for entry in st.functions.values() {
            items.extend(entry.internal_rows());
        }
        let mut out = JsonObject::new();
        out.insert("functions".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(out));
    }

    if let Some(rest) = path.strip_prefix("/v1/functions/") {
        if let Some(name) = rest.strip_suffix("/status")
            && method == "GET"
        {
            if let Some(entry) = st.functions.get(name) {
                return (200, "OK", entry.status_json(name));
            }
            return err_json(404, "Not Found", "not_found", "function pool not found");
        }
        if let Some(name) = rest.strip_suffix("/rollback")
            && method == "POST"
        {
            let req = parse_json(body).unwrap();
            let rev = req
                .as_object()
                .unwrap()
                .get("revision")
                .and_then(JsonValue::as_u64)
                .unwrap();
            let Some(entry) = st.functions.get_mut(name) else {
                return err_json(404, "Not Found", "not_found", "function pool not found");
            };
            let Some(target) = entry.revisions.get(&rev).cloned() else {
                return err_json(404, "Not Found", "not_found", "function revision not found");
            };
            entry.record.insert("revision".into(), JsonValue::from(rev));
            entry.record.insert(
                "queue_object_id".into(),
                JsonValue::from(target.queue_object_id),
            );
            match target.image {
                Some(ref img) => {
                    entry
                        .record
                        .insert("image".into(), JsonValue::from(img.as_str()));
                }
                None => {
                    entry.record.remove("image");
                }
            }
            match target.spec_digest {
                Some(ref dig) => {
                    entry
                        .record
                        .insert("spec_digest".into(), JsonValue::from(dig.as_str()));
                }
                None => {
                    entry.record.remove("spec_digest");
                }
            }
            return (200, "OK", entry.public_json());
        }
        if let Some((name, rev_str)) = rest.split_once("/revisions/")
            && method == "DELETE"
        {
            let rev: u64 = rev_str.parse().unwrap();
            let Some(entry) = st.functions.get_mut(name) else {
                return err_json(404, "Not Found", "not_found", "function pool not found");
            };
            if rev == entry.current_rev() {
                return err_json(
                    400,
                    "Bad Request",
                    "invalid_request",
                    "cannot retire current revision",
                );
            }
            if entry.revisions.remove(&rev).is_none() {
                return err_json(404, "Not Found", "not_found", "function revision not found");
            }
            let mut out = JsonObject::new();
            out.insert("deleted".into(), JsonValue::from(true));
            out.insert("name".into(), JsonValue::from(name));
            out.insert("revision".into(), JsonValue::from(rev));
            return (200, "OK", JsonValue::Object(out));
        }

        let name = rest;
        match method {
            "GET" => {
                if let Some(entry) = st.functions.get(name) {
                    return (200, "OK", entry.public_json());
                }
                return err_json(404, "Not Found", "not_found", "function pool not found");
            }
            "PATCH" => {
                let req = parse_json(body).unwrap();
                let patch = req.as_object().unwrap();
                let Some(entry) = st.functions.get_mut(name) else {
                    return err_json(404, "Not Found", "not_found", "function pool not found");
                };
                let old_image = entry
                    .record
                    .get("image")
                    .and_then(JsonValue::as_str)
                    .map(ToOwned::to_owned);
                let old_digest = entry
                    .record
                    .get("spec_digest")
                    .and_then(JsonValue::as_str)
                    .map(ToOwned::to_owned);
                let old_qid = entry
                    .record
                    .get("queue_object_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(100);

                let mut cand = entry.record.clone();
                for (k, v) in patch {
                    if k == "expected_revision" {
                        continue;
                    }
                    if v.is_null() {
                        cand.remove(k);
                    } else {
                        cand.insert(k.clone(), v.clone());
                    }
                }
                let new_image = cand
                    .get("image")
                    .and_then(JsonValue::as_str)
                    .map(ToOwned::to_owned);
                let new_digest = cand
                    .get("spec_digest")
                    .and_then(JsonValue::as_str)
                    .map(ToOwned::to_owned);
                let creates_rev = new_image != old_image || new_digest != old_digest;
                if let Some(exp) = patch.get("expected_revision").and_then(JsonValue::as_u64) {
                    let next_rev = entry.highest_revision + 1;
                    if !creates_rev {
                        return err_json(
                            409,
                            "Conflict",
                            "revision_conflict",
                            &format!(
                                "expected new revision {exp}, but patch does not create a new revision"
                            ),
                        );
                    }
                    if exp != next_rev {
                        return err_json(
                            409,
                            "Conflict",
                            "revision_conflict",
                            &format!(
                                "expected new revision {exp}, but next revision is {next_rev}"
                            ),
                        );
                    }
                }
                if creates_rev {
                    let new_rev = entry.highest_revision + 1;
                    entry.highest_revision = new_rev;
                    let new_qid = old_qid + 1;
                    cand.insert("revision".into(), JsonValue::from(new_rev));
                    cand.insert("queue_object_id".into(), JsonValue::from(new_qid));
                    entry.revisions.insert(
                        new_rev,
                        MockFnRev {
                            revision: new_rev,
                            queue_object_id: new_qid,
                            image: new_image,
                            spec_digest: new_digest,
                            created_at_unix_ms: 1700000001000,
                        },
                    );
                }
                entry.record = cand;
                return (200, "OK", entry.public_json());
            }
            "DELETE" => {
                let Some(removed) = st.functions.remove(name) else {
                    return err_json(404, "Not Found", "not_found", "function pool not found");
                };
                let id = removed
                    .record
                    .get("id")
                    .and_then(JsonValue::as_str)
                    .unwrap_or(name);
                let mut out = JsonObject::new();
                out.insert("deleted".into(), JsonValue::from(true));
                out.insert("id".into(), JsonValue::from(id));
                return (200, "OK", JsonValue::Object(out));
            }
            _ => {}
        }
    }

    if path == "/v1/triggers/cron" && method == "POST" {
        let req = parse_json(body).unwrap();
        let obj = req.as_object().unwrap();
        let name = obj.get("name").unwrap().as_str().unwrap().to_owned();
        if st.triggers.contains_key(&name) {
            return err_json(409, "Conflict", "already_exists", "duplicate");
        }
        let sid = st.next_schedule_id;
        st.next_schedule_id += 1;
        let cron_id =
            rvisor_common::id::format_opaque_id_u64(rvisor_common::id::ID_PREFIX_CRON, sid);
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let mut rec = JsonObject::new();
        rec.insert("id".into(), JsonValue::from(cron_id.as_str()));
        rec.insert(
            "tenant_id".into(),
            JsonValue::from(
                obj.get("tenant_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1),
            ),
        );
        rec.insert("name".into(), JsonValue::from(name.as_str()));
        rec.insert("expr".into(), obj.get("expr").cloned().unwrap());
        rec.insert(
            "target_function".into(),
            obj.get("target_function")
                .cloned()
                .unwrap_or(JsonValue::Null),
        );
        rec.insert(
            "target_image".into(),
            obj.get("target_image").cloned().unwrap_or(JsonValue::Null),
        );
        rec.insert(
            "spec_digest".into(),
            obj.get("spec_digest").cloned().unwrap_or(JsonValue::Null),
        );
        rec.insert(
            "at_least_once".into(),
            JsonValue::from(
                obj.get("at_least_once")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(true),
            ),
        );
        rec.insert(
            "cancel_existing_run".into(),
            JsonValue::from(
                obj.get("cancel_existing_run")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false),
            ),
        );
        rec.insert("enabled".into(), JsonValue::from(enabled));
        rec.insert(
            "next_firing_unix_ms".into(),
            if enabled {
                JsonValue::from(1700006400000u64)
            } else {
                JsonValue::Null
            },
        );
        rec.insert("last_fired_unix_ms".into(), JsonValue::Null);
        rec.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        rec.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        st.triggers.insert(cron_id, rec.clone());
        return (201, "Created", JsonValue::Object(rec));
    }

    if (path == "/v1/triggers/cron" || path == "/internal/v1/triggers/cron") && method == "GET" {
        let items = st
            .triggers
            .values()
            .cloned()
            .map(JsonValue::Object)
            .collect();
        let mut out = JsonObject::new();
        out.insert("triggers".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(out));
    }

    if let Some(id) = path.strip_prefix("/v1/triggers/cron/") {
        match method {
            "GET" => {
                if let Some(rec) = st.triggers.get(id) {
                    return (200, "OK", JsonValue::Object(rec.clone()));
                }
                return err_json(404, "Not Found", "not_found", "cron trigger not found");
            }
            "PATCH" => {
                let req = parse_json(body).unwrap();
                let patch = req.as_object().unwrap();
                let Some(rec) = st.triggers.get_mut(id) else {
                    return err_json(404, "Not Found", "not_found", "cron trigger not found");
                };
                for (k, v) in patch {
                    rec.insert(k.clone(), v.clone());
                }
                let enabled = rec
                    .get("enabled")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(true);
                rec.insert(
                    "next_firing_unix_ms".into(),
                    if enabled {
                        JsonValue::from(1700009000000u64)
                    } else {
                        JsonValue::Null
                    },
                );
                return (200, "OK", JsonValue::Object(rec.clone()));
            }
            "DELETE" => {
                if st.triggers.remove(id).is_none() {
                    return err_json(404, "Not Found", "not_found", "cron trigger not found");
                }
                let mut out = JsonObject::new();
                out.insert("deleted".into(), JsonValue::from(true));
                out.insert("id".into(), JsonValue::from(id));
                return (200, "OK", JsonValue::Object(out));
            }
            _ => {}
        }
    }

    err_json(404, "Not Found", "not_found", "unknown route")
}

fn err_json(
    status: u16,
    reason: &'static str,
    code: &str,
    msg: &str,
) -> (u16, &'static str, JsonValue) {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(msg));
    (status, reason, JsonValue::Object(obj))
}

#[test]
fn cli_function_and_cron_crud_against_mock() {
    let srv = MockServer::start();
    let url = srv.url();
    let key = Some("mock-key");

    // Help output mentions new subcommands and flags.
    let help_fn = Command::new(rvisor_bin())
        .args(["function", "--help"])
        .output()
        .unwrap();
    assert!(help_fn.status.success());
    let help_fn_out = String::from_utf8_lossy(&help_fn.stdout);
    assert!(help_fn_out.contains("rvisor function create"));
    assert!(help_fn_out.contains("rvisor function status"));
    assert!(help_fn_out.contains("rvisor function rollback"));
    assert!(help_fn_out.contains("rvisor function retire"));
    assert!(help_fn_out.contains("--max-concurrency"));
    assert!(help_fn_out.contains("--expected-revision"));

    let help_cron = Command::new(rvisor_bin())
        .args(["cron", "--help"])
        .output()
        .unwrap();
    assert!(help_cron.status.success());
    assert!(String::from_utf8_lossy(&help_cron.stdout).contains("rvisor cron create"));

    // Function create with --max-concurrency -> ls -> status -> update (+conflict) -> rollback -> retire -> rm -> 404
    let r = run_cli(
        &url,
        key,
        &[
            "--json",
            "function",
            "create",
            "infer",
            "--image",
            "registry.local/infer:v1",
            "--target-concurrency",
            "2",
            "--max-concurrency",
            "6",
            "--queue-age-target",
            "250ms",
        ],
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let v = parse_json(std::str::from_utf8(&r.stdout).unwrap().trim()).unwrap();
    let fn_id = v.get("id").and_then(JsonValue::as_str).unwrap().to_owned();
    assert!(fn_id.starts_with("func-"), "unexpected id: {fn_id}");
    assert_eq!(v.get("name").and_then(JsonValue::as_str), Some("infer"));
    assert_eq!(v.get("revision").and_then(JsonValue::as_u64), Some(1));
    assert_eq!(
        v.get("max_concurrency").and_then(JsonValue::as_u64),
        Some(6)
    );
    assert_eq!(
        v.get("queue_age_target_ms").and_then(JsonValue::as_u64),
        Some(250)
    );

    let r_ls = run_cli(&url, key, &["function", "ls"]);
    assert!(r_ls.status.success());
    let ls_out = String::from_utf8_lossy(&r_ls.stdout);
    assert!(ls_out.contains("NAME") && ls_out.contains("REV") && ls_out.contains("infer"));

    let r_status_tbl = run_cli(&url, key, &["function", "status", "infer"]);
    assert!(
        r_status_tbl.status.success(),
        "{}",
        String::from_utf8_lossy(&r_status_tbl.stderr)
    );
    let st_out = String::from_utf8_lossy(&r_status_tbl.stdout);
    assert!(st_out.contains("REV") && st_out.contains("READY") && st_out.contains("true"));

    let r_status_json = run_cli(&url, key, &["--json", "function", "status", "infer"]);
    assert!(r_status_json.status.success());
    let st_v = parse_json(std::str::from_utf8(&r_status_json.stdout).unwrap().trim()).unwrap();
    assert_eq!(st_v.get("name").and_then(JsonValue::as_str), Some("infer"));
    assert_eq!(
        st_v.get("revisions")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        1
    );

    // Wrong --expected-revision returns EXIT_ERROR (1) with revision conflict message.
    let r_conflict = run_cli(
        &url,
        key,
        &[
            "function",
            "update",
            "infer",
            "--image",
            "registry.local/infer:v2",
            "--expected-revision",
            "9",
        ],
    );
    assert_eq!(r_conflict.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&r_conflict.stderr).contains("revision conflict"));

    // Matching --expected-revision creates rev 2 and updates max_concurrency.
    let r_upd = run_cli(
        &url,
        key,
        &[
            "--json",
            "function",
            "update",
            "infer",
            "--image",
            "registry.local/infer:v2",
            "--max-concurrency",
            "10",
            "--min-replicas",
            "2",
            "--max-replicas",
            "32",
            "--clear-queue-age-target-ms",
            "--expected-revision",
            "2",
        ],
    );
    assert!(
        r_upd.status.success(),
        "{}",
        String::from_utf8_lossy(&r_upd.stderr)
    );
    let v_upd = parse_json(std::str::from_utf8(&r_upd.stdout).unwrap().trim()).unwrap();
    assert_eq!(v_upd.get("revision").and_then(JsonValue::as_u64), Some(2));
    assert_eq!(
        v_upd.get("max_concurrency").and_then(JsonValue::as_u64),
        Some(10)
    );
    assert_eq!(
        v_upd.get("min_replicas").and_then(JsonValue::as_u64),
        Some(2)
    );
    assert!(v_upd.get("queue_age_target_ms").is_none());

    // Internal-ls now returns both revisions, current first then remaining ascending.
    let r_int = run_cli(&url, key, &["--json", "function", "internal-ls"]);
    assert!(r_int.status.success());
    let v_int = parse_json(std::str::from_utf8(&r_int.stdout).unwrap().trim()).unwrap();
    let int_items = v_int
        .get("functions")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert_eq!(int_items.len(), 2);
    assert_eq!(
        int_items[0].get("revision").and_then(JsonValue::as_u64),
        Some(2)
    );
    assert_eq!(
        int_items[0].get("current").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        int_items[1].get("revision").and_then(JsonValue::as_u64),
        Some(1)
    );
    assert_eq!(
        int_items[1].get("current").and_then(JsonValue::as_bool),
        Some(false)
    );

    // Help text documents that --json prints fields known to this CLI.
    let r_help = run_cli(&url, key, &["function", "--help"]);
    assert!(r_help.status.success());
    assert!(
        String::from_utf8_lossy(&r_help.stdout).contains("fields known to this CLI"),
        "{}",
        String::from_utf8_lossy(&r_help.stdout)
    );

    // --tenant-id 0 is accepted by the CLI on function routes.
    let r_ls_t0 = run_cli(&url, key, &["--json", "function", "ls", "--tenant-id", "0"]);
    assert!(
        r_ls_t0.status.success(),
        "{}",
        String::from_utf8_lossy(&r_ls_t0.stderr)
    );

    // Rollback missing --to -> EXIT_USAGE (2).
    let r_rb_usage = run_cli(&url, key, &["function", "rollback", "infer"]);
    assert_eq!(r_rb_usage.status.code(), Some(2));

    // Rollback to rev 1 -> succeeds and switches revision back to 1.
    let r_rb = run_cli(
        &url,
        key,
        &["--json", "function", "rollback", "infer", "--to", "1"],
    );
    assert!(
        r_rb.status.success(),
        "{}",
        String::from_utf8_lossy(&r_rb.stderr)
    );
    let v_rb = parse_json(std::str::from_utf8(&r_rb.stdout).unwrap().trim()).unwrap();
    assert_eq!(v_rb.get("revision").and_then(JsonValue::as_u64), Some(1));

    // Retire non-current rev 2.
    let r_ret = run_cli(&url, key, &["function", "retire", "infer", "2"]);
    assert!(
        r_ret.status.success(),
        "{}",
        String::from_utf8_lossy(&r_ret.stderr)
    );
    assert!(String::from_utf8_lossy(&r_ret.stdout).contains("retired function infer revision 2"));

    let r_rm = run_cli(&url, key, &["function", "rm", "infer"]);
    assert!(r_rm.status.success());
    assert!(String::from_utf8_lossy(&r_rm.stdout).contains(&format!("deleted function {fn_id}")));

    // 404 maps to EXIT_NOT_FOUND (3)
    let r_404 = run_cli(&url, key, &["function", "get", "infer"]);
    assert_eq!(r_404.status.code(), Some(3));

    // Cron create -> ls -> internal-ls -> get -> update -> rm -> 404
    let c = run_cli(
        &url,
        key,
        &[
            "--json",
            "cron",
            "create",
            "nightly",
            "--expr",
            "0 2 * * *",
            "--target-function",
            "backup-fn",
        ],
    );
    assert!(c.status.success(), "{}", String::from_utf8_lossy(&c.stderr));
    let vc = parse_json(std::str::from_utf8(&c.stdout).unwrap().trim()).unwrap();
    let cron_id = vc.get("id").and_then(JsonValue::as_str).unwrap().to_owned();
    assert!(
        cron_id.starts_with("cron-"),
        "unexpected cron id: {cron_id}"
    );
    assert_eq!(vc.get("name").and_then(JsonValue::as_str), Some("nightly"));
    assert_eq!(vc.get("enabled").and_then(JsonValue::as_bool), Some(true));

    let c_ls = run_cli(&url, key, &["cron", "ls"]);
    assert!(c_ls.status.success());
    assert!(String::from_utf8_lossy(&c_ls.stdout).contains("nightly"));

    let c_upd = run_cli(
        &url,
        key,
        &[
            "--json",
            "cron",
            "update",
            &cron_id,
            "--expr",
            "*/15 * * * *",
            "--no-at-least-once",
            "--cancel-existing-run",
            "--disabled",
        ],
    );
    assert!(
        c_upd.status.success(),
        "{}",
        String::from_utf8_lossy(&c_upd.stderr)
    );
    let vc_upd = parse_json(std::str::from_utf8(&c_upd.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        vc_upd.get("expr").and_then(JsonValue::as_str),
        Some("*/15 * * * *")
    );
    assert_eq!(
        vc_upd.get("at_least_once").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(
        vc_upd
            .get("cancel_existing_run")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert!(vc_upd.get("next_firing_unix_ms").unwrap().is_null());

    let c_rm = run_cli(&url, key, &["cron", "rm", &cron_id]);
    assert!(c_rm.status.success());
    assert!(
        String::from_utf8_lossy(&c_rm.stdout).contains(&format!("deleted cron trigger {cron_id}"))
    );

    let c_404 = run_cli(&url, key, &["cron", "get", &cron_id]);
    assert_eq!(c_404.status.code(), Some(3));
}

struct LiveApi {
    child: Child,
    http_url: String,
    internal_url: String,
    _dir: tempfile::TempDir,
}

impl Drop for LiveApi {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn api_bin() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let profile = exe.ancestors().find(|p| {
        matches!(
            p.file_name().and_then(|s| s.to_str()),
            Some("debug" | "release")
        )
    })?;
    let bin = profile.join("rvisor-infra-api");
    bin.is_file().then_some(bin)
}

#[test]
fn cli_function_and_cron_against_live_api_if_built() {
    let Some(bin) = api_bin() else {
        eprintln!("skipping live CLI test: build `rvisor-infra-api` first");
        return;
    };
    let admin_key = "cli-live-fn-cron-admin";
    let dir = tempdir("live");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
    ])
    .arg("--state-dir")
    .arg(dir.path().join("state"))
    .args(["--api-key", admin_key, "--ready-timeout-ms", "200"])
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
        internal_url: String::new(),
        _dir: dir,
    };
    let stdout = api.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    while api.http_url.is_empty() || api.internal_url.is_empty() {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening= and internal_listen=");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
        } else if let Some(addr) = line.strip_prefix("internal_listen=") {
            api.internal_url = format!("http://{addr}");
        }
    }

    let r = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json",
            "function",
            "create",
            "live-fn",
            "--image",
            "registry.local/live:v1",
            "--target-concurrency",
            "2",
            "--max-concurrency",
            "6",
        ],
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));

    let r_st = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "status", "live-fn"],
    );
    assert!(
        r_st.status.success(),
        "{}",
        String::from_utf8_lossy(&r_st.stderr)
    );
    let st_v = parse_json(std::str::from_utf8(&r_st.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        st_v.get("name").and_then(JsonValue::as_str),
        Some("live-fn")
    );

    let r_v2 = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json",
            "function",
            "update",
            "live-fn",
            "--image",
            "registry.local/live:v2",
            "--expected-revision",
            "1",
        ],
    );
    assert!(
        r_v2.status.success(),
        "{}",
        String::from_utf8_lossy(&r_v2.stderr)
    );

    let r_rb = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "rollback", "live-fn", "--to", "1"],
    );
    assert!(
        r_rb.status.success(),
        "{}",
        String::from_utf8_lossy(&r_rb.stderr)
    );

    let r_ret = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "retire", "live-fn", "2"],
    );
    assert!(
        r_ret.status.success(),
        "{}",
        String::from_utf8_lossy(&r_ret.stderr)
    );

    let r_int = run_cli_with_internal(
        &api.http_url,
        Some(&api.internal_url),
        Some(admin_key),
        &["--json", "function", "ls", "--internal"],
    );
    assert!(r_int.status.success());
    assert!(String::from_utf8_lossy(&r_int.stdout).contains("live-fn"));

    // Default admin tenant_id=1 works end-to-end via CLI --tenant-id 1 (#2906 unified tenancy).
    let r_t1_ls = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "ls", "--tenant-id", "1"],
    );
    assert!(
        r_t1_ls.status.success(),
        "{}",
        String::from_utf8_lossy(&r_t1_ls.stderr)
    );
    assert!(String::from_utf8_lossy(&r_t1_ls.stdout).contains("live-fn"));
    let r_t1_get = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "get", "live-fn", "--tenant-id", "1"],
    );
    assert!(
        r_t1_get.status.success(),
        "{}",
        String::from_utf8_lossy(&r_t1_get.stderr)
    );

    let c = run_cli(
        &api.http_url,
        Some(admin_key),
        &[
            "--json",
            "cron",
            "create",
            "live-cron",
            "--expr",
            "*/5 * * * *",
            "--target-function",
            "live-fn",
        ],
    );
    assert!(c.status.success(), "{}", String::from_utf8_lossy(&c.stderr));
    let vc = parse_json(std::str::from_utf8(&c.stdout).unwrap().trim()).unwrap();
    let live_cron_id = vc.get("id").and_then(JsonValue::as_str).unwrap().to_owned();
    assert!(
        vc.get("next_firing_unix_ms")
            .and_then(JsonValue::as_u64)
            .is_some()
    );

    assert!(
        run_cli(
            &api.http_url,
            Some(admin_key),
            &["cron", "rm", &live_cron_id]
        )
        .status
        .success()
    );
    assert!(
        run_cli(
            &api.http_url,
            Some(admin_key),
            &["function", "rm", "live-fn"]
        )
        .status
        .success()
    );
}
