use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};

use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

use crate::address::{build_ipv4_tcp_packet, build_ipv6_udp_packet, parse_ip_packet, tcp_flags};
use crate::dns::{InMemoryAliasDirectory, MockUpstreamResolver};
use crate::location::{
    LocationAnswer, LocationEntry, LocationLookup, MESH_ID_BIT, MeshMemberships, MeshSet,
};
use crate::nic::{InMemoryNicPort, NicFrame};
use crate::policy::{
    DedicatedIngressIp, DomainPattern, DomainRule, EgressBlock, EgressDecision, EgressPolicy,
    FlowKey, RuleAction,
};
use crate::ratelimit::RateLimits;
use crate::switch::{
    EgressUplink, ManualClock, SandboxRegistration, SandboxRollbackOptions, Switch, SwitchConfig,
    SwitchError,
};
use crate::tunnel::UdpTunnelTransport;

const INTRA_KEY: [u8; 32] = [0x22; 32];
const INTER_KEY: [u8; 32] = [0x33; 32];
const POLICY_KEY: [u8; 32] = [0x44; 32];

struct AlwaysPendingLocations;

impl LocationLookup for AlwaysPendingLocations {
    fn lookup(&self, _job_id: JobId) -> Option<LocationEntry> {
        None
    }

    fn lookup_or_pending(&self, _job_id: JobId) -> LocationAnswer {
        LocationAnswer::Pending
    }
}

#[derive(Default)]
struct RecordingUplink {
    removed: Mutex<Vec<JobId>>,
    reset_flows: Mutex<Vec<JobId>>,
}

impl EgressUplink for RecordingUplink {
    fn send(&self, _job_id: JobId, _tenant_id: ProjectId, _frame: NicFrame) {}

    fn sandbox_removed(&self, job_id: JobId) {
        self.removed.lock().unwrap().push(job_id);
    }

    fn sandbox_reset_flows(&self, job_id: JobId) {
        self.reset_flows.lock().unwrap().push(job_id);
    }
}

fn make_switch(locations: Arc<dyn LocationLookup>) -> Switch {
    let mut cfg = SwitchConfig::new(1, 1, INTER_KEY, POLICY_KEY);
    cfg.tunnel_crypto.intra_region_key = Some(INTRA_KEY);
    let transport =
        UdpTunnelTransport::bind("127.0.0.1:0".parse().unwrap()).expect("bind test tunnel");
    Switch::new(
        cfg,
        Arc::new(transport),
        locations,
        Arc::new(InMemoryAliasDirectory::new()),
        Arc::new(MockUpstreamResolver::new()),
        Arc::new(ManualClock::new(1_000)),
        None,
    )
    .expect("Switch::new")
}

#[test]
fn rollback_unknown_job_returns_not_found() {
    let sw = make_switch(Arc::new(AlwaysPendingLocations));
    let missing = JobId::new(1, 999);
    let err = sw
        .rollback_sandbox_in_place(missing, SandboxRollbackOptions::default())
        .expect_err("unknown sandbox must fail");
    assert!(matches!(err, SwitchError::SandboxNotFound(id) if id == missing));
    assert_eq!(sw.stats().sandbox_rollbacks_in_place, 0);
}

#[test]
fn rollback_preserves_identity_and_flushes_stale_flow_state() {
    let sw = make_switch(Arc::new(AlwaysPendingLocations));
    let uplink = Arc::new(RecordingUplink::default());
    sw.set_egress_uplink(Arc::clone(&uplink) as Arc<dyn EgressUplink>)
        .expect("set uplink");

    let job_a = JobId::new(1, 10);
    let job_remote = JobId::new(1, 77);
    let (nic_a, warden_a) = InMemoryNicPort::pair(64);
    let egress_block = EgressBlock {
        region_id: 1,
        public_ipv4: Ipv4Addr::new(198, 51, 100, 10),
        port_base: 10_000,
        port_len: 1_024,
    };
    let dedicated_ip = DedicatedIngressIp {
        region_id: 1,
        ip: IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5)),
    };
    let mut policy = EgressPolicy::deny_all();
    policy.domain_rules.push(DomainRule {
        pattern: DomainPattern::Exact("api.example.com".to_owned()),
        action: RuleAction::Allow,
    });

    let ip_a = sw
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 7,
            network_id: 100,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![egress_block],
            dedicated_ingress_ips: vec![dedicated_ip],
            egress_policy: policy,
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(nic_a),
            imported_state: None,
        })
        .expect("register job_a");

    let mesh_id = MESH_ID_BIT | 42;
    let meshes = MeshMemberships::named(&[(mesh_id, "appmesh")]).expect("mesh memberships");
    sw.set_mesh_memberships(job_a, 3, meshes)
        .expect("set mesh memberships");

    let activity = sw
        .sandbox_activity_handle(job_a)
        .expect("activity handle before rollback");
    assert!(activity.is_registered());

    // Populate a learned DNS allowance + a remembered policy flow verdict, plus a
    // held location frame and a queued stale pre-rollback TX frame.
    let dst_ip = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let src_v4 = egress_block.public_ipv4;
    let flow_key = FlowKey {
        src_ip: IpAddr::V4(src_v4),
        dst_ip,
        src_port: 10_001,
        dst_port: 443,
    };
    let syn_pkt = build_ipv4_tcp_packet(
        src_v4,
        Ipv4Addr::new(93, 184, 216, 34),
        10_001,
        443,
        1_000,
        0,
        tcp_flags::SYN,
        65_535,
        &[],
    );
    let parsed_syn = parse_ip_packet(&syn_pkt).expect("parse syn");
    let reg_gen_before = {
        let mut st = sw.state.lock().unwrap();
        let sb = st.sandboxes.get_mut(&job_a).unwrap();
        sb.policy_engine
            .record_learned_allowance(dst_ip, "api.example.com", 60_000);
        let decision = sb
            .policy_engine
            .evaluate_egress(&parsed_syn, syn_pkt, 1_000);
        assert!(matches!(decision, EgressDecision::Allow(_)));
        sb.registration_gen
    };

    // Enqueue a sandbox-to-sandbox packet to an unknown remote job so it gets held in HoldQueue.
    let remote_ip = sw.address_config().sandbox_ipv6(job_remote);
    let held_pkt = build_ipv6_udp_packet(ip_a, remote_ip, 5000, 5001, b"pre-rollback-held");
    warden_a
        .tx_send(NicFrame::new_ip(held_pkt))
        .expect("send held pkt");
    sw.poll_once();
    assert_eq!(sw.held_location_frame_count(), 1);

    // Enqueue two stale pre-rollback TX frames without polling them yet.
    let stale_pkt_1 = build_ipv6_udp_packet(ip_a, remote_ip, 5002, 5003, b"stale-1");
    let stale_pkt_2 = build_ipv6_udp_packet(ip_a, remote_ip, 5004, 5005, b"stale-2");
    warden_a
        .tx_send(NicFrame::new_ip(stale_pkt_1))
        .expect("send stale 1");
    warden_a
        .tx_send(NicFrame::new_ip(stale_pkt_2))
        .expect("send stale 2");

    let report = sw
        .rollback_sandbox_in_place(job_a, SandboxRollbackOptions::default())
        .expect("rollback_sandbox_in_place");

    assert_eq!(report.job_id, job_a);
    assert_eq!(report.ipv6, ip_a);
    assert_eq!(report.registration_gen, reg_gen_before);
    assert_eq!(report.egress_blocks_preserved, 1);
    assert_eq!(report.dedicated_ingress_ips_preserved, 1);
    assert_eq!(report.mesh_count_preserved, 1);
    assert_eq!(report.flushed_policy_flows, 1);
    assert_eq!(report.flushed_held_frames, 1);
    assert_eq!(report.drained_tx_frames, 2);
    assert!(report.uplink_flows_reset);
    assert!(!report.nic_swapped);

    // Identity, registration, mesh memberships, activity handle, and learned DNS allowances are preserved.
    assert!(activity.is_registered());
    assert_eq!(sw.registered_sandbox_count(), 1);
    assert_eq!(sw.held_location_frame_count(), 0);
    assert_eq!(sw.stats().sandbox_rollbacks_in_place, 1);
    assert_eq!(sw.environment_id(job_a), Some(3));
    assert_eq!(
        sw.mesh_memberships(job_a),
        Some(MeshSet::new(&[mesh_id]).unwrap())
    );
    assert_eq!(
        sw.mesh_membership_names(job_a),
        Some(vec![Some("appmesh".to_owned())])
    );
    assert_eq!(
        sw.attached_sandbox_metadata(),
        vec![(job_a, vec![egress_block])]
    );

    // Uplink received `sandbox_reset_flows`, NOT `sandbox_removed`.
    assert_eq!(*uplink.reset_flows.lock().unwrap(), vec![job_a]);
    assert!(uplink.removed.lock().unwrap().is_empty());

    // Remembered flow state was cleared while learned DNS allowance survived.
    let exported = sw.export_sandbox_state(job_a).expect("export state");
    assert_eq!(exported.learned_allowances.len(), 1);
    assert_eq!(exported.learned_allowances[0].domain, "api.example.com");
    assert!(exported.flow_verdicts.is_empty());
    assert!(
        sw.state
            .lock()
            .unwrap()
            .sandboxes
            .get(&job_a)
            .unwrap()
            .policy_engine
            .flow_verdict(&flow_key)
            .is_none()
    );
}

#[test]
fn rollback_with_new_nic_swaps_ring_and_forwards_post_rollback_traffic() {
    let sw = make_switch(Arc::new(AlwaysPendingLocations));
    let job_a = JobId::new(1, 20);
    let job_b = JobId::new(1, 21);

    let (nic_a_old, warden_a_old) = InMemoryNicPort::pair(64);
    let (nic_b, warden_b) = InMemoryNicPort::pair(64);

    let ip_a = sw
        .register_sandbox(SandboxRegistration {
            job_id: job_a,
            tenant_id: 9,
            network_id: 200,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(nic_a_old),
            imported_state: None,
        })
        .expect("register job_a");
    let ip_b = sw
        .register_sandbox(SandboxRegistration {
            job_id: job_b,
            tenant_id: 9,
            network_id: 200,
            epoch: PlacementEpoch(1),
            lease_deadline_ms: u64::MAX,
            egress_blocks: vec![],
            dedicated_ingress_ips: vec![],
            egress_policy: EgressPolicy::deny_all(),
            rate_limits: RateLimits::UNLIMITED,
            nic: Arc::new(nic_b),
            imported_state: None,
        })
        .expect("register job_b");

    // Queue a stale frame on the old NIC that must never be forwarded after swap.
    let stale = build_ipv6_udp_packet(ip_a, ip_b, 4000, 4001, b"stale-old-nic");
    warden_a_old
        .tx_send(NicFrame::new_ip(stale))
        .expect("send stale");

    let (nic_a_new, warden_a_new) = InMemoryNicPort::pair(64);
    let report = sw
        .rollback_sandbox_in_place(
            job_a,
            SandboxRollbackOptions {
                new_nic: Some(Arc::new(nic_a_new)),
                drain_tx_ring: true,
            },
        )
        .expect("rollback with new_nic");
    assert!(report.nic_swapped);
    assert_eq!(report.ipv6, ip_a);
    assert_eq!(report.drained_tx_frames, 0);

    // Send a fresh post-rollback packet on the new NIC and verify delivery to job_b.
    let fresh = build_ipv6_udp_packet(ip_a, ip_b, 4010, 4011, b"fresh-after-rollback");
    warden_a_new
        .tx_send(NicFrame::new_ip(fresh.clone()))
        .expect("send fresh");
    sw.poll_once();

    let mut rx_b = Vec::new();
    let n = warden_b.rx_recv_batch(&mut rx_b, 8);
    assert_eq!(n, 1);
    assert_eq!(rx_b[0].payload, fresh);

    // Replies from job_b now land on the new NIC, not the old one.
    let reply = build_ipv6_udp_packet(ip_b, ip_a, 4011, 4010, b"reply-to-new-nic");
    warden_b
        .tx_send(NicFrame::new_ip(reply.clone()))
        .expect("send reply");
    sw.poll_once();

    let mut rx_a_new = Vec::new();
    assert_eq!(warden_a_new.rx_recv_batch(&mut rx_a_new, 8), 1);
    assert_eq!(rx_a_new[0].payload, reply);

    let mut rx_a_old = Vec::new();
    assert_eq!(warden_a_old.rx_recv_batch(&mut rx_a_old, 8), 0);
}
