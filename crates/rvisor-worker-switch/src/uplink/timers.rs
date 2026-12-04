//! Idle, connect-deadline, and stack timer handling for [`super::gateway::Gateway`].

use std::cmp::Reverse;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;

use super::gateway::Gateway;
use super::tcp::Phase;

pub(super) const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

impl Gateway {
    pub(super) fn next_timeout(&self) -> Option<Duration> {
        if !self.ready.is_empty() {
            return Some(Duration::ZERO);
        }
        let now = Instant::now();
        let mut deadline = self.next_sweep;
        let mut sooner = |t: Instant| deadline = Some(deadline.map_or(t, |d| d.min(t)));
        if let Some(retry) = self.nic_full_retry {
            sooner(now + retry);
        }
        if let Some(Reverse((t, ..))) = self.connect_deadlines.peek() {
            sooner(*t);
        }
        let now_us = self.now_us();
        for sb in self.sandboxes.values() {
            if let Some(us) = sb.stack.next_timer_deadline_us() {
                sooner(now + Duration::from_micros(us.saturating_sub(now_us)));
            }
        }
        deadline.map(|d| d.saturating_duration_since(now))
    }

    pub(super) fn run_timers(&mut self, now: Instant) {
        let now_us = self.now_us();
        let due: Vec<JobId> = self
            .sandboxes
            .iter()
            .filter(|(_, sb)| {
                sb.stack
                    .next_timer_deadline_us()
                    .is_some_and(|us| us <= now_us)
            })
            .map(|(&job, _)| job)
            .collect();
        for job in due {
            let actions = self.sandboxes[&job].stack.poll_timers(now_us);
            self.after_stack(job, actions);
        }

        while let Some(&Reverse((deadline, shard, sequence, key))) = self.connect_deadlines.peek() {
            if deadline > now {
                break;
            }
            self.connect_deadlines.pop();
            let job = JobId { shard, sequence };
            let pending = self
                .sandboxes
                .get(&job)
                .and_then(|sb| sb.tcp.get(&key))
                .is_some_and(|flow| flow.phase != Phase::Open && flow.connect_deadline <= now);
            if pending {
                self.close_tcp(job, key, true, true);
            }
        }

        if self.next_sweep.is_some_and(|t| t <= now) {
            self.sweep(now);
        }
    }

    /// Close idle UDP sockets and drop the stacks of sandboxes that hold nothing.
    fn sweep(&mut self, now: Instant) {
        let idle = self.config.udp_idle_timeout;
        let mut closed = 0usize;
        let registry = self.poll.registry();
        let tokens = &mut self.tokens;
        self.sandboxes.retain(|_, sb| {
            sb.udp.retain(|_, flow| {
                let keep = now.duration_since(flow.last_active) < idle;
                if !keep {
                    let _ = registry.deregister(&mut flow.sock);
                    tokens.remove(&flow.token);
                    closed += 1;
                }
                keep
            });
            !sb.tcp.is_empty()
                || !sb.udp.is_empty()
                || sb.touched
                || sb.stack.tcp_engine().total_live_connections() > 0
        });
        self.flows -= closed;
        let c = self.counters();
        c.udp_open.fetch_sub(closed as u64, Ordering::Relaxed);
        c.sandboxes
            .store(self.sandboxes.len() as u64, Ordering::Relaxed);
        self.next_sweep = (!self.sandboxes.is_empty()).then(|| now + SWEEP_INTERVAL);
    }
}
