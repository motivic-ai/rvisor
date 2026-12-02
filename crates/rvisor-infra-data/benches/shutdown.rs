#![forbid(unsafe_code)]

//! Benchmark of the write gap clients see when the Raft leader gets `SIGTERM` against `SIGKILL`.
//!
//! Run with:
//! `cargo bench -p rvisor-infra-data --bench shutdown`

#[cfg(unix)]
#[allow(dead_code)]
#[path = "../tests/support/shutdown.rs"]
mod harness;

#[cfg(unix)]
mod unix_bench {
    use std::collections::HashSet;
    use std::thread;
    use std::time::{Duration, Instant};

    use rvisor_infra_data::ObjectKind;

    use crate::harness::{
        Ack, Client, Cluster, Load, Unknown, WRITERS, audit, find_leader, ms, named,
    };

    #[derive(Clone, Copy, PartialEq)]
    enum Stop {
        Term,
        Kill,
        /// Control: the same load for the same time on an undisturbed cluster.
        Nothing,
    }

    struct GapRow {
        /// The member signalled had acknowledged the last write before the signal.
        led: bool,
        gap_ms: f64,
        failover_ms: f64,
        max_silence_ms: f64,
        unknown_stopped: usize,
        unknown_other: usize,
    }

    /// A fresh cluster, four durable writers, one signal to the leader. `gap_ms` is the silence
    /// that ends at the first write acknowledged by another member after the signal: no client had
    /// a write acknowledged for that long. `failover_ms` runs from the signal to that write.
    fn leader_gap_trial(trial: usize, stop: Stop) -> GapRow {
        let name = match stop {
            Stop::Term => "TERM",
            Stop::Kill => "KILL",
            Stop::Nothing => "NONE",
        };
        let mut cluster = Cluster::start(&format!("gap-{name}-{trial}"));
        let addrs = cluster.addrs();
        let mut admin = Client::new(&addrs, 0);
        let ctr = admin
            .read("counter", |c| {
                c.create_or_open(&named(ObjectKind::Counter, "hits"))
            })
            .object_id;
        let mut ring_req = named(ObjectKind::Ring, "events");
        ring_req.capacity = 1 << 22;
        ring_req.max_bytes = 1 << 30;
        let ring = admin
            .read("ring", |c| c.create_or_open(&ring_req))
            .object_id;

        let load = Load::start(&addrs, admin.target, ctr, ring);
        load.wait_acked(1, "first write");
        thread::sleep(Duration::from_secs(1));
        let leader = find_leader(&mut admin, ctr);
        let m = &mut cluster.members[leader];
        let sent = Instant::now();
        let (exit_ms, code) = match stop {
            Stop::Term => {
                m.proc.signal("-TERM");
                let status = m.proc.wait_exit(Duration::from_secs(10));
                (ms(sent.elapsed()), status.and_then(|s| s.code()))
            }
            Stop::Kill => {
                m.proc.kill();
                (ms(sent.elapsed()), None)
            }
            Stop::Nothing => (0.0, None),
        };
        load.wait_acked(load.acked() + WRITERS as u64, "writes after the signal");
        thread::sleep(Duration::from_secs(1));
        let tallies = load.finish();
        let v = audit(&mut admin, ctr, ring, &tallies);

        let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
        acks.sort_by_key(|a| a.at);
        let max_silence_ms = acks
            .windows(2)
            .map(|w| ms(w[1].at - w[0].at))
            .fold(0.0, f64::max);
        let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
        let (failover_ms, gap_ms) = acks
            .iter()
            .position(|a| a.at >= sent && a.node != leader)
            .filter(|_| stop != Stop::Nothing)
            .map_or((f64::NAN, f64::NAN), |i| {
                let before = acks[i.saturating_sub(1)].at;
                (ms(acks[i].at - sent), ms(acks[i].at - before))
            });
        let unknown: Vec<&Unknown> = tallies.iter().flat_map(|t| &t.unknown).collect();
        let unknown_stopped = unknown
            .iter()
            .filter(|u| stop != Stop::Nothing && u.node == leader && u.at >= sent)
            .count();
        let acked_by: HashSet<usize> = acks.iter().map(|a| a.node).collect();
        println!(
            "[trial={trial}] signal={name} leader=node-{} led={led} exit_ms={exit_ms:.1} exit_code={code:?} \
             failover_ms={failover_ms:.1} gap_ms={gap_ms:.1} max_silence_ms={max_silence_ms:.1} acked={} \
             acked_by_members={} unknown_on_stopped_leader={unknown_stopped} unknown_elsewhere={} \
             draining={} redirects={} lost={} duplicated={}",
            cluster.members[leader].id,
            acks.len(),
            acked_by.len(),
            unknown.len() - unknown_stopped,
            tallies.iter().map(|t| t.draining).sum::<u64>(),
            tallies.iter().map(|t| t.redirects).sum::<u64>(),
            v.lost,
            v.duplicated,
        );
        for u in &unknown {
            let at = if u.at >= sent {
                ms(u.at - sent)
            } else {
                -ms(sent - u.at)
            };
            println!(
                "[trial={trial}] signal={name} unknown at {at:.1} ms from the signal on node-{}: {}",
                cluster.members[u.node].id, u.err
            );
        }
        assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
        GapRow {
            led,
            gap_ms,
            failover_ms,
            max_silence_ms,
            unknown_stopped,
            unknown_other: unknown.len() - unknown_stopped,
        }
    }

    pub(crate) fn bench_leader_sigterm_vs_sigkill_gap() {
        let trials: usize = std::env::var("RVISOR_DATA_SHUTDOWN_TRIALS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let kinds = [Stop::Term, Stop::Kill, Stop::Nothing];
        let mut rows: [Vec<GapRow>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for trial in 1..=trials {
            // Rotate the order so no kind always runs first.
            for k in 0..kinds.len() {
                let k = (k + trial) % kinds.len();
                rows[k].push(leader_gap_trial(trial, kinds[k]));
            }
        }
        let span = |rows: &[GapRow], f: fn(&GapRow) -> f64| {
            let (lo, hi) = rows
                .iter()
                .filter(|r| r.led)
                .map(f)
                .fold((f64::MAX, f64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
            if lo > hi {
                "-".to_owned()
            } else {
                format!("{lo:.1}-{hi:.1}")
            }
        };
        println!(
            "--- leader stop, {WRITERS} durable writers, {trials} trials each, min-max over trials \
             whose signal reached the leader ---"
        );
        println!(
            "| leader gets | trials | gap_ms | failover_ms | max_silence_ms | unknown on stopped leader | unknown elsewhere |"
        );
        println!("|---|---|---|---|---|---|---|");
        for (name, rows) in ["SIGTERM", "SIGKILL", "nothing"].iter().zip(&rows) {
            println!(
                "| {name} | {} | {} | {} | {} | {} | {} |",
                rows.iter().filter(|r| r.led).count(),
                span(rows, |r| r.gap_ms),
                span(rows, |r| r.failover_ms),
                span(rows, |r| r.max_silence_ms),
                span(rows, |r| r.unknown_stopped as f64),
                span(rows, |r| r.unknown_other as f64),
            );
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1).filter(|a| a != "--bench");
    let case = args.next();
    if let Some(extra) = args.next() {
        eprintln!("unexpected argument: {extra}\ncases: bench_leader_sigterm_vs_sigkill_gap");
        std::process::exit(2);
    }
    match case.as_deref() {
        None | Some("bench_leader_sigterm_vs_sigkill_gap") => {
            #[cfg(unix)]
            unix_bench::bench_leader_sigterm_vs_sigkill_gap();
            #[cfg(not(unix))]
            {
                eprintln!("shutdown benchmark requires unix");
                std::process::exit(1);
            }
        }
        Some(other) => {
            eprintln!(
                "unknown benchmark case: {other}\ncases: bench_leader_sigterm_vs_sigkill_gap"
            );
            std::process::exit(2);
        }
    }
}
