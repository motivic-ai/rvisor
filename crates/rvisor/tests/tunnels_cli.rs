#![forbid(unsafe_code)]

//! Integration tests for CLI tunnel subcommands:
//! - `rvisor sandbox tunnel <id> <port> [--public] [--json]`
//! - `rvisor sandbox tunnels <id> [--show-tokens] [--json]`
//! - `rvisor sandbox untunnel <id> <port> [--json]`
//! - `rvisor sandbox tunnel-rotate <id> <port> [--json]`

use rvisor::json::{JsonObject, JsonValue, parse_json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_sdk::MAX_TUNNELS_PER_SANDBOX;

const TEST_JOB_ID: &str = "job-0000000000000001";
const MISSING_JOB_ID: &str = "job-00000000000000z7";

fn rvisor_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rvisor")
}

#[derive(Clone)]
struct Rec {
    tunnel_id: String,
    port: u16,
    url: String,
    hostname: String,
    auth: String,
    token: Option<String>,
    generation: u64,
    created_at_unix_ms: u64,
}

impl Rec {
    fn to_json(&self) -> JsonValue {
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
struct State {
    tunnels: BTreeMap<(String, u16), Rec>,
    seq: u64,
    return_501: bool,
}

struct MockTunnelServer {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockTunnelServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local_addr");
        listener.set_nonblocking(true).expect("set_nonblocking");
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let st_bg = Arc::clone(&state);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => handle_conn(stream, &st_bg),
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
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockTunnelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_conn(mut stream: TcpStream, state: &Arc<Mutex<State>>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut req_line = String::new();
    if reader.read_line(&mut req_line).is_err() || req_line.is_empty() {
        return;
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }

    let (status, reason, json_body) = {
        let mut st = state.lock().unwrap();
        let (status, reason, val) = dispatch(&mut st, &method, &target, &body);
        (status, reason, val.to_json_string())
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn err_obj(code: &str, msg: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.insert("error".into(), JsonValue::from(code));
    obj.insert("message".into(), JsonValue::from(msg));
    JsonValue::Object(obj)
}

fn dispatch(
    st: &mut State,
    method: &str,
    target: &str,
    body: &[u8],
) -> (u16, &'static str, JsonValue) {
    if st.return_501 {
        return (
            501,
            "Not Implemented",
            err_obj("not_implemented", "tunnels disabled"),
        );
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let Some(rest) = path.strip_prefix("/v1/sandboxes/") else {
        return (404, "Not Found", err_obj("not_found", "unknown path"));
    };
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 2 || parts[1] != "tunnels" {
        return (404, "Not Found", err_obj("not_found", "unknown path"));
    }
    let jid = parts[0].to_owned();
    if jid != TEST_JOB_ID {
        return (404, "Not Found", err_obj("not_found", "sandbox not found"));
    }

    if method == "GET" && parts.len() == 2 {
        let items: Vec<JsonValue> = st
            .tunnels
            .iter()
            .filter(|((k, _), _)| k == &jid)
            .map(|(_, r)| r.to_json())
            .collect();
        let mut obj = JsonObject::new();
        obj.insert("tunnels".into(), JsonValue::Array(items));
        return (200, "OK", JsonValue::Object(obj));
    }

    if parts.len() == 3 {
        let Ok(port) = parts[2].parse::<u16>() else {
            return (400, "Bad Request", err_obj("invalid_port", "bad port"));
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
                        err_obj("invalid_body", "request body is not valid UTF-8"),
                    );
                };
                let Ok(val) = parse_json(text) else {
                    return (
                        400,
                        "Bad Request",
                        err_obj("invalid_body", "request body is not valid JSON"),
                    );
                };
                let Some(obj) = val.as_object() else {
                    return (
                        400,
                        "Bad Request",
                        err_obj("invalid_body", "request body must be a JSON object"),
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
                                err_obj("invalid_auth", "auth must be `token` or `public`"),
                            );
                        }
                    },
                }
            };
            if let Some(existing) = st.tunnels.get(&key) {
                if existing.auth == req_auth {
                    return (200, "OK", existing.to_json());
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
                    JsonValue::from("exposure differs from existing tunnel"),
                );
                err.insert("current".into(), JsonValue::Object(cur));
                return (409, "Conflict", JsonValue::Object(err));
            }
            if st.tunnels.keys().filter(|(k, _)| k == &jid).count() >= MAX_TUNNELS_PER_SANDBOX {
                return (
                    409,
                    "Conflict",
                    err_obj("too_many_tunnels", "max 16 tunnels per sandbox"),
                );
            }
            st.seq += 1;
            let tid = format!("{:032x}", st.seq);
            let hostname = format!("{}.tunnels.rvisor.test", &tid[..12]);
            let token = if req_auth == "public" {
                None
            } else {
                Some(format!("rvt_cli_secret_{}_g1", &tid[..12]))
            };
            let rec = Rec {
                tunnel_id: tid,
                port,
                url: format!("https://{hostname}"),
                hostname,
                auth: req_auth,
                token,
                generation: 1,
                created_at_unix_ms: 1700000000000,
            };
            let val = rec.to_json();
            st.tunnels.insert(key, rec);
            return (201, "Created", val);
        }

        if method == "GET" {
            return match st.tunnels.get(&key) {
                Some(existing) => (200, "OK", existing.to_json()),
                None => (404, "Not Found", err_obj("not_found", "tunnel not found")),
            };
        }

        if method == "DELETE" {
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
            let mut obj = JsonObject::new();
            obj.insert("removed".into(), JsonValue::from(removed));
            return (200, "OK", JsonValue::Object(obj));
        }
    }

    if method == "POST" && parts.len() == 4 && parts[3] == "rotate" {
        let Ok(port) = parts[2].parse::<u16>() else {
            return (400, "Bad Request", err_obj("invalid_port", "bad port"));
        };
        let key = (jid, port);
        let parsed = parse_json(std::str::from_utf8(body).unwrap_or("{}")).unwrap();
        let req_tid = parsed.get("tunnel_id").and_then(JsonValue::as_str).unwrap();
        let from_gen = parsed
            .get("from_generation")
            .and_then(JsonValue::as_u64)
            .unwrap();
        let Some(existing) = st.tunnels.get_mut(&key) else {
            return (404, "Not Found", err_obj("not_found", "tunnel not found"));
        };
        if existing.tunnel_id != req_tid {
            return (404, "Not Found", err_obj("not_found", "tunnel not found"));
        }
        if existing.auth != "token" {
            return (
                409,
                "Conflict",
                err_obj("tunnel_not_token_auth", "cannot rotate a public tunnel"),
            );
        }
        if existing.generation == from_gen {
            existing.generation = from_gen + 1;
            existing.token = Some(format!(
                "rvt_cli_secret_{}_g{}",
                &existing.tunnel_id[..12],
                existing.generation
            ));
            return (200, "OK", existing.to_json());
        }
        if existing.generation == from_gen + 1 {
            return (200, "OK", existing.to_json());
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

    (404, "Not Found", err_obj("not_found", "unknown route"))
}

fn run_cli(url: &str, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(rvisor_bin())
        .env_remove("RVISOR_API_URL")
        .env_remove("RVISOR_API_KEY")
        .env_remove("RVISOR_API_KEY_FILE")
        .env_remove("RVISOR_RPC_URL")
        .arg("--url")
        .arg(url)
        .args(args)
        .output()
        .expect("spawn rvisor");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_tunnel_tunnels_rotate_untunnel_outputs_and_exit_codes() {
    let srv = MockTunnelServer::start();
    let url = srv.url();

    // 1. Empty list prints `(no tunnels)`.
    let (code, stdout, stderr) = run_cli(&url, &["sandbox", "tunnel", "create", "ls", TEST_JOB_ID]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(stdout.trim(), "(no tunnels)");

    // 2. Create token tunnel: prints URL and token once, on its own labelled line.
    let (code, stdout, stderr) =
        run_cli(&url, &["sandbox", "tunnel", "create", TEST_JOB_ID, "8080"]);
    assert_eq!(code, 0, "stderr={stderr}");
    let url_lines: Vec<&str> = stdout.lines().filter(|l| l.starts_with("url: ")).collect();
    let tok_lines: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("token: "))
        .collect();
    assert_eq!(url_lines.len(), 1, "stdout={stdout}");
    assert_eq!(tok_lines.len(), 1, "stdout={stdout}");
    let token_g1 = tok_lines[0].strip_prefix("token: ").unwrap().to_owned();
    assert!(token_g1.starts_with("rvt_cli_secret_"));
    // Token appears strictly once in output.
    assert_eq!(stdout.matches(&token_g1).count(), 1, "stdout={stdout}");

    // 3. Create public tunnel: prints URL and NO token line; `--json` emits JSON object.
    let (code, stdout, stderr) = run_cli(
        &url,
        &[
            "sandbox",
            "tunnel",
            "create",
            TEST_JOB_ID,
            "9090",
            "--public",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("auth: public"), "stdout={stdout}");
    assert!(stdout.contains("url: https://"), "stdout={stdout}");
    assert!(!stdout.contains("token:"), "stdout={stdout}");

    let (code, stdout, stderr) = run_cli(
        &url,
        &["--json", "sandbox", "tunnel", "create", TEST_JOB_ID, "8080"],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let tun_json = parse_json(stdout.trim()).unwrap();
    assert_eq!(tun_json.get("port").and_then(JsonValue::as_u64), Some(8080));
    assert_eq!(
        tun_json.get("token").and_then(JsonValue::as_str),
        Some(token_g1.as_str())
    );

    // 4. `tunnels` without `--show-tokens` NEVER prints tokens (human AND `--json`).
    let (code, stdout, stderr) = run_cli(&url, &["sandbox", "tunnel", "create", "ls", TEST_JOB_ID]);
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("PORT"), "stdout={stdout}");
    assert!(stdout.contains("8080"), "stdout={stdout}");
    assert!(stdout.contains("9090"), "stdout={stdout}");
    assert!(
        !stdout.contains(&token_g1),
        "token leaked in tunnels: {stdout}"
    );

    let (code, stdout, stderr) = run_cli(
        &url,
        &["--json", "sandbox", "tunnel", "create", "ls", TEST_JOB_ID],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(
        !stdout.contains(&token_g1),
        "token leaked in tunnels --json without --show-tokens: {stdout}"
    );
    let list_json = parse_json(stdout.trim()).unwrap();
    assert_eq!(
        list_json
            .get("tunnels")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        2
    );

    // 5. `tunnels --show-tokens` prints tokens (human AND `--json`).
    let (code, stdout, stderr) = run_cli(
        &url,
        &[
            "sandbox",
            "tunnel",
            "create",
            "ls",
            TEST_JOB_ID,
            "--show-tokens",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("TOKEN"), "stdout={stdout}");
    assert!(stdout.contains(&token_g1), "stdout={stdout}");

    let (code, stdout, stderr) = run_cli(
        &url,
        &[
            "--json",
            "sandbox",
            "tunnel",
            "create",
            "ls",
            TEST_JOB_ID,
            "--show-tokens",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains(&token_g1), "stdout={stdout}");

    // 6. Conflicting exposure returns EXIT_ERROR (1) without leaking token.
    let (code, _stdout, stderr) = run_cli(
        &url,
        &[
            "sandbox",
            "tunnel",
            "create",
            TEST_JOB_ID,
            "8080",
            "--public",
        ],
    );
    assert_eq!(code, 1, "stderr={stderr}");
    assert!(stderr.contains("tunnel conflict"), "stderr={stderr}");
    assert!(!stderr.contains(&token_g1), "stderr={stderr}");

    // 7. `tunnel-rotate` advances generation to 2 and prints the new token.
    let (code, stdout, stderr) = run_cli(
        &url,
        &["sandbox", "tunnel", "create", "rotate", TEST_JOB_ID, "8080"],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert!(stdout.contains("generation: 2"), "stdout={stdout}");
    let tok_g2 = stdout
        .lines()
        .find_map(|l| l.strip_prefix("token: "))
        .expect("token line on rotate");
    assert_ne!(tok_g2, token_g1);

    // 8. `tunnel-rotate --json` works and advances to gen 3.
    let (code, stdout, stderr) = run_cli(
        &url,
        &[
            "--json",
            "sandbox",
            "tunnel",
            "create",
            "rotate",
            TEST_JOB_ID,
            "8080",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let rot_json = parse_json(stdout.trim()).unwrap();
    assert_eq!(
        rot_json.get("generation").and_then(JsonValue::as_u64),
        Some(3)
    );

    // 8b. `tunnel-rotate` on public tunnel returns EXIT_ERROR (1) with tunnel_not_token_auth.
    let (code, _stdout, stderr) = run_cli(
        &url,
        &["sandbox", "tunnel", "create", "rotate", TEST_JOB_ID, "9090"],
    );
    assert_eq!(code, 1, "stderr={stderr}");
    assert!(
        stderr.contains("not token-authenticated"),
        "stderr={stderr}"
    );

    // 9. `untunnel` removes the port (`removed: true`), second call is quiet (`removed: false`).
    let (code, stdout, stderr) = run_cli(
        &url,
        &["sandbox", "tunnel", "create", "rm", TEST_JOB_ID, "8080"],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(stdout.trim(), "removed: true");

    let (code, stdout, stderr) = run_cli(
        &url,
        &[
            "--json",
            "sandbox",
            "tunnel",
            "create",
            "rm",
            TEST_JOB_ID,
            "8080",
        ],
    );
    assert_eq!(code, 0, "stderr={stderr}");
    let del_json = parse_json(stdout.trim()).unwrap();
    assert_eq!(
        del_json.get("removed").and_then(JsonValue::as_bool),
        Some(false)
    );

    // 10. `tunnel-rotate` on empty port -> 404 -> EXIT_NOT_FOUND (3).
    let (code, _stdout, stderr) = run_cli(
        &url,
        &["sandbox", "tunnel", "create", "rotate", TEST_JOB_ID, "8080"],
    );
    assert_eq!(code, 3, "stderr={stderr}");

    // 11. Invalid ports -> EXIT_USAGE (2).
    for bad_port in ["0", "65536", "notaport"] {
        let (code, _stdout, stderr) = run_cli(
            &url,
            &["sandbox", "tunnel", "create", TEST_JOB_ID, bad_port],
        );
        assert_eq!(code, 2, "bad_port={bad_port}, stderr={stderr}");
    }

    // 12. Unknown sandbox -> 404 -> EXIT_NOT_FOUND (3).
    let (code, _stdout, _stderr) =
        run_cli(&url, &["sandbox", "tunnel", "create", "ls", MISSING_JOB_ID]);
    assert_eq!(code, 3);

    // 13. 501 Not Implemented -> EXIT_NOT_IMPLEMENTED (4).
    srv.state.lock().unwrap().return_501 = true;
    let (code, _stdout, _stderr) =
        run_cli(&url, &["sandbox", "tunnel", "create", "ls", TEST_JOB_ID]);
    assert_eq!(code, 4);
}
