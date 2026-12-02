#![forbid(unsafe_code)]

//! Switch-level tests for mesh-qualified DNS names (`<alias>.<mesh>.mesh.rvisor.internal`),
//! unambiguous short aliases (`<alias>.rvisor.internal`), setter validation, and TCP/53.

mod support;

use std::sync::Arc;

use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker_switch::{
    DNS_CLASS_IN, DNS_TYPE_AAAA, EgressPolicy, ImportedSandboxState, InMemoryNicPort, MESH_ID_BIT,
    MeshMemberships, MeshSet, RCODE_NOERROR, RateLimits, SandboxRegistration, SwitchError,
};
use support::{
    MeshCluster, TcpDnsClient, assert_same_negative_dns_reply, parse_single_aaaa_answer,
    poll_until, query_dns_aaaa, query_dns_aaaa_wire, query_dns_raw_wire, recv_one, send_udp_v6,
};

fn build_raw_dns_query_labels(id: u16, raw_labels: &[&[u8]], qtype: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    for label in raw_labels {
        out.push(label.len() as u8);
        out.extend_from_slice(label);
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
    out
}

/// Test 1: Two meshes with the same alias naming different jobs -> short alias returns NXDOMAIN
/// byte-identical to an unknown name and increments `dns_ambiguous_alias`; each qualified name
/// answers its own job without incrementing `dns_ambiguous_alias`.
#[test]
fn two_meshes_ambiguous_short_alias_and_qualified_disambiguation() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8101;
    let mesh_b = MESH_ID_BIT | 0x8102;
    let job_asker = JobId::new(1, 101);
    let job_a = JobId::new(1, 102);
    let job_b = JobId::new(1, 103);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        5,
        10,
        MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
    );
    let (ip_a, _warden_a) = cluster.register_in_env(
        &sw,
        job_a,
        1,
        5,
        20,
        MeshMemberships::named(&[(mesh_a, "alpha")]).unwrap(),
    );
    let (ip_b, _warden_b) = cluster.register_in_env(
        &sw,
        job_b,
        1,
        5,
        30,
        MeshMemberships::named(&[(mesh_b, "beta")]).unwrap(),
    );

    cluster.aliases.set_alias(1, 5, mesh_a, "db", job_a);
    cluster.aliases.set_alias(1, 5, mesh_b, "db", job_b);

    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 1, unknown_name);
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);

    // Ambiguous short alias -> NXDOMAIN byte-identical to unknown name, counter == 1.
    let short_name = "db.rvisor.internal";
    let (short_wire, short_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 2, short_name);
    assert_same_negative_dns_reply(
        short_name,
        &short_wire,
        &short_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    // Qualified names disambiguate cleanly without bumping `dns_ambiguous_alias`.
    let msg_alpha = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        3,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&msg_alpha), ip_a);

    let msg_beta = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        4,
        "db.beta.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&msg_beta), ip_b);
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);
}

/// Test 2: Same alias in two meshes naming the SAME job, and in home network + one mesh naming
/// the SAME job -> short alias answers cleanly and `dns_ambiguous_alias` stays 0.
#[test]
fn short_alias_same_job_across_meshes_and_home_network_answers() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8201;
    let mesh_b = MESH_ID_BIT | 0x8202;
    let job_asker = JobId::new(1, 201);
    let job_shared_meshes = JobId::new(1, 202);
    let job_home_and_mesh = JobId::new(1, 203);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        2,
        10,
        MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
    );
    let (ip_shared_meshes, _) = cluster.register_in_env(
        &sw,
        job_shared_meshes,
        1,
        2,
        20,
        MeshSet::new(&[mesh_a, mesh_b]).unwrap(),
    );
    let (ip_home_and_mesh, _) = cluster.register_in_env(
        &sw,
        job_home_and_mesh,
        1,
        2,
        10, // same home network as asker
        MeshSet::new(&[mesh_a]).unwrap(),
    );

    cluster
        .aliases
        .set_alias(1, 2, mesh_a, "dual-mesh", job_shared_meshes);
    cluster
        .aliases
        .set_alias(1, 2, mesh_b, "dual-mesh", job_shared_meshes);

    cluster
        .aliases
        .set_alias(1, 2, 10, "home-and-mesh", job_home_and_mesh);
    cluster
        .aliases
        .set_alias(1, 2, mesh_a, "home-and-mesh", job_home_and_mesh);

    let resp_meshes = query_dns_aaaa(&sw, &warden_asker, ip_asker, 1, "dual-mesh.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&resp_meshes), ip_shared_meshes);

    let resp_home_mesh = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        2,
        "home-and-mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&resp_home_mesh), ip_home_and_mesh);
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);
}

/// Test 3: Home network and a mesh naming different jobs -> short alias gets NXDOMAIN (counted),
/// byte-identical to unknown; qualified mesh name answers the mesh job.
#[test]
fn home_network_and_mesh_different_jobs_short_alias_is_ambiguous() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8301;
    let job_asker = JobId::new(1, 301);
    let job_home = JobId::new(1, 302);
    let job_mesh = JobId::new(1, 303);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        0,
        10,
        MeshMemberships::named(&[(mesh_a, "backend")]).unwrap(),
    );
    let (_ip_home, _) = cluster.register_in_env(&sw, job_home, 1, 0, 10, MeshSet::EMPTY);
    let (ip_mesh, _) =
        cluster.register_in_env(&sw, job_mesh, 1, 0, 20, MeshSet::new(&[mesh_a]).unwrap());

    cluster.aliases.set_alias(1, 0, 10, "svc", job_home);
    cluster.aliases.set_alias(1, 0, mesh_a, "svc", job_mesh);

    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 1, unknown_name);

    let short_name = "svc.rvisor.internal";
    let (short_wire, short_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 2, short_name);
    assert_same_negative_dns_reply(
        short_name,
        &short_wire,
        &short_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    let qual_msg = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        3,
        "svc.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&qual_msg), ip_mesh);
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);
}

/// Test 4: Ambiguity removed by reachability filter (one target left its mesh, is in another
/// environment, or is an unreachable home-network alias) -> short alias answers the remaining
/// reachable job with counter unchanged.
#[test]
fn reachability_filter_clears_short_alias_ambiguity() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8401;
    let mesh_b = MESH_ID_BIT | 0x8402;
    let job_asker = JobId::new(1, 401);
    let job_left_mesh = JobId::new(1, 402);
    let job_other_env = JobId::new(1, 403);
    let job_live_b = JobId::new(1, 404);
    let job_other_home_net = JobId::new(1, 405);
    let job_home_other_env = JobId::new(1, 406);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        4,
        10,
        MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
    );
    let _ = cluster.register_in_env(
        &sw,
        job_left_mesh,
        1,
        4,
        20,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    let _ = cluster.register_in_env(
        &sw,
        job_other_env,
        1,
        9,
        21,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    let (ip_live_b, _) =
        cluster.register_in_env(&sw, job_live_b, 1, 4, 22, MeshSet::new(&[mesh_b]).unwrap());
    // Home-network alias targets that fail the home-network reachability filter:
    // one in a different home network (99), one in a different environment (9).
    let _ = cluster.register_in_env(&sw, job_other_home_net, 1, 4, 99, MeshSet::EMPTY);
    let _ = cluster.register_in_env(&sw, job_home_other_env, 1, 9, 10, MeshSet::EMPTY);

    // Remove `job_left_mesh` from `mesh_a` while keeping its stale alias entry in `mesh_a`.
    sw.set_mesh_memberships(job_left_mesh, 4, MeshSet::EMPTY)
        .unwrap();

    cluster
        .aliases
        .set_alias(1, 4, mesh_a, "left-case", job_left_mesh);
    cluster
        .aliases
        .set_alias(1, 4, mesh_b, "left-case", job_live_b);

    cluster
        .aliases
        .set_alias(1, 4, mesh_a, "env-case", job_other_env);
    cluster
        .aliases
        .set_alias(1, 4, mesh_b, "env-case", job_live_b);

    cluster
        .aliases
        .set_alias(1, 4, 10, "home-net-case", job_other_home_net);
    cluster
        .aliases
        .set_alias(1, 4, mesh_b, "home-net-case", job_live_b);

    cluster
        .aliases
        .set_alias(1, 4, 10, "home-env-case", job_home_other_env);
    cluster
        .aliases
        .set_alias(1, 4, mesh_b, "home-env-case", job_live_b);

    let resp_left = query_dns_aaaa(&sw, &warden_asker, ip_asker, 1, "left-case.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&resp_left), ip_live_b);

    let resp_env = query_dns_aaaa(&sw, &warden_asker, ip_asker, 2, "env-case.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&resp_env), ip_live_b);

    let resp_home_net = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        3,
        "home-net-case.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&resp_home_net), ip_live_b);

    let resp_home_env = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        4,
        "home-env-case.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&resp_home_env), ip_live_b);

    assert_eq!(sw.stats().dns_ambiguous_alias, 0);
}

/// Test 5: Qualified name refusals (every one byte-identical to an unknown name) and
/// case-insensitive resolution (including raw uppercase/mixed-case wire bytes).
#[test]
fn qualified_name_refusals_and_case_insensitivity() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8501;
    let mesh_b = MESH_ID_BIT | 0x8502;
    let mesh_other_sb = MESH_ID_BIT | 0x8503;

    let job_asker = JobId::new(1, 501);
    let job_target_a = JobId::new(1, 30);
    let job_target_b = JobId::new(1, 502);
    let job_other_sb = JobId::new(1, 503);
    let job_other_tenant = JobId::new(1, 504);
    let job_other_env = JobId::new(1, 505);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        3,
        10,
        MeshMemberships::named(&[(mesh_a, "Backend"), (mesh_b, "cache")]).unwrap(),
    );
    let (ip_target_a, _) = cluster.register_in_env(
        &sw,
        job_target_a,
        1,
        3,
        20,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    let _ = cluster.register_in_env(
        &sw,
        job_target_b,
        1,
        3,
        21,
        MeshSet::new(&[mesh_b]).unwrap(),
    );
    // Another sandbox on the SAME switch holds `mesh_other_sb` named "secret" with alias "db".
    let (ip_other_sb, warden_other_sb) = cluster.register_in_env(
        &sw,
        job_other_sb,
        1,
        3,
        22,
        MeshMemberships::named(&[(mesh_other_sb, "secret")]).unwrap(),
    );
    // Target in another tenant with the same mesh id (`mesh_a`).
    let _ = cluster.register_in_env(
        &sw,
        job_other_tenant,
        2,
        3,
        23,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    // Target in another environment with the same mesh id (`mesh_a`).
    let _ = cluster.register_in_env(
        &sw,
        job_other_env,
        1,
        9,
        24,
        MeshSet::new(&[mesh_a]).unwrap(),
    );

    cluster.aliases.set_alias(1, 3, mesh_a, "db", job_target_a);
    cluster
        .aliases
        .set_alias(1, 3, mesh_a, "1-30", job_target_a);
    cluster
        .aliases
        .set_alias(1, 3, mesh_b, "only-cache", job_target_b);
    cluster
        .aliases
        .set_alias(1, 3, mesh_other_sb, "db", job_other_sb);
    cluster
        .aliases
        .set_alias(1, 3, mesh_a, "other-tenant-db", job_other_tenant);
    cluster
        .aliases
        .set_alias(1, 3, mesh_a, "other-env-db", job_other_env);

    // Sanity check: the other sandbox on the same switch CAN resolve its own "secret" mesh.
    let other_ok = query_dns_aaaa(
        &sw,
        &warden_other_sb,
        ip_other_sb,
        1,
        "db.secret.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&other_ok), ip_other_sb);

    // Baseline unknown name.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 10, unknown_name);

    let refused_cases = [
        // Mesh name held only by another sandbox on the same switch.
        "db.secret.mesh.rvisor.internal",
        // Right mesh name ("backend"), alias exists only in asker's OTHER mesh ("cache").
        "only-cache.backend.mesh.rvisor.internal",
        // Target in another tenant with the same mesh id.
        "other-tenant-db.backend.mesh.rvisor.internal",
        // Target in another environment with the same mesh id.
        "other-env-db.backend.mesh.rvisor.internal",
        // Three labels before `.mesh`.
        "a.db.backend.mesh.rvisor.internal",
        // One label before `.mesh`.
        "backend.mesh.rvisor.internal",
        // Job-id label in the alias position.
        "1-30.backend.mesh.rvisor.internal",
    ];

    for (idx, name) in refused_cases.iter().enumerate() {
        let (wire, msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 20 + idx as u16, name);
        assert_same_negative_dns_reply(name, &wire, &msg, unknown_name, &unk_wire, &unk_msg);
    }
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);

    // Upper-case and mixed-case spellings (sent as literal uppercase wire labels) DO answer.
    for (idx, labels) in [
        &[
            b"DB".as_slice(),
            b"BACKEND",
            b"MESH",
            b"RVISOR",
            b"INTERNAL",
        ][..],
        &[
            b"Db".as_slice(),
            b"BaCkEnD",
            b"MeSh",
            b"RvIsOr",
            b"InTeRnAl",
        ][..],
    ]
    .iter()
    .enumerate()
    {
        let raw_q = build_raw_dns_query_labels(40 + idx as u16, labels, DNS_TYPE_AAAA);
        let (_, msg) = query_dns_raw_wire(&sw, &warden_asker, ip_asker, 54000 + idx as u16, &raw_q);
        assert_eq!(msg.rcode(), RCODE_NOERROR);
        assert_eq!(parse_single_aaaa_answer(&msg), ip_target_a);
    }
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);
}

/// Test 6: Membership change (rename and removal) updates qualified DNS immediately while
/// forwarding to the target's address continues to follow the mesh id rule.
#[test]
fn membership_rename_and_removal_updates_qualified_dns_and_forwarding() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8601;
    let job_asker = JobId::new(1, 601);
    let job_target = JobId::new(1, 602);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        2,
        10,
        MeshMemberships::named(&[(mesh_a, "oldname")]).unwrap(),
    );
    let (ip_target, warden_target) =
        cluster.register_in_env(&sw, job_target, 1, 2, 20, MeshSet::new(&[mesh_a]).unwrap());

    cluster.aliases.set_alias(1, 2, mesh_a, "db", job_target);

    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = query_dns_aaaa_wire(&sw, &warden_asker, ip_asker, 1, unknown_name);

    // Initial qualified name answers.
    let ok_initial = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        2,
        "db.oldname.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&ok_initial), ip_target);

    // 1. Replace the mesh name while keeping the same mesh id.
    sw.set_mesh_memberships(
        job_asker,
        2,
        MeshMemberships::named(&[(mesh_a, "newname")]).unwrap(),
    )
    .unwrap();

    // Old qualified name now gets NXDOMAIN; new qualified name answers.
    let (old_wire, old_msg) = query_dns_aaaa_wire(
        &sw,
        &warden_asker,
        ip_asker,
        3,
        "db.oldname.mesh.rvisor.internal",
    );
    assert_same_negative_dns_reply(
        "db.oldname.mesh.rvisor.internal",
        &old_wire,
        &old_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    let ok_renamed = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        4,
        "db.newname.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&ok_renamed), ip_target);

    // Forwarding still succeeds because the mesh id did not change.
    send_udp_v6(&warden_asker, ip_asker, ip_target, b"after-rename-ok");
    let mut got = None;
    poll_until("delivery after rename", &[&sw], || {
        got = recv_one(&warden_target);
        got.is_some()
    });
    assert!(got.unwrap().payload.ends_with(b"after-rename-ok"));
    assert_eq!(sw.stats().mesh_forwarded_frames, 1);
    assert_eq!(sw.stats().cross_tenant_drops, 0);

    // 2. Remove the mesh membership completely.
    sw.set_mesh_memberships(job_asker, 2, MeshSet::EMPTY)
        .unwrap();

    let (removed_wire, removed_msg) = query_dns_aaaa_wire(
        &sw,
        &warden_asker,
        ip_asker,
        5,
        "db.newname.mesh.rvisor.internal",
    );
    assert_same_negative_dns_reply(
        "db.newname.mesh.rvisor.internal",
        &removed_wire,
        &removed_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );

    // Forwarding to the cached target IP now drops and increments `cross_tenant_drops`.
    send_udp_v6(&warden_asker, ip_asker, ip_target, b"after-remove-dropped");
    poll_until("drop after removal", &[&sw], || {
        sw.stats().cross_tenant_drops == 1
    });
    assert!(recv_one(&warden_target).is_none());
    assert_eq!(sw.stats().mesh_forwarded_frames, 1);
}

/// Test 7: Same mesh NAME for two different mesh ids on one switch (across two tenants, and
/// across two environments of one tenant) -> each asker's qualified name reaches only its own
/// mesh's target.
#[test]
fn same_mesh_name_different_ids_isolated_across_tenants_and_environments() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    // Two tenants using the same mesh name "backend" for two distinct mesh ids.
    let mesh_t1 = MESH_ID_BIT | 0x8701;
    let mesh_t2 = MESH_ID_BIT | 0x8702;
    let t1_asker = JobId::new(1, 701);
    let t1_target = JobId::new(1, 702);
    let t2_asker = JobId::new(1, 703);
    let t2_target = JobId::new(1, 704);

    let (ip_t1_asker, w_t1_asker) = cluster.register_in_env(
        &sw,
        t1_asker,
        1,
        0,
        10,
        MeshMemberships::named(&[(mesh_t1, "backend")]).unwrap(),
    );
    let (ip_t1_target, _) =
        cluster.register_in_env(&sw, t1_target, 1, 0, 11, MeshSet::new(&[mesh_t1]).unwrap());
    let (ip_t2_asker, w_t2_asker) = cluster.register_in_env(
        &sw,
        t2_asker,
        2,
        0,
        20,
        MeshMemberships::named(&[(mesh_t2, "backend")]).unwrap(),
    );
    let (ip_t2_target, _) =
        cluster.register_in_env(&sw, t2_target, 2, 0, 21, MeshSet::new(&[mesh_t2]).unwrap());

    cluster.aliases.set_alias(1, 0, mesh_t1, "db", t1_target);
    cluster.aliases.set_alias(2, 0, mesh_t2, "db", t2_target);
    // Alias registered only in tenant 2's "backend" mesh.
    cluster
        .aliases
        .set_alias(2, 0, mesh_t2, "only-t2", t2_target);

    let r1 = query_dns_aaaa(
        &sw,
        &w_t1_asker,
        ip_t1_asker,
        1,
        "db.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r1), ip_t1_target);

    let r2 = query_dns_aaaa(
        &sw,
        &w_t2_asker,
        ip_t2_asker,
        2,
        "db.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r2), ip_t2_target);
    assert_ne!(ip_t1_target, ip_t2_target);

    // Sanity check: tenant 2 resolves "only-t2" in both qualified and short forms.
    let r2_only_qual = query_dns_aaaa(
        &sw,
        &w_t2_asker,
        ip_t2_asker,
        10,
        "only-t2.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r2_only_qual), ip_t2_target);
    let r2_only_short =
        query_dns_aaaa(&sw, &w_t2_asker, ip_t2_asker, 11, "only-t2.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&r2_only_short), ip_t2_target);

    // Negative check: tenant 1 gets NXDOMAIN byte-identical to an unknown name for both
    // qualified and short forms of tenant 2's alias.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (t1_unk_wire, t1_unk_msg) =
        query_dns_aaaa_wire(&sw, &w_t1_asker, ip_t1_asker, 12, unknown_name);
    for (txid, name) in [
        (13u16, "only-t2.backend.mesh.rvisor.internal"),
        (14, "only-t2.rvisor.internal"),
    ] {
        let (wire, msg) = query_dns_aaaa_wire(&sw, &w_t1_asker, ip_t1_asker, txid, name);
        assert_same_negative_dns_reply(name, &wire, &msg, unknown_name, &t1_unk_wire, &t1_unk_msg);
    }

    // Two environments of one tenant (tenant 3) using the same mesh name "backend" for two ids.
    let mesh_dev = MESH_ID_BIT | 0x8703;
    let mesh_prod = MESH_ID_BIT | 0x8704;
    let dev_asker = JobId::new(1, 705);
    let dev_target = JobId::new(1, 706);
    let prod_asker = JobId::new(1, 707);
    let prod_target = JobId::new(1, 708);

    let (ip_dev_asker, w_dev_asker) = cluster.register_in_env(
        &sw,
        dev_asker,
        3,
        1,
        30,
        MeshMemberships::named(&[(mesh_dev, "backend")]).unwrap(),
    );
    let (ip_dev_target, _) = cluster.register_in_env(
        &sw,
        dev_target,
        3,
        1,
        31,
        MeshSet::new(&[mesh_dev]).unwrap(),
    );
    let (ip_prod_asker, w_prod_asker) = cluster.register_in_env(
        &sw,
        prod_asker,
        3,
        2,
        40,
        MeshMemberships::named(&[(mesh_prod, "backend")]).unwrap(),
    );
    let (ip_prod_target, _) = cluster.register_in_env(
        &sw,
        prod_target,
        3,
        2,
        41,
        MeshSet::new(&[mesh_prod]).unwrap(),
    );

    cluster.aliases.set_alias(3, 1, mesh_dev, "db", dev_target);
    cluster
        .aliases
        .set_alias(3, 2, mesh_prod, "db", prod_target);
    // Alias registered only in prod (env 2)'s "backend" mesh.
    cluster
        .aliases
        .set_alias(3, 2, mesh_prod, "only-prod", prod_target);

    let r_dev = query_dns_aaaa(
        &sw,
        &w_dev_asker,
        ip_dev_asker,
        3,
        "db.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r_dev), ip_dev_target);

    let r_prod = query_dns_aaaa(
        &sw,
        &w_prod_asker,
        ip_prod_asker,
        4,
        "db.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r_prod), ip_prod_target);
    assert_ne!(ip_dev_target, ip_prod_target);

    // Sanity check: prod resolves "only-prod" in both qualified and short forms.
    let r_prod_only_qual = query_dns_aaaa(
        &sw,
        &w_prod_asker,
        ip_prod_asker,
        20,
        "only-prod.backend.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r_prod_only_qual), ip_prod_target);
    let r_prod_only_short = query_dns_aaaa(
        &sw,
        &w_prod_asker,
        ip_prod_asker,
        21,
        "only-prod.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r_prod_only_short), ip_prod_target);

    // Negative check: dev gets NXDOMAIN byte-identical to an unknown name for both qualified
    // and short forms of prod's alias.
    let (dev_unk_wire, dev_unk_msg) =
        query_dns_aaaa_wire(&sw, &w_dev_asker, ip_dev_asker, 22, unknown_name);
    for (txid, name) in [
        (23u16, "only-prod.backend.mesh.rvisor.internal"),
        (24, "only-prod.rvisor.internal"),
    ] {
        let (wire, msg) = query_dns_aaaa_wire(&sw, &w_dev_asker, ip_dev_asker, txid, name);
        assert_same_negative_dns_reply(
            name,
            &wire,
            &msg,
            unknown_name,
            &dev_unk_wire,
            &dev_unk_msg,
        );
    }
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);
}

/// Test 8: Setter validation rejects bad labels, duplicate names, and more names than ids,
/// leaving the sandbox's previous memberships, environment, names, and DNS untouched.
#[test]
fn setter_validation_rejects_invalid_inputs_without_mutating_state() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8801;
    let mesh_b = MESH_ID_BIT | 0x8802;
    let job_asker = JobId::new(1, 801);
    let job_target = JobId::new(1, 802);

    let initial_ids = MeshSet::new(&[mesh_a]).unwrap();
    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        7,
        10,
        MeshMemberships::named(&[(mesh_a, "Original-1")]).unwrap(),
    );
    let (ip_target, _) =
        cluster.register_in_env(&sw, job_target, 1, 7, 20, MeshSet::new(&[mesh_a]).unwrap());
    cluster.aliases.set_alias(1, 7, mesh_a, "db", job_target);

    // Stored lowercase.
    assert_eq!(sw.mesh_memberships(job_asker), Some(initial_ids));
    assert_eq!(
        sw.mesh_membership_names(job_asker),
        Some(vec![Some("original-1".to_owned())])
    );

    let set_ab = MeshSet::new(&[mesh_a, mesh_b]).unwrap();
    let over_max = "a".repeat(64);
    let bad_updates = [
        // Bad labels
        MeshMemberships::named(&[(mesh_b, "")]).unwrap(),
        MeshMemberships::named(&[(mesh_b, &over_max)]).unwrap(),
        MeshMemberships::named(&[(mesh_b, "-leading")]).unwrap(),
        MeshMemberships::named(&[(mesh_b, "trailing-")]).unwrap(),
        MeshMemberships::named(&[(mesh_b, "has.dot")]).unwrap(),
        MeshMemberships::named(&[(mesh_b, "caf\u{00e9}")]).unwrap(),
        // Duplicate names (exact and case-insensitive)
        MeshMemberships::named(&[(mesh_a, "dup"), (mesh_b, "dup")]).unwrap(),
        MeshMemberships::named(&[(mesh_a, "Dup"), (mesh_b, "dup")]).unwrap(),
        // More names than ids (both Some and trailing None)
        MeshMemberships::with_names(MeshSet::new(&[mesh_b]).unwrap(), [Some("one"), Some("two")]),
        MeshMemberships::with_names(MeshSet::new(&[mesh_b]).unwrap(), [Some("one"), None]),
        MeshMemberships::with_names(MeshSet::EMPTY, [Some("extra")]),
        // Bad label in second slot while first slot is valid
        MeshMemberships::with_names(set_ab, [Some("ok"), Some("bad.label")]),
    ];

    for (idx, bad) in bad_updates.into_iter().enumerate() {
        let err = sw
            .set_mesh_memberships(job_asker, 99, bad)
            .expect_err("invalid membership update must fail");
        assert!(
            matches!(err, SwitchError::InvalidConfig(_)),
            "case {idx}: expected InvalidConfig, got {err:?}"
        );
        // Previous environment, ids, and names are completely untouched.
        assert_eq!(sw.environment_id(job_asker), Some(7));
        assert_eq!(sw.mesh_memberships(job_asker), Some(initial_ids));
        assert_eq!(
            sw.mesh_membership_names(job_asker),
            Some(vec![Some("original-1".to_owned())])
        );
    }

    // Qualified DNS still resolves with the original membership and name.
    let resp = query_dns_aaaa(
        &sw,
        &warden_asker,
        ip_asker,
        1,
        "db.original-1.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&resp), ip_target);
}

/// Test 9: TCP/53 path exercises Case 1 (ambiguous short alias + qualified disambiguation) and
/// Case 5's first two refusals (mesh name held only by another sandbox on the same switch, and
/// right mesh name with alias only in the asker's other mesh), all byte-identical to unknown.
#[test]
fn tcp_dns_ambiguous_short_alias_qualified_and_refusals() {
    let cluster = MeshCluster::new();
    let sw = cluster.spawn_switch(1, 1);

    let mesh_a = MESH_ID_BIT | 0x8901;
    let mesh_b = MESH_ID_BIT | 0x8902;
    let mesh_other = MESH_ID_BIT | 0x8903;

    let job_asker = JobId::new(1, 901);
    let job_a = JobId::new(1, 902);
    let job_b = JobId::new(1, 903);
    let job_other = JobId::new(1, 904);

    let (ip_asker, warden_asker) = cluster.register_in_env(
        &sw,
        job_asker,
        1,
        6,
        10,
        MeshMemberships::named(&[(mesh_a, "alpha"), (mesh_b, "beta")]).unwrap(),
    );
    let (ip_a, _) = cluster.register_in_env(&sw, job_a, 1, 6, 20, MeshSet::new(&[mesh_a]).unwrap());
    let (ip_b, _) = cluster.register_in_env(&sw, job_b, 1, 6, 21, MeshSet::new(&[mesh_b]).unwrap());
    let _ = cluster.register_in_env(
        &sw,
        job_other,
        1,
        6,
        22,
        MeshMemberships::named(&[(mesh_other, "secret")]).unwrap(),
    );

    cluster.aliases.set_alias(1, 6, mesh_a, "db", job_a);
    cluster.aliases.set_alias(1, 6, mesh_b, "db", job_b);
    cluster.aliases.set_alias(1, 6, mesh_b, "only-beta", job_b);
    cluster.aliases.set_alias(1, 6, mesh_other, "db", job_other);

    let mut tcp = TcpDnsClient::open(&sw, &warden_asker, ip_asker, 55_100);

    let unknown_name = "does-not-exist.rvisor.internal";
    let (unk_wire, unk_msg) = tcp.query_aaaa_wire(&sw, &warden_asker, 1, unknown_name);
    assert_eq!(sw.stats().dns_ambiguous_alias, 0);

    // Case 1 over TCP/53: ambiguous short alias -> NXDOMAIN byte-identical to unknown, counter == 1.
    let short_name = "db.rvisor.internal";
    let (short_wire, short_msg) = tcp.query_aaaa_wire(&sw, &warden_asker, 2, short_name);
    assert_same_negative_dns_reply(
        short_name,
        &short_wire,
        &short_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    // Qualified names disambiguate over TCP/53 without incrementing counter.
    let (_, alpha_msg) =
        tcp.query_aaaa_wire(&sw, &warden_asker, 3, "db.alpha.mesh.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&alpha_msg), ip_a);

    let (_, beta_msg) = tcp.query_aaaa_wire(&sw, &warden_asker, 4, "db.beta.mesh.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&beta_msg), ip_b);
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    // Case 5 (first two refusals) over TCP/53:
    // 1) Mesh name held only by another sandbox on the same switch.
    let secret_name = "db.secret.mesh.rvisor.internal";
    let (secret_wire, secret_msg) = tcp.query_aaaa_wire(&sw, &warden_asker, 5, secret_name);
    assert_same_negative_dns_reply(
        secret_name,
        &secret_wire,
        &secret_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );

    // 2) Right mesh name ("alpha") with alias existing only in asker's OTHER mesh ("beta").
    let wrong_mesh_alias = "only-beta.alpha.mesh.rvisor.internal";
    let (wrong_wire, wrong_msg) = tcp.query_aaaa_wire(&sw, &warden_asker, 6, wrong_mesh_alias);
    assert_same_negative_dns_reply(
        wrong_mesh_alias,
        &wrong_wire,
        &wrong_msg,
        unknown_name,
        &unk_wire,
        &unk_msg,
    );
    assert_eq!(sw.stats().dns_ambiguous_alias, 1);

    tcp.close(&sw, &warden_asker);
}

/// Test 10: Moving a sandbox with named mesh memberships from sw1 to sw2 via `prepare_move_in` +
/// `attach_moved_sandbox` preserves qualified names and short-alias rules (including ambiguity)
/// on sw2 with no further setter call; invalid/duplicate names in `prepare_move_in` fail without
/// creating or modifying any pending move-in entry.
#[test]
fn move_cutover_preserves_mesh_names_and_rejects_invalid_prepare_move_in() {
    let cluster = MeshCluster::new();
    let sw1 = cluster.spawn_switch(1, 1);
    let sw2 = cluster.spawn_switch(2, 1);

    let mesh_a = MESH_ID_BIT | 0x8A01;
    let mesh_b = MESH_ID_BIT | 0x8A02;
    let tenant_id = 1;
    let env_id = 4;

    let job_asker = JobId::new(1, 1001);
    let job_a = JobId::new(1, 1002);
    let job_b = JobId::new(1, 1003);
    let job_unique = JobId::new(1, 1004);

    let asker_meshes = MeshMemberships::named(&[(mesh_a, "Alpha"), (mesh_b, "beta")]).unwrap();
    let (ip_asker, warden_asker1) =
        cluster.register_in_env(&sw1, job_asker, tenant_id, env_id, 10, asker_meshes.clone());
    let (ip_a, _) = cluster.register_in_env(
        &sw1,
        job_a,
        tenant_id,
        env_id,
        20,
        MeshSet::new(&[mesh_a]).unwrap(),
    );
    let (ip_b, _) = cluster.register_in_env(
        &sw2,
        job_b,
        tenant_id,
        env_id,
        21,
        MeshSet::new(&[mesh_b]).unwrap(),
    );
    let (ip_unique, _) = cluster.register_in_env(
        &sw2,
        job_unique,
        tenant_id,
        env_id,
        22,
        MeshSet::new(&[mesh_a]).unwrap(),
    );

    cluster
        .aliases
        .set_alias(tenant_id, env_id, mesh_a, "db", job_a);
    cluster
        .aliases
        .set_alias(tenant_id, env_id, mesh_b, "db", job_b);
    cluster
        .aliases
        .set_alias(tenant_id, env_id, mesh_a, "only-a", job_unique);

    // Baseline on sw1 before move: qualified names answer, unique short alias answers,
    // ambiguous short alias returns NXDOMAIN byte-identical to unknown and increments counter.
    let unknown_name = "does-not-exist.rvisor.internal";
    let (sw1_unk_wire, sw1_unk_msg) =
        query_dns_aaaa_wire(&sw1, &warden_asker1, ip_asker, 1, unknown_name);
    assert_eq!(sw1.stats().dns_ambiguous_alias, 0);

    let r1_a = query_dns_aaaa(
        &sw1,
        &warden_asker1,
        ip_asker,
        2,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r1_a), ip_a);
    let r1_b = query_dns_aaaa(
        &sw1,
        &warden_asker1,
        ip_asker,
        3,
        "db.beta.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r1_b), ip_b);
    let r1_unique = query_dns_aaaa(&sw1, &warden_asker1, ip_asker, 4, "only-a.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&r1_unique), ip_unique);

    let (sw1_amb_wire, sw1_amb_msg) =
        query_dns_aaaa_wire(&sw1, &warden_asker1, ip_asker, 5, "db.rvisor.internal");
    assert_same_negative_dns_reply(
        "db.rvisor.internal",
        &sw1_amb_wire,
        &sw1_amb_msg,
        unknown_name,
        &sw1_unk_wire,
        &sw1_unk_msg,
    );
    assert_eq!(sw1.stats().dns_ambiguous_alias, 1);

    // Invalid prepare_move_in inputs (bad label, 64-byte label, duplicate name, extra name)
    // must fail with InvalidConfig and leave NO pending entry on sw2.
    let over_max = "a".repeat(64);
    let bad_prepare_cases = [
        MeshMemberships::named(&[(mesh_a, "-bad")]).unwrap(),
        MeshMemberships::named(&[(mesh_a, &over_max)]).unwrap(),
        MeshMemberships::named(&[(mesh_a, "Dup"), (mesh_b, "dup")]).unwrap(),
        MeshMemberships::with_names(
            MeshSet::new(&[mesh_a]).unwrap(),
            [Some("alpha"), Some("extra")],
        ),
    ];
    for (idx, bad) in bad_prepare_cases.into_iter().enumerate() {
        let err = sw2
            .prepare_move_in(
                job_asker,
                PlacementEpoch(2),
                10,
                env_id,
                bad,
                Some(sw1.local_tunnel_addr()),
            )
            .expect_err("invalid prepare_move_in must fail");
        assert!(
            matches!(err, SwitchError::InvalidConfig(_)),
            "case {idx}: expected InvalidConfig, got {err:?}"
        );
    }

    // Confirm no pending entry was created by the failed prepare_move_in calls.
    let (probe_port, _probe_warden) = InMemoryNicPort::pair(16);
    let attach_err = sw2
        .attach_moved_sandbox(SandboxRegistration {
            job_id: job_asker,
            tenant_id,
            network_id: 10,
            epoch: PlacementEpoch(2),
            lease_deadline_ms: u64::MAX,
            egress_blocks: Vec::new(),
            dedicated_ingress_ips: Vec::new(),
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(probe_port),
            imported_state: None,
        })
        .expect_err("attach must fail when no valid prepare_move_in succeeded");
    assert!(matches!(
        attach_err,
        SwitchError::MoveInNotPrepared(id) if id == job_asker
    ));

    // A second, valid prepare_move_in carrying the named memberships succeeds.
    sw2.prepare_move_in(
        job_asker,
        PlacementEpoch(2),
        10,
        env_id,
        asker_meshes,
        Some(sw1.local_tunnel_addr()),
    )
    .expect("valid prepare_move_in after failed attempts must succeed");

    // A subsequent invalid prepare_move_in must fail without clobbering the valid pending entry.
    let clobber_err = sw2
        .prepare_move_in(
            job_asker,
            PlacementEpoch(2),
            10,
            99,
            MeshMemberships::named(&[(mesh_a, "bad.name")]).unwrap(),
            Some(sw1.local_tunnel_addr()),
        )
        .expect_err("invalid prepare_move_in must fail");
    assert!(matches!(clobber_err, SwitchError::InvalidConfig(_)));

    // Complete move-out from sw1 and attach on sw2 WITHOUT calling set_mesh_memberships.
    let move_out = sw1
        .begin_move_out(
            job_asker,
            0,
            sw2.worker_id(),
            sw2.local_tunnel_addr(),
            sw2.region_id(),
            PlacementEpoch(2),
        )
        .expect("begin_move_out");
    let (port_asker2, warden_asker2) = InMemoryNicPort::pair(256);
    sw2.attach_moved_sandbox(SandboxRegistration {
        job_id: job_asker,
        tenant_id,
        network_id: 10,
        epoch: PlacementEpoch(2),
        lease_deadline_ms: u64::MAX,
        egress_blocks: Vec::new(),
        dedicated_ingress_ips: Vec::new(),
        egress_policy: EgressPolicy::deny_all(),
        rate_limits: RateLimits::UNLIMITED,
        nic: Arc::new(port_asker2),
        imported_state: Some(ImportedSandboxState::SealedToken(
            move_out.sealed_state_token,
        )),
    })
    .expect("attach_moved_sandbox");

    assert_eq!(sw2.environment_id(job_asker), Some(env_id));
    assert_eq!(
        sw2.mesh_memberships(job_asker),
        Some(MeshSet::new(&[mesh_a, mesh_b]).unwrap())
    );
    assert_eq!(
        sw2.mesh_membership_names(job_asker),
        Some(vec![Some("alpha".to_owned()), Some("beta".to_owned())])
    );

    // On sw2, qualified names answer immediately with no further call, and short-alias rules
    // (unambiguous answer + ambiguous NXDOMAIN byte-identical to unknown) behave as on sw1.
    let (sw2_unk_wire, sw2_unk_msg) =
        query_dns_aaaa_wire(&sw2, &warden_asker2, ip_asker, 10, unknown_name);
    assert_eq!(sw2.stats().dns_ambiguous_alias, 0);

    let r2_a = query_dns_aaaa(
        &sw2,
        &warden_asker2,
        ip_asker,
        11,
        "db.alpha.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r2_a), ip_a);
    let r2_b = query_dns_aaaa(
        &sw2,
        &warden_asker2,
        ip_asker,
        12,
        "db.beta.mesh.rvisor.internal",
    );
    assert_eq!(parse_single_aaaa_answer(&r2_b), ip_b);
    let r2_unique = query_dns_aaaa(&sw2, &warden_asker2, ip_asker, 13, "only-a.rvisor.internal");
    assert_eq!(parse_single_aaaa_answer(&r2_unique), ip_unique);
    assert_eq!(sw2.stats().dns_ambiguous_alias, 0);

    let (sw2_amb_wire, sw2_amb_msg) =
        query_dns_aaaa_wire(&sw2, &warden_asker2, ip_asker, 14, "db.rvisor.internal");
    assert_same_negative_dns_reply(
        "db.rvisor.internal",
        &sw2_amb_wire,
        &sw2_amb_msg,
        unknown_name,
        &sw2_unk_wire,
        &sw2_unk_msg,
    );
    assert_eq!(sw2.stats().dns_ambiguous_alias, 1);
}
