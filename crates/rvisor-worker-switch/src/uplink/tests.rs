use std::sync::Arc;

use rvisor_protocol::JobId;

use super::admission::{Holdings, admits};
use super::tcp::{MIN_HOST_SOCKET_BUFFER, connect_bounded};
use super::{HostSocketUplink, HostUplinkConfig};
use crate::nic::NicFrame;
use crate::switch::{EgressReturn, EgressUplink, ReturnError};

/// Tenant `t`'s sandboxes ask for flows in turn, each until refused; returns what each
/// tenant ends up holding.
fn grab(config: &HostUplinkConfig, sandboxes: &[usize]) -> Vec<usize> {
    let tenants = sandboxes.iter().max().map_or(0, |t| t + 1);
    let mut held = vec![0usize; tenants];
    let mut present = vec![false; tenants];
    for &t in sandboxes {
        present[t] = true;
        let mut sandbox = 0;
        loop {
            let total: usize = held.iter().sum();
            let h = Holdings {
                total,
                tenant: held[t],
                tenants: present.iter().filter(|p| **p).count(),
                sandbox,
                sandbox_udp: None,
            };
            if !admits(config, h) {
                break;
            }
            held[t] += 1;
            sandbox += 1;
        }
    }
    held
}

#[test]
fn a_tenant_cannot_take_the_budget_whatever_its_sandbox_count() {
    for max_flows in [4096, 512] {
        let config = HostUplinkConfig {
            max_flows,
            ..HostUplinkConfig::default()
        };
        // Tenant 0 runs 34 sandboxes first (the reviewer's 12 + 22), then tenant 1 one.
        let mut order = vec![0; 34];
        order.push(1);
        let held = grab(&config, &order);
        assert!(held[0] <= max_flows / 2, "{max_flows}: {held:?}");
        assert!(
            held[1] >= 1,
            "{max_flows}: the second tenant is locked out: {held:?}"
        );
        // Seven sandboxes were enough under a per-sandbox share at 512.
        let held = grab(&config, &[0, 0, 0, 0, 0, 0, 0, 1]);
        assert!(
            held[0] <= max_flows / 2 && held[1] >= 1,
            "{max_flows}: {held:?}"
        );
    }
}

#[test]
fn past_three_quarters_each_tenant_is_held_to_its_share() {
    let config = HostUplinkConfig {
        max_flows: 64,
        max_flows_per_sandbox: 64,
        ..HostUplinkConfig::default()
    };
    // Three tenants, one sandbox each: 32, then 16 to the three-quarter mark, then the
    // third gets its quarter of an even split.
    assert_eq!(grab(&config, &[0, 1, 2]), [32, 16, 5]);
}

#[test]
fn seven_cooperating_tenants_cannot_starve_an_eighth_newcomer() {
    for max_flows in [64, 512, 4096] {
        let config = HostUplinkConfig {
            max_flows,
            max_flows_per_sandbox: max_flows,
            max_flows_per_tenant: max_flows,
            ..HostUplinkConfig::default()
        };
        // Seven tenants each grab sequentially, then an 8th newcomer arrives.
        let held = grab(&config, &[0, 1, 2, 3, 4, 5, 6, 7]);
        let small_cap = (max_flows / 64).max(1);
        assert!(
            held[7] >= small_cap,
            "max_flows={max_flows}: 8th newcomer got {} < {small_cap} ({held:?})",
            held[7]
        );

        // Even if 7 heavy tenants already hold 7/8 of max_flows, none of them can take
        // from the final eighth while an 8th newcomer still gets `small_cap` flows.
        let seven_eighths = max_flows - max_flows / 8;
        let heavy_each = seven_eighths / 7;
        assert!(
            !admits(
                &config,
                Holdings {
                    total: seven_eighths,
                    tenant: heavy_each,
                    tenants: 7,
                    sandbox: heavy_each,
                    sandbox_udp: None,
                },
            ),
            "max_flows={max_flows}: heavy tenant admitted past 7/8"
        );
        assert!(
            admits(
                &config,
                Holdings {
                    total: seven_eighths,
                    tenant: 0,
                    tenants: 8,
                    sandbox: 0,
                    sandbox_udp: None,
                },
            ),
            "max_flows={max_flows}: newcomer refused in final 1/8 reserve"
        );
    }
}

#[test]
fn host_sockets_have_fixed_kernel_buffers_whatever_the_setting() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    // Linux caps the value at `rmem_max`/`wmem_max`, doubles it, and stops autotuning a
    // buffer that was set.
    let max = |f: &str| -> usize {
        let v = std::fs::read_to_string(format!("/proc/sys/net/core/{f}")).unwrap();
        v.trim().parse().unwrap()
    };
    let defaults = HostUplinkConfig::default();
    let settings = [
        (defaults.host_recv_buffer, defaults.host_send_buffer),
        (0, 0),
        (64 << 10, 128 << 10),
    ];
    for (recv, send) in settings {
        let stream = connect_bounded(listener.local_addr().unwrap(), (recv, send)).unwrap();
        let sock = socket2::SockRef::from(&stream);
        let want = |v: usize, cap: &str| 2 * v.max(MIN_HOST_SOCKET_BUFFER).min(max(cap));
        assert_eq!(
            sock.recv_buffer_size().unwrap(),
            want(recv, "rmem_max"),
            "{recv}"
        );
        assert_eq!(
            sock.send_buffer_size().unwrap(),
            want(send, "wmem_max"),
            "{send}"
        );
    }
    assert_eq!(
        (defaults.host_recv_buffer, defaults.host_send_buffer),
        (256 << 10, 256 << 10)
    );
}

struct NoopReturn;

impl EgressReturn for NoopReturn {
    fn deliver(&self, _job_id: JobId, _frame: NicFrame) -> Result<(), ReturnError> {
        Ok(())
    }
}

#[test]
fn sandbox_removed_after_stop_is_noop() {
    let ret: Arc<dyn EgressReturn> = Arc::new(NoopReturn);
    let uplink = HostSocketUplink::spawn(HostUplinkConfig::default(), Arc::downgrade(&ret))
        .expect("spawn uplink");
    assert!(uplink.is_running());

    uplink.stop();
    assert!(!uplink.is_running());

    uplink.sandbox_removed(JobId {
        shard: 1,
        sequence: 42,
    });
    assert!(
        uplink.shared.inbox.lock().unwrap().msgs.is_empty(),
        "stopped uplink should not enqueue Msg::Removed"
    );
}
