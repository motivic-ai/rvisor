#![forbid(unsafe_code)]

//! `"tier":"batch"` on `POST /v1/sandboxes`: the `--enable-batch-tier` gate, `within_ms`
//! converted once to `batch_start_deadline_unix_ms`, refusals, idempotent retry, and the
//! tenant quota line for the tier.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, JobTier, LeaderTerm};

use rvisor_infra_log::{
    MAX_BATCH_WITHIN_MS as MAX_WITHIN_MS, MIN_BATCH_WITHIN_MS as MIN_WITHIN_MS,
};

struct Resp {
    status: u16,
    body: String,
}

fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write");
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).expect("status line");
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).expect("header");
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            len = v.trim().parse().unwrap();
        }
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).expect("body");
    Resp {
        status,
        body: String::from_utf8(buf).unwrap(),
    }
}

fn json_u64(body: &str, key: &str) -> Option<u64> {
    let pat = format!(r#""{key}":"#);
    let rest = &body[body.find(&pat)? + pat.len()..];
    rest.chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()
}

fn json_str(body: &str, key: &str) -> Option<String> {
    let pat = format!(r#""{key}":""#);
    let rest = &body[body.find(&pat)? + pat.len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn start(enable_batch_tier: bool, api_key: Option<&str>) -> (ApiServer, SharedShardLog) {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(api_key.map(str::to_owned))
        .with_batch_tier(enable_batch_tier),
    )
    .expect("start api");
    (api, log)
}

const JSON: (&str, &str) = ("Content-Type", "application/json");
const ACCEPT: (&str, &str) = ("Accept", "application/json");

fn create(addr: SocketAddr, extra: &[(&str, &str)], body: &str) -> Resp {
    let mut headers = vec![JSON, ACCEPT];
    headers.extend_from_slice(extra);
    http(addr, "POST", "/v1/sandboxes", &headers, body)
}

fn job_id(body: &str) -> JobId {
    let s = json_str(body, "job_id").expect("job_id");
    s.parse::<JobId>().expect("job id text")
}

#[test]
fn batch_is_refused_with_501_while_the_flag_is_off() {
    let (api, _log) = start(false, None);
    for body in [
        r#"{"tier":"batch","within_ms":60000}"#,
        r#"{"tier":"batch"}"#,
        r#"{"tier":"batch","within_ms":0}"#,
        r#"{"tier":"batch","within_ms":"soon"}"#,
    ] {
        let r = create(api.local_addr(), &[], body);
        assert_eq!(r.status, 501, "{body}: {}", r.body);
        assert!(r.body.contains("unsupported_job_tier"), "{}", r.body);
    }
    let spot = create(api.local_addr(), &[], r#"{"tier":"spot"}"#);
    assert_eq!(spot.status, 201, "{}", spot.body);
}

#[test]
fn batch_converts_within_ms_once_and_a_retry_keeps_the_deadline() {
    let (api, log) = start(true, None);
    let addr = api.local_addr();
    let idem = ("Idempotency-Key", "0102030405060708090a0b0c0d0e0f10");
    let body = r#"{"tier":"batch","within_ms":60000}"#;

    let before = now_unix_ms();
    let first = create(addr, &[idem], body);
    let after = now_unix_ms();
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(json_str(&first.body, "tier").as_deref(), Some("batch"));
    let deadline = json_u64(&first.body, "batch_start_deadline_unix_ms").expect("deadline");
    assert!(
        (before + 60_000..=after + 60_000).contains(&deadline),
        "{deadline} not within [{before}, {after}] + 60000"
    );

    let id = job_id(&first.body);
    let record = log.query_job(id).create_request.expect("record");
    assert_eq!(record.flags.tier().unwrap(), JobTier::Batch);
    assert_eq!(record.batch_start_deadline_unix_ms, deadline);

    thread::sleep(Duration::from_millis(20));
    let retry = create(addr, &[idem], r#"{"tier":"batch","within_ms":120000}"#);
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert_eq!(job_id(&retry.body), id);
    assert_eq!(
        json_u64(&retry.body, "batch_start_deadline_unix_ms"),
        Some(deadline)
    );
    assert!(!log.query_job(JobId::new(id.shard, id.sequence + 1)).found);

    let get = http(addr, "GET", &format!("/v1/sandboxes/{}", id), &[ACCEPT], "");
    assert_eq!(get.status, 200, "{}", get.body);
    assert_eq!(json_str(&get.body, "tier").as_deref(), Some("batch"));
    assert_eq!(
        json_u64(&get.body, "batch_start_deadline_unix_ms"),
        Some(deadline)
    );

    // Public /v1/sandboxes is JSON-only; text/plain key=value payloads are rejected with 400.
    let text = http(
        addr,
        "POST",
        "/v1/sandboxes",
        &[("Content-Type", "text/plain")],
        "tier=batch\nwithin_ms=60000\n",
    );
    assert_eq!(text.status, 400, "{}", text.body);
    assert!(text.body.contains("invalid_request"), "{}", text.body);

    let spot = create(addr, &[], r#"{"tier":"spot"}"#);
    assert_eq!(spot.status, 201, "{}", spot.body);
    assert!(
        !spot.body.contains("batch_start_deadline_unix_ms"),
        "{}",
        spot.body
    );
}

#[test]
fn within_ms_is_refused_on_other_tiers_and_out_of_bounds() {
    let (api, log) = start(true, None);
    let too_small = format!(r#"{{"tier":"batch","within_ms":{}}}"#, MIN_WITHIN_MS - 1);
    let too_large = format!(r#"{{"tier":"batch","within_ms":{}}}"#, MAX_WITHIN_MS + 1);
    for body in [
        r#"{"tier":"batch"}"#,
        r#"{"tier":"batch","within_ms":0}"#,
        too_small.as_str(),
        too_large.as_str(),
        r#"{"tier":"batch","within_ms":"60000"}"#,
        r#"{"tier":"batch","within_ms":-5}"#,
        r#"{"tier":"spot","within_ms":60000}"#,
        r#"{"tier":"on-demand","within_ms":60000}"#,
        r#"{"within_ms":60000}"#,
    ] {
        let r = create(api.local_addr(), &[], body);
        assert_eq!(r.status, 400, "{body}: {}", r.body);
        assert!(r.body.contains("within_ms"), "{body}: {}", r.body);
    }
    let min = format!(r#"{{"tier":"batch","within_ms":{MIN_WITHIN_MS}}}"#);
    let first = create(api.local_addr(), &[], &min);
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(
        job_id(&first.body),
        JobId::new(0, 1),
        "no refused create spent a sequence"
    );
    let max = format!(r#"{{"tier":"batch","within_ms":{MAX_WITHIN_MS}}}"#);
    let ok = create(api.local_addr(), &[], &max);
    assert_eq!(ok.status, 201, "{}", ok.body);
    assert!(log.query_job(JobId::new(0, 2)).found);
}

#[test]
fn batch_has_its_own_tenant_quota_line() {
    let (api, _log) = start(true, Some("admin-key"));
    let addr = api.local_addr();
    let internal = api.internal_addr();
    let admin = ("Authorization", "Bearer admin-key");
    let t = create_tenant(internal, admin);
    let auth = format!("Bearer {t}");
    let tenant = ("Authorization", auth.as_str());

    let b1 = create(addr, &[tenant], r#"{"tier":"batch","within_ms":60000}"#);
    assert_eq!(b1.status, 201, "{}", b1.body);
    let b2 = create(addr, &[tenant], r#"{"tier":"batch","within_ms":60000}"#);
    assert_eq!(b2.status, 403, "{}", b2.body);
    assert!(b2.body.contains("batch"), "{}", b2.body);
    let spot = create(addr, &[tenant], r#"{"tier":"spot"}"#);
    assert_eq!(spot.status, 201, "{}", spot.body);

    // /v1/tenants* is removed from public listener (404).
    let pub_tenants = http(addr, "GET", "/v1/tenants/30/quotas", &[admin, ACCEPT], "");
    assert_eq!(pub_tenants.status, 404, "{}", pub_tenants.body);

    // Public /v1/quotas exposes the tenant's batch quota row without shard internals.
    let pub_quotas = http(addr, "GET", "/v1/quotas", &[tenant, ACCEPT], "");
    assert_eq!(pub_quotas.status, 200, "{}", pub_quotas.body);
    assert!(pub_quotas.body.contains(r#""workspace_id":"ws-"#));
    assert!(!pub_quotas.body.contains("per_shard"));
    assert!(!pub_quotas.body.contains("shard_count"));
    let pub_batch = &pub_quotas.body[pub_quotas.body.find(r#""batch":"#).expect("batch row")..];
    assert_eq!(json_u64(pub_batch, "max_concurrent_jobs"), Some(1));
    assert_eq!(json_u64(pub_batch, "active_jobs"), Some(1));

    // Internal /internal/v1/tenants/<id>/quotas & /internal/v1/tenants/<id> expose full admin view.
    let quotas = http(
        internal,
        "GET",
        "/internal/v1/tenants/30/quotas",
        &[admin, ACCEPT],
        "",
    );
    assert_eq!(quotas.status, 200, "{}", quotas.body);
    let batch_part = &quotas.body[quotas.body.find(r#""batch":"#).expect("batch row")..];
    assert_eq!(json_u64(batch_part, "max_concurrent_jobs"), Some(1));
    assert_eq!(json_u64(batch_part, "active_jobs"), Some(1));

    let get = http(
        internal,
        "GET",
        "/internal/v1/tenants/30",
        &[admin, ACCEPT],
        "",
    );
    assert_eq!(get.status, 200, "{}", get.body);
    assert!(get.body.contains(r#""batch":{"#), "{}", get.body);
}

#[test]
fn batch_deadline_defaults_after_start_deadline_and_rejects_earlier_explicit() {
    const DEFAULT_DEADLINE_OFFSET_MS: u64 = 300_000;
    const ONE_HOUR_MS: u64 = 3_600_000;

    let (api, log) = start(true, None);
    let addr = api.local_addr();

    // Batch create without explicit `deadline_unix_ms` gets 300 s of start-up budget
    // AFTER `batch_start_deadline_unix_ms`, not after `now_ms`.
    let before = now_unix_ms();
    let batch = create(
        addr,
        &[],
        &format!(r#"{{"tier":"batch","within_ms":{ONE_HOUR_MS}}}"#),
    );
    let after = now_unix_ms();
    assert_eq!(batch.status, 201, "{}", batch.body);
    let batch_id = job_id(&batch.body);
    let batch_rec = log.query_job(batch_id).create_request.expect("record");
    assert!(
        (before + ONE_HOUR_MS..=after + ONE_HOUR_MS)
            .contains(&batch_rec.batch_start_deadline_unix_ms),
        "unexpected batch_start_deadline_unix_ms: {}",
        batch_rec.batch_start_deadline_unix_ms
    );
    assert_eq!(
        batch_rec.deadline_unix_ms,
        batch_rec
            .batch_start_deadline_unix_ms
            .saturating_add(DEFAULT_DEADLINE_OFFSET_MS),
        "batch default deadline_unix_ms must be batch_start_deadline_unix_ms + 300s"
    );
    assert!(
        batch_rec.deadline_unix_ms > after + DEFAULT_DEADLINE_OFFSET_MS,
        "batch deadline_unix_ms must exceed now + 300s"
    );

    // Explicit `deadline_unix_ms` earlier than `batch_start_deadline_unix_ms` is rejected with 400.
    let too_early = now_unix_ms() + 60_000;
    let bad = create(
        addr,
        &[],
        &format!(r#"{{"tier":"batch","within_ms":{ONE_HOUR_MS},"deadline_unix_ms":{too_early}}}"#),
    );
    assert_eq!(bad.status, 400, "{}", bad.body);
    assert!(
        bad.body.contains("deadline_unix_ms") && bad.body.contains("batch_start_deadline_unix_ms"),
        "{}",
        bad.body
    );

    // Explicit `deadline_unix_ms` after `batch_start_deadline_unix_ms` is accepted verbatim.
    let explicit_ok_deadline = now_unix_ms() + ONE_HOUR_MS + 600_000;
    let explicit_ok = create(
        addr,
        &[],
        &format!(
            r#"{{"tier":"batch","within_ms":{ONE_HOUR_MS},"deadline_unix_ms":{explicit_ok_deadline}}}"#
        ),
    );
    assert_eq!(explicit_ok.status, 201, "{}", explicit_ok.body);
    let explicit_id = job_id(&explicit_ok.body);
    assert_eq!(
        explicit_id,
        JobId::new(0, 2),
        "rejected create must not spend a sequence"
    );
    let explicit_rec = log.query_job(explicit_id).create_request.expect("record");
    assert_eq!(explicit_rec.deadline_unix_ms, explicit_ok_deadline);

    // On-demand and spot creates keep the exact `now_ms + 300_000` default.
    for tier in ["on-demand", "spot"] {
        let t0 = now_unix_ms();
        let resp = create(addr, &[], &format!(r#"{{"tier":"{tier}"}}"#));
        let t1 = now_unix_ms();
        assert_eq!(resp.status, 201, "{tier}: {}", resp.body);
        let id = job_id(&resp.body);
        let rec = log.query_job(id).create_request.expect("record");
        assert_eq!(rec.batch_start_deadline_unix_ms, 0);
        assert!(
            (t0 + DEFAULT_DEADLINE_OFFSET_MS..=t1 + DEFAULT_DEADLINE_OFFSET_MS)
                .contains(&rec.deadline_unix_ms),
            "{tier}: deadline {} not within [{t0}, {t1}] + {DEFAULT_DEADLINE_OFFSET_MS}",
            rec.deadline_unix_ms
        );
    }
}

fn create_tenant(internal_addr: SocketAddr, admin: (&str, &str)) -> String {
    let r = http(
        internal_addr,
        "POST",
        "/internal/v1/tenants",
        &[admin, JSON],
        r#"{
            "tenant_id": 30,
            "name": "batchy",
            "quota_mode": "home_shard",
            "batch": {"max_concurrent_jobs": 1, "max_create_rate_per_sec": 50, "max_memory_mib": 4096},
            "issue_key": true
        }"#,
    );
    assert_eq!(r.status, 201, "{}", r.body);
    json_str(&r.body, "api_key").expect("api_key")
}
