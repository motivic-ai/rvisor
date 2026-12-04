#![forbid(unsafe_code)]

//! `runtime: bare` on the create route: admin key only, fail closed for everyone else.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore, hash_index};
use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, SpecStore, TenantQuotaMode, TenantRecord, TenantRegistry,
    format_blob_id_hex,
};
use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::{
    CreateMode, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, PreemptionOutcome,
};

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
    body[start..]
        .split_once('"')
        .unwrap()
        .0
        .parse::<JobId>()
        .expect("job id text")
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
    let path = format!("/v1/sandboxes/{}", bare_job);
    let (status, body) = send(addr, "GET", &path, tenant, "application/json", "");
    assert_eq!(status, 404, "body={body}");
    let (status, body) = send(addr, "GET", "/v1/sandboxes", tenant, "application/json", "");
    assert_eq!(status, 200, "body={body}");
    assert!(!body.contains(&format!("\"{}\"", bare_job)), "body={body}");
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
        format!(
            r#"{{"runtime":"bare","spec_digest":"{SPEC}","mode":"resume","job_id":"job-0000000000000001"}}"#
        ),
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

    let rvisor_id = rvisor_job.to_string();
    let bare_id = bare_job.to_string();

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

#[test]
fn vivid_tenant_create_retry_read_and_authentication() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, tenant_key) = start(&log, true);
    let tenant = tenant_key.as_deref();
    let addr = api.local_addr();
    let payload = r#"{"runtime":"vivid","tier":"spot","memory_mib":384,"request_id":"0102030405060708090a0b0c0d0e0f10"}"#;
    let (status, body) = post_json(addr, tenant, payload);
    assert_eq!(status, 201, "{body}");
    let id = job_id_of(&body);
    let rec = log.query_job(id).create_request.unwrap();
    assert_eq!(rec.runtime, JobRuntime::Vivid);
    assert_eq!(
        rec.flags.preemption_outcome().unwrap(),
        PreemptionOutcome::Terminate
    );
    assert_eq!(rec.tenant_id, 1);
    assert_eq!(rec.memory_mib, 384);
    assert_eq!(rec.flags.tier().unwrap(), rvisor_protocol::JobTier::Spot);
    let (status, retry) = post_json(addr, tenant, payload);
    assert_eq!(status, 200, "{retry}");
    assert_eq!(job_id_of(&retry), id);
    for path in [format!("/v1/sandboxes/{id}"), "/v1/sandboxes".into()] {
        let (status, body) = send(addr, "GET", &path, tenant, "application/json", "");
        assert_eq!(status, 200, "{body}");
        assert!(body.contains(r#""runtime":"vivid""#), "{body}");
        assert!(body.contains(&id.to_string()), "{body}");
    }
    let rvisor = payload.replace("vivid", "rvisor");
    let (status, body) = post_json(addr, tenant, &rvisor);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("request_id_conflict"), "{body}");
    assert_eq!(log.query_job(id).create_request, Some(rec));

    let rvisor = rvisor.replace("01020304", "02020304");
    let (status, body) = post_json(addr, tenant, &rvisor);
    assert_eq!(status, 201, "{body}");
    let other_id = job_id_of(&body);
    let other = log.query_job(other_id).create_request.unwrap();
    assert_eq!(other.runtime, JobRuntime::Rvisor);
    let (status, body) = post_json(addr, tenant, &rvisor.replace("rvisor", "vivid"));
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("request_id_conflict"), "{body}");
    assert_eq!(log.query_job(other_id).create_request, Some(other));
    assert_eq!(log.list_jobs().len(), 2);
    for (first, second, id_byte) in [("bare", "rvisor", "b1"), ("rvisor", "bare", "b2")] {
        let create = |runtime| {
            post_json(
                addr,
                Some("fleet-admin"),
                &format!(
                    r#"{{"runtime":"{runtime}","request_id":"{}","spec_digest":"{SPEC}"}}"#,
                    id_byte.repeat(16)
                ),
            )
        };
        let (status, body) = create(first);
        assert_eq!(status, 201, "{first}: {body}");
        let id = job_id_of(&body);
        let before = log.query_job(id);
        let (status, body) = create(second);
        assert_eq!(status, 409, "{first} then {second}: {body}");
        assert!(body.contains("request_id_conflict"), "{body}");
        assert_eq!(log.query_job(id), before);
    }
    for runtime in ["rvisor", "vivid"] {
        let (status, body) = post_json(addr, None, &format!(r#"{{"runtime":"{runtime}"}}"#));
        assert_eq!(status, 401, "{body}");
        let (status, body) = post_json(
            addr,
            tenant,
            &format!(r#"{{"runtime":"{runtime}","tenant_id":2}}"#),
        );
        assert_eq!(status, 403, "{body}");
        assert!(body.contains("tenant_mismatch"), "{body}");
    }
    let revoked = api.tenants().issue_api_key(1, "revoked").unwrap();
    assert!(
        api.tenants()
            .revoke_api_key(1, &revoked.metadata.key_id)
            .unwrap()
    );
    let (status, body) = post_json(addr, Some(&revoked.plaintext_key), payload);
    assert_eq!(status, 401, "{body}");
}

#[test]
fn vivid_create_refuses_unsupported_features_in_json_and_text() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, key) = start(&log, true);
    let addr = api.local_addr();
    let mut null_fields = String::from(r#"{"runtime":"vivid""#);
    let mut refuse = |field: &str, value: &str, message: &str| {
        null_fields.push_str(&format!(r#","{field}":null"#));
        for (ct, payload) in [
            (
                "application/json",
                format!(r#"{{"runtime":"vivid","{field}":{value}}}"#),
            ),
            (
                "text/plain",
                format!("runtime=vivid\n{field}={}\n", value.trim_matches('"')),
            ),
        ] {
            let (status, body) = post(addr, key.as_deref(), ct, &payload);
            assert_eq!(status, 400, "{payload}: {body}");
            assert!(
                body.contains("invalid_request") && body.contains(message),
                "{payload}: {body}"
            );
        }
    };
    for (fields, value, message) in [
        (
            "port ports exposed_ports encrypted_ports unencrypted_ports h2_ports tunnel tunnels ingress ingress_routes alias name hostname",
            "[8080]",
            "runtime `vivid` does not support ports, tunnels, ingress routes or network aliases",
        ),
        (
            "network_policy net_policy egress_policy network_id policy_id egress_kbps",
            "7",
            "runtime `vivid` does not support network or egress policy",
        ),
        (
            "mesh meshes mesh_ids mesh_memberships",
            "[1]",
            "runtime `vivid` does not support mesh memberships",
        ),
        (
            "gpu gpus",
            r#"{"kind":"h100","count":1}"#,
            "runtime `vivid` does not support gpu requests",
        ),
        (
            "volumes volume_mounts",
            r#"["data"]"#,
            "runtime `vivid` does not support volumes",
        ),
    ] {
        for field in fields.split_whitespace() {
            refuse(field, value, message);
        }
    }
    for (field, value) in [
        ("unknown_field", "0"),
        ("arch", r#""aarch64""#),
        ("os", r#""linux""#),
        ("cpu_caps", "[]"),
        ("cpu_perf", "1.5"),
        ("cpu_class", r#""zen5""#),
        ("region", r#""us-west""#),
        ("disk_mib", "20480"),
        ("vcpus_limit", "2"),
        ("ram_mib_limit", "768"),
        ("max_pids", "32"),
        ("max_open_fds", "64"),
        ("constraints", r#"{"gpu":{}}"#),
        ("options", r#"{"volume_mounts":[]}"#),
    ] {
        refuse(
            field,
            value,
            &format!("runtime `vivid` does not take `{field}`"),
        );
    }
    let digest = format!(r#""{SPEC}""#);
    for (field, value) in [
        ("spec", digest.as_str()),
        ("spec_digest", &digest),
        ("image_digest", &digest),
        ("argv", "[]"),
        ("env", "{}"),
        ("tty", "false"),
    ] {
        refuse(
            field,
            value,
            &format!(
                "runtime `vivid` selects its root only with `image` in this slice and does not take `{field}`"
            ),
        );
    }
    for (field, canonical) in [
        ("manifest", "manifest_digest"),
        ("snapshot_digest", "manifest_digest"),
        ("preemption", "preemption_outcome"),
    ] {
        refuse(
            field,
            r#""""#,
            &format!("runtime `vivid` does not take `{field}`; use `{canonical}`"),
        );
    }
    let zero = "00".repeat(32);
    for (ct, payload) in [
        (
            "application/json",
            format!(
                r#"{{"runtime":"vivid","manifest_digest":"{zero}","snapshot_digest":"{SPEC}"}}"#
            ),
        ),
        (
            "text/plain",
            format!("runtime=vivid\nmanifest_digest={zero}\nsnapshot_digest={SPEC}"),
        ),
    ] {
        let (status, body) = post(addr, key.as_deref(), ct, &payload);
        assert_eq!(status, 400, "{payload}: {body}");
        assert!(
            body.contains("invalid_request")
                && body.contains("does not take `snapshot_digest`; use `manifest_digest`"),
            "{body}"
        );
    }
    for value in ["", "null"] {
        let (status, body) = post(
            addr,
            key.as_deref(),
            "text/plain",
            &format!("runtime=vivid\noptions={value}"),
        );
        assert_eq!(status, 400, "{body}");
        assert!(
            body.contains("invalid_request") && body.contains("does not take `options`"),
            "{body}"
        );
    }
    for (ct, payload, message) in [
        (
            "application/json",
            r#"{"runtime":"vivid","spec_digest":"unavailable","spec_digest":null}"#,
            "duplicate key `spec_digest` in JSON object at byte 47",
        ),
        (
            "text/plain",
            "runtime=vivid\nvcpus={\"requested\":2,\"limit\":4}\nvcpus=1",
            "duplicate key `vcpus` in key=value payload",
        ),
        (
            "application/json",
            r#"{"runtime":"vivid","vcpus":{"requested":2,"requested":1}}"#,
            "duplicate key `requested` in JSON object at byte 42",
        ),
        (
            "application/json",
            r#"{"runtime":"rvisor","memory_mib":64,"memory_mib":128}"#,
            "duplicate key `memory_mib` in JSON object at byte 36",
        ),
        (
            "text/plain",
            "runtime=rvisor\nmemory_mib=64\nmemory_mib=128",
            "duplicate key `memory_mib` in key=value payload",
        ),
    ] {
        let (status, body) = post(addr, key.as_deref(), ct, payload);
        assert_eq!(status, 400, "{payload}: {body}");
        assert!(
            body.contains("invalid_request") && body.contains(message),
            "{payload}: {body}"
        );
    }
    assert!(log.list_jobs().is_empty());
    null_fields.push('}');
    let (status, body) = post_json(addr, key.as_deref(), &null_fields);
    assert_eq!(status, 201, "{body}");
}

#[test]
fn vivid_create_modes_outcomes_and_tiers() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, key) = start(&log, true);
    let create = |fields: &str| {
        post_json(
            api.local_addr(),
            key.as_deref(),
            &format!(r#"{{"runtime":"vivid",{fields}}}"#),
        )
    };
    for (ct, payload, path, field) in [
        (
            "application/json",
            r#"{"runtime":"vivid","wait_ready":false,"wait":true}"#,
            "/v1/sandboxes",
            "wait",
        ),
        (
            "text/plain",
            "runtime=vivid\nwait_ready=false\nwait=1",
            "/v1/sandboxes",
            "wait",
        ),
        (
            "application/json",
            r#"{"runtime":"vivid","wait":true}"#,
            "/v1/sandboxes?wait=0",
            "wait",
        ),
        (
            "text/plain",
            "runtime=vivid\nwait_timeout_ms=37",
            "/v1/sandboxes?wait_timeout_ms=41",
            "wait_timeout_ms",
        ),
    ] {
        let (status, body) = send(api.local_addr(), "POST", path, key.as_deref(), ct, payload);
        assert_eq!(status, 400, "{payload}: {body}");
        assert!(
            body.contains("invalid_request") && body.contains(&format!("`{field}`")),
            "{body}"
        );
    }
    let query_create = |query, runtime| {
        send(
            api.local_addr(),
            "POST",
            &format!("/v1/sandboxes?{query}"),
            key.as_deref(),
            "application/json",
            &format!(r#"{{"runtime":"{runtime}"}}"#),
        )
    };
    for (query, message) in [
        (
            "arch=aarch64",
            "runtime `vivid` does not take the query parameter `arch`",
        ),
        (
            "stream_shell=1&stream_shell=0",
            "runtime `vivid` takes the query parameter `stream_shell` once",
        ),
        (
            "wait=1&wait=1",
            "runtime `vivid` takes the query parameter `wait` once",
        ),
        (
            "wait_timeout_ms=5&wait_timeout_ms=5",
            "runtime `vivid` takes the query parameter `wait_timeout_ms` once",
        ),
    ] {
        let (status, body) = query_create(query, "vivid");
        assert_eq!(status, 400, "{query}: {body}");
        assert!(
            body.contains("invalid_request") && body.contains(message),
            "{query}: {body}"
        );
    }
    assert!(log.list_jobs().is_empty());
    for (query, runtime) in [("stream_shell=0", "vivid"), ("arch=aarch64", "rvisor")] {
        let (status, body) = query_create(query, runtime);
        assert_eq!(status, 201, "{query}: {body}");
    }
    for fields in [
        format!(r#""manifest_digest":"{SPEC}""#),
        format!(r#""mode":"clone","manifest_digest":"{SPEC}""#),
        r#""mode":"clone""#.into(),
        r#""mode":"resume","job_id":"job-0000000000000001""#.into(),
    ] {
        let (status, body) = create(&fields);
        assert_eq!(status, 400, "{fields}: {body}");
        assert!(
            body.contains("vivid") && body.contains("cannot be checkpointed yet"),
            "{body}"
        );
    }
    for outcome in ["move", "stop"] {
        let (status, body) = create(&format!(r#""preemption_outcome":"{outcome}""#));
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("vivid") && body.contains(outcome), "{body}");
    }
    let (status, body) = create(r#""tier":"batch""#);
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("batch"), "{body}");
    let (status, body) = create(r#""preemption_outcome":"terminate""#);
    assert_eq!(status, 201, "{body}");
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_default_wait_timeout(Duration::from_secs(30))
        .with_batch_tier(true),
    )
    .unwrap();
    // The client read timeout is shorter than the default wait. This job has no worker.
    let (status, body) = send(
        api.local_addr(),
        "POST",
        "/v1/sandboxes?wait=1&wait_timeout_ms=1",
        None,
        "application/json",
        r#"{"runtime":"vivid"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let now = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    };
    let before = now();
    let deadline = before + 300_000;
    let (status, body) = post_json(
        api.local_addr(),
        None,
        &format!(
            r#"{{
        "runtime":"vivid", "kind":"sandbox", "request_id":"{request_id}", "tenant_id":17,
        "mode":"create", "job_id":"{zero_job}", "manifest_digest":"{zero_digest}",
        "tier":"batch", "within_ms":60000, "deadline_unix_ms":{deadline}, "preemption_outcome":"terminate",
        "cpu_millis":1750, "memory_mib":768, "shape_class":3,
        "wait_ready":false, "wait":false, "wait_timeout_ms":37,
        "sensitive":true, "policy_id":0, "egress_kbps":0
    }}"#,
            request_id = "12".repeat(16),
            zero_job = JobId::ZERO,
            zero_digest = "00".repeat(32)
        ),
    );
    assert_eq!(status, 201, "{body}");
    let record = log.query_job(job_id_of(&body)).create_request.unwrap();
    assert_eq!(record.runtime, JobRuntime::Vivid);
    assert_eq!(record.kind, JobKind::Sandbox);
    assert_eq!(record.tenant_id, 17);
    assert_eq!(record.request_id, [0x12; 16]);
    assert_eq!(record.job_id, JobId::ZERO);
    assert_eq!(record.manifest_digest, [0; 32]);
    assert_eq!(record.spec_digest, [0; 32]);
    assert_eq!(record.flags.mode(), CreateMode::Create);
    assert_eq!(record.flags.tier().unwrap(), JobTier::Batch);
    assert_eq!(
        record.flags.preemption_outcome().unwrap(),
        PreemptionOutcome::Terminate
    );
    assert!((before + 60_000..=now() + 60_000).contains(&record.batch_start_deadline_unix_ms));
    assert_eq!(record.deadline_unix_ms, deadline);
    assert_eq!(record.cpu_millis, 1750);
    assert_eq!(record.memory_mib, 768);
    assert_eq!(record.shape_class, 3);
    assert!(record.flags.is_sensitive());
    assert_eq!(record.policy_id, 0);
}

#[test]
fn vivid_only_runs_sandboxes() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, key) = start(&log, true);
    for kind in ["image-build", "function", "workflow"] {
        let (status, body) = post_json(
            api.local_addr(),
            key.as_deref(),
            &format!(r#"{{"kind":"{kind}","runtime":"vivid"}}"#),
        );
        assert_eq!(status, 501, "{body}");
        assert!(
            body.contains("vivid") && body.contains("sandboxes only"),
            "{body}"
        );
    }
    for (path, payload) in [
        (
            "/v1/functions",
            r#"{"name":"f","image":"img","queue_object_id":1,"runtime":"vivid"}"#,
        ),
        ("/v1/workflows", r#"{"name":"w","runtime":"vivid"}"#),
    ] {
        let (status, body) = send(
            api.local_addr(),
            "POST",
            path,
            key.as_deref(),
            "application/json",
            payload,
        );
        assert_eq!(status, 400, "{body}");
        assert!(
            body.contains("vivid") && body.contains("sandboxes only"),
            "{body}"
        );
    }
    let (status, body) = send(
        api.local_addr(),
        "POST",
        "/v1/workflows",
        key.as_deref(),
        "application/json",
        r#"{"name":"w"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let (status, body) = send(
        api.local_addr(),
        "PATCH",
        "/v1/workflows/w",
        key.as_deref(),
        "application/json",
        r#"{"runtime":"vivid"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("vivid") && body.contains("sandboxes only"),
        "{body}"
    );
}

#[test]
fn vivid_aliases_and_ingress_refused_for_tenant_and_admin() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (api, key) = start(&log, true);
    let (status, body) = post_json(api.local_addr(), key.as_deref(), r#"{"runtime":"vivid"}"#);
    assert_eq!(status, 201, "{body}");
    let id = job_id_of(&body);
    for auth in [key.as_deref(), Some("fleet-admin")] {
        for (method, path, payload, feature) in [
            (
                "PUT",
                "/v1/aliases/test",
                format!(r#"{{"tenant_id":1,"job_id":"{id}"}}"#),
                "alias",
            ),
            (
                "POST",
                "/v1/ingress/routes",
                format!(
                    r#"{{"tenant_id":1,"hostname":"test.apps.rvisor.local","job_id":"{id}","port":8080}}"#
                ),
                "ingress",
            ),
            (
                "POST",
                "/v1/ingress/routes",
                format!(
                    r#"{{"tenant_id":1,"hostname":"net.apps.rvisor.local","job_id":"{id}","network_id":7,"port":8080}}"#
                ),
                "ingress",
            ),
            (
                "POST",
                "/v1/ingress/routes",
                format!(
                    r#"{{"tenant_id":1,"hostname":"pool.apps.rvisor.local","target":{{"kind":"replica_pool","service_id":"svc","replicas":[{{"job_id":"{id}","endpoint":"localhost"}}]}}}}"#
                ),
                "ingress",
            ),
        ] {
            let (status, body) = send(
                api.local_addr(),
                method,
                path,
                auth,
                "application/json",
                &payload,
            );
            assert_eq!(status, 400, "{path}: {body}");
            assert!(
                body.contains("vivid") && body.contains(feature),
                "{path}: {body}"
            );
        }
    }
}

struct TestTempDir(PathBuf);

impl TestTempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-api-vivid-img-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn vivid_image_admission_composes_spec_and_enforces_dedup_and_store_presence() {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let (no_store_api, no_store_tenant) = start(&log, true);
    let (status, body) = post_json(
        no_store_api.local_addr(),
        no_store_tenant.as_deref(),
        r#"{"runtime":"vivid","image":"img-a"}"#,
    );
    assert_eq!(status, 501, "{body}");
    assert!(body.contains("inline_spec_unavailable"), "{body}");
    let (status, body) = post_json(
        no_store_api.local_addr(),
        no_store_tenant.as_deref(),
        r#"{"runtime":"vivid"}"#,
    );
    assert_eq!(status, 201, "{body}");

    let tmp = TestTempDir::new("admission");
    let store = Arc::new(LocalDirStore::open(&tmp.0).expect("open blob store"));
    let img_a_bytes = b"vivid-image-a";
    let img_b_bytes = b"vivid-image-b";
    let img_a = hash_index(img_a_bytes);
    let img_b = hash_index(img_b_bytes);
    store.put(&img_a, img_a_bytes).expect("put img_a");
    store.put(&img_b, img_b_bytes).expect("put img_b");
    let expected_spec_a = ColdBootSpec {
        image: img_a,
        argv: Vec::new(),
        env: Vec::new(),
        tty: false,
        options: Default::default(),
    };
    let expected_spec_a_id = hash_index(&expected_spec_a.encode().unwrap());

    let spec_store = SpecStore::new(store.clone())
        .with_image_alias("img-a", img_a)
        .unwrap()
        .with_image_alias("img-b", img_b)
        .unwrap();

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let reg = TenantRegistry::new();
    reg.create_tenant(TenantRecord::new(1, "tenant-a", TenantQuotaMode::HomeShard))
        .unwrap();
    let tenant_key = reg.issue_api_key(1, "default").unwrap().plaintext_key;
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_api_key(Some("fleet-admin".into()))
        .with_tenants(reg)
        .with_spec_store(spec_store),
    )
    .unwrap();
    let addr = api.local_addr();

    // JSON create with named image composes and stores ColdBootSpec.
    let req_img =
        r#"{"runtime":"vivid","image":"img-a","request_id":"aa0102030405060708090a0b0c0d0e0f"}"#;
    let (status, body) = post_json(addr, Some(&tenant_key), req_img);
    assert_eq!(status, 201, "{body}");
    let id_json = job_id_of(&body);
    let rec = log.query_job(id_json).create_request.unwrap();
    assert_eq!(rec.runtime, JobRuntime::Vivid);
    assert_eq!(rec.spec_digest, expected_spec_a_id.digest);
    assert_eq!(
        store.get_cold_boot_spec(&expected_spec_a_id).unwrap(),
        expected_spec_a
    );

    // Idempotent retry with the same image succeeds (200) and returns the same job.
    let (status, body) = post_json(addr, Some(&tenant_key), req_img);
    assert_eq!(status, 200, "{body}");
    assert_eq!(job_id_of(&body), id_json);

    // Retry with a different image or with zero-spec conflicts (409).
    let (status, body) = post_json(
        addr,
        Some(&tenant_key),
        r#"{"runtime":"vivid","image":"img-b","request_id":"aa0102030405060708090a0b0c0d0e0f"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("request_id_conflict"), "{body}");
    let (status, body) = post_json(
        addr,
        Some(&tenant_key),
        r#"{"runtime":"vivid","request_id":"aa0102030405060708090a0b0c0d0e0f"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("request_id_conflict"), "{body}");

    // Zero-spec create followed by named-image retry with the same request_id conflicts (409).
    let (status, body) = post_json(
        addr,
        Some(&tenant_key),
        r#"{"runtime":"vivid","image":null,"request_id":"bb0102030405060708090a0b0c0d0e0f"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let id_zero = job_id_of(&body);
    assert_eq!(
        log.query_job(id_zero).create_request.unwrap().spec_digest,
        [0u8; 32]
    );
    let (status, body) = post_json(
        addr,
        Some(&tenant_key),
        r#"{"runtime":"vivid","image":"img-a","request_id":"bb0102030405060708090a0b0c0d0e0f"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("request_id_conflict"), "{body}");

    // Text/KV form also resolves `image` and records the exact same ColdBootSpec digest.
    let (status, body) = post(
        addr,
        Some(&tenant_key),
        "text/plain",
        "runtime=vivid\nimage=img-a\n",
    );
    assert_eq!(status, 201, "{body}");
    let id_kv: JobId = body
        .lines()
        .find_map(|line| line.strip_prefix("job_id="))
        .unwrap_or_else(|| panic!("job_id line in text body: {body}"))
        .parse()
        .expect("job id text");
    assert_eq!(
        log.query_job(id_kv).create_request.unwrap().spec_digest,
        expected_spec_a_id.digest
    );

    // Unknown image alias, empty KV image, and non-string JSON image are refused (400).
    let (status, body) = post_json(
        addr,
        Some(&tenant_key),
        r#"{"runtime":"vivid","image":"missing"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("unknown_image"), "{body}");
    let (status, body) = post(
        addr,
        Some(&tenant_key),
        "text/plain",
        "runtime=vivid\nimage=\n",
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("unknown_image"), "{body}");
    let (status, body) = post_json(addr, Some(&tenant_key), r#"{"runtime":"vivid","image":42}"#);
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("invalid_request"), "{body}");

    // Raw 66-hex blob id is refused for a tenant key and accepted for the admin key.
    let raw_hex = format_blob_id_hex(&img_a);
    let raw_body = format!(r#"{{"runtime":"vivid","image":"{raw_hex}"}}"#);
    let (status, body) = post_json(addr, Some(&tenant_key), &raw_body);
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("invalid_request"), "{body}");
    let (status, body) = post_json(addr, Some("fleet-admin"), &raw_body);
    assert_eq!(status, 201, "{body}");
    let id_admin = job_id_of(&body);
    assert_eq!(
        log.query_job(id_admin).create_request.unwrap().spec_digest,
        expected_spec_a_id.digest
    );
}
