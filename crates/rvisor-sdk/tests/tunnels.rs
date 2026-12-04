#![forbid(unsafe_code)]

//! Comprehensive tests for sandbox tunnels (`/v1/sandboxes/<id>/tunnels*`):
//! - get-or-create (`201` then `200`, same id/URL/token; two clients share tunnel)
//! - conflicting exposure (`Error::TunnelConflict { current, .. }`, changes nothing)
//! - lost response on create, stop, rotate, list, and get (fresh AND reused keep-alive sockets)
//! - stop, recreate, stale handle `stop() == false` leaving new tunnel live, stale `refresh()` -> `Error::TunnelGone`
//! - `untunnel` stops whoever owns the port and is quiet when empty
//! - retried rotate rotates once, stale generation rotate is `409`, other holder `refresh()` picks up rotated token
//! - 16-tunnel limit error (`Error::TunnelLimit`)
//! - strict parsing of every malformed field & response invariant
//! - `TunnelToken` / `TunnelInfo` / `Tunnel` / `Error` never print the secret through `Debug` or `Display`

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_sdk::{
    Client, ClientConfig, DeleteTunnelResponse, Error, JobId, JsonObject, JsonValue,
    MAX_TUNNELS_PER_SANDBOX, TunnelAuth, TunnelCurrent, TunnelGenerationCurrent, TunnelInfo,
    TunnelList, TunnelToken, parse_json, validate_tunnel_id, validate_tunnel_port,
};

const TEST_JOB_ID: &str = "job-0000000000000001";

#[derive(Clone)]
struct FakeTunnelRec {
    tunnel_id: String,
    port: u16,
    url: String,
    hostname: String,
    auth: String,
    token: Option<String>,
    generation: u64,
    created_at_unix_ms: u64,
}

impl FakeTunnelRec {
    fn to_json_value(&self) -> JsonValue {
        let mut obj = JsonObject::new();
        obj.insert("tunnel_id".into(), JsonValue::from(self.tunnel_id.as_str()));
        obj.insert("port".into(), JsonValue::from(u64::from(self.port)));
        obj.insert("url".into(), JsonValue::from(self.url.as_str()));
        obj.insert("hostname".into(), JsonValue::from(self.hostname.as_str()));
        obj.insert("auth".into(), JsonValue::from(self.auth.as_str()));
        obj.insert(
            "token".into(),
            match self.token {
                Some(ref t) => JsonValue::from(t.as_str()),
                None => JsonValue::Null,
            },
        );
        obj.insert("generation".into(), JsonValue::from(self.generation));
        obj.insert(
            "created_at_unix_ms".into(),
            JsonValue::from(self.created_at_unix_ms),
        );
        JsonValue::Object(obj)
    }
}

#[derive(Default)]
struct FakeState {
    tunnels: BTreeMap<(String, u16), FakeTunnelRec>,
    requests: Vec<(String, String, u16)>,
    drop_after_act: Vec<(String, String, Option<bool>)>,
    truncate_body: Vec<(String, String)>,
    response_overrides: Vec<(String, String, u16, JsonValue)>,
    sandbox_gone: bool,
    limit_status: u16,
    limit_code: String,
    seq: u64,
}

impl FakeState {
    fn new(limit_status: u16, limit_code: &str) -> Self {
        Self {
            tunnels: BTreeMap::new(),
            requests: Vec::new(),
            drop_after_act: Vec::new(),
            truncate_body: Vec::new(),
            response_overrides: Vec::new(),
            sandbox_gone: false,
            limit_status,
            limit_code: limit_code.to_owned(),
            seq: 0,
        }
    }

    fn next_id(&mut self) -> String {
        self.seq += 1;
        format!("{:032x}", self.seq)
    }

    fn should_drop(&mut self, method: &str, target: &str, reused: bool) -> bool {
        if let Some(pos) = self.drop_after_act.iter().position(|(m, sub, req_reused)| {
            m == method && target.contains(sub.as_str()) && req_reused.is_none_or(|r| r == reused)
        }) {
            self.drop_after_act.remove(pos);
            true
        } else {
            false
        }
    }

    fn should_truncate(&mut self, method: &str, target: &str) -> bool {
        if let Some(pos) = self
            .truncate_body
            .iter()
            .position(|(m, sub)| m == method && target.contains(sub.as_str()))
        {
            self.truncate_body.remove(pos);
            true
        } else {
            false
        }
    }

    fn pop_override(&mut self, method: &str, target: &str) -> Option<(u16, JsonValue)> {
        let pos = self
            .response_overrides
            .iter()
            .position(|(m, sub, _, _)| m == method && target.contains(sub.as_str()))?;
        let (_, _, status, payload) = self.response_overrides.remove(pos);
        Some((status, payload))
    }
}

struct FakeTunnelServer {
    addr: SocketAddr,
    state: Arc<Mutex<FakeState>>,
    stop: Arc<AtomicBool>,
    accept_handle: Option<thread::JoinHandle<()>>,
    conn_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

impl FakeTunnelServer {
    fn start() -> Self {
        Self::start_with_limit(409, "too_many_tunnels")
    }

    fn start_with_limit(limit_status: u16, limit_code: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let state = Arc::new(Mutex::new(FakeState::new(limit_status, limit_code)));
        let stop = Arc::new(AtomicBool::new(false));
        let conn_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(Vec::new()));

        let state_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);
        let handles_bg = Arc::clone(&conn_handles);
        let accept_handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state_bg);
                        let stop_c = Arc::clone(&stop_bg);
                        let h = thread::spawn(move || serve_conn(stream, st, stop_c));
                        handles_bg.lock().unwrap().push(h);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            state,
            stop,
            accept_handle: Some(accept_handle),
            conn_handles,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn push_drop(&self, method: &str, path_sub: &str, require_reused: Option<bool>) {
        self.state.lock().unwrap().drop_after_act.push((
            method.to_owned(),
            path_sub.to_owned(),
            require_reused,
        ));
    }
}

impl Drop for FakeTunnelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        let handles = std::mem::take(&mut *self.conn_handles.lock().unwrap());
        for h in handles {
            let _ = h.join();
        }
    }
}

fn read_http_request(reader: &mut BufReader<TcpStream>) -> Option<(String, String, bool, Vec<u8>)> {
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) | Err(_) => return None,
        Ok(_) => {}
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();

    let mut content_length = 0usize;
    let mut keep_alive = true;
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {}
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("connection") && v.trim().eq_ignore_ascii_case("close")
            {
                keep_alive = false;
            }
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return None;
    }
    Some((method, target, keep_alive, body))
}

fn serve_conn(stream: TcpStream, state: Arc<Mutex<FakeState>>, stop: Arc<AtomicBool>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut writer = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    let mut req_count = 0usize;

    while !stop.load(Ordering::Acquire) {
        let Some((method, target, keep_alive, body)) = read_http_request(&mut reader) else {
            break;
        };
        let reused = req_count > 0;
        req_count += 1;

        let (status, reason, resp_json, drop_now, truncate_now) = {
            let mut st = state.lock().unwrap();
            let (status, reason, payload) = if let Some((s, p)) = st.pop_override(&method, &target)
            {
                (s, "OK", p)
            } else {
                dispatch_request(&mut st, &method, &target, &body)
            };
            let drop_now = st.should_drop(&method, &target, reused);
            let truncate_now = !drop_now && st.should_truncate(&method, &target);
            st.requests.push((
                method.clone(),
                target.clone(),
                if drop_now || truncate_now { 0 } else { status },
            ));
            (
                status,
                reason,
                payload.to_json_string(),
                drop_now,
                truncate_now,
            )
        };

        if drop_now {
            return;
        }

        if truncate_now {
            let bytes = resp_json.as_bytes();
            let half = (bytes.len() / 2).max(1);
            let head = format!(
                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            let _ = writer.write_all(head.as_bytes());
            let _ = writer.write_all(&bytes[..half]);
            return;
        }

        let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
        let head = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n",
            resp_json.len()
        );
        if writer.write_all(head.as_bytes()).is_err()
            || writer.write_all(resp_json.as_bytes()).is_err()
        {
            break;
        }
        if !keep_alive {
            break;
        }
    }
}

fn err_json(code: &str, msg: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(msg));
    JsonValue::Object(obj)
}

fn dispatch_request(
    st: &mut FakeState,
    method: &str,
    target: &str,
    body: &[u8],
) -> (u16, &'static str, JsonValue) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if method == "GET" && path == "/healthz" {
        let mut obj = JsonObject::new();
        obj.insert("status".into(), JsonValue::from("ok"));
        return (200, "OK", JsonValue::Object(obj));
    }

    let Some(rest) = path.strip_prefix("/v1/sandboxes/") else {
        return (404, "Not Found", err_json("not_found", "unknown path"));
    };
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 2 || parts[1] != "tunnels" {
        return (404, "Not Found", err_json("not_found", "unknown path"));
    }
    let jid = parts[0].to_owned();
    if jid != TEST_JOB_ID || st.sandbox_gone {
        return (404, "Not Found", err_json("not_found", "sandbox not found"));
    }

    if method == "GET" && parts.len() == 2 {
        let items: Vec<JsonValue> = st
            .tunnels
            .iter()
            .filter(|((k, _), _)| k == &jid)
            .map(|(_, rec)| rec.to_json_value())
            .collect();
        let mut obj = JsonObject::new();
        obj.insert("tunnels".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(obj));
    }

    if parts.len() == 3 {
        let Ok(port) = parts[2].parse::<u16>() else {
            return (400, "Bad Request", err_json("invalid_port", "invalid port"));
        };
        let key = (jid.clone(), port);

        if method == "PUT" {
            let req_auth = if body.is_empty() {
                "token".to_owned()
            } else {
                let Ok(text) = std::str::from_utf8(body) else {
                    return (
                        400,
                        "Bad Request",
                        err_json("invalid_body", "request body is not valid UTF-8"),
                    );
                };
                let Ok(val) = parse_json(text) else {
                    return (
                        400,
                        "Bad Request",
                        err_json("invalid_body", "request body is not valid JSON"),
                    );
                };
                let Some(obj) = val.as_object() else {
                    return (
                        400,
                        "Bad Request",
                        err_json("invalid_body", "request body must be a JSON object"),
                    );
                };
                match obj.get("auth") {
                    None => "token".to_owned(),
                    Some(v) => match v.as_str() {
                        Some("token") => "token".to_owned(),
                        Some("public") => "public".to_owned(),
                        _ => {
                            return (
                                400,
                                "Bad Request",
                                err_json("invalid_auth", "auth must be `token` or `public`"),
                            );
                        }
                    },
                }
            };
            if let Some(existing) = st.tunnels.get(&key) {
                if existing.auth == req_auth {
                    return (200, "OK", existing.to_json_value());
                }
                let mut cur = JsonObject::new();
                cur.insert(
                    "tunnel_id".into(),
                    JsonValue::from(existing.tunnel_id.as_str()),
                );
                cur.insert("auth".into(), JsonValue::from(existing.auth.as_str()));
                let mut err = JsonObject::new();
                err.insert("error".into(), JsonValue::from("tunnel_conflict"));
                err.insert(
                    "message".into(),
                    JsonValue::from("port already has a tunnel with a different exposure"),
                );
                err.insert("current".into(), JsonValue::Object(cur));
                return (409, "Conflict", JsonValue::Object(err));
            }

            let count = st.tunnels.keys().filter(|(k, _)| k == &jid).count();
            if count >= MAX_TUNNELS_PER_SANDBOX {
                let status = st.limit_status;
                let code = st.limit_code.clone();
                return (
                    status,
                    "Too Many Requests",
                    err_json(&code, "sandbox reached 16 tunnel limit"),
                );
            }

            let tid = st.next_id();
            let hostname = format!("{}.tunnels.rvisor.test", &tid[..12]);
            let token = if req_auth == "public" {
                None
            } else {
                Some(format!("rvt_rust_{}_g1", &tid[..12]))
            };
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let rec = FakeTunnelRec {
                tunnel_id: tid,
                port,
                url: format!("https://{hostname}"),
                hostname,
                auth: req_auth,
                token,
                generation: 1,
                created_at_unix_ms: now_ms,
            };
            let val = rec.to_json_value();
            st.tunnels.insert(key, rec);
            return (201, "Created", val);
        }

        if method == "GET" {
            return match st.tunnels.get(&key) {
                Some(existing) => (200, "OK", existing.to_json_value()),
                None => (404, "Not Found", err_json("not_found", "tunnel not found")),
            };
        }

        if method == "DELETE" {
            let mut obj = JsonObject::new();
            let req_tid = query
                .split('&')
                .find_map(|pair| pair.strip_prefix("tunnel_id="));
            let removed = match st.tunnels.get(&key) {
                None => false,
                Some(existing) => {
                    if let Some(tid) = req_tid
                        && existing.tunnel_id != tid
                    {
                        false
                    } else {
                        st.tunnels.remove(&key);
                        true
                    }
                }
            };
            obj.insert("removed".into(), JsonValue::from(removed));
            return (200, "OK", JsonValue::Object(obj));
        }
    }

    if method == "POST" && parts.len() == 4 && parts[3] == "rotate" {
        let Ok(port) = parts[2].parse::<u16>() else {
            return (400, "Bad Request", err_json("invalid_port", "invalid port"));
        };
        let key = (jid, port);
        let parsed = parse_json(std::str::from_utf8(body).unwrap_or("{}")).unwrap();
        let req_tid = parsed.get("tunnel_id").and_then(JsonValue::as_str).unwrap();
        let from_gen = parsed
            .get("from_generation")
            .and_then(JsonValue::as_u64)
            .unwrap();

        let Some(existing) = st.tunnels.get_mut(&key) else {
            return (404, "Not Found", err_json("not_found", "tunnel not found"));
        };
        if existing.tunnel_id != req_tid {
            return (404, "Not Found", err_json("not_found", "tunnel not found"));
        }
        if existing.auth != "token" {
            return (
                409,
                "Conflict",
                err_json("tunnel_not_token_auth", "cannot rotate a public tunnel"),
            );
        }
        let Some(next_gen) = from_gen.checked_add(1) else {
            return (
                400,
                "Bad Request",
                err_json("invalid_generation", "from_generation overflow"),
            );
        };
        if existing.generation == from_gen {
            existing.generation = next_gen;
            existing.token = Some(format!(
                "rvt_rust_{}_g{}",
                &existing.tunnel_id[..12],
                existing.generation
            ));
            return (200, "OK", existing.to_json_value());
        }
        if existing.generation == next_gen {
            return (200, "OK", existing.to_json_value());
        }
        let mut cur = JsonObject::new();
        cur.insert(
            "tunnel_id".into(),
            JsonValue::from(existing.tunnel_id.as_str()),
        );
        cur.insert("generation".into(), JsonValue::from(existing.generation));
        let mut err = JsonObject::new();
        err.insert(
            "error".into(),
            JsonValue::from("tunnel_generation_conflict"),
        );
        err.insert(
            "message".into(),
            JsonValue::from(format!(
                "tunnel generation is {}, expected {from_gen}",
                existing.generation
            )),
        );
        err.insert("current".into(), JsonValue::Object(cur));
        return (409, "Conflict", JsonValue::Object(err));
    }

    (
        404,
        "Not Found",
        err_json("not_found", "unknown tunnel route"),
    )
}

#[test]
fn get_or_create_returns_201_then_200_and_two_clients_share_tunnel() {
    let srv = FakeTunnelServer::start();
    let c1 = Client::connect(srv.url()).unwrap();
    let c2 = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let t1 = c1.tunnel(id, 8080, false).unwrap();
    let t2 = c1.tunnel(id, 8080, false).unwrap();
    let t_other = c2.tunnel(id, 8080, false).unwrap();

    let put_statuses: Vec<u16> = srv
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, p, _)| m == "PUT" && p.contains("/tunnels/8080"))
        .map(|(_, _, st)| *st)
        .collect();
    assert_eq!(put_statuses, vec![201, 200, 200]);

    assert_eq!(t1.tunnel_id(), t2.tunnel_id());
    assert_eq!(t1.url(), t2.url());
    assert_eq!(t1.token(), t2.token());
    assert_eq!(t1.auth(), TunnelAuth::Token);
    assert_eq!(t1.generation(), 1);
    assert!(t1.token().is_some());

    assert_eq!(t_other.tunnel_id(), t1.tunnel_id());
    assert_eq!(t_other.url(), t1.url());
    assert_eq!(t_other.token(), t1.token());

    let pub_t = c1.tunnel(id, 9090, true).unwrap();
    assert_eq!(pub_t.auth(), TunnelAuth::Public);
    assert!(pub_t.token().is_none());
    assert_eq!(c1.tunnels(id).unwrap().len(), 2);
}

#[test]
fn conflicting_exposure_returns_tunnel_conflict_with_current_and_changes_nothing() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let tok = c.tunnel(id, 8080, false).unwrap();
    let err = c.tunnel(id, 8080, true).unwrap_err();
    assert!(err.is_tunnel_conflict());
    assert_eq!(err.status_code(), Some(409));
    match err {
        Error::TunnelConflict { current, .. } => {
            assert_eq!(current.tunnel_id, tok.tunnel_id());
            assert_eq!(current.auth, TunnelAuth::Token);
        }
        other => panic!("expected Error::TunnelConflict, got {other:?}"),
    }

    let still = c.get_tunnel(id, 8080).unwrap();
    assert_eq!(still.tunnel_id, tok.tunnel_id());
    assert_eq!(still.auth, TunnelAuth::Token);
    assert_eq!(still.token.as_ref(), tok.token());
}

#[test]
fn lost_response_on_create_stop_rotate_fresh_and_reused_converges() {
    let srv = FakeTunnelServer::start();
    let id = JobId::new(0, 1);

    // 1. Fresh connections (keep_alive = false)
    let c_fresh = Client::new(ClientConfig::new(srv.url()).with_keep_alive(false)).unwrap();
    srv.push_drop("PUT", "/tunnels/8001", Some(false));
    let mut t = c_fresh.tunnel(id, 8001, false).unwrap();
    assert_eq!(t.port(), 8001);
    assert_eq!(t.generation(), 1);
    let put_statuses: Vec<u16> = srv
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, p, _)| m == "PUT" && p.contains("/tunnels/8001"))
        .map(|(_, _, st)| *st)
        .collect();
    assert_eq!(put_statuses, vec![0, 200]);

    srv.push_drop("POST", "/tunnels/8001/rotate", Some(false));
    let prev_tok = t.token().unwrap().expose().to_owned();
    t.rotate().unwrap();
    assert_eq!(t.generation(), 2);
    assert_ne!(t.token().unwrap().expose(), prev_tok);

    srv.push_drop("DELETE", "/tunnels/8001", Some(false));
    assert!(!t.stop().unwrap());
    assert!(
        !srv.state
            .lock()
            .unwrap()
            .tunnels
            .contains_key(&(TEST_JOB_ID.into(), 8001))
    );

    // 2. Reused keep-alive connections (keep_alive = true)
    let c_reused = Client::new(ClientConfig::new(srv.url()).with_keep_alive(true)).unwrap();
    assert!(c_reused.health().unwrap().is_ok());
    srv.push_drop("PUT", "/tunnels/8002", Some(true));
    let mut t2 = c_reused.tunnel(id, 8002, false).unwrap();
    assert_eq!(t2.port(), 8002);
    assert_eq!(t2.generation(), 1);

    assert!(c_reused.health().unwrap().is_ok());
    srv.push_drop("POST", "/tunnels/8002/rotate", Some(true));
    let prev_tok2 = t2.token().unwrap().expose().to_owned();
    t2.rotate().unwrap();
    assert_eq!(t2.generation(), 2);
    assert_ne!(t2.token().unwrap().expose(), prev_tok2);

    assert!(c_reused.health().unwrap().is_ok());
    srv.push_drop("GET", "/tunnels/8002", Some(true));
    assert_eq!(
        c_reused.get_tunnel(id, 8002).unwrap().tunnel_id,
        t2.tunnel_id()
    );

    assert!(c_reused.health().unwrap().is_ok());
    srv.push_drop(
        "GET",
        "/v1/sandboxes/job-0000000000000001/tunnels",
        Some(true),
    );
    assert_eq!(c_reused.tunnels(id).unwrap().len(), 1);

    assert!(c_reused.health().unwrap().is_ok());
    srv.push_drop("DELETE", "/tunnels/8002", Some(true));
    assert!(!t2.stop().unwrap());
    assert!(
        !srv.state
            .lock()
            .unwrap()
            .tunnels
            .contains_key(&(TEST_JOB_ID.into(), 8002))
    );
}

#[test]
fn stale_handle_stop_and_refresh_and_untunnel() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let mut t_old = c.tunnel(id, 8080, false).unwrap();
    let mut t_old_other = c.tunnel(id, 8080, false).unwrap();
    assert!(t_old.stop().unwrap());
    assert!(!t_old.stop().unwrap());
    let err_empty = t_old.refresh().unwrap_err();
    assert!(err_empty.is_tunnel_gone());
    match err_empty {
        Error::TunnelGone { replaced_by, .. } => assert!(replaced_by.is_none()),
        other => panic!("expected Error::TunnelGone, got {other:?}"),
    }

    // Recreate on same port -> new tunnel_id.
    let t_new = c.tunnel(id, 8080, false).unwrap();
    assert_ne!(t_new.tunnel_id(), t_old.tunnel_id());

    // Stale handle stop returns false and leaves t_new live.
    assert!(!t_old.stop().unwrap());
    assert_eq!(c.get_tunnel(id, 8080).unwrap().tunnel_id, t_new.tunnel_id());

    // Another unstopped stale handle refresh returns TunnelGone with replaced_by.
    let err_rep = t_old_other.refresh().unwrap_err();
    match err_rep {
        Error::TunnelGone { replaced_by, .. } => {
            assert_eq!(replaced_by.as_deref(), Some(t_new.tunnel_id()));
        }
        other => panic!("expected Error::TunnelGone, got {other:?}"),
    }
    // Stale handle rotate against the replaced tunnel (server 404) returns TunnelGone.
    let err_rot = t_old_other.rotate().unwrap_err();
    assert!(
        err_rot.is_tunnel_gone(),
        "expected TunnelGone, got {err_rot:?}"
    );

    // untunnel stops whoever owns the port, and is quiet when none exists.
    assert!(c.untunnel(id, 8080).unwrap());
    assert!(!c.untunnel(id, 8080).unwrap());
    assert!(c.tunnels(id).unwrap().is_empty());
}

#[test]
fn retried_rotate_stale_generation_409_and_other_holder_refresh() {
    let srv = FakeTunnelServer::start();
    let c1 = Client::connect(srv.url()).unwrap();
    let c2 = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let mut t1 = c1.tunnel(id, 8080, false).unwrap();
    let mut t2 = c2.tunnel(id, 8080, false).unwrap();
    let orig_tok = t1.token().unwrap().expose().to_owned();

    // Replaying rotate(from_generation=1) twice rotates once.
    let r1 = c1.rotate_tunnel(id, 8080, t1.tunnel_id(), 1).unwrap();
    let r2 = c1.rotate_tunnel(id, 8080, t1.tunnel_id(), 1).unwrap();
    assert_eq!(r1.generation, 2);
    assert_eq!(r2.generation, 2);
    assert_eq!(r1.token, r2.token);
    assert_ne!(r1.token.as_ref().unwrap().expose(), orig_tok);

    // Other holder picks up rotated token via refresh().
    t2.refresh().unwrap();
    assert_eq!(t2.generation(), 2);
    assert_eq!(t2.token(), r1.token.as_ref());

    // Advance to gen 3.
    t2.rotate().unwrap();
    assert_eq!(t2.generation(), 3);

    // Stale generation 1 rotate from t1 returns HTTP 409 tunnel_generation_conflict with current.
    let stale_err = t1.rotate().unwrap_err();
    assert!(stale_err.is_tunnel_generation_conflict());
    assert_eq!(stale_err.status_code(), Some(409));
    assert_eq!(stale_err.error_code(), Some("tunnel_generation_conflict"));
    match stale_err {
        Error::TunnelGenerationConflict { current, .. } => {
            assert_eq!(current.tunnel_id, t1.tunnel_id());
            assert_eq!(current.generation, 3);
        }
        other => panic!("expected Error::TunnelGenerationConflict, got {other:?}"),
    }
    assert_eq!(t1.generation(), 1);

    // t1 refreshes to gen 3.
    t1.refresh().unwrap();
    assert_eq!(t1.generation(), 3);
    assert_eq!(t1.token(), t2.token());
}

#[test]
fn limit_error_maps_to_tunnel_limit() {
    for (status, code, limit) in [
        (409, "too_many_tunnels", true),
        (429, "too_many_tunnels", false),
        (409, "tunnel_limit_exceeded", false),
        (403, "quota_exceeded", false),
    ] {
        let srv = FakeTunnelServer::start_with_limit(status, code);
        let c = Client::connect(srv.url()).unwrap();
        let id = JobId::new(0, 1);

        for i in 0..MAX_TUNNELS_PER_SANDBOX {
            c.tunnel(id, 8000 + i as u16, false).unwrap();
        }
        let err = c
            .tunnel(id, 8000 + MAX_TUNNELS_PER_SANDBOX as u16, false)
            .unwrap_err();
        assert_eq!(err.is_tunnel_limit(), limit, "{status} {code}: {err:?}");
        assert_eq!(err.status_code(), Some(status));
    }
}

#[test]
fn strict_parsing_rejects_every_malformed_field() {
    let valid_token_json = r#"{
        "tunnel_id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "port": 8080,
        "url": "https://aaaaaaaaaaaa.tunnels.rvisor.test",
        "hostname": "aaaaaaaaaaaa.tunnels.rvisor.test",
        "auth": "token",
        "token": "rvt_secret_value_12345",
        "generation": 1,
        "created_at_unix_ms": 1700000000000
    }"#;
    let base_val = parse_json(valid_token_json).unwrap();
    let parsed = TunnelInfo::from_json_value(&base_val).unwrap();
    assert_eq!(parsed.port, 8080);

    // Public tunnel with null token or omitted token succeeds.
    let mut pub_obj = base_val.as_object().unwrap().clone();
    pub_obj.insert("auth".into(), JsonValue::from("public"));
    pub_obj.insert("token".into(), JsonValue::Null);
    assert!(
        TunnelInfo::from_json_value(&JsonValue::Object(pub_obj.clone()))
            .unwrap()
            .token
            .is_none()
    );
    pub_obj.remove("token");
    assert!(
        TunnelInfo::from_json_value(&JsonValue::Object(pub_obj.clone()))
            .unwrap()
            .token
            .is_none()
    );

    // Missing each required field on token tunnel.
    for key in [
        "tunnel_id",
        "port",
        "url",
        "hostname",
        "auth",
        "token",
        "generation",
        "created_at_unix_ms",
    ] {
        let mut obj = base_val.as_object().unwrap().clone();
        obj.remove(key);
        assert!(
            TunnelInfo::from_json_value(&JsonValue::Object(obj)).is_err(),
            "missing `{key}` must fail"
        );
    }

    // Wrong types / out of range / invalid hex / bad auth / token mismatch.
    let bad_cases: Vec<(&str, JsonValue)> = vec![
        ("tunnel_id", JsonValue::from("a".repeat(31).as_str())),
        ("tunnel_id", JsonValue::from("a".repeat(33).as_str())),
        ("tunnel_id", JsonValue::from("A".repeat(32).as_str())),
        ("tunnel_id", JsonValue::from("g".repeat(32).as_str())),
        ("tunnel_id", JsonValue::from(123u64)),
        ("port", JsonValue::from(0u64)),
        ("port", JsonValue::from(65536u64)),
        ("port", JsonValue::from(true)),
        ("port", JsonValue::from("8080")),
        ("url", JsonValue::from("")),
        ("url", JsonValue::from("ftp://example.com")),
        ("url", JsonValue::from("https://")),
        ("url", JsonValue::from("https://bad host")),
        ("hostname", JsonValue::from("")),
        ("hostname", JsonValue::from("bad host")),
        ("auth", JsonValue::from("TOKEN")),
        ("auth", JsonValue::from("bearer")),
        ("auth", JsonValue::from(1u64)),
        ("token", JsonValue::Null),
        ("token", JsonValue::from("")),
        ("token", JsonValue::from("tok\nline")),
        ("token", JsonValue::from(123u64)),
        ("generation", JsonValue::from(0u64)),
        ("generation", JsonValue::from(true)),
        ("generation", JsonValue::from("1")),
        ("created_at_unix_ms", JsonValue::from(false)),
        ("created_at_unix_ms", JsonValue::from("100")),
    ];
    for (key, bad_val) in bad_cases {
        let mut obj = base_val.as_object().unwrap().clone();
        obj.insert(key.into(), bad_val.clone());
        assert!(
            TunnelInfo::from_json_value(&JsonValue::Object(obj)).is_err(),
            "`{key}`={bad_val:?} must fail"
        );
    }

    // Public tunnel with any non-null token fails and never leaks the secret!
    for bad_tok in [
        JsonValue::from("rvt_secret_should_not_leak"),
        JsonValue::from(""),
        JsonValue::from(42u64),
        JsonValue::from(false),
    ] {
        let mut obj = pub_obj.clone();
        obj.insert("token".into(), bad_tok);
        let err = TunnelInfo::from_json_value(&JsonValue::Object(obj)).unwrap_err();
        assert!(!err.to_string().contains("rvt_secret_should_not_leak"));
    }

    // List, Delete, Current, and validators.
    assert!(TunnelList::from_json_value(&parse_json(r#"{"tunnels":"bad"}"#).unwrap()).is_err());
    assert!(
        DeleteTunnelResponse::from_json_value(&parse_json(r#"{"removed":"true"}"#).unwrap())
            .is_err()
    );
    assert!(
        TunnelCurrent::from_json_value(
            &parse_json(r#"{"tunnel_id":"short","auth":"token"}"#).unwrap()
        )
        .is_err()
    );
    assert!(validate_tunnel_port(0).is_err());
    assert!(validate_tunnel_id(&"A".repeat(32)).is_err());
}

#[test]
fn token_is_absent_from_debug_display_and_error_messages() {
    let secret = "rvt_RUST_ULTRA_SECRET_TOKEN_XYZ";
    let tok = TunnelToken::new(secret).unwrap();
    assert!(!format!("{tok:?}").contains(secret));
    assert!(!format!("{tok}").contains(secret));
    assert_eq!(tok.expose(), secret);

    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let mut t = c.tunnel(id, 8080, false).unwrap();
    srv.state
        .lock()
        .unwrap()
        .tunnels
        .get_mut(&(TEST_JOB_ID.into(), 8080))
        .unwrap()
        .token = Some(secret.to_owned());
    t.refresh().unwrap();
    assert_eq!(t.token().unwrap().expose(), secret);

    assert!(!format!("{t:?}").contains(secret));
    assert!(!format!("{:?}", t.info()).contains(secret));
    let listing = c.list_tunnels(id).unwrap();
    assert!(!format!("{listing:?}").contains(secret));

    let conflict_err = c.tunnel(id, 8080, true).unwrap_err();
    assert!(!format!("{conflict_err:?}").contains(secret));
    assert!(!format!("{conflict_err}").contains(secret));

    assert!(t.stop().unwrap());
    let gone_err = t.refresh().unwrap_err();
    assert!(!format!("{gone_err:?}").contains(secret));
    assert!(!format!("{gone_err}").contains(secret));

    // Control-char token rejection must not echo the secret.
    let bad_tok_err = TunnelToken::new(format!("{secret}\n")).unwrap_err();
    assert!(!format!("{bad_tok_err:?}").contains(secret));
    assert!(!format!("{bad_tok_err}").contains(secret));
}

#[test]
fn malformed_tunnel_conflict_without_current_is_rejected() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let h = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let _ = read_http_request(&mut reader);
        let body = r#"{"error":"tunnel_conflict","message":"conflict without current"}"#;
        let resp = format!(
            "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    });
    let client = Client::connect(format!("http://{addr}")).unwrap();
    let err = client
        .create_tunnel(JobId::new(0, 1), 8080, TunnelAuth::Token)
        .unwrap_err();
    h.join().unwrap();
    assert!(
        matches!(err, Error::Protocol(_)),
        "expected Protocol, got {err:?}"
    );
}

#[test]
fn both_lost_attempts_return_transport_error_after_two_requests() {
    let srv = FakeTunnelServer::start();
    let c = Client::new(ClientConfig::new(srv.url()).with_keep_alive(false)).unwrap();
    let id = JobId::new(0, 1);

    srv.push_drop("PUT", "/tunnels/8010", None);
    srv.push_drop("PUT", "/tunnels/8010", None);
    let err = c.tunnel(id, 8010, false).unwrap_err();
    assert!(err.is_transport(), "expected Transport, got {err:?}");

    let put_statuses: Vec<u16> = srv
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, p, _)| m == "PUT" && p.contains("/tunnels/8010"))
        .map(|(_, _, st)| *st)
        .collect();
    assert_eq!(put_statuses, vec![0, 0]);
}

#[test]
fn mid_body_truncation_is_retried_once() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    srv.state
        .lock()
        .unwrap()
        .truncate_body
        .push(("PUT".into(), "/tunnels/8011".into()));
    let t = c.tunnel(id, 8011, false).unwrap();
    assert_eq!(t.port(), 8011);
    assert_eq!(t.generation(), 1);

    let put_statuses: Vec<u16> = srv
        .state
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|(m, p, _)| m == "PUT" && p.contains("/tunnels/8011"))
        .map(|(_, _, st)| *st)
        .collect();
    assert_eq!(put_statuses, vec![0, 200]);
}

#[test]
fn handle_operations_after_sandbox_is_gone_404() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let t_stop = c.tunnel(id, 8080, false).unwrap();
    let mut t_live = c.tunnel(id, 8080, false).unwrap();
    srv.state.lock().unwrap().sandbox_gone = true;

    assert!(!t_stop.stop().unwrap());

    let refresh_err = t_live.refresh().unwrap_err();
    assert!(
        matches!(
            refresh_err,
            Error::TunnelGone {
                replaced_by: None,
                ..
            }
        ),
        "expected TunnelGone, got {refresh_err:?}"
    );

    // High-level Tunnel::rotate maps 404 to TunnelGone; low-level Client::rotate_tunnel stays NotFound.
    let rotate_err = t_live.rotate().unwrap_err();
    assert!(
        matches!(
            rotate_err,
            Error::TunnelGone {
                replaced_by: None,
                ..
            }
        ),
        "expected TunnelGone on Tunnel::rotate after sandbox 404, got {rotate_err:?}"
    );
    let raw_rotate_err = c
        .rotate_tunnel(id, 8080, t_live.tunnel_id(), t_live.generation())
        .unwrap_err();
    assert!(
        raw_rotate_err.is_not_found(),
        "expected NotFound on Client::rotate_tunnel after sandbox 404, got {raw_rotate_err:?}"
    );
}

#[test]
fn cross_field_response_guards_reject_mismatches() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);
    let tid_a = "a".repeat(32);
    let tid_b = "b".repeat(32);

    let make_rec = |tid: &str, port: u16, auth: &str, generation: u64| {
        FakeTunnelRec {
            tunnel_id: tid.to_owned(),
            port,
            url: format!("https://{}.tunnels.rvisor.test", &tid[..12]),
            hostname: format!("{}.tunnels.rvisor.test", &tid[..12]),
            auth: auth.to_owned(),
            token: if auth == "public" {
                None
            } else {
                Some("rvt_guard_value".to_owned())
            },
            generation,
            created_at_unix_ms: 1700000000000,
        }
        .to_json_value()
    };

    // create_tunnel: mismatched port
    srv.state.lock().unwrap().response_overrides.push((
        "PUT".into(),
        "/tunnels/8080".into(),
        201,
        make_rec(&tid_a, 9090, "token", 1),
    ));
    assert!(matches!(
        c.create_tunnel(id, 8080, TunnelAuth::Token).unwrap_err(),
        Error::Protocol(_)
    ));

    // create_tunnel: mismatched auth
    srv.state.lock().unwrap().response_overrides.push((
        "PUT".into(),
        "/tunnels/8080".into(),
        201,
        make_rec(&tid_a, 8080, "public", 1),
    ));
    assert!(matches!(
        c.create_tunnel(id, 8080, TunnelAuth::Token).unwrap_err(),
        Error::Protocol(_)
    ));

    // get_tunnel: mismatched port
    srv.state.lock().unwrap().response_overrides.push((
        "GET".into(),
        "/tunnels/8080".into(),
        200,
        make_rec(&tid_a, 9090, "token", 1),
    ));
    assert!(matches!(
        c.get_tunnel(id, 8080).unwrap_err(),
        Error::Protocol(_)
    ));

    // rotate_tunnel: mismatched port
    srv.state.lock().unwrap().response_overrides.push((
        "POST".into(),
        "/tunnels/8080/rotate".into(),
        200,
        make_rec(&tid_a, 9090, "token", 2),
    ));
    assert!(matches!(
        c.rotate_tunnel(id, 8080, &tid_a, 1).unwrap_err(),
        Error::Protocol(_)
    ));

    // rotate_tunnel: mismatched tunnel_id
    srv.state.lock().unwrap().response_overrides.push((
        "POST".into(),
        "/tunnels/8080/rotate".into(),
        200,
        make_rec(&tid_b, 8080, "token", 2),
    ));
    assert!(matches!(
        c.rotate_tunnel(id, 8080, &tid_a, 1).unwrap_err(),
        Error::Protocol(_)
    ));

    // rotate_tunnel: generation != n + 1 (both n and n + 2)
    for bad_gen in [1u64, 3u64] {
        srv.state.lock().unwrap().response_overrides.push((
            "POST".into(),
            "/tunnels/8080/rotate".into(),
            200,
            make_rec(&tid_a, 8080, "token", bad_gen),
        ));
        assert!(matches!(
            c.rotate_tunnel(id, 8080, &tid_a, 1).unwrap_err(),
            Error::Protocol(_)
        ));
    }
}

#[test]
fn rotate_from_generation_bounds_and_u64_max_no_overflow() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let t = c.create_tunnel(id, 8080, TunnelAuth::Token).unwrap();
    let before = srv.state.lock().unwrap().requests.len();

    assert!(matches!(
        c.rotate_tunnel(id, 8080, &t.tunnel_id, 0).unwrap_err(),
        Error::InvalidInput(_)
    ));
    assert!(matches!(
        c.rotate_tunnel(id, 8080, &t.tunnel_id, u64::MAX)
            .unwrap_err(),
        Error::InvalidInput(_)
    ));
    assert_eq!(srv.state.lock().unwrap().requests.len(), before);

    // u64::MAX - 1 advances cleanly to u64::MAX without overflow.
    srv.state
        .lock()
        .unwrap()
        .tunnels
        .get_mut(&(TEST_JOB_ID.into(), 8080))
        .unwrap()
        .generation = u64::MAX - 1;
    let rotated = c
        .rotate_tunnel(id, 8080, &t.tunnel_id, u64::MAX - 1)
        .unwrap();
    assert_eq!(rotated.generation, u64::MAX);
}

#[test]
fn stopped_handle_refuses_refresh_and_rotate_without_network_calls() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let mut t = c.tunnel(id, 8080, false).unwrap();
    assert!(t.stop().unwrap());

    let reqs_after_stop = srv.state.lock().unwrap().requests.len();
    let refresh_err = t.refresh().unwrap_err();
    assert!(
        matches!(
            refresh_err,
            Error::TunnelGone {
                replaced_by: None,
                ..
            }
        ),
        "expected TunnelGone, got {refresh_err:?}"
    );
    let rotate_err = t.rotate().unwrap_err();
    assert!(
        matches!(
            rotate_err,
            Error::TunnelGone {
                replaced_by: None,
                ..
            }
        ),
        "expected TunnelGone, got {rotate_err:?}"
    );
    assert_eq!(
        srv.state.lock().unwrap().requests.len(),
        reqs_after_stop,
        "stopped handle must not issue network calls on refresh/rotate"
    );
}

#[test]
fn rotate_public_tunnel_returns_tunnel_not_token_auth() {
    let srv = FakeTunnelServer::start();
    let c = Client::connect(srv.url()).unwrap();
    let id = JobId::new(0, 1);

    let mut pub_t = c.tunnel(id, 9090, true).unwrap();
    let err = pub_t.rotate().unwrap_err();
    assert!(err.is_tunnel_not_token_auth(), "got {err:?}");
    assert_eq!(err.status_code(), Some(409));
    assert_eq!(err.error_code(), Some("tunnel_not_token_auth"));

    let raw_err = c
        .rotate_tunnel(id, 9090, pub_t.tunnel_id(), pub_t.generation())
        .unwrap_err();
    assert!(raw_err.is_tunnel_not_token_auth(), "got {raw_err:?}");
}

#[test]
fn malformed_tunnel_generation_conflict_current_is_rejected() {
    let valid = TunnelGenerationCurrent::from_json_value(
        &parse_json(r#"{"tunnel_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","generation":3}"#).unwrap(),
    )
    .unwrap();
    assert_eq!(valid.generation, 3);
    assert_eq!(valid.tunnel_id, "a".repeat(32));

    for bad_json in [
        r#"{"tunnel_id":"short","generation":2}"#,
        r#"{"tunnel_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","generation":0}"#,
        r#"{"tunnel_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#,
        r#"{"generation":2}"#,
    ] {
        assert!(
            TunnelGenerationCurrent::from_json_value(&parse_json(bad_json).unwrap()).is_err(),
            "expected error for {bad_json}"
        );
    }

    for body in [
        r#"{"error":"tunnel_generation_conflict","message":"missing current"}"#,
        r#"{"error":"tunnel_generation_conflict","message":"zero gen","current":{"tunnel_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","generation":0}}"#,
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_owned = body.to_owned();
        let h = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let _ = read_http_request(&mut reader);
            let resp = format!(
                "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_owned.len(),
                body_owned
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let client = Client::connect(format!("http://{addr}")).unwrap();
        let err = client
            .rotate_tunnel(JobId::new(0, 1), 8080, &"a".repeat(32), 1)
            .unwrap_err();
        h.join().unwrap();
        assert!(
            matches!(err, Error::Protocol(_)),
            "expected Protocol for {body}, got {err:?}"
        );
    }
}
