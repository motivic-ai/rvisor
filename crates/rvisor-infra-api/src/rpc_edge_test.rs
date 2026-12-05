use super::*;
use std::sync::atomic::AtomicBool;

use rvisor_infra_log::{ShardLog, SharedShardLog};
use rvisor_protocol::LeaderTerm;

use crate::backend::{ApiBackend, LogBackend};
use crate::directory::{CertificateKeySource, IngressDirectory, TenantAliasDirectory};
use crate::internal_ingress::{
    IngressSignRateLimit, SignRateLimiter, VersionWaiterSlots, WakeDemandTracker,
};
use crate::routes::AdminKeyHash;
use crate::tenancy::TenantRegistry;

fn make_state(admin_key: Option<&str>, signer_key: Option<&str>) -> ApiState {
    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    ApiState {
        backend: LogBackend::from_config(ApiBackend::EmbeddedLog(log), Duration::from_secs(1))
            .expect("embedded backend"),
        admin_key: admin_key.map(|k| AdminKeyHash::from_plaintext(k).unwrap()),
        ingress_signer_key: signer_key.map(|k| AdminKeyHash::from_plaintext(k).unwrap()),
        tenants: TenantRegistry::new(),
        aliases: TenantAliasDirectory::new(),
        ingress: IngressDirectory::default(),
        certs: CertificateKeySource::new(),
        service_tokens: crate::service_auth::ServiceTokenStore::new(),
        router_tokens: crate::router_tokens::RouterTokenStore::new(),
        functions: Arc::new(crate::functions::FunctionPoolStore::default()),
        workflows: crate::workflows::WorkflowStore::new(),
        secrets: crate::secrets::SecretStoreHandle::in_memory(),
        billing: crate::billing::BillingStoreHandle::in_memory(),
        image_builds: crate::image_builds::ImageBuildStore::new(),
        context_upload_limits: crate::image_build_contexts::ContextUploadLimits::default(),
        context_upload_slots: crate::image_build_contexts::ContextUploadSlots::new(1),
        ingress_wakeup_handler: None,
        wake_demand: WakeDemandTracker::new(),
        version_waiters: VersionWaiterSlots::new(1),
        ingress_remote_signer: None,
        ingress_sign_limiter: SignRateLimiter::new(IngressSignRateLimit::default()),
        cron_triggers: crate::cron::CronTriggerStore::new(),
        membership: None,
        spec_store: None,
        worker_rpc_timeout: Duration::from_secs(1),
        worker_mtls: None,
        terminate_wait_timeout: Duration::from_secs(1),
        default_wait_timeout_ms: 1000,
        enable_batch_tier: false,
        stop: Arc::new(AtomicBool::new(false)),
        attaches: crate::console::AttachSlots::new(1),
        execs: crate::exec::ExecSlots::new(1),
        peer_key: None,
        tunnel_token_key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &[0x42u8; 32]),
        tunnel_watch_rounds: std::sync::atomic::AtomicU64::new(0),
        attach_ticket_issuer: None,
        attach_ticket_ttl_ms: rvisor_protocol::DEFAULT_ATTACH_TICKET_TTL_MS,
        attach_ticket_edge_addr: None,
        data_grant_issuer: None,
        data_grant_audience: None,
        data_grant_default_ttl_ms: crate::DEFAULT_DATA_GRANT_TTL_MS,
        admission_hold: crate::functions::ADMISSION_HOLD,
        admission_valid_ms: crate::functions::ADMISSION_VALID,
        admission_sample_stale: crate::functions::ADMISSION_SAMPLE_STALE,
        clock: None,
        snapshots: crate::routes::SnapshotIdMap::new(),
        idle_tracker: Arc::new(crate::idle_pause::IdleActivityTracker::new()),
        named_registry: crate::named_registry::NamedRegistryHandle::in_memory(),
        bucket_mounts: crate::bucket_mounts::BucketMountRegistry::new(),
        self_weak: std::sync::OnceLock::new(),
        resume_ready_in_flight: std::sync::Mutex::new(std::collections::HashSet::new()),
        control_store: None,
        history: crate::control_store::HistoryStore::in_memory(),
        idle_pause_lease: Arc::new(crate::control_store::SingletonLeaseGate::always_leader(
            crate::control_store::CONTROL_LEASE_IDLE_PAUSE,
        )),
        tunnel_watcher_lease: Arc::new(crate::control_store::SingletonLeaseGate::always_leader(
            crate::control_store::CONTROL_LEASE_TUNNEL_WATCHER,
        )),
        region_fallback: None,
        meshes: Arc::new(crate::meshes::MeshStore::in_memory()),
    }
}

fn make_ctx(auth_token: Option<&str>, meta: Vec<(&str, &str)>) -> RequestContext {
    RequestContext {
        method_id: METHOD_LIST_SANDBOXES,
        stream_id: 1,
        flags: 0,
        deadline_at: Instant::now() + Duration::from_secs(5),
        auth_token: auth_token.map(ToOwned::to_owned),
        metadata: meta
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
    }
}

#[test]
fn open_mode_returns_unauthenticated_and_rejects_signer_key_and_smuggling() {
    let state = make_state(None, Some("signer-tok-123"));

    // Open mode with no auth returns Unauthenticated (never Admin).
    let id = authenticate_rpc(&make_ctx(None, vec![]), &state).expect("open mode allowed");
    assert_eq!(id, AuthIdentity::Unauthenticated);

    // Signer key in auth_token -> Unauthenticated.
    assert_eq!(
        authenticate_rpc(&make_ctx(Some("signer-tok-123"), vec![]), &state)
            .unwrap_err()
            .code,
        StatusCode::Unauthenticated
    );

    // Signer key in authorization metadata -> Unauthenticated.
    assert_eq!(
        authenticate_rpc(
            &make_ctx(None, vec![("authorization", "Bearer signer-tok-123")]),
            &state
        )
        .unwrap_err()
        .code,
        StatusCode::Unauthenticated
    );

    // Signer key smuggled alongside another auth_token -> Unauthenticated.
    assert_eq!(
        authenticate_rpc(
            &make_ctx(
                Some("other-tok"),
                vec![("Authorization", "Bearer signer-tok-123")]
            ),
            &state
        )
        .unwrap_err()
        .code,
        StatusCode::Unauthenticated
    );

    // Dual auth smuggling even without signer key -> Unauthenticated.
    assert_eq!(
        authenticate_rpc(
            &make_ctx(Some("tok-a"), vec![("authorization", "Bearer tok-a")]),
            &state
        )
        .unwrap_err()
        .code,
        StatusCode::Unauthenticated
    );
}

#[test]
fn auth_mode_rejects_dual_auth_and_non_graphic_tokens() {
    let state = make_state(Some("admin-secret"), None);

    // Dual auth with matching admin token in both channels -> Unauthenticated.
    assert_eq!(
        authenticate_rpc(
            &make_ctx(
                Some("admin-secret"),
                vec![("authorization", "Bearer admin-secret")]
            ),
            &state
        )
        .unwrap_err()
        .code,
        StatusCode::Unauthenticated
    );

    // Control chars, internal space, DEL, and non-ASCII -> Unauthenticated.
    for bad in [
        "admin-secret\r\n",
        "admin\0secret",
        "admin\x1fsecret",
        "admin\x7fsecret",
        "admin secret",
        "admin\u{00A0}secret",
    ] {
        assert_eq!(
            authenticate_rpc(&make_ctx(Some(bad), vec![]), &state)
                .unwrap_err()
                .code,
            StatusCode::Unauthenticated,
            "expected rejection for auth_token={bad:?}"
        );
        assert_eq!(
            authenticate_rpc(
                &make_ctx(None, vec![("authorization", &format!("Bearer {bad}"))]),
                &state
            )
            .unwrap_err()
            .code,
            StatusCode::Unauthenticated,
            "expected rejection for metadata={bad:?}"
        );
    }
}

#[test]
fn rpc_auth_rejects_scoped_router_tokens_in_open_and_authenticated_modes() {
    for admin in [None, Some("admin-secret")] {
        let state = make_state(admin, None);
        let issued = state
            .router_tokens
            .issue(10, "svc-a", "router-1", 1_700_000_000_000)
            .expect("issue router token");
        let tok = issued.token.as_str();
        let bearer = format!("Bearer {tok}");

        for ctx in [
            make_ctx(Some(tok), vec![]),
            make_ctx(None, vec![("authorization", &bearer)]),
            make_ctx(None, vec![("authorization", tok)]),
            make_ctx(Some("other"), vec![("authorization", &bearer)]),
        ] {
            assert_eq!(
                authenticate_rpc(&ctx, &state).unwrap_err().code,
                StatusCode::PermissionDenied,
                "router token must be rejected on RVRP (admin={admin:?})"
            );
        }
    }
}
