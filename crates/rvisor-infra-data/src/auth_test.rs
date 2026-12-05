use super::*;
use crate::error::StatusCode;
use crate::tls::{DEFAULT_DATA_CLIENT_ROLES, DEFAULT_DATA_SVID_SHARD};

#[test]
fn every_opcode_has_its_grant_rule() {
    use GrantRule::{AnyBit, Bit, Free, Named, Never};
    let (bit0, bit1) = (Bit(DATA_GRANT_OP_READ), Bit(DATA_GRANT_OP_WRITE));
    let table: &[(Opcode, GrantRule)] = &[
        (Opcode::Hello, Free),
        (Opcode::Ping, Free),
        (Opcode::OpenSession, Never),
        (Opcode::HeartbeatSession, Never),
        (Opcode::CloseSession, Never),
        (Opcode::CreateOrOpenObject, Named),
        (Opcode::DeleteObject, Bit(DATA_GRANT_OP_DELETE)),
        (Opcode::ListObjects, Never),
        (Opcode::CancelStream, Free),
        (Opcode::BlobRoots, Never),
        (Opcode::SessionOpenFenced, Never),
        (Opcode::OpenObject, Named),
        (Opcode::ObjectScan, Never),
        (Opcode::GrantPresent, Never),
        (Opcode::GrantPresentForwarded, Never),
        (Opcode::RingAppend, bit1),
        (Opcode::RingFetch, bit0),
        (Opcode::RingSeek, bit0),
        (Opcode::RingStats, AnyBit),
        (Opcode::QueuePut, bit1),
        (Opcode::QueueGet, bit0),
        (Opcode::QueueAck, bit0),
        (Opcode::QueueNack, bit0),
        (Opcode::QueueStats, AnyBit),
        (Opcode::QueuePeek, bit0),
        (Opcode::DictGet, bit0),
        (Opcode::DictPut, bit1),
        (Opcode::DictDelete, bit1),
        (Opcode::DictCas, bit1),
        (Opcode::DictKeys, bit0),
        (Opcode::DictScan, bit0),
        (Opcode::DictChanges, bit0),
        (Opcode::DictTx, bit1),
        (Opcode::DictLen, bit0),
        (Opcode::DictClear, bit1),
        (Opcode::DictDebit, bit1),
        (Opcode::CounterAdd, bit1),
        (Opcode::CounterGet, bit0),
        (Opcode::CounterSet, bit1),
        (Opcode::CounterCas, bit1),
        (Opcode::LockAcquire, bit1),
        (Opcode::LockRelease, bit1),
        (Opcode::LockRenew, bit1),
        (Opcode::LockCheck, bit0),
        (Opcode::FutureResolve, bit1),
        (Opcode::FutureAwait, bit0),
        (Opcode::FutureSubscribe, bit0),
        (Opcode::FutureAckNotification, bit0),
        (Opcode::SyncDictDelta, Never),
        (Opcode::SyncCounterDelta, Never),
    ];
    for &(opcode, rule) in table {
        assert_eq!(grant_rule(opcode), rule, "{opcode:?}");
    }
    // One row per opcode: every raw value that decodes is in the table.
    let known = (0..=u16::MAX).filter_map(Opcode::from_u16).count();
    assert_eq!(table.len(), known);
}

#[test]
fn exhaustive_opcode_rule_table() {
    // Every Opcode in proto.rs must appear here with its expected autoscaler permission on a
    // reserved namespace (`true` = read opcode, `false` = refused for autoscaler).
    let table: &[(Opcode, bool)] = &[
        // Control / Session / Catalog (0x00xx)
        (Opcode::Hello, false),
        (Opcode::Ping, false),
        (Opcode::OpenSession, false),
        (Opcode::HeartbeatSession, false),
        (Opcode::CloseSession, false),
        (Opcode::CreateOrOpenObject, false),
        (Opcode::DeleteObject, false),
        (Opcode::ListObjects, true),
        (Opcode::CancelStream, false),
        (Opcode::BlobRoots, false),
        (Opcode::SessionOpenFenced, false),
        (Opcode::OpenObject, true),
        (Opcode::ObjectScan, true),
        (Opcode::GrantPresent, false),
        (Opcode::GrantPresentForwarded, false),
        // Ring (0x01xx)
        (Opcode::RingAppend, false),
        (Opcode::RingFetch, true),
        (Opcode::RingSeek, false),
        (Opcode::RingStats, true),
        // Queue (0x02xx)
        (Opcode::QueuePut, false),
        (Opcode::QueueGet, false),
        (Opcode::QueueAck, false),
        (Opcode::QueueNack, false),
        (Opcode::QueueStats, true),
        (Opcode::QueuePeek, true),
        // Dict (0x03xx)
        (Opcode::DictGet, true),
        (Opcode::DictPut, false),
        (Opcode::DictDelete, false),
        (Opcode::DictCas, false),
        (Opcode::DictKeys, true),
        (Opcode::DictScan, true),
        (Opcode::DictChanges, true),
        (Opcode::DictTx, false),
        (Opcode::DictLen, true),
        (Opcode::DictClear, false),
        (Opcode::DictDebit, false),
        // Counter (0x04xx)
        (Opcode::CounterAdd, false),
        (Opcode::CounterGet, true),
        (Opcode::CounterSet, false),
        (Opcode::CounterCas, false),
        // Lock (0x05xx)
        (Opcode::LockAcquire, false),
        (Opcode::LockRelease, false),
        (Opcode::LockRenew, false),
        (Opcode::LockCheck, true),
        // Future (0x06xx)
        (Opcode::FutureResolve, false),
        (Opcode::FutureAwait, true),
        (Opcode::FutureSubscribe, false),
        (Opcode::FutureAckNotification, false),
        // Replication & Cross-Region Sync (0x07xx)
        (Opcode::SyncDictDelta, false),
        (Opcode::SyncCounterDelta, false),
    ];

    // Verify the table covers every valid Opcode in `proto.rs` without duplicates.
    let mut all_opcodes = Vec::new();
    for raw in 0..=u16::MAX {
        if let Some(op) = Opcode::from_u16(raw) {
            all_opcodes.push(op);
        }
    }
    assert_eq!(
        table.len(),
        all_opcodes.len(),
        "opcode rule table must classify every Opcode in proto.rs"
    );
    for op in &all_opcodes {
        assert_eq!(
            table.iter().filter(|(t, _)| t == op).count(),
            1,
            "Opcode::{op:?} must appear exactly once in rule table"
        );
    }

    // Verify every SvidRoleKind appears in RESERVED_ROLE_RULES.
    assert_eq!(RESERVED_ROLE_RULES.len(), DEFAULT_DATA_CLIENT_ROLES.len());
    for role in DEFAULT_DATA_CLIENT_ROLES {
        assert_eq!(
            RESERVED_ROLE_RULES
                .iter()
                .filter(|(r, _)| *r == role)
                .count(),
            1,
            "role {role:?} must appear once in RESERVED_ROLE_RULES"
        );
    }

    let reserved_ns = "rvisor.control";
    let ordinary_namespaces = ["", "tenant-a", "rvisor", "rvisor_control", "app.rvisor.x"];

    for &(opcode, expect_autoscaler_ok) in table {
        assert_eq!(
            is_read_opcode(opcode),
            expect_autoscaler_ok,
            "is_read_opcode mismatch for {opcode:?}"
        );

        // Unauthenticated (no TLS), peer DataNode, and Api are allowed everything.
        assert!(authorize(Caller::None, reserved_ns, opcode).is_ok());
        assert!(authorize(Caller::DataNode, reserved_ns, opcode).is_ok());
        assert!(authorize(Caller::Role(SvidRoleKind::Api), reserved_ns, opcode).is_ok());

        // Autoscaler: read opcodes only on reserved namespaces.
        let auto_res = authorize(Caller::Role(SvidRoleKind::Autoscaler), reserved_ns, opcode);
        if expect_autoscaler_ok {
            assert!(
                auto_res.is_ok(),
                "autoscaler must be allowed {opcode:?} on reserved namespace"
            );
        } else {
            let err = auto_res.expect_err("autoscaler must be refused non-read on reserved");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
            let msg = err.to_string();
            assert!(msg.contains("autoscaler"), "msg missing role: {msg}");
            assert!(msg.contains("reserved"), "msg missing reserved: {msg}");
            assert!(!msg.contains("rvisor.control"), "msg leaked ns/name: {msg}");
        }

        // Every other role is refused on reserved namespaces.
        for role in [
            SvidRoleKind::Worker,
            SvidRoleKind::Switch,
            SvidRoleKind::Edge,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Log,
            SvidRoleKind::Membership,
        ] {
            let err = authorize(Caller::Role(role), reserved_ns, opcode)
                .expect_err("non-control role must be refused on reserved namespace");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
            let msg = err.to_string();
            assert!(msg.contains(role_name(role)), "msg missing role: {msg}");
            assert!(msg.contains("reserved"), "msg missing reserved: {msg}");
        }

        // Ordinary namespaces remain open to every admitted role.
        for ns in ordinary_namespaces {
            assert!(authorize(Caller::None, ns, opcode).is_ok());
            assert!(authorize(Caller::DataNode, ns, opcode).is_ok());
            for role in DEFAULT_DATA_CLIENT_ROLES {
                assert!(
                    authorize(Caller::Role(role), ns, opcode).is_ok(),
                    "role {role:?} must be allowed {opcode:?} on ordinary namespace '{ns}'"
                );
            }
        }
    }
}

#[test]
fn caller_from_verified_svid_classifies_data_nodes_and_roles() {
    let td = "rvisor.test";
    let shard = Some(DEFAULT_DATA_SVID_SHARD);
    let same_region_data =
        SvidId::from_role(td, &SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "n1")).unwrap();
    let cross_region_data =
        SvidId::from_role(td, &SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "n2")).unwrap();
    let other_log_shard = SvidId::from_role(td, &SvidRole::log("us-west", "0", "log-1")).unwrap();
    let api = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).unwrap();
    let autoscaler = SvidId::from_role(td, &SvidRole::autoscaler("us-west", "as-1")).unwrap();
    let worker = SvidId::from_role(td, &SvidRole::worker("us-west", "w-1")).unwrap();

    assert_eq!(
        Caller::from_verified_svid(&same_region_data, Some(td), shard).unwrap(),
        Caller::DataNode
    );
    assert_eq!(
        Caller::from_verified_svid(&cross_region_data, Some(td), shard).unwrap(),
        Caller::DataNode
    );
    assert_eq!(
        Caller::from_verified_svid(&same_region_data, Some(td), None).unwrap(),
        Caller::Role(SvidRoleKind::Log)
    );
    assert_eq!(
        Caller::from_verified_svid(&other_log_shard, Some(td), shard).unwrap(),
        Caller::Role(SvidRoleKind::Log)
    );
    assert_eq!(
        Caller::from_verified_svid(&api, Some(td), shard).unwrap(),
        Caller::Role(SvidRoleKind::Api)
    );
    assert_eq!(
        Caller::from_verified_svid(&autoscaler, Some(td), shard).unwrap(),
        Caller::Role(SvidRoleKind::Autoscaler)
    );
    assert_eq!(
        Caller::from_verified_svid(&worker, Some(td), shard).unwrap(),
        Caller::Role(SvidRoleKind::Worker)
    );

    let wrong_td = SvidId::from_role("other.td", &SvidRole::api("us-west", "api-1")).unwrap();
    assert_eq!(
        Caller::from_verified_svid(&wrong_td, Some(td), shard)
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );

    assert!(authorize_reserved_write(Caller::None, true, Opcode::RingFetch).is_ok());
    assert!(authorize_reserved_write(Caller::DataNode, true, Opcode::RingFetch).is_ok());
    assert!(
        authorize_reserved_write(Caller::Role(SvidRoleKind::Api), true, Opcode::RingFetch).is_ok()
    );
    assert!(
        authorize_reserved_write(
            Caller::Role(SvidRoleKind::Autoscaler),
            false,
            Opcode::RingFetch
        )
        .is_ok()
    );
    assert_eq!(
        authorize_reserved_write(
            Caller::Role(SvidRoleKind::Autoscaler),
            true,
            Opcode::RingFetch
        )
        .unwrap_err()
        .status_code(),
        StatusCode::Unauthorized
    );
    assert_eq!(
        authorize_reserved_write(Caller::Role(SvidRoleKind::Worker), true, Opcode::RingFetch)
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );
}

#[test]
fn authorize_sync_allows_only_none_and_data_node() {
    use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

    let sync_opcodes = [Opcode::SyncDictDelta, Opcode::SyncCounterDelta];
    let all_roles = [
        SvidRoleKind::Api,
        SvidRoleKind::Autoscaler,
        SvidRoleKind::Worker,
        SvidRoleKind::Switch,
        SvidRoleKind::Edge,
        SvidRoleKind::Scheduler,
        SvidRoleKind::Log,
        SvidRoleKind::Membership,
    ];
    assert_eq!(all_roles.len(), DEFAULT_DATA_CLIENT_ROLES.len());

    let job_grant = JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 42),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: u64::MAX,
        ephemeral_kinds: 0,
        audience: "rvisor.test/data".into(),
        namespace: "tenant-a".into(),
        holder: "spiffe://rvisor.test/role/worker/region/us-west/id/w-1".into(),
        entries: Vec::new(),
    });

    for opcode in sync_opcodes {
        assert!(
            authorize_sync(Caller::None, opcode).is_ok(),
            "Caller::None must be allowed {opcode:?}"
        );
        assert!(
            authorize_sync(Caller::DataNode, opcode).is_ok(),
            "Caller::DataNode must be allowed {opcode:?}"
        );

        for role in all_roles {
            let err = authorize_sync(Caller::Role(role), opcode)
                .expect_err("non-DataNode role must be refused sync");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
            let msg = err.to_string();
            assert!(
                msg.contains(role_name(role)),
                "msg missing role '{}': {msg}",
                role_name(role)
            );
            assert!(
                msg.contains(&format!("{opcode:?}")),
                "msg missing opcode {opcode:?}: {msg}"
            );
        }

        let err = authorize_sync(Caller::Job(&job_grant), opcode)
            .expect_err("Caller::Job must be refused sync");
        assert_eq!(err.status_code(), StatusCode::Unauthorized);
        let msg = err.to_string();
        assert!(
            msg.contains(&job_grant.grant().job_id.to_string()),
            "msg missing job_id: {msg}"
        );
        assert!(
            msg.contains(&format!("{opcode:?}")),
            "msg missing opcode {opcode:?}: {msg}"
        );
    }
}

#[test]
fn scheduler_billing_quota_target_and_scoped_auth_exhaustive() {
    use rvisor_protocol::{Attempt, JobId, PlacementEpoch};

    let all_kinds = [
        ObjectKind::Ring,
        ObjectKind::Queue,
        ObjectKind::Dict,
        ObjectKind::Counter,
        ObjectKind::Lock,
        ObjectKind::RLock,
        ObjectKind::RWLock,
        ObjectKind::Future,
    ];
    let known_kinds = (0..=u8::MAX).filter_map(ObjectKind::from_u8).count();
    assert_eq!(all_kinds.len(), known_kinds);

    let all_opcodes: Vec<Opcode> = (0..=u16::MAX).filter_map(Opcode::from_u16).collect();
    assert!(!all_opcodes.is_empty());

    // 1. `is_scheduler_billing_quota_target`: true iff exact (rvisor.control, rvisor.billing.quotas, Dict).
    assert!(is_scheduler_billing_quota_target(
        CONTROL_NAMESPACE,
        BILLING_QUOTAS_DICT_NAME,
        ObjectKind::Dict,
    ));
    for kind in all_kinds {
        assert_eq!(
            is_scheduler_billing_quota_target(CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, kind),
            kind == ObjectKind::Dict,
            "kind={kind:?}"
        );
    }
    for bad_name in [
        "",
        "other",
        "rvisor.billing.quotas2",
        "rvisor.billing.quota",
        "RVISOR.BILLING.QUOTAS",
    ] {
        assert!(!is_scheduler_billing_quota_target(
            CONTROL_NAMESPACE,
            bad_name,
            ObjectKind::Dict,
        ));
    }
    for bad_ns in [
        "",
        "tenant-a",
        "rvisor.other",
        "rvisor.billing",
        "rvisor.control.sub",
        "RVISOR.CONTROL",
    ] {
        assert!(!is_scheduler_billing_quota_target(
            bad_ns,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict,
        ));
    }

    let scheduler = Caller::Role(SvidRoleKind::Scheduler);
    let job_grant = JobGrant::new(DataGrant {
        kid: 1,
        job_id: JobId::new(0, 99),
        incarnation: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        worker_id: 1,
        not_after_unix_ms: u64::MAX,
        ephemeral_kinds: 0,
        audience: "rvisor.test/data".into(),
        namespace: "tenant-a".into(),
        holder: "spiffe://rvisor.test/role/worker/region/us-west/id/w-1".into(),
        entries: Vec::new(),
    });

    // 2. `authorize_reserved_object`: Scheduler allowed ONLY for
    //    (CreateOrOpenObject | OpenObject | DictDebit) on (rvisor.control, rvisor.billing.quotas, Dict).
    for &opcode in &all_opcodes {
        let expect_scheduler_ok = matches!(
            opcode,
            Opcode::CreateOrOpenObject | Opcode::OpenObject | Opcode::DictDebit
        );
        let res = authorize_reserved_object(
            scheduler,
            true,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict,
            opcode,
        );
        if expect_scheduler_ok {
            assert!(
                res.is_ok(),
                "scheduler must be allowed {opcode:?} on billing quota dict"
            );
        } else {
            let err = res.expect_err("scheduler must be refused non-allowed opcode");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
            let msg = err.to_string();
            assert!(msg.contains("scheduler"), "msg missing role: {msg}");
            assert!(msg.contains("reserved"), "msg missing reserved: {msg}");
            assert!(
                !msg.contains(BILLING_QUOTAS_DICT_NAME),
                "msg leaked object name: {msg}"
            );
        }

        // Non-Dict kinds under the same name are always refused for Scheduler.
        for kind in all_kinds.into_iter().filter(|k| *k != ObjectKind::Dict) {
            let err = authorize_reserved_object(
                scheduler,
                true,
                CONTROL_NAMESPACE,
                BILLING_QUOTAS_DICT_NAME,
                kind,
                opcode,
            )
            .expect_err("scheduler must be refused non-Dict kind");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
        }

        // Other names in rvisor.control are always refused for Scheduler.
        for bad_name in ["", "rvisor.billing.quotas2", "other"] {
            let err = authorize_reserved_object(
                scheduler,
                true,
                CONTROL_NAMESPACE,
                bad_name,
                ObjectKind::Dict,
                opcode,
            )
            .expect_err("scheduler must be refused other names in rvisor.control");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
        }

        // Other reserved namespaces are always refused for Scheduler.
        for bad_ns in ["rvisor.other", "rvisor.billing"] {
            let err = authorize_reserved_object(
                scheduler,
                true,
                bad_ns,
                BILLING_QUOTAS_DICT_NAME,
                ObjectKind::Dict,
                opcode,
            )
            .expect_err("scheduler must be refused other reserved namespaces");
            assert_eq!(err.status_code(), StatusCode::Unauthorized);
        }

        // Non-reserved objects remain allowed for Scheduler.
        assert!(
            authorize_reserved_object(
                scheduler,
                false,
                "tenant-a",
                BILLING_QUOTAS_DICT_NAME,
                ObjectKind::Dict,
                opcode,
            )
            .is_ok()
        );

        // Every other role (including Job) is completely unchanged on the billing quota dict.
        for role in DEFAULT_DATA_CLIENT_ROLES
            .into_iter()
            .filter(|r| *r != SvidRoleKind::Scheduler)
        {
            let scoped = authorize_reserved_object(
                Caller::Role(role),
                true,
                CONTROL_NAMESPACE,
                BILLING_QUOTAS_DICT_NAME,
                ObjectKind::Dict,
                opcode,
            );
            let baseline = authorize(Caller::Role(role), CONTROL_NAMESPACE, opcode);
            assert_eq!(
                scoped.is_ok(),
                baseline.is_ok(),
                "role {role:?} changed for {opcode:?}"
            );
        }
        let job_res = authorize_reserved_object(
            Caller::Job(&job_grant),
            true,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict,
            opcode,
        );
        assert_eq!(
            job_res.unwrap_err().status_code(),
            StatusCode::Unauthorized,
            "Caller::Job must stay refused on reserved billing dict for {opcode:?}"
        );
    }

    // 3. `authorize_open_object`: Scheduler allowed ONLY on (rvisor.control, rvisor.billing.quotas)
    //    with kind_raw == 0 or ObjectKind::Dict as u8.
    assert!(
        authorize_open_object(scheduler, CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, 0).is_ok()
    );
    assert!(
        authorize_open_object(
            scheduler,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict as u8,
        )
        .is_ok()
    );
    for kind in all_kinds.into_iter().filter(|k| *k != ObjectKind::Dict) {
        let err = authorize_open_object(
            scheduler,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            kind as u8,
        )
        .expect_err("scheduler open_object must refuse non-Dict kind");
        assert_eq!(err.status_code(), StatusCode::Unauthorized);
    }
    assert_eq!(
        authorize_open_object(scheduler, CONTROL_NAMESPACE, BILLING_QUOTAS_DICT_NAME, 99)
            .unwrap_err()
            .status_code(),
        StatusCode::Unauthorized
    );
    for bad_name in ["", "rvisor.billing.quotas2", "other"] {
        assert_eq!(
            authorize_open_object(scheduler, CONTROL_NAMESPACE, bad_name, 0)
                .unwrap_err()
                .status_code(),
            StatusCode::Unauthorized
        );
        assert_eq!(
            authorize_open_object(
                scheduler,
                CONTROL_NAMESPACE,
                bad_name,
                ObjectKind::Dict as u8,
            )
            .unwrap_err()
            .status_code(),
            StatusCode::Unauthorized
        );
    }
    for bad_ns in ["rvisor.other", "rvisor.billing"] {
        assert_eq!(
            authorize_open_object(scheduler, bad_ns, BILLING_QUOTAS_DICT_NAME, 0)
                .unwrap_err()
                .status_code(),
            StatusCode::Unauthorized
        );
        assert_eq!(
            authorize_open_object(
                scheduler,
                bad_ns,
                BILLING_QUOTAS_DICT_NAME,
                ObjectKind::Dict as u8,
            )
            .unwrap_err()
            .status_code(),
            StatusCode::Unauthorized
        );
    }
    // Ordinary namespaces stay allowed for Scheduler regardless of kind_raw.
    assert!(authorize_open_object(scheduler, "tenant-a", "any", 0).is_ok());
    assert!(authorize_open_object(scheduler, "tenant-a", "any", ObjectKind::Counter as u8).is_ok());

    // Other roles on authorize_open_object for billing quota dict match authorize(..., OpenObject).
    assert!(
        authorize_open_object(
            Caller::None,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict as u8,
        )
        .is_ok()
    );
    assert!(
        authorize_open_object(
            Caller::DataNode,
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict as u8,
        )
        .is_ok()
    );
    assert!(
        authorize_open_object(
            Caller::Role(SvidRoleKind::Api),
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            0,
        )
        .is_ok()
    );
    assert!(
        authorize_open_object(
            Caller::Role(SvidRoleKind::Autoscaler),
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            0,
        )
        .is_ok()
    );
    for role in [
        SvidRoleKind::Worker,
        SvidRoleKind::Switch,
        SvidRoleKind::Edge,
        SvidRoleKind::Log,
        SvidRoleKind::Membership,
    ] {
        assert_eq!(
            authorize_open_object(
                Caller::Role(role),
                CONTROL_NAMESPACE,
                BILLING_QUOTAS_DICT_NAME,
                ObjectKind::Dict as u8,
            )
            .unwrap_err()
            .status_code(),
            StatusCode::Unauthorized
        );
    }
    assert_eq!(
        authorize_open_object(
            Caller::Job(&job_grant),
            CONTROL_NAMESPACE,
            BILLING_QUOTAS_DICT_NAME,
            ObjectKind::Dict as u8,
        )
        .unwrap_err()
        .status_code(),
        StatusCode::Unauthorized
    );
}
