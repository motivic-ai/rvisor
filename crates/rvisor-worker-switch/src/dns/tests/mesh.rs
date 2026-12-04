use rvisor_protocol::JobId;

use crate::address::AddressConfig;
use crate::location::{MeshNames, MeshSet};
use crate::policy::EgressPolicy;

use super::super::wire::*;
use super::*;

#[test]
fn internal_job_id_and_alias_resolution_enforces_tenant_isolation() {
    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let sb_a = JobId::new(2, 42);
    let sb_b = JobId::new(2, 99);
    aliases.set_alias(1, 0, 10, "api", sb_a);
    aliases.set_alias(2, 0, 20, "api", sb_b);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();
    let resolve = |id| {
        if id == sb_a {
            Some((1, 0, 10, MeshSet::EMPTY))
        } else if id == sb_b {
            Some((2, 0, 20, MeshSet::EMPTY))
        } else {
            None
        }
    };

    // Tenant 1 resolves its own alias "api.rvisor.internal" -> sb_a's IPv6!
    let q = build_dns_query(1, "api.rvisor.internal", DNS_TYPE_AAAA);
    let out = proxy.handle_query(
        &q,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let resp = DnsMessage::parse(&out.response_wire).unwrap();
    assert_eq!(resp.rcode(), RCODE_NOERROR);
    assert!(!out.ambiguous_alias);
    assert_eq!(resp.answers.len(), 1);
    assert_eq!(resp.answers[0].rdata, addr_cfg.sandbox_ipv6(sb_a).octets());

    // Tenant 1 resolves sb_b by ID -> different network -> NXDOMAIN (no oracle)!
    let q_cross = build_dns_query(2, "2-99.rvisor.internal", DNS_TYPE_AAAA);
    let out_cross = proxy.handle_query(
        &q_cross,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let resp_cross = DnsMessage::parse(&out_cross.response_wire).unwrap();
    assert_eq!(resp_cross.rcode(), RCODE_NXDOMAIN);
    assert!(!out_cross.ambiguous_alias);
    assert!(resp_cross.answers.is_empty());
}

#[test]
fn internal_dns_resolves_shared_mesh_job_id_and_alias_precedence() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let mesh_a = MESH_ID_BIT | 1;
    let mesh_b = MESH_ID_BIT | 2;
    let sb_home = JobId::new(1, 10);
    let sb_ma = JobId::new(1, 20);
    let sb_mb = JobId::new(1, 30);

    aliases.set_alias(1, 0, 10, "svc", sb_home);
    aliases.set_alias(1, 0, mesh_a, "svc", sb_ma);
    aliases.set_alias(1, 0, mesh_a, "mesh-svc", sb_ma);
    aliases.set_alias(1, 0, mesh_b, "mesh-svc", sb_mb);

    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();
    let meshes_ab = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
    let names_ab =
        MeshNames::validate_for(meshes_ab, &[Some("alpha".into()), Some("beta".into())]).unwrap();
    let meshes_ba = MeshSet::new(&[mesh_b, mesh_a]).unwrap();
    let names_ba =
        MeshNames::validate_for(meshes_ba, &[Some("beta".into()), Some("alpha".into())]).unwrap();
    let resolve = |id| {
        if id == sb_home {
            Some((1, 0, 10, MeshSet::EMPTY))
        } else if id == sb_ma {
            Some((1, 0, 20, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_mb {
            Some((1, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
        } else {
            None
        }
    };

    let unknown_name = "unknown.rvisor.internal";
    let q_unknown = build_dns_query(4, unknown_name, DNS_TYPE_AAAA);
    let out_unknown = proxy.handle_query(
        &q_unknown, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
    );
    let resp_unknown = DnsMessage::parse(&out_unknown.response_wire).unwrap();
    assert_eq!(resp_unknown.rcode(), RCODE_NXDOMAIN);
    assert!(resp_unknown.answers.is_empty());
    assert!(!out_unknown.ambiguous_alias);

    // Home network alias and mesh alias naming different jobs -> ambiguous NXDOMAIN
    // (byte-identical to unknown name), while qualified mesh name answers the mesh target.
    let q = build_dns_query(1, "svc.rvisor.internal", DNS_TYPE_AAAA);
    let out = proxy.handle_query(&q, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve);
    assert!(out.ambiguous_alias);
    assert_same_negative_dns_reply(
        "svc.rvisor.internal",
        &out.response_wire,
        unknown_name,
        &out_unknown.response_wire,
    );
    let q_svc_alpha = build_dns_query(11, "svc.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA);
    let out_svc_alpha = proxy.handle_query(
        &q_svc_alpha,
        1,
        0,
        10,
        meshes_ab,
        &names_ab,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_svc_alpha.ambiguous_alias);
    let resp_svc_alpha = DnsMessage::parse(&out_svc_alpha.response_wire).unwrap();
    assert_eq!(resp_svc_alpha.rcode(), RCODE_NOERROR);
    assert_eq!(
        resp_svc_alpha.answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_ma).octets()
    );

    // Same alias in two meshes naming different jobs -> ambiguous NXDOMAIN regardless of
    // mesh declaration order; qualified names disambiguate each target.
    let q_m = build_dns_query(2, "mesh-svc.rvisor.internal", DNS_TYPE_AAAA);
    let out_ab = proxy.handle_query(&q_m, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve);
    assert!(out_ab.ambiguous_alias);
    assert_same_negative_dns_reply(
        "mesh-svc.rvisor.internal",
        &out_ab.response_wire,
        unknown_name,
        &out_unknown.response_wire,
    );

    let out_ba = proxy.handle_query(&q_m, 1, 0, 10, meshes_ba, &names_ba, &policy, 1000, resolve);
    assert!(out_ba.ambiguous_alias);
    assert_same_negative_dns_reply(
        "mesh-svc.rvisor.internal",
        &out_ba.response_wire,
        unknown_name,
        &out_unknown.response_wire,
    );

    let q_m_alpha = build_dns_query(12, "mesh-svc.alpha.mesh.rvisor.internal", DNS_TYPE_AAAA);
    let out_m_alpha = proxy.handle_query(
        &q_m_alpha, 1, 0, 10, meshes_ba, &names_ba, &policy, 1000, resolve,
    );
    assert!(!out_m_alpha.ambiguous_alias);
    let resp_m_alpha = DnsMessage::parse(&out_m_alpha.response_wire).unwrap();
    assert_eq!(resp_m_alpha.rcode(), RCODE_NOERROR);
    assert_eq!(
        resp_m_alpha.answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_ma).octets()
    );

    let q_m_beta = build_dns_query(13, "mesh-svc.beta.mesh.rvisor.internal", DNS_TYPE_AAAA);
    let out_m_beta = proxy.handle_query(
        &q_m_beta, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
    );
    assert!(!out_m_beta.ambiguous_alias);
    let resp_m_beta = DnsMessage::parse(&out_m_beta.response_wire).unwrap();
    assert_eq!(resp_m_beta.rcode(), RCODE_NOERROR);
    assert_eq!(
        resp_m_beta.answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_mb).octets()
    );

    // Non-member gets NXDOMAIN (not ambiguous) for both short and qualified mesh aliases.
    let out_none = proxy.handle_query(
        &q_m,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_none.ambiguous_alias);
    assert_eq!(
        DnsMessage::parse(&out_none.response_wire).unwrap().rcode(),
        RCODE_NXDOMAIN
    );
    let out_none_qual = proxy.handle_query(
        &q_m_alpha,
        1,
        0,
        10,
        MeshSet::EMPTY,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert!(!out_none_qual.ambiguous_alias);
    assert_same_negative_dns_reply(
        "mesh-svc.alpha.mesh.rvisor.internal",
        &out_none_qual.response_wire,
        unknown_name,
        &out_unknown.response_wire,
    );

    // Job-id resolves across different home networks when a mesh is shared in the same tenant
    // and environment.
    let q_id = build_dns_query(3, "1-30.rvisor.internal", DNS_TYPE_AAAA);
    let out_id = proxy.handle_query(
        &q_id, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, resolve,
    );
    assert!(!out_id.ambiguous_alias);
    let resp_id = DnsMessage::parse(&out_id.response_wire).unwrap();
    assert_eq!(resp_id.rcode(), RCODE_NOERROR);
    assert_eq!(
        resp_id.answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_mb).octets()
    );

    // Same mesh id in another tenant gets the same negative answer as an unknown name.
    let out_other_tenant =
        proxy.handle_query(&q_id, 1, 0, 10, meshes_ab, &names_ab, &policy, 1000, |id| {
            if id == sb_mb {
                Some((2, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        });
    assert!(!out_other_tenant.ambiguous_alias);
    let resp_other_tenant = DnsMessage::parse(&out_other_tenant.response_wire).unwrap();
    assert_eq!(resp_other_tenant.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_tenant.answers.len(), resp_unknown.answers.len());

    // Same tenant and mesh id in another environment also gets NXDOMAIN.
    let out_other_env =
        proxy.handle_query(&q_id, 1, 1, 10, meshes_ab, &names_ab, &policy, 1000, |id| {
            if id == sb_mb {
                Some((1, 2, 99, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        });
    assert!(!out_other_env.ambiguous_alias);
    let resp_other_env = DnsMessage::parse(&out_other_env.response_wire).unwrap();
    assert_eq!(resp_other_env.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_env.answers.len(), resp_unknown.answers.len());

    // Mesh alias registered under another tenant is not resolved by tenant 1.
    aliases.set_alias(2, 0, mesh_b, "other-tenant-svc", sb_mb);
    let q_other_alias = build_dns_query(5, "other-tenant-svc.rvisor.internal", DNS_TYPE_AAAA);
    let out_other_alias = proxy.handle_query(
        &q_other_alias,
        1,
        0,
        10,
        meshes_ab,
        &names_ab,
        &policy,
        1000,
        |id| {
            if id == sb_mb {
                Some((2, 0, 99, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        },
    );
    assert!(!out_other_alias.ambiguous_alias);
    let resp_other_alias = DnsMessage::parse(&out_other_alias.response_wire).unwrap();
    assert_eq!(resp_other_alias.rcode(), resp_unknown.rcode());
    assert_eq!(resp_other_alias.answers.len(), resp_unknown.answers.len());

    // Mesh alias registered under environment 2 is not resolved by an asker in environment 1.
    aliases.set_alias(1, 2, mesh_b, "other-env-svc", sb_mb);
    let q_other_env_alias = build_dns_query(6, "other-env-svc.rvisor.internal", DNS_TYPE_AAAA);
    let out_other_env_alias = proxy.handle_query(
        &q_other_env_alias,
        1,
        1,
        10,
        meshes_ab,
        &names_ab,
        &policy,
        1000,
        |id| {
            if id == sb_mb {
                Some((1, 2, 99, MeshSet::new(&[mesh_b]).unwrap()))
            } else {
                None
            }
        },
    );
    assert!(!out_other_env_alias.ambiguous_alias);
    let resp_other_env_alias = DnsMessage::parse(&out_other_env_alias.response_wire).unwrap();
    assert_eq!(resp_other_env_alias.rcode(), resp_unknown.rcode());
    assert_eq!(
        resp_other_env_alias.answers.len(),
        resp_unknown.answers.len()
    );
}

#[test]
fn mesh_alias_validates_target_tenant_env_and_exact_mesh_with_fallback() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();

    let mesh_1 = MESH_ID_BIT | 0x10;
    let mesh_2 = MESH_ID_BIT | 0x20;
    let meshes_12 = MeshSet::new(&[mesh_1, mesh_2]).unwrap();
    let set_m1 = MeshSet::new(&[mesh_1]).unwrap();
    let set_m2 = MeshSet::new(&[mesh_2]).unwrap();

    let target_removed = JobId::new(3, 1);
    let target_other_shared_mesh = JobId::new(3, 2);
    let target_wrong_tenant = JobId::new(3, 3);
    let target_wrong_env = JobId::new(3, 4);
    let target_gone = JobId::new(3, 5);
    let target_m2_live = JobId::new(3, 6);

    aliases.set_alias(1, 7, mesh_1, "removed", target_removed);
    aliases.set_alias(1, 7, mesh_1, "only-m2", target_other_shared_mesh);
    aliases.set_alias(1, 7, mesh_1, "wrong-tenant", target_wrong_tenant);
    aliases.set_alias(1, 7, mesh_1, "wrong-env", target_wrong_env);
    aliases.set_alias(1, 7, mesh_1, "gone", target_gone);
    // Same alias in M1 (stale target not in M1) and M2 (live target in M2): falls through to M2.
    aliases.set_alias(1, 7, mesh_1, "fallback", target_other_shared_mesh);
    aliases.set_alias(1, 7, mesh_2, "fallback", target_m2_live);

    let resolve = |id| {
        if id == target_removed {
            Some((1, 7, 20, MeshSet::EMPTY))
        } else if id == target_other_shared_mesh {
            // Target shares mesh_2 with the asker, NOT mesh_1 where the alias lives.
            Some((1, 7, 21, set_m2))
        } else if id == target_wrong_tenant {
            Some((2, 7, 22, set_m1))
        } else if id == target_wrong_env {
            Some((1, 8, 23, set_m1))
        } else if id == target_m2_live {
            Some((1, 7, 24, set_m2))
        } else {
            None
        }
    };

    let unknown_name = "does-not-exist.rvisor.internal";
    let unknown_out = proxy.handle_query(
        &build_dns_query(1, unknown_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );

    // Target left mesh_1 -> byte-identical negative reply.
    let removed_name = "removed.rvisor.internal";
    let removed_out = proxy.handle_query(
        &build_dns_query(2, removed_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert_same_negative_dns_reply(
        removed_name,
        &removed_out.response_wire,
        unknown_name,
        &unknown_out.response_wire,
    );

    // Target belongs to another shared mesh (mesh_2) but NOT mesh_1 -> byte-identical negative.
    let only_m2_name = "only-m2.rvisor.internal";
    let only_m2_out = proxy.handle_query(
        &build_dns_query(3, only_m2_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert_same_negative_dns_reply(
        only_m2_name,
        &only_m2_out.response_wire,
        unknown_name,
        &unknown_out.response_wire,
    );

    // Target has wrong tenant -> byte-identical negative.
    let wrong_tenant_name = "wrong-tenant.rvisor.internal";
    let wrong_tenant_out = proxy.handle_query(
        &build_dns_query(4, wrong_tenant_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert_same_negative_dns_reply(
        wrong_tenant_name,
        &wrong_tenant_out.response_wire,
        unknown_name,
        &unknown_out.response_wire,
    );

    // Target has wrong environment -> byte-identical negative.
    let wrong_env_name = "wrong-env.rvisor.internal";
    let wrong_env_out = proxy.handle_query(
        &build_dns_query(5, wrong_env_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert_same_negative_dns_reply(
        wrong_env_name,
        &wrong_env_out.response_wire,
        unknown_name,
        &unknown_out.response_wire,
    );

    // Target unknown to resolve_sandbox_network (gone) -> byte-identical negative.
    let gone_name = "gone.rvisor.internal";
    let gone_out = proxy.handle_query(
        &build_dns_query(6, gone_name, DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert_same_negative_dns_reply(
        gone_name,
        &gone_out.response_wire,
        unknown_name,
        &unknown_out.response_wire,
    );

    // Non-qualifying hit in mesh_1 falls through to qualifying hit in mesh_2.
    let fallback_out = proxy.handle_query(
        &build_dns_query(7, "fallback.rvisor.internal", DNS_TYPE_AAAA),
        1,
        7,
        10,
        meshes_12,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert!(!fallback_out.ambiguous_alias);
    let fallback_resp = DnsMessage::parse(&fallback_out.response_wire).unwrap();
    assert_eq!(fallback_resp.rcode(), RCODE_NOERROR);
    assert_eq!(fallback_resp.answers.len(), 1);
    assert_eq!(
        fallback_resp.answers[0].rdata,
        addr_cfg.sandbox_ipv6(target_m2_live).octets()
    );
}

#[test]
fn home_network_alias_validates_target_network_tenant_env_and_presence() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();

    let mesh_1 = MESH_ID_BIT | 0x30;
    let set_m1 = MeshSet::new(&[mesh_1]).unwrap();

    let target_ok = JobId::new(4, 1);
    let target_wrong_net = JobId::new(4, 2);
    let target_wrong_tenant = JobId::new(4, 3);
    let target_wrong_env = JobId::new(4, 4);
    let target_gone = JobId::new(4, 5);
    let target_mesh_fallback = JobId::new(4, 6);

    aliases.set_alias(1, 5, 10, "ok", target_ok);
    aliases.set_alias(1, 5, 10, "wrong-net", target_wrong_net);
    aliases.set_alias(1, 5, 10, "wrong-tenant", target_wrong_tenant);
    aliases.set_alias(1, 5, 10, "wrong-env", target_wrong_env);
    aliases.set_alias(1, 5, 10, "gone", target_gone);
    // Stale home-network alias falls through to qualifying mesh alias.
    aliases.set_alias(1, 5, 10, "home-stale-mesh-live", target_wrong_net);
    aliases.set_alias(1, 5, mesh_1, "home-stale-mesh-live", target_mesh_fallback);

    let resolve = |id| {
        if id == target_ok {
            Some((1, 5, 10, MeshSet::EMPTY))
        } else if id == target_wrong_net {
            Some((1, 5, 20, MeshSet::EMPTY))
        } else if id == target_wrong_tenant {
            Some((2, 5, 10, MeshSet::EMPTY))
        } else if id == target_wrong_env {
            Some((1, 6, 10, MeshSet::EMPTY))
        } else if id == target_mesh_fallback {
            Some((1, 5, 99, set_m1))
        } else {
            None
        }
    };

    let unknown_name = "does-not-exist.rvisor.internal";
    let unknown_out = proxy.handle_query(
        &build_dns_query(10, unknown_name, DNS_TYPE_AAAA),
        1,
        5,
        10,
        set_m1,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );

    // Matching (tenant, env, network_id) resolves positively.
    let ok_out = proxy.handle_query(
        &build_dns_query(11, "ok.rvisor.internal", DNS_TYPE_AAAA),
        1,
        5,
        10,
        set_m1,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    let ok_resp = DnsMessage::parse(&ok_out.response_wire).unwrap();
    assert_eq!(ok_resp.rcode(), RCODE_NOERROR);
    assert_eq!(ok_resp.answers.len(), 1);
    assert_eq!(
        ok_resp.answers[0].rdata,
        addr_cfg.sandbox_ipv6(target_ok).octets()
    );

    // Wrong home network, wrong tenant, wrong environment, or missing job -> byte-identical negative.
    for (txid, name) in [
        (12u16, "wrong-net.rvisor.internal"),
        (13, "wrong-tenant.rvisor.internal"),
        (14, "wrong-env.rvisor.internal"),
        (15, "gone.rvisor.internal"),
    ] {
        let out = proxy.handle_query(
            &build_dns_query(txid, name, DNS_TYPE_AAAA),
            1,
            5,
            10,
            set_m1,
            &MeshNames::EMPTY,
            &policy,
            1000,
            resolve,
        );
        assert_same_negative_dns_reply(
            name,
            &out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );
    }

    // Non-qualifying home-network alias falls through to qualifying mesh alias.
    let fallthrough_out = proxy.handle_query(
        &build_dns_query(16, "home-stale-mesh-live.rvisor.internal", DNS_TYPE_AAAA),
        1,
        5,
        10,
        set_m1,
        &MeshNames::EMPTY,
        &policy,
        1000,
        resolve,
    );
    assert!(!fallthrough_out.ambiguous_alias);
    let fallthrough_resp = DnsMessage::parse(&fallthrough_out.response_wire).unwrap();
    assert_eq!(fallthrough_resp.rcode(), RCODE_NOERROR);
    assert_eq!(fallthrough_resp.answers.len(), 1);
    assert_eq!(
        fallthrough_resp.answers[0].rdata,
        addr_cfg.sandbox_ipv6(target_mesh_fallback).octets()
    );
}

#[test]
fn qualified_mesh_dns_resolution_and_refusals() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();

    let mesh_a = MESH_ID_BIT | 0x101;
    let mesh_b = MESH_ID_BIT | 0x102;
    let mesh_unnamed = MESH_ID_BIT | 0x103;
    let asker_meshes = MeshSet::new(&[mesh_a, mesh_b, mesh_unnamed]).unwrap();
    let asker_names = MeshNames::validate_for(
        asker_meshes,
        &[Some("Backend".into()), Some("cache".into()), None],
    )
    .unwrap();

    let sb_a = JobId::new(1, 30);
    let sb_b = JobId::new(1, 31);
    let sb_unnamed = JobId::new(1, 32);
    let sb_wrong_tenant = JobId::new(1, 33);
    let sb_wrong_env = JobId::new(1, 34);
    let sb_not_member = JobId::new(1, 35);

    aliases.set_alias(1, 4, mesh_a, "db", sb_a);
    aliases.set_alias(1, 4, mesh_b, "only-cache", sb_b);
    aliases.set_alias(1, 4, mesh_unnamed, "bare", sb_unnamed);
    // Even if a job-id-like string were stored in the directory, qualified lookup refuses it.
    aliases.set_alias(1, 4, mesh_a, "1-30", sb_a);
    aliases.set_alias(1, 4, mesh_a, "wrong-tenant", sb_wrong_tenant);
    aliases.set_alias(1, 4, mesh_a, "wrong-env", sb_wrong_env);
    aliases.set_alias(1, 4, mesh_a, "left-mesh", sb_not_member);

    let resolve = |id| {
        if id == sb_a {
            Some((1, 4, 20, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_b {
            Some((1, 4, 21, MeshSet::new(&[mesh_b]).unwrap()))
        } else if id == sb_unnamed {
            Some((1, 4, 22, MeshSet::new(&[mesh_unnamed]).unwrap()))
        } else if id == sb_wrong_tenant {
            Some((2, 4, 23, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_wrong_env {
            Some((1, 9, 24, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_not_member {
            Some((1, 4, 25, MeshSet::new(&[mesh_b]).unwrap()))
        } else {
            None
        }
    };

    // Valid qualified name resolves, including raw uppercase/mixed-case wire labels.
    for (txid, raw_labels) in [
        (
            1u16,
            &[
                b"db".as_slice(),
                b"backend",
                b"mesh",
                b"rvisor",
                b"internal",
            ][..],
        ),
        (
            2,
            &[
                b"DB".as_slice(),
                b"BACKEND",
                b"MESH",
                b"RVISOR",
                b"INTERNAL",
            ][..],
        ),
        (
            3,
            &[
                b"Db".as_slice(),
                b"BaCkEnD",
                b"MeSh",
                b"RvIsOr",
                b"InTeRnAl",
            ][..],
        ),
    ] {
        let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_AAAA);
        let out = proxy.handle_query(
            &q,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!out.ambiguous_alias);
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(resp.answers[0].rdata, addr_cfg.sandbox_ipv6(sb_a).octets());
    }

    // Unnamed membership resolves by short alias, has no qualified form.
    let q_bare = build_dns_query(4, "bare.rvisor.internal", DNS_TYPE_AAAA);
    let out_bare = proxy.handle_query(
        &q_bare,
        1,
        4,
        10,
        asker_meshes,
        &asker_names,
        &policy,
        1000,
        resolve,
    );
    assert_eq!(
        DnsMessage::parse(&out_bare.response_wire).unwrap().answers[0].rdata,
        addr_cfg.sandbox_ipv6(sb_unnamed).octets()
    );

    let unknown_name = "no-such-name.rvisor.internal";
    let unknown_out = proxy.handle_query(
        &build_dns_query(10, unknown_name, DNS_TYPE_AAAA),
        1,
        4,
        10,
        asker_meshes,
        &asker_names,
        &policy,
        1000,
        resolve,
    );
    assert!(!unknown_out.ambiguous_alias);

    // Every malformed / unauthorized qualified name produces the exact same NXDOMAIN bytes.
    let refused_names = [
        "db.other-mesh.mesh.rvisor.internal",
        "only-cache.backend.mesh.rvisor.internal",
        "unknown.backend.mesh.rvisor.internal",
        "wrong-tenant.backend.mesh.rvisor.internal",
        "wrong-env.backend.mesh.rvisor.internal",
        "left-mesh.backend.mesh.rvisor.internal",
        "1-30.backend.mesh.rvisor.internal",
        "backend.mesh.rvisor.internal",
        "a.db.backend.mesh.rvisor.internal",
        "db.backend.rvisor.internal",
    ];
    for (idx, name) in refused_names.iter().enumerate() {
        let q = build_dns_query(20 + idx as u16, name, DNS_TYPE_AAAA);
        let out = proxy.handle_query(
            &q,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(
            !out.ambiguous_alias,
            "qualified refusal must not set ambiguous_alias: {name}"
        );
        assert_same_negative_dns_reply(
            name,
            &out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );
    }

    // Raw wire labels containing literal `.` bytes fail `decode_dns_name` with FORMERR.
    for (txid, raw_labels) in [
        (
            40u16,
            &[b".backend".as_slice(), b"mesh", b"rvisor", b"internal"][..],
        ),
        (
            41,
            &[b"db.".as_slice(), b"mesh", b"rvisor", b"internal"][..],
        ),
        (42, &[b".".as_slice(), b"mesh", b"rvisor", b"internal"][..]),
    ] {
        let q = build_raw_dns_query_labels(txid, raw_labels, DNS_TYPE_AAAA);
        let out = proxy.handle_query(
            &q,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!out.ambiguous_alias);
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_FORMERR);
        assert!(resp.answers.is_empty());
    }
}

#[test]
fn reserved_mesh_alias_is_refused_in_short_and_qualified_forms() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let inner_aliases = InMemoryAliasDirectory::new();
    let aliases = CountingAliasDirectory::new(&inner_aliases);
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();

    let mesh_backend = MESH_ID_BIT | 0x301;
    let mesh_named_mesh = MESH_ID_BIT | 0x302;
    let asker_meshes = MeshSet::new(&[mesh_backend, mesh_named_mesh]).unwrap();
    let asker_names =
        MeshNames::validate_for(asker_meshes, &[Some("backend".into()), Some("mesh".into())])
            .unwrap();

    let sb_home = JobId::new(1, 50);
    let sb_backend = JobId::new(1, 51);
    let sb_mesh = JobId::new(1, 52);

    // Register literal alias "mesh" in home network and both meshes, plus normal aliases.
    inner_aliases.set_alias(1, 4, 10, "mesh", sb_home);
    inner_aliases.set_alias(1, 4, mesh_backend, "mesh", sb_backend);
    inner_aliases.set_alias(1, 4, mesh_named_mesh, "mesh", sb_mesh);
    inner_aliases.set_alias(1, 4, 10, "home-svc", sb_home);
    inner_aliases.set_alias(1, 4, mesh_backend, "db", sb_backend);
    inner_aliases.set_alias(1, 4, mesh_named_mesh, "other", sb_mesh);

    let resolve = |id| {
        if id == sb_home {
            Some((1, 4, 10, MeshSet::EMPTY))
        } else if id == sb_backend {
            Some((1, 4, 20, MeshSet::new(&[mesh_backend]).unwrap()))
        } else if id == sb_mesh {
            Some((1, 4, 21, MeshSet::new(&[mesh_named_mesh]).unwrap()))
        } else {
            None
        }
    };

    let unknown_name = "no-such-name.rvisor.internal";
    let unknown_out = proxy.handle_query(
        &build_dns_query(1, unknown_name, DNS_TYPE_AAAA),
        1,
        4,
        10,
        asker_meshes,
        &asker_names,
        &policy,
        1000,
        resolve,
    );
    assert!(!unknown_out.ambiguous_alias);

    // Reserved label `mesh` is refused before consulting the alias directory,
    // returning byte-identical NXDOMAIN with ambiguous_alias == false.
    aliases.reset();
    for (idx, name) in [
        "mesh.rvisor.internal",
        "mesh.backend.mesh.rvisor.internal",
        "mesh.mesh.mesh.rvisor.internal",
    ]
    .iter()
    .enumerate()
    {
        let q = build_dns_query(10 + idx as u16, name, DNS_TYPE_AAAA);
        let out = proxy.handle_query(
            &q,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(
            !out.ambiguous_alias,
            "reserved mesh alias must not be marked ambiguous: {name}"
        );
        assert_same_negative_dns_reply(
            name,
            &out.response_wire,
            unknown_name,
            &unknown_out.response_wire,
        );
    }
    assert_eq!(
        aliases.calls(),
        0,
        "reserved `mesh` alias must be refused before consulting the alias directory"
    );

    // Other entries in the alias directory still resolve normally.
    for (idx, (name, expected)) in [
        ("home-svc.rvisor.internal", sb_home),
        ("db.rvisor.internal", sb_backend),
        ("db.backend.mesh.rvisor.internal", sb_backend),
        ("other.mesh.mesh.rvisor.internal", sb_mesh),
    ]
    .iter()
    .enumerate()
    {
        let q = build_dns_query(20 + idx as u16, name, DNS_TYPE_AAAA);
        let out = proxy.handle_query(
            &q,
            1,
            4,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!out.ambiguous_alias);
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(
            resp.answers[0].rdata,
            addr_cfg.sandbox_ipv6(*expected).octets()
        );
    }
}

#[test]
fn short_alias_same_job_answers_and_reachability_clears_ambiguity() {
    use crate::location::MESH_ID_BIT;

    let addr_cfg = AddressConfig::default();
    let aliases = InMemoryAliasDirectory::new();
    let upstream = MockUpstreamResolver::new();
    let proxy = DnsProxy {
        address_config: &addr_cfg,
        aliases: &aliases,
        upstream: &upstream,
    };
    let policy = EgressPolicy::deny_all();

    let mesh_a = MESH_ID_BIT | 0x201;
    let mesh_b = MESH_ID_BIT | 0x202;
    let asker_meshes = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
    let asker_names =
        MeshNames::validate_for(asker_meshes, &[Some("a".into()), Some("b".into())]).unwrap();

    let sb_shared = JobId::new(2, 1);
    let sb_other_env = JobId::new(2, 2);
    let sb_left_mesh = JobId::new(2, 3);
    let sb_live_b = JobId::new(2, 4);

    // Same job in both meshes.
    aliases.set_alias(1, 3, mesh_a, "same-two-meshes", sb_shared);
    aliases.set_alias(1, 3, mesh_b, "same-two-meshes", sb_shared);

    // Same job in home network (10) and mesh_a.
    aliases.set_alias(1, 3, 10, "same-home-and-mesh", sb_shared);
    aliases.set_alias(1, 3, mesh_a, "same-home-and-mesh", sb_shared);

    // Different jobs, but mesh_a target is in another environment -> mesh_b target wins.
    aliases.set_alias(1, 3, mesh_a, "env-filtered", sb_other_env);
    aliases.set_alias(1, 3, mesh_b, "env-filtered", sb_live_b);

    // Different jobs, but mesh_a target left mesh_a -> mesh_b target wins.
    aliases.set_alias(1, 3, mesh_a, "left-filtered", sb_left_mesh);
    aliases.set_alias(1, 3, mesh_b, "left-filtered", sb_live_b);

    let resolve = |id| {
        if id == sb_shared {
            Some((1, 3, 10, asker_meshes))
        } else if id == sb_other_env {
            Some((1, 99, 20, MeshSet::new(&[mesh_a]).unwrap()))
        } else if id == sb_left_mesh {
            Some((1, 3, 21, MeshSet::EMPTY))
        } else if id == sb_live_b {
            Some((1, 3, 22, MeshSet::new(&[mesh_b]).unwrap()))
        } else {
            None
        }
    };

    for (txid, name, expected) in [
        (1u16, "same-two-meshes.rvisor.internal", sb_shared),
        (2, "same-home-and-mesh.rvisor.internal", sb_shared),
        (3, "env-filtered.rvisor.internal", sb_live_b),
        (4, "left-filtered.rvisor.internal", sb_live_b),
    ] {
        let out = proxy.handle_query(
            &build_dns_query(txid, name, DNS_TYPE_AAAA),
            1,
            3,
            10,
            asker_meshes,
            &asker_names,
            &policy,
            1000,
            resolve,
        );
        assert!(!out.ambiguous_alias, "{name} should not be ambiguous");
        let resp = DnsMessage::parse(&out.response_wire).unwrap();
        assert_eq!(resp.rcode(), RCODE_NOERROR);
        assert_eq!(resp.answers.len(), 1);
        assert_eq!(
            resp.answers[0].rdata,
            addr_cfg.sandbox_ipv6(expected).octets()
        );
    }
}
