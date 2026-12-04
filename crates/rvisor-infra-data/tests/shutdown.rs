#![forbid(unsafe_code)]
#![cfg(unix)]

//! `rvisor-infra-data` under `SIGTERM`: a single node in every durability mode, the bounds on
//! the exit, and a rolling restart of a three-process Raft cluster under load.
//!
//! Clients here never resend a non-idempotent request after an ambiguous failure: a request is
//! acknowledged, cleanly refused (`Draining`, `NotLeader`, or no connection: not applied, so it
//! is sent again), or counted as unknown and dropped.

#[allow(dead_code)]
#[path = "support/shutdown.rs"]
mod harness;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use harness::{
    Ack, Client, Cluster, Load, Proc, RETRY_FOR, Unknown, WRITERS, audit, find_leader, ms, named,
    published_addr, server_bin, temp_dir, wait_for,
};
use rvisor_blob::MemoryStore;
use rvisor_infra_data::{
    BinReader, BinWriter, CreateOrOpenReq, DataClient, DataError, DataLog, DataLogEntry,
    DataServer, DataService, DataServiceConfig, FLAG_DURABLE, FRAME_HEADER_LEN, ListenEndpoint,
    LocalWalDataLog, ObjectKind, Opcode, RawFrameHeader, StatusCode, SystemClock,
};
use rvisor_protocol::LeaderTerm;

// --- single node ---

struct Single {
    dir: tempfile::TempDir,
    runs: u32,
    durability: &'static str,
}

impl Single {
    fn new(label: &str, durability: &'static str) -> Self {
        Self {
            dir: temp_dir(label),
            runs: 0,
            durability,
        }
    }

    fn start(&mut self, extra: &[&str]) -> (Proc, Vec<String>) {
        self.runs += 1;
        let addr_file = self.dir.path().join(format!("addr-{}", self.runs));
        let mut cmd = Command::new(server_bin());
        cmd.arg("--state-dir")
            .arg(self.dir.path().join("state"))
            .args(["--durability", self.durability])
            .arg("--addr-file")
            .arg(&addr_file)
            .args(extra);
        let mut proc = Proc::spawn(cmd, self.dir.path().join(format!("stderr-{}", self.runs)));
        let addr = published_addr(&mut proc, &addr_file)
            .unwrap_or_else(|| panic!("server exited at startup: {}", proc.stderr()));
        (proc, vec![addr])
    }
}

fn read_frame_header(stream: &mut TcpStream) -> RawFrameHeader {
    let mut hdr = [0u8; FRAME_HEADER_LEN];
    stream.read_exact(&mut hdr).expect("read frame header");
    RawFrameHeader::decode(&hdr)
}

/// SIGTERM under load: exit 0, no unknown outcome, and after a restart on the same state
/// directory every acknowledged write is there exactly once. The writes carry `FLAG_DURABLE`:
/// without it (and without `durable_default`) a single node never logs a write at all, so no
/// restart keeps it. In `buffered` mode the acknowledgement does not wait for the disk either.
fn single_node_sigterm_under_load(durability: &'static str) {
    let mut node = Single::new(durability, durability);
    let (mut proc, addrs) = node.start(&[]);
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    let ring = admin.must("ring", |c| {
        c.create_or_open(&named(ObjectKind::Ring, "events"))
    });
    let quiet = admin.must("ring", |c| {
        c.create_or_open(&named(ObjectKind::Ring, "quiet"))
    });

    // Parked in a long-poll, idle after one request, and stuck half-way through a header.
    let parked = {
        let mut c = DataClient::connect_str(&addrs[0]).expect("connect long-poll client");
        let quiet = quiet.object_id;
        thread::spawn(move || {
            c.ring_fetch(quiet, "parked", 0, 0, 0, 60_000)
                .map(|r| r.items.len())
        })
    };
    let mut idle = DataClient::connect_str(&addrs[0]).expect("connect idle client");
    idle.ping(1).expect("ping");
    let mut half = TcpStream::connect(&addrs[0]).expect("connect half-frame client");
    half.write_all(b"RVDT\x01\x00")
        .expect("write half a header");

    let load = Load::start(&addrs, 0, ctr.object_id, ring.object_id);
    load.wait_acked(400, "load before SIGTERM");
    let sent = Instant::now();
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| panic!("no exit after SIGTERM: {}", proc.stderr()));
    let exit = sent.elapsed();
    let tallies = load.finish();
    assert_eq!(status.code(), Some(0), "stderr: {}", proc.stderr());

    let unknown: Vec<&str> = tallies
        .iter()
        .flat_map(|t| t.unknown.iter().map(|u| u.err.as_str()))
        .collect();
    assert!(unknown.is_empty(), "unknown outcomes: {unknown:?}");
    // A writer the host starves through the whole drain never sends during it.
    assert!(
        tallies.iter().any(|t| t.draining > 0),
        "no writer was told Draining"
    );
    match parked.join().expect("long-poll client") {
        Ok(0) | Err(DataError::Draining(_)) => {}
        other => panic!("parked long-poll: {other:?}"),
    }
    // The idle connection was closed, yet its next request reads the shutdown notice.
    assert!(matches!(
        idle.counter_add(ctr.object_id, 1, true),
        Err(DataError::Draining(_))
    ));
    // Having taken the notice, the client sends nothing more on that connection.
    assert!(matches!(idle.ping(2), Err(DataError::Draining(_))));
    let notice = read_frame_header(&mut half);
    assert_eq!(
        (notice.status, notice.stream_id, notice.opcode),
        (StatusCode::Draining as u16, 0, Opcode::Ping as u16)
    );

    let acked: u64 = tallies.iter().map(|t| t.acks.len() as u64).sum();
    eprintln!("single {durability}: acked={acked} exit_ms={:.1}", ms(exit));
    if durability == "memory" {
        return;
    }
    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    let v = audit(&mut cli, ctr.object_id, ring.object_id, &tallies);
    assert_eq!((v.lost, v.duplicated), (0, 0));
    assert_eq!(v.counter, v.counter_acked);
    assert_eq!(v.ring_items, v.ring_acked);
}

#[test]
fn sigterm_single_node_memory() {
    single_node_sigterm_under_load("memory");
}

#[test]
fn sigterm_single_node_buffered() {
    single_node_sigterm_under_load("buffered");
}

#[test]
fn sigterm_single_node_fdatasync() {
    single_node_sigterm_under_load("fdatasync");
}

#[test]
fn sigint_stops_cleanly_too() {
    let mut node = Single::new("sigint", "buffered");
    let (mut proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    let ctr = cli.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    cli.must("add", |c| c.counter_add(ctr.object_id, 5, true));
    proc.signal("-INT");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .expect("exit after SIGINT");
    assert_eq!(status.code(), Some(0), "stderr: {}", proc.stderr());
    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    assert_eq!(cli.read("get", |c| c.counter_get(ctr.object_id, false)), 5);
}

/// A client that asks for far more than it reads leaves its connection thread blocked in
/// `write`, which no drain can finish. It connects to the member `target` picks once the value
/// it asks for is written.
fn stuck_client(
    addrs: &[String],
    cli: &mut Client,
    target: impl FnOnce(&mut Client) -> usize,
) -> (DataClient, usize) {
    // Both are idempotent, so they are retried through a leader lost to a slow disk.
    let dict = cli.read("dict", |c| {
        c.create_or_open(&named(ObjectKind::Dict, "big"))
    });
    let value = vec![7u8; 1 << 20];
    cli.read("put", |c| {
        c.dict_put(dict.object_id, &[(b"k", &value)], false)
    });
    let idx = target(cli);
    let mut stuck = DataClient::connect_str(&addrs[idx]).expect("connect stuck client");
    let mut req = Vec::new();
    req.extend_from_slice(&dict.object_id.to_le_bytes());
    req.extend_from_slice(&1u32.to_le_bytes());
    req.extend_from_slice(&1u32.to_le_bytes());
    req.push(b'k');
    for _ in 0..256 {
        stuck
            .send_pipelined(Opcode::DictGet, 0, &req)
            .expect("queue DictGet");
    }
    stuck.flush().expect("send DictGets");
    // Let the server fill both socket buffers.
    thread::sleep(Duration::from_millis(300));
    (stuck, idx)
}

/// The deadline: a stuck client cannot hold the process, and what was acknowledged before the
/// deadline is flushed even though the stop is not clean.
#[test]
fn sigterm_deadline_bounds_the_exit_and_still_flushes() {
    let mut node = Single::new("deadline", "buffered");
    let (mut proc, addrs) = node.start(&["--shutdown-timeout-ms", "400"]);
    let mut cli = Client::new(&addrs, 0);
    let ctr = cli.must("counter", |c| {
        c.create_or_open(&named(ObjectKind::Counter, "hits"))
    });
    for _ in 0..100 {
        cli.must("add", |c| c.counter_add(ctr.object_id, 1, true));
    }
    let _stuck = stuck_client(&addrs, &mut cli, |_| 0);

    let sent = Instant::now();
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| panic!("no exit at the deadline: {}", proc.stderr()));
    let exit = sent.elapsed();
    eprintln!("deadline: exit_ms={:.1}", ms(exit));
    assert_eq!(status.code(), Some(1), "stderr: {}", proc.stderr());
    assert!(
        exit >= Duration::from_millis(400),
        "exited before the deadline"
    );
    // 400 ms of drain plus the 1 s the final flush is allowed. A thread inside `fdatasync` holds
    // the exit until the call returns, which on a loaded host has taken over a second more.
    assert!(
        exit < Duration::from_millis(1_400 + 3_000),
        "exit took {exit:?}: {}",
        proc.stderr()
    );
    assert!(proc.stderr().contains("shutdown was not clean"));

    let (_proc, addrs) = node.start(&[]);
    let mut cli = Client::new(&addrs, 0);
    assert_eq!(
        cli.read("get", |c| c.counter_get(ctr.object_id, false)),
        100
    );
}

#[test]
fn second_sigterm_exits_at_once() {
    let mut node = Single::new("twice", "memory");
    let (mut proc, addrs) = node.start(&["--shutdown-timeout-ms", "60000"]);
    let mut cli = Client::new(&addrs, 0);
    let _stuck = stuck_client(&addrs, &mut cli, |_| 0);

    proc.signal("-TERM");
    assert!(
        proc.wait_exit(Duration::from_millis(500)).is_none(),
        "the drain should be waiting on the stuck client"
    );
    proc.signal("-TERM");
    let status = proc
        .wait_exit(Duration::from_secs(5))
        .unwrap_or_else(|| panic!("no exit after the second SIGTERM: {}", proc.stderr()));
    assert_eq!(status.code(), Some(1));
}

// --- three-process Raft cluster ---

/// Every member gets SIGTERM and is started again, the leader first, while four clients write.
/// Nothing acknowledged is lost, nothing is applied twice, no request sent to a member that was
/// shutting down ends with an unknown outcome (other than a leader deposed by a slow disk, which
/// is counted and printed), and a session opened before the restarts keeps its ephemeral object.
#[test]
fn raft_rolling_restart_under_load_loses_nothing() {
    let mut cluster = Cluster::start("rolling");
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    let ring = admin
        .read("ring", |c| {
            c.create_or_open(&named(ObjectKind::Ring, "events"))
        })
        .object_id;
    let (session, _) = admin.must("session", |c| c.open_session(120_000, "rolling"));
    let ephemeral = admin
        .must("ephemeral counter", |c| {
            c.create_or_open(&CreateOrOpenReq::ephemeral(
                ObjectKind::Counter,
                "app",
                session,
            ))
        })
        .object_id;
    admin.must("write ephemeral", |c| c.counter_add(ephemeral, 7, true));

    let began = Instant::now();
    let load = Load::start(&addrs, admin.target, ctr, ring);
    load.wait_acked(100, "load before the first restart");

    // (member, SIGTERM sent, member serving again)
    let mut windows: Vec<(usize, Instant, Instant)> = Vec::new();
    let leader = find_leader(&mut admin, ctr);
    let order = [leader, (leader + 1) % 3, (leader + 2) % 3];
    for idx in order {
        let was_leader = find_leader(&mut admin, ctr) == idx;
        let m = &mut cluster.members[idx];
        let sent = Instant::now();
        m.proc.signal("-TERM");
        let status = m.proc.wait_exit(Duration::from_secs(10));
        let exit = sent.elapsed();
        let code = status.and_then(|s| s.code());
        assert_eq!(code, Some(0), "node {}: {}", m.id, m.proc.stderr());
        let id = m.id;
        cluster.restart(idx);

        // The member is back once it has applied everything acknowledged before it returned.
        let floor = admin.read("read counter", |c| c.counter_get(ctr, false));
        wait_for("restarted member catches up", RETRY_FOR, || {
            let mut c = DataClient::connect_str(&addrs[idx]).ok()?;
            (c.counter_get(ctr, true).ok()? >= floor).then_some(())
        });
        windows.push((idx, sent, Instant::now()));
        eprintln!(
            "rolling: node={id} was_leader={was_leader} sigterm_at_ms={:.0} exit_ms={:.1} back_ms={:.1}",
            ms(sent - began),
            ms(exit),
            ms(sent.elapsed())
        );
        load.wait_acked(load.acked() + 100, "load after a restart");
    }

    let tallies = load.finish();
    let v = audit(&mut admin, ctr, ring, &tallies);
    let draining: u64 = tallies.iter().map(|t| t.draining).sum();
    let redirects: u64 = tallies.iter().map(|t| t.redirects).sum();
    let unknown: Vec<&Unknown> = tallies.iter().flat_map(|t| &t.unknown).collect();
    let in_window = |u: &Unknown, same_node: bool| {
        windows
            .iter()
            .any(|&(idx, from, to)| (u.node == idx) == same_node && from <= u.at && u.at <= to)
    };
    // From a member between its SIGTERM and its return: the shutdown's doing, unless it is the
    // ambiguous leadership-loss error (`not leader` / `OutcomeUnknown` "leadership was lost") of
    // a leader that lost its quorum to a slow disk (issue 301); the stop itself never deposes a
    // leader, it stops the node once no request is dispatching.
    let (deposed_in_window, from_shutdown): (Vec<String>, Vec<String>) = unknown
        .iter()
        .filter(|u| in_window(u, true))
        .map(|u| format!("node {}: {}", cluster.members[u.node].id, u.err))
        .partition(|e| is_deposed_unknown(e));
    // From another member while one was away: a leader that lost its quorum to a slow disk.
    let beside_shutdown = unknown.iter().filter(|u| in_window(u, false)).count();
    eprintln!(
        "rolling: counter={} acked={} ring_items={} ring_acked={} unknown={} unknown_from_shutdown={} \
         deposed_in_window={} unknown_on_other_members_meanwhile={beside_shutdown} draining={draining} \
         redirects={redirects} lost={} duplicated={}",
        v.counter,
        v.counter_acked,
        v.ring_items,
        v.ring_acked,
        v.unknown,
        from_shutdown.len(),
        deposed_in_window.len(),
        v.lost,
        v.duplicated
    );
    for u in &unknown {
        eprintln!(
            "rolling: unknown at_ms={:.0} on node {}: {}",
            ms(u.at - began),
            cluster.members[u.node].id,
            u.err
        );
    }
    assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
    assert!(from_shutdown.is_empty(), "{from_shutdown:?}");
    assert!(draining > 0, "no client was told Draining by the leader");
    if v.unknown == 0 {
        assert_eq!(v.counter, v.counter_acked);
        assert_eq!(v.ring_items, v.ring_acked);
    }

    admin.read("heartbeat", |c| c.heartbeat_session(session, 0));
    assert_eq!(
        admin.read("read ephemeral", |c| c.counter_get(ephemeral, false)),
        7
    );
}

/// Returns true when an `unknown` error string represents a leader that lost quorum / leadership
/// after appending a proposal (legacy `"not leader"` or post-#434 `RaftError::OutcomeUnknown`'s
/// `"appended, then leadership was lost"`). Any other unknown error (such as an I/O drop or
/// shutdown-induced timeout) returns false so the test still fails on real shutdown bugs.
fn is_deposed_unknown(err: &str) -> bool {
    err.contains("not leader") || err.contains("leadership was lost")
}

#[test]
fn deposed_unknown_matcher_recognizes_outcome_unknown_and_rejects_other_errors() {
    assert!(is_deposed_unknown(
        "Timeout(\"proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)\")"
    ));
    assert!(is_deposed_unknown("Timeout(\"not leader\")"));
    assert!(!is_deposed_unknown("Timeout(\"raft operation timed out\")"));
    assert!(!is_deposed_unknown("Io(\"connection reset by peer\")"));
}

/// The reviewer's case: a client connected to the leader that never reads keeps the leader's
/// drain open until `--shutdown-timeout-ms`, but not its Raft node, so the writers fail over
/// to a new leader before the deadline and the stopping leader leaves none of them with an
/// unknown outcome.
///
/// A trial is inconclusive, and run again on a fresh cluster (at most three), when the client
/// did not stick (the leader exits 0 before the deadline), when the member signalled had not
/// acknowledged the last write before the signal (leadership had moved), when the leader logs
/// that real requests were still dispatching at the deadline, or when a write on it ended with
/// the ambiguous leadership-loss error (`not leader` / `OutcomeUnknown` "leadership was lost")
/// of a leader that lost its quorum to a slow host (issue 301). A stop held by the non-reading
/// client's own request fails the test, and so does any other unknown outcome. The leader logs
/// when it stopped its Raft node: a stop at the deadline fails the test, and a failover past
/// the deadline after an early stop (an election the host slowed down) is inconclusive.
#[test]
fn raft_leader_stop_is_not_held_by_a_client_that_does_not_read() {
    const DEADLINE: Duration = Duration::from_millis(3_000);
    let mut inconclusive = Vec::new();
    for attempt in 1..=3 {
        let mut cluster = Cluster::start(&format!("stuck-{attempt}"));
        let addrs = cluster.addrs();
        let mut admin = Client::new(&addrs, 0);
        let ctr = admin
            .read("counter", |c| {
                c.create_or_open(&named(ObjectKind::Counter, "hits"))
            })
            .object_id;
        let ring = admin
            .read("ring", |c| {
                c.create_or_open(&named(ObjectKind::Ring, "events"))
            })
            .object_id;
        let load = Load::start(&addrs, admin.target, ctr, ring);
        load.wait_acked(50, "load before SIGTERM");
        let (stuck, leader) = stuck_client(&addrs, &mut admin, |c| find_leader(c, ctr));

        let m = &mut cluster.members[leader];
        let sent = Instant::now();
        m.proc.signal("-TERM");
        let status = m
            .proc
            .wait_exit(DEADLINE + Duration::from_secs(5))
            .unwrap_or_else(|| panic!("no exit: {}", m.proc.stderr()));
        let exit = sent.elapsed();
        let stderr = m.proc.stderr();
        load.wait_acked(load.acked() + WRITERS as u64, "writes after the exit");
        let tallies = load.finish();
        drop(stuck);
        let v = audit(&mut admin, ctr, ring, &tallies);

        let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
        acks.sort_by_key(|a| a.at);
        let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
        let failover = acks
            .iter()
            .find(|a| a.at >= sent && a.node != leader)
            .map(|a| a.at - sent)
            .expect("a write acknowledged by another member");
        let unknown: Vec<&String> = tallies
            .iter()
            .flat_map(|t| &t.unknown)
            .filter(|u| u.node == leader && u.at >= sent)
            .map(|u| &u.err)
            .collect();
        let deposed = unknown.iter().any(|e| is_deposed_unknown(e));
        let stuck = status.code() == Some(1) && exit >= DEADLINE;
        let cut = stderr
            .lines()
            .find(|l| l.contains("still dispatching"))
            .map(str::to_owned);
        let raft_stop_ms: u64 = stderr
            .lines()
            .find_map(|l| l.strip_prefix("rvisor-infra-data: Raft node stopped "))
            .and_then(|l| l.split(' ').next()?.parse().ok())
            .unwrap_or_else(|| panic!("no Raft stop logged: {stderr}"));
        eprintln!(
            "stuck: attempt={attempt} stuck={stuck} led={led} exit_ms={:.1} code={:?} \
             raft_stop_ms={raft_stop_ms} failover_ms={:.1} unknown_on_stopped_leader={} lost={} \
             duplicated={} cut={cut:?}",
            ms(exit),
            status.code(),
            ms(failover),
            unknown.len(),
            v.lost,
            v.duplicated
        );
        assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
        if let Some(line) = &cut {
            assert!(
                !line.contains("DictGet"),
                "the non-reading client held the Raft stop: {line}"
            );
        }
        let why = if !stuck {
            Some("the client did not stick")
        } else if !led {
            Some("leadership had moved before the signal")
        } else if cut.is_some() {
            Some("real requests were still dispatching at the deadline")
        } else if deposed {
            assert!(unknown.iter().all(|e| is_deposed_unknown(e)), "{unknown:?}");
            Some("the leader lost its quorum to the host before its Raft stop")
        } else {
            None
        };
        let why = why.or_else(|| {
            // Not held: the leader stopped its node early; the election took the rest.
            assert!(
                raft_stop_ms < DEADLINE.as_millis() as u64,
                "the Raft stop waited {raft_stop_ms} ms"
            );
            (failover >= DEADLINE).then_some("the election after an early Raft stop was slow")
        });
        if let Some(why) = why {
            inconclusive.push(format!("attempt {attempt}: {why}"));
            continue;
        }
        assert!(unknown.is_empty(), "{unknown:?}");
        return;
    }
    panic!("no conclusive trial: {inconclusive:?}");
}

/// Planned SIGTERM on the leader transfers leadership via `TimeoutNow` before stopping Raft,
/// exits 0 cleanly, loses or duplicates zero writes, and hands leadership to a follower quickly.
#[test]
fn raft_planned_sigterm_transfers_leadership_without_election_timeout() {
    let mut cluster =
        Cluster::start_with_args("planned-transfer", &["--shutdown-timeout-ms", "2000"]);
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    let ring = admin
        .read("ring", |c| {
            c.create_or_open(&named(ObjectKind::Ring, "events"))
        })
        .object_id;

    let load = Load::start(&addrs, admin.target, ctr, ring);
    load.wait_acked(50, "load before SIGTERM");
    let leader = find_leader(&mut admin, ctr);
    let old_leader_id = cluster.members[leader].id;

    let sent = Instant::now();
    cluster.members[leader].proc.signal("-TERM");
    let status = cluster.members[leader]
        .proc
        .wait_exit(Duration::from_secs(10))
        .unwrap_or_else(|| {
            panic!(
                "leader node-{old_leader_id} did not exit after SIGTERM: {}",
                cluster.members[leader].proc.stderr()
            )
        });
    let exit = sent.elapsed();
    let leader_stderr = cluster.members[leader].proc.stderr();
    assert_eq!(status.code(), Some(0), "leader stderr: {leader_stderr}");

    load.wait_acked(load.acked() + WRITERS as u64, "writes after SIGTERM");
    let tallies = load.finish();
    let v = audit(&mut admin, ctr, ring, &tallies);

    let mut acks: Vec<&Ack> = tallies.iter().flat_map(|t| &t.acks).collect();
    acks.sort_by_key(|a| a.at);
    let led = acks.iter().rfind(|a| a.at < sent).map(|a| a.node) == Some(leader);
    let failover = acks
        .iter()
        .find(|a| a.at >= sent && a.node != leader)
        .map(|a| a.at - sent)
        .expect("a write acknowledged by a follower after SIGTERM");
    let unknown_on_leader: Vec<&String> = tallies
        .iter()
        .flat_map(|t| &t.unknown)
        .filter(|u| u.node == leader && u.at >= sent)
        .map(|u| &u.err)
        .collect();
    let new_leader = find_leader(&mut admin, ctr);
    let new_leader_id = cluster.members[new_leader].id;

    eprintln!(
        "planned-transfer: old_leader=node-{old_leader_id} new_leader=node-{new_leader_id} \
         led={led} exit_ms={:.1} failover_ms={:.1} unknown_on_leader={} lost={} duplicated={}",
        ms(exit),
        ms(failover),
        unknown_on_leader.len(),
        v.lost,
        v.duplicated,
    );

    assert_ne!(
        new_leader_id, old_leader_id,
        "leadership must move to a follower"
    );
    assert_eq!((v.lost, v.duplicated), (0, 0), "{}", cluster.stderr());
    assert!(
        unknown_on_leader.is_empty(),
        "unknown outcomes on stopped leader: {unknown_on_leader:?}\n{leader_stderr}"
    );
    if led {
        assert!(
            leader_stderr.contains("transferred Raft leadership to node "),
            "expected planned leadership transfer log in leader stderr:\n{leader_stderr}"
        );
    }
    assert!(
        failover < Duration::from_secs(2),
        "failover took too long: {failover:?}\n{}",
        cluster.stderr()
    );
}

/// If all followers are already dead when the leader receives SIGTERM, leadership transfer must
/// abort cleanly within the bounded shutdown budget and the leader must exit 0 without hanging.
#[test]
fn raft_sigterm_transfer_with_unreachable_peers_stays_bounded() {
    let mut cluster =
        Cluster::start_with_args("unreachable-peers", &["--shutdown-timeout-ms", "600"]);
    let addrs = cluster.addrs();
    let mut admin = Client::new(&addrs, 0);
    let ctr = admin
        .read("counter", |c| {
            c.create_or_open(&named(ObjectKind::Counter, "hits"))
        })
        .object_id;
    admin.must("initial write", |c| c.counter_add(ctr, 1, true));
    let leader = find_leader(&mut admin, ctr);
    // Drop our client connection so no client holds the drain open.
    drop(admin);

    for (idx, m) in cluster.members.iter_mut().enumerate() {
        if idx != leader {
            m.proc.kill();
        }
    }

    let sent = Instant::now();
    cluster.members[leader].proc.signal("-TERM");
    let status = cluster.members[leader]
        .proc
        .wait_exit(Duration::from_secs(5))
        .unwrap_or_else(|| {
            panic!(
                "leader hung on SIGTERM with unreachable peers: {}",
                cluster.members[leader].proc.stderr()
            )
        });
    let exit = sent.elapsed();
    let stderr = cluster.members[leader].proc.stderr();
    eprintln!(
        "unreachable-peers: leader=node-{} exit_ms={:.1} code={:?}",
        cluster.members[leader].id,
        ms(exit),
        status.code()
    );
    assert_eq!(status.code(), Some(0), "leader stderr: {stderr}");
    assert!(
        exit < Duration::from_millis(2_500),
        "leader exit was not bounded ({exit:?}): {stderr}"
    );
    assert!(
        stderr.contains("Raft node stopped"),
        "expected Raft shutdown log in stderr: {stderr}"
    );
}

// --- durable burst shutdown & unix socket permissions ---

/// A `DataLog` wrapper around an in-memory WAL that returns non-zero sync tokens and pauses
/// inside `wait_synced` when armed, allowing deterministic testing of `InDispatch` around
/// `dispatch_durable_burst`.
struct BlockingSyncLog {
    inner: LocalWalDataLog,
    armed: AtomicBool,
    wait_synced_calls: AtomicUsize,
    state: Mutex<(bool, bool)>, // (entered_wait_synced, released)
    cv: Condvar,
}

impl BlockingSyncLog {
    fn new() -> Self {
        Self {
            inner: LocalWalDataLog::in_memory(),
            armed: AtomicBool::new(false),
            wait_synced_calls: AtomicUsize::new(0),
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn arm(&self) {
        let mut s = self.state.lock().unwrap();
        *s = (false, false);
        self.wait_synced_calls.store(0, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let mut s = self.state.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while !s.0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return false;
            }
            let (guard, _) = self.cv.wait_timeout(s, rem).unwrap();
            s = guard;
        }
        true
    }

    fn release(&self) {
        let mut s = self.state.lock().unwrap();
        s.1 = true;
        self.cv.notify_all();
    }
}

impl DataLog for BlockingSyncLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        self.inner.append(payload)
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        let idx = self.inner.append(payload)?;
        Ok((idx, idx))
    }

    fn wait_synced(&self, _sync_token: u64) -> Result<(), DataError> {
        self.wait_synced_calls.fetch_add(1, Ordering::SeqCst);
        if self.armed.swap(false, Ordering::SeqCst) {
            let mut s = self.state.lock().unwrap();
            s.0 = true;
            self.cv.notify_all();
            let deadline = Instant::now() + Duration::from_secs(10);
            while !s.1 {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (guard, _) = self.cv.wait_timeout(s, rem).unwrap();
                s = guard;
            }
        }
        Ok(())
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.inner.append_batch(payloads)
    }

    fn replay_from(&self, from_index: u64) -> Result<Vec<DataLogEntry>, DataError> {
        self.inner.replay_from(from_index)
    }

    fn leader_term(&self) -> LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(&self, term: LeaderTerm) -> Result<LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }
}

/// A pipelined durable burst (`FLAG_DURABLE` on multiple frames sent back-to-back) must hold
/// `InDispatch` across `dispatch_durable_burst` so `on_writes_stopped` (e.g. Raft shutdown) does
/// not run mid-burst, and every frame in the burst finishes cleanly before shutdown completes.
#[test]
fn durable_burst_holds_in_dispatch_during_shutdown() {
    let log = Arc::new(BlockingSyncLog::new());
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig::default(),
            Arc::clone(&log) as Arc<dyn DataLog>,
            Arc::new(MemoryStore::new()),
            Arc::new(SystemClock::new()),
        )
        .expect("open service"),
    );
    svc.start_serving().expect("start_serving");
    let hook_ran = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&hook_ran);
    let handle = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind tcp")
        .with_reaper(false)
        .on_writes_stopped(move || {
            hook_flag.store(true, Ordering::SeqCst);
        })
        .spawn();

    let mut client = DataClient::connect(handle.bound_addr()).expect("connect");
    let ctr = client
        .create_or_open(&named(ObjectKind::Counter, "burst-shutdown"))
        .expect("create counter");

    // Arm the sync barrier and send 4 pipelined FLAG_DURABLE CounterAdd frames so
    // `dispatch_durable_burst` triggers on the connection thread.
    log.arm();
    let mut payload = BinWriter::with_capacity(16);
    payload.write_u64(ctr.object_id);
    payload.write_i64(1);
    for _ in 0..4 {
        client
            .send_pipelined(Opcode::CounterAdd, FLAG_DURABLE, payload.as_slice())
            .expect("send pipelined CounterAdd");
    }
    client.flush().expect("flush durable burst");

    assert!(
        log.wait_until_entered(Duration::from_secs(5)),
        "durable burst did not enter wait_synced"
    );

    // Trigger shutdown while the durable burst is in-flight inside `wait_synced`.
    let shutdown_thread = thread::spawn(move || {
        handle.shutdown();
    });

    // Give the shutdown coordinator time to reach `wait_for_dispatches`; `on_writes_stopped`
    // must NOT fire while `dispatch_durable_burst` is still running.
    thread::sleep(Duration::from_millis(120));
    assert!(
        !hook_ran.load(Ordering::SeqCst),
        "on_writes_stopped ran while dispatch_durable_burst was still in flight"
    );

    // Release the sync barrier; all 4 frames in the burst must complete cleanly, and then
    // `on_writes_stopped` must run and shutdown must finish.
    log.release();
    for expected in 1i64..=4 {
        let (_hdr, resp) = client
            .recv_raw()
            .unwrap_or_else(|e| panic!("burst frame {expected} failed: {e:?}"));
        let mut r = BinReader::new(&resp);
        let val = r.read_i64().expect("read counter value");
        r.finish().expect("finish response");
        assert_eq!(val, expected);
    }

    assert_eq!(
        log.wait_synced_calls.load(Ordering::SeqCst),
        1,
        "4 pipelined FLAG_DURABLE frames should coalesce into a single dispatch_durable_burst wait_synced"
    );

    // Any subsequent request on the connection after shutdown is active must be cleanly refused
    // with `Draining`.
    let err = client
        .counter_add(ctr.object_id, 1, true)
        .expect_err("request after shutdown must fail");
    assert!(
        matches!(err, DataError::Draining(_)),
        "expected Draining after shutdown, got {err:?}"
    );
    drop(client);

    shutdown_thread.join().expect("shutdown thread panicked");
    assert!(
        hook_ran.load(Ordering::SeqCst),
        "on_writes_stopped must run once the durable burst finishes"
    );
}

#[test]
fn unix_listener_socket_has_0600_permissions() {
    let dir = temp_dir("unix-perms");
    let sock_path = dir.path().join("data.sock");
    let handle = DataServer::bind(
        ListenEndpoint::Unix(sock_path.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind unix socket")
    .with_reaper(false)
    .spawn();

    let mode = std::fs::metadata(&sock_path)
        .expect("stat unix socket")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode,
        0o600,
        "unix socket {} must have mode 0600, got {:o}",
        sock_path.display(),
        mode
    );

    handle.shutdown();
}
