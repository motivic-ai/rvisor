#![forbid(unsafe_code)]

//! CLI integration tests for `rvisor function` and `rvisor cron` subcommands
//! against an in-process mock HTTP/1.1 server and (when built) live `rvisor-infra-api`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rvisor_sdk::{JsonObject, JsonValue, parse_json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-cli-fn-cron-{label}-{}-{}",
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

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

fn run_cli(url: &str, api_key: Option<&str>, args: &[&str]) -> Output {
    let mut cmd = Command::new(rvisor_bin());
    cmd.env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_GATEWAY_URL")
        .env_remove("RVISOR_PLATFORM_GATEWAY_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_RPC_URL")
        .arg("--url")
        .arg(url);
    if let Some(key) = api_key {
        cmd.arg("--api-key").arg(key);
    }
    cmd.args(args);
    cmd.output().expect("execute rvisor CLI")
}

struct MockState {
    functions: BTreeMap<String, JsonObject>,
    triggers: BTreeMap<String, JsonObject>,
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
        let mut rec = JsonObject::new();
        rec.insert("name".into(), JsonValue::from(name.as_str()));
        rec.insert(
            "tenant_id".into(),
            JsonValue::from(
                obj.get("tenant_id")
                    .and_then(JsonValue::as_u64)
                    .unwrap_or(1),
            ),
        );
        if let Some(v) = obj.get("image") {
            rec.insert("image".into(), v.clone());
        }
        if let Some(v) = obj.get("spec_digest") {
            rec.insert("spec_digest".into(), v.clone());
        }
        rec.insert(
            "queue_object_id".into(),
            obj.get("queue_object_id").cloned().unwrap(),
        );
        rec.insert(
            "shape_class".into(),
            obj.get("shape_class")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(0u64)),
        );
        rec.insert(
            "cpu_millis".into(),
            obj.get("cpu_millis")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(1000u64)),
        );
        rec.insert(
            "memory_mib".into(),
            obj.get("memory_mib")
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
        rec.insert(
            "target_concurrency".into(),
            obj.get("target_concurrency")
                .cloned()
                .unwrap_or_else(|| JsonValue::from(1u64)),
        );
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
        st.functions.insert(name, rec.clone());
        return (201, "Created", JsonValue::Object(rec));
    }

    if (path == "/v1/functions" || path == "/v1/internal/functions") && method == "GET" {
        let items = st
            .functions
            .values()
            .cloned()
            .map(JsonValue::Object)
            .collect();
        let mut out = JsonObject::new();
        out.insert("functions".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(out));
    }

    if let Some(name) = path.strip_prefix("/v1/functions/") {
        match method {
            "GET" => {
                if let Some(rec) = st.functions.get(name) {
                    return (200, "OK", JsonValue::Object(rec.clone()));
                }
                return err_json(404, "Not Found", "not_found", "function pool not found");
            }
            "PATCH" => {
                let req = parse_json(body).unwrap();
                let patch = req.as_object().unwrap();
                let Some(rec) = st.functions.get_mut(name) else {
                    return err_json(404, "Not Found", "not_found", "function pool not found");
                };
                for (k, v) in patch {
                    if v.is_null() {
                        rec.remove(k);
                    } else {
                        rec.insert(k.clone(), v.clone());
                    }
                }
                return (200, "OK", JsonValue::Object(rec.clone()));
            }
            "DELETE" => {
                if st.functions.remove(name).is_none() {
                    return err_json(404, "Not Found", "not_found", "function pool not found");
                }
                let mut out = JsonObject::new();
                out.insert("deleted".into(), JsonValue::from(true));
                out.insert("name".into(), JsonValue::from(name));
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
        let enabled = obj
            .get("enabled")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let mut rec = JsonObject::new();
        rec.insert("schedule_id".into(), JsonValue::from(sid));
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
            "next_firing_unix_sec".into(),
            if enabled {
                JsonValue::from(1700006400u64)
            } else {
                JsonValue::Null
            },
        );
        rec.insert("last_fired_unix_sec".into(), JsonValue::Null);
        rec.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        rec.insert(
            "updated_at_unix_ms".into(),
            JsonValue::from(1700000000000u64),
        );
        st.triggers.insert(name, rec.clone());
        return (201, "Created", JsonValue::Object(rec));
    }

    if (path == "/v1/triggers/cron" || path == "/v1/internal/triggers/cron") && method == "GET" {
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

    if let Some(name) = path.strip_prefix("/v1/triggers/cron/") {
        match method {
            "GET" => {
                if let Some(rec) = st.triggers.get(name) {
                    return (200, "OK", JsonValue::Object(rec.clone()));
                }
                return err_json(404, "Not Found", "not_found", "cron trigger not found");
            }
            "PATCH" => {
                let req = parse_json(body).unwrap();
                let patch = req.as_object().unwrap();
                let Some(rec) = st.triggers.get_mut(name) else {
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
                    "next_firing_unix_sec".into(),
                    if enabled {
                        JsonValue::from(1700009000u64)
                    } else {
                        JsonValue::Null
                    },
                );
                return (200, "OK", JsonValue::Object(rec.clone()));
            }
            "DELETE" => {
                if st.triggers.remove(name).is_none() {
                    return err_json(404, "Not Found", "not_found", "cron trigger not found");
                }
                let mut out = JsonObject::new();
                out.insert("deleted".into(), JsonValue::from(true));
                out.insert("name".into(), JsonValue::from(name));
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

    // Help output
    let help_fn = Command::new(rvisor_bin())
        .args(["function", "--help"])
        .output()
        .unwrap();
    assert!(help_fn.status.success());
    assert!(String::from_utf8_lossy(&help_fn.stdout).contains("rvisor function create"));

    let help_cron = Command::new(rvisor_bin())
        .args(["cron", "--help"])
        .output()
        .unwrap();
    assert!(help_cron.status.success());
    assert!(String::from_utf8_lossy(&help_cron.stdout).contains("rvisor cron create"));

    // Function create -> ls -> internal-ls -> get -> update -> rm -> 404
    let r = run_cli(
        &url,
        key,
        &[
            "--json",
            "function",
            "create",
            "infer",
            "--queue-object-id",
            "77",
            "--image",
            "registry.local/infer:v1",
            "--queue-age-target-ms",
            "250",
        ],
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let v = parse_json(std::str::from_utf8(&r.stdout).unwrap().trim()).unwrap();
    assert_eq!(v.get("name").and_then(JsonValue::as_str), Some("infer"));
    assert_eq!(
        v.get("queue_age_target_ms").and_then(JsonValue::as_u64),
        Some(250)
    );

    let r_ls = run_cli(&url, key, &["function", "ls"]);
    assert!(r_ls.status.success());
    let ls_out = String::from_utf8_lossy(&r_ls.stdout);
    assert!(ls_out.contains("NAME") && ls_out.contains("infer"));

    let r_int = run_cli(&url, key, &["--json", "function", "internal-ls"]);
    assert!(r_int.status.success());
    let v_int = parse_json(std::str::from_utf8(&r_int.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_int
            .get("functions")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        1
    );

    let r_upd = run_cli(
        &url,
        key,
        &[
            "--json",
            "function",
            "update",
            "infer",
            "--min-replicas",
            "2",
            "--max-replicas",
            "32",
            "--clear-queue-age-target-ms",
        ],
    );
    assert!(
        r_upd.status.success(),
        "{}",
        String::from_utf8_lossy(&r_upd.stderr)
    );
    let v_upd = parse_json(std::str::from_utf8(&r_upd.stdout).unwrap().trim()).unwrap();
    assert_eq!(
        v_upd.get("min_replicas").and_then(JsonValue::as_u64),
        Some(2)
    );
    assert!(v_upd.get("queue_age_target_ms").is_none());

    let r_rm = run_cli(&url, key, &["function", "rm", "infer"]);
    assert!(r_rm.status.success());
    assert!(String::from_utf8_lossy(&r_rm.stdout).contains("deleted function infer"));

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
            "nightly",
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
    assert!(vc_upd.get("next_firing_unix_sec").unwrap().is_null());

    let c_rm = run_cli(&url, key, &["cron", "rm", "nightly"]);
    assert!(c_rm.status.success());
    assert!(String::from_utf8_lossy(&c_rm.stdout).contains("deleted cron trigger nightly"));

    let c_404 = run_cli(&url, key, &["cron", "get", "nightly"]);
    assert_eq!(c_404.status.code(), Some(3));
}

struct LiveApi {
    child: Child,
    http_url: String,
    _dir: TempDir,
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
    let dir = TempDir::new("live");
    let mut cmd = Command::new(bin);
    cmd.args(["--listen", "127.0.0.1:0"])
        .arg("--state-dir")
        .arg(dir.0.join("state"))
        .args(["--api-key", admin_key, "--ready-timeout-ms", "200"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut api = LiveApi {
        child: cmd.spawn().expect("spawn rvisor-infra-api"),
        http_url: String::new(),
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
    loop {
        let line = rx
            .recv_timeout(Duration::from_secs(15))
            .expect("rvisor-infra-api did not report listening=");
        if let Some(addr) = line.strip_prefix("listening=") {
            api.http_url = format!("http://{addr}");
            break;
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
            "--queue-object-id",
            "99",
            "--image",
            "registry.local/live:v1",
        ],
    );
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));

    let r_int = run_cli(
        &api.http_url,
        Some(admin_key),
        &["--json", "function", "ls", "--internal"],
    );
    assert!(r_int.status.success());
    assert!(String::from_utf8_lossy(&r_int.stdout).contains("live-fn"));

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
    assert!(
        vc.get("next_firing_unix_sec")
            .and_then(JsonValue::as_u64)
            .is_some()
    );

    assert!(
        run_cli(&api.http_url, Some(admin_key), &["cron", "rm", "live-cron"])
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
