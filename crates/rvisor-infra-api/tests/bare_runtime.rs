#![forbid(unsafe_code)]

//! `runtime: bare` on the create route: admin key only, fail closed for everyone else.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{JobId, JobRuntime, LeaderTerm, PreemptionOutcome};

const SPEC: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn post(addr: SocketAddr, auth: Option<&str>, content_type: &str, body: &str) -> (u16, String) {
    send(addr, "POST", "/v1/sandboxes", auth, content_type, body)
}

fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    content_type: &str,
    body: &str,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth = auth.map_or(String::new(), |a| format!("Authorization: Bearer {a}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Type: {content_type}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let status = resp.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = resp
        .split_once("\r\n\r\n")
        .map_or("", |(_, b)| b)
        .to_owned();
    (status, body)
}

fn post_json(addr: SocketAddr, auth: Option<&str>, body: &str) -> (u16, String) {
    post(addr, auth, "application/json", body)
}

fn job_id_of(body: &str) -> JobId {
    let start = body.find(r#""job_id":""#).expect("job_id in body") + 10;
    let (shard, seq) = body[start..]
        .split_once('"')
        .unwrap()
        .0
        .split_once(':')
        .unwrap();
    JobId::new(shard.parse().unwrap(), seq.parse().unwrap())
}

fn start(log: &SharedShardLog, with_keys: bool) -> (ApiServer, Option<String>) {
    let mut config = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(log.clone()),
    );
    let mut tenant_key = None;
    if with_keys {
        let tenants = TenantRegistry::new();
        tenants
            .create_tenant(TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard))
            .unwrap();
        tenant_key = Some(tenants.issue_api_key(1, "k1").unwrap().plaintext_key);
        config = config
            .with_api_key(Some("fleet-admin".into()))
            .with_tenants(tenants);
    }
    (ApiServer::start(config).expect("start api"), tenant_key)
}

#[test]
fn bare_runtime_is_refused_for_tenant_keys_and_accepted_for_the_admin_key() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, tenant_key) = start(&log, true);
    let addr = api.local_addr();
    let tenant = tenant_key.as_deref();
    let bare = format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","memory_mib":64}}"#);

    let (status, body) = post_json(addr, tenant, &bare);
    assert_eq!(status, 403, "body={body}");
    assert!(body.contains("forbidden_runtime"), "body={body}");
    let (status, body) = post(
        addr,
        tenant,
        "text/plain",
        &format!("runtime=bare\nspec_digest={SPEC}\n"),
    );
    assert_eq!(status, 403, "key=value form, body={body}");
    let (status, body) = post_json(
        addr,
        tenant,
        &format!(r#"{{"runtime":"bare","tenant_id":1,"spec_digest":"{SPEC}"}}"#),
    );
    assert_eq!(status, 403, "explicit own tenant_id, body={body}");

    // The tenant still creates ordinary sandboxes, recorded with the `rvisor` runtime.
    let (status, body) = post_json(addr, tenant, r#"{"runtime":"rvisor","memory_mib":64}"#);
    assert_eq!(status, 201, "body={body}");
    let rvisor_job = job_id_of(&body);
    let rec = log.query_job(rvisor_job).create_request.unwrap();
    assert_eq!(rec.runtime, JobRuntime::Rvisor);

    // Nothing reached the log for the refused creates: the only job so far is the tenant's own.
    let (status, body) = post_json(addr, Some("fleet-admin"), &bare);
    assert_eq!(status, 201, "body={body}");
    let bare_job = job_id_of(&body);
    assert_eq!(bare_job.sequence, rvisor_job.sequence + 1);
    let rec = log.query_job(bare_job).create_request.unwrap();
    assert_eq!(rec.runtime, JobRuntime::Bare);
    assert_eq!(rec.spec_digest, [0x22; 32]);
    assert_eq!(rec.manifest_digest, [0; 32]);
    assert_eq!(rec.tenant_id, 0, "bare jobs belong to the operator");
    assert_eq!(
        rec.flags.preemption_outcome().unwrap(),
        PreemptionOutcome::Terminate
    );

    // The operator's job is invisible to every tenant key.
    let path = format!("/v1/sandboxes/{}:{}", bare_job.shard, bare_job.sequence);
    let (status, body) = send(addr, "GET", &path, tenant, "application/json", "");
    assert_eq!(status, 404, "body={body}");
    let (status, body) = send(addr, "GET", "/v1/sandboxes", tenant, "application/json", "");
    assert_eq!(status, 200, "body={body}");
    assert!(
        !body.contains(&format!("\"{}:{}\"", bare_job.shard, bare_job.sequence)),
        "body={body}"
    );
    let (status, body) = send(
        addr,
        "POST",
        &format!("{path}/terminate"),
        tenant,
        "application/json",
        "{}",
    );
    assert_eq!(status, 404, "body={body}");
}

#[test]
fn bare_runtime_fails_closed_without_any_key() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, _) = start(&log, false);
    let (status, body) = post_json(
        api.local_addr(),
        None,
        &format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}"}}"#),
    );
    assert_eq!(status, 403, "open mode must not grant bare, body={body}");
}

#[test]
fn bare_runtime_validates_its_shape_and_unknown_runtimes_are_refused() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, _) = start(&log, true);
    let addr = api.local_addr();
    let admin = Some("fleet-admin");
    for body in [
        r#"{"runtime":"bare"}"#.to_owned(),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","manifest_digest":"{SPEC}"}}"#),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","mode":"resume","job_id":"0:1"}}"#),
        r#"{"runtime":"vm"}"#.to_owned(),
        r#"{"runtime":""}"#.to_owned(),
        r#"{"runtime":1}"#.to_owned(),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","tenant_id":0}}"#),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","tenant_id":1}}"#),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","preemption_outcome":"move"}}"#),
        format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","preemption_outcome":"stop"}}"#),
    ] {
        let (status, resp) = post_json(addr, admin, &body);
        assert_eq!(status, 400, "request={body} body={resp}");
    }
    let (status, body) = post_json(
        addr,
        admin,
        &format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","preemption_outcome":"terminate"}}"#),
    );
    assert_eq!(status, 201, "body={body}");
}

#[test]
fn get_and_list_sandboxes_expose_runtime_field() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, tenant_key) = start(&log, true);
    let addr = api.local_addr();
    let admin = Some("fleet-admin");
    let tenant = tenant_key.as_deref();

    let (status, rvisor_create) =
        post_json(addr, tenant, r#"{"runtime":"rvisor","memory_mib":64}"#);
    assert_eq!(status, 201, "body={rvisor_create}");
    assert!(
        rvisor_create.contains(r#""runtime":"rvisor""#),
        "POST create response missing runtime=rvisor: {rvisor_create}"
    );
    let rvisor_job = job_id_of(&rvisor_create);

    let (status, bare_create) = post_json(
        addr,
        admin,
        &format!(r#"{{"runtime":"bare","spec_digest":"{SPEC}","memory_mib":64}}"#),
    );
    assert_eq!(status, 201, "body={bare_create}");
    assert!(
        bare_create.contains(r#""runtime":"bare""#),
        "POST create response missing runtime=bare: {bare_create}"
    );
    let bare_job = job_id_of(&bare_create);

    let rvisor_id = format!("{}:{}", rvisor_job.shard, rvisor_job.sequence);
    let bare_id = format!("{}:{}", bare_job.shard, bare_job.sequence);

    // GET /v1/sandboxes/<id> exposes "runtime":"rvisor" for sandboxes.
    let (status, body) = send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{rvisor_id}"),
        admin,
        "application/json",
        "",
    );
    assert_eq!(status, 200, "body={body}");
    assert!(
        body.contains(r#""runtime":"rvisor""#),
        "GET rvisor job missing runtime=rvisor: {body}"
    );

    let (status, body) = send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{rvisor_id}"),
        tenant,
        "application/json",
        "",
    );
    assert_eq!(status, 200, "body={body}");
    assert!(
        body.contains(r#""runtime":"rvisor""#),
        "tenant GET rvisor job missing runtime=rvisor: {body}"
    );

    // GET /v1/sandboxes/<id> exposes "runtime":"bare" for bare jobs.
    let (status, body) = send(
        addr,
        "GET",
        &format!("/v1/sandboxes/{bare_id}"),
        admin,
        "application/json",
        "",
    );
    assert_eq!(status, 200, "body={body}");
    assert!(
        body.contains(r#""runtime":"bare""#),
        "GET bare job missing runtime=bare: {body}"
    );

    // GET /v1/sandboxes as admin includes both with their respective runtimes.
    let (status, list_body) = send(addr, "GET", "/v1/sandboxes", admin, "application/json", "");
    assert_eq!(status, 200, "body={list_body}");
    let array_start = list_body.find('[').expect("sandboxes array start") + 1;
    let array_end = list_body.rfind(']').expect("sandboxes array end");
    let entries: Vec<&str> = list_body[array_start..array_end].split("},{").collect();
    assert_eq!(entries.len(), 2, "body={list_body}");
    let rvisor_entry = entries
        .iter()
        .find(|e| e.contains(&format!(r#""job_id":"{rvisor_id}""#)))
        .expect("rvisor entry in admin list");
    assert!(
        rvisor_entry.contains(r#""runtime":"rvisor""#),
        "rvisor list entry missing runtime=rvisor: {rvisor_entry}"
    );
    let bare_entry = entries
        .iter()
        .find(|e| e.contains(&format!(r#""job_id":"{bare_id}""#)))
        .expect("bare entry in admin list");
    assert!(
        bare_entry.contains(r#""runtime":"bare""#),
        "bare list entry missing runtime=bare: {bare_entry}"
    );

    // GET /v1/sandboxes as tenant sees only its rvisor sandbox with "runtime":"rvisor".
    let (status, tenant_list) = send(addr, "GET", "/v1/sandboxes", tenant, "application/json", "");
    assert_eq!(status, 200, "body={tenant_list}");
    assert!(
        tenant_list.contains(r#""runtime":"rvisor""#),
        "tenant list missing runtime=rvisor: {tenant_list}"
    );
    assert!(
        !tenant_list.contains(r#""runtime":"bare""#),
        "tenant list leaked bare job: {tenant_list}"
    );
}
