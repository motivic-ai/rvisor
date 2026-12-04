#![forbid(unsafe_code)]
#![cfg(target_os = "linux")]

//! Phase 2.3 real Ubuntu Python 3 SDK end-to-end tests running stock `/usr/bin/python3`
//! inside the real `rvisor-warden` binary over `/run/rvisor/data` (`file:///run/rvisor/data`
//! auto-detected via `S_ISCHR`).

#[path = "support/python_rootfs.rs"]
mod python_rootfs;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use python_rootfs::{
    StagedPythonRootfs, find_warden_bin, require_real_warden, run_bounded_status, temp_dir,
};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataError, DataServer, DataService, ListenEndpoint, LockMode,
    ObjectKind,
};
use rvisor_kernel_platform::SeccompTrapPlatform;
use rvisor_worker_data::{
    SocketDataUpstreamRelay, UpstreamDataRelay, UpstreamEndpoint, WorkerDataConfig,
    WorkerDataDaemon,
};

const WARDEN_TIMEOUT: Duration = Duration::from_secs(90);

const GUEST_E2E_SCRIPT: &str = r#"import os
import sys

if "/app" not in sys.path:
    sys.path.insert(0, "/app")

# Prove S_ISCHR auto-detection with RVISOR_DATA_URL unset.
os.environ.pop("RVISOR_DATA_URL", None)

from rvisor import Counter, DataClient, Dict, Lock, Queue, Ring
from rvisor.data import ABSENT
from rvisor.data_client import DataSession, ObjectKind, resolve_data_url

url = resolve_data_url()
assert url == "file:///run/rvisor/data", f"expected file:///run/rvisor/data, got {url!r}"

NS = "py-e2e"

# 1. Ring: append 4 messages, read back and verify exact payloads/seqs.
ring = Ring("py-ring", namespace=NS, codec="bytes")
want_ring = [f"msg-{i}".encode("utf-8") for i in range(4)]
for i, payload in enumerate(want_ring):
    seq = ring.append(payload)
    assert seq == i, f"expected ring seq {i}, got {seq}"
entries = ring.read(from_seq=0, max_items=16, timeout=0.0)
assert len(entries) == 4, f"expected 4 ring entries, got {len(entries)}"
for i, entry in enumerate(entries):
    assert entry.seq == i, f"entry seq mismatch: {entry.seq} != {i}"
    assert entry.value == want_ring[i], f"entry payload mismatch: {entry.value!r}"

# 2. Queue: put 3 messages, get + ack, verify QueueStats.
queue = Queue("py-queue", namespace=NS, codec="bytes")
want_q = [f"q-{i}".encode("utf-8") for i in range(3)]
for payload in want_q:
    queue.put(payload)
got_q = []
for _ in range(3):
    msg = queue.get(timeout=1.0)
    assert msg is not None, "expected queue message"
    got_q.append(msg.value)
    assert msg.ack() == 1
assert got_q == want_q, f"queue payloads mismatch: {got_q!r}"
qstats = queue.stats()
assert qstats.queued == 0, f"expected queued=0, got {qstats}"
assert qstats.in_flight == 0, f"expected in_flight=0, got {qstats}"
assert qstats.total_enqueued == 3, f"expected total_enqueued=3, got {qstats}"
assert qstats.total_acked == 3, f"expected total_acked=3, got {qstats}"

# 3. Dict: put, get, cas, delete scratch key.
d = Dict("py-dict", namespace=NS, codec="bytes")
d.put("hello", b"from-ubuntu-python")
assert d.get("hello") == b"from-ubuntu-python"
cas1 = d.cas("cas-key", ABSENT, b"v1")
assert cas1.swapped, f"expected cas1 swap, got {cas1}"
cas2 = d.cas("cas-key", b"v1", b"v2")
assert cas2.swapped, f"expected cas2 swap, got {cas2}"
assert d.get("cas-key") == b"v2"
d.put("scratch", b"to-delete")
assert d.delete_key("scratch") is True
assert d.get("scratch") is None

# 4. Counter: add(7) + add(35) -> 42.
c = Counter("py-counter", namespace=NS)
assert c.add(7) == 7
assert c.add(35) == 42
assert c.get() == 42

# 5. Lock: acquire, verify fencing token > 0, release, re-acquire & release.
lk = Lock("py-lock", namespace=NS, ttl=10.0)
h1 = lk.acquire(timeout=2.0)
assert h1.fencing_token > 0, f"expected positive fencing token, got {h1.fencing_token}"
h1.release()
h2 = lk.acquire(timeout=2.0)
assert h2.fencing_token > h1.fencing_token, (
    f"expected monotonic token {h2.fencing_token} > {h1.fencing_token}"
)
h2.release()

# 6. Ephemeral session object + un-released lock lease cleanup after sandbox exit.
raw_client = DataClient()
sess = DataSession(raw_client, ttl_ms=400, label="py-e2e-ephem", auto_heartbeat=False)
ephem_desc = raw_client.create_or_open_object(
    ObjectKind.DICT,
    namespace=NS,
    name="",
    session_id=sess.session_id,
)
raw_client.dict_put(ephem_desc.object_id, [(b"ephem-k", b"ephem-v")])
ephem_got = raw_client.dict_get(ephem_desc.object_id, [b"ephem-k"])
assert len(ephem_got) == 1 and ephem_got[0].present and ephem_got[0].value == b"ephem-v"

ephem_lock = Lock("py-ephemeral-lock", namespace=NS, ttl=0.4)
ephem_handle = ephem_lock.acquire(timeout=2.0)
assert ephem_handle.fencing_token > 0

# Intentionally exit WITHOUT deleting ephem_desc, closing sess, or releasing ephem_handle.
print(f"EPHEM_OID={ephem_desc.object_id}")
print(f"EPHEM_LOCK_TOKEN={ephem_handle.fencing_token}")
print("PYTHON_E2E_OK", flush=True)
"#;

const GUEST_NS_SCRIPT: &str = r#"import os
import sys

if "/app" not in sys.path:
    sys.path.insert(0, "/app")

os.environ.pop("RVISOR_DATA_URL", None)

from rvisor import DataError, Dict
from rvisor.data_client import StatusCode, resolve_data_url

my_ns = sys.argv[1]
other_ns = sys.argv[2]
secret = sys.argv[3].encode("utf-8")

url = resolve_data_url()
assert url == "file:///run/rvisor/data", f"expected file:///run/rvisor/data, got {url!r}"

d = Dict("shared-kv", namespace=my_ns, codec="bytes")
d.put("secret", secret)
assert d.get("secret") == secret, f"own secret mismatch in {my_ns}"

# Attempting to open the other tenant's namespace must be rejected by DataScope.
try:
    Dict("shared-kv", namespace=other_ns, codec="bytes")
except DataError as exc:
    assert exc.status_code == int(StatusCode.UNAUTHORIZED), (
        f"expected UNAUTHORIZED (12), got {exc.status_code}: {exc}"
    )
else:
    raise AssertionError(f"expected DataScope to block cross-namespace access to {other_ns}")

print(f"PYTHON_NS_OK ns={my_ns}", flush=True)
"#;

const GUEST_RELAY_SCRIPT: &str = r#"import os
import sys

if "/app" not in sys.path:
    sys.path.insert(0, "/app")

os.environ.pop("RVISOR_DATA_URL", None)

from rvisor import DataError, Queue, Ring
from rvisor.data_client import StatusCode, resolve_data_url

my_ns = sys.argv[1]
other_ns = sys.argv[2]

url = resolve_data_url()
assert url == "file:///run/rvisor/data", f"expected file:///run/rvisor/data, got {url!r}"

# Ring over WorkerRelayDataFile (rvisor-ring shared memory)
ring = Ring("relay-ring", namespace=my_ns, codec="bytes")
want_ring = [b"shm-0", b"shm-1", b"shm-2"]
for i, payload in enumerate(want_ring):
    seq = ring.append(payload)
    assert seq == i, f"expected ring seq {i}, got {seq}"
entries = ring.read(from_seq=0, max_items=16, timeout=0.0)
assert [e.value for e in entries] == want_ring, f"ring mismatch: {entries}"

# Queue over WorkerRelayDataFile (rvisor-ring shared memory)
queue = Queue("relay-queue", namespace=my_ns, codec="bytes")
queue.put(b"job-a")
queue.put(b"job-b")
m1 = queue.get(timeout=0.0)
m2 = queue.get(timeout=0.0)
assert m1 is not None and m1.value == b"job-a"
assert m2 is not None and m2.value == b"job-b"
assert m1.ack() == 1
assert m2.ack() == 1

# Cross-namespace access must be rejected with UNAUTHORIZED by WorkerRelayDataFile.
try:
    Ring("relay-ring", namespace=other_ns, codec="bytes")
except DataError as exc:
    assert exc.status_code == int(StatusCode.UNAUTHORIZED), (
        f"expected UNAUTHORIZED (12), got {exc.status_code}: {exc}"
    )
else:
    raise AssertionError(f"expected WorkerRelayDataFile to block namespace {other_ns}")

print(f"PYTHON_RELAY_OK ns={my_ns}", flush=True)
"#;

fn check_prerequisites() -> Option<std::path::PathBuf> {
    let Some(warden) = find_warden_bin() else {
        eprintln!(
            "skipping ubuntu_python_e2e: rvisor-warden binary not built \
             (build with `cargo build -p rvisor-warden` or set RVISOR_REQUIRE_REAL_WARDEN=1)"
        );
        return None;
    };
    if !Path::new("/usr/bin/python3").is_file() {
        assert!(
            !require_real_warden(),
            "/usr/bin/python3 not found on host (RVISOR_REQUIRE_REAL_WARDEN=1)"
        );
        eprintln!("skipping ubuntu_python_e2e: /usr/bin/python3 not found on host");
        return None;
    }
    if let Err(e) = SeccompTrapPlatform::new() {
        assert!(
            !require_real_warden(),
            "SeccompTrapPlatform unavailable: {e:?} (RVISOR_REQUIRE_REAL_WARDEN=1)"
        );
        eprintln!("skipping ubuntu_python_e2e: SeccompTrapPlatform unavailable: {e:?}");
        return None;
    }
    Some(warden)
}

fn parse_u64_field(stdout: &str, prefix: &str) -> u64 {
    stdout
        .lines()
        .find_map(|line| line.trim().strip_prefix(prefix))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("missing {prefix}<u64> in guest stdout:\n{stdout}"))
}

#[test]
fn ubuntu_python_sdk_primitives_and_ephemeral_cleanup_over_chardev() {
    let Some(warden) = check_prerequisites() else {
        return;
    };

    let staged = StagedPythonRootfs::build("rvisor-py-e2e-root").expect("stage python3 rootfs");
    staged
        .write_app_script("guest_e2e.py", GUEST_E2E_SCRIPT)
        .expect("write guest_e2e.py");

    let tmp = temp_dir("rvisor-py-e2e-sock");
    let sock = tmp.path().join("data.sock");
    let server = DataServer::bind(
        ListenEndpoint::Unix(sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind DataServer")
    .spawn();

    let (status, stdout, stderr) = run_bounded_status(
        Command::new(&warden)
            .args(["--platform", "auto", "--rootfs"])
            .arg(staged.root())
            .arg("--data-socket")
            .arg(&sock)
            .args([
                "--data-namespace",
                "py-e2e",
                "--run",
                "/usr/bin/python3",
                "--",
                "-I",
                "-B",
                "/app/guest_e2e.py",
            ]),
        WARDEN_TIMEOUT,
    )
    .expect("run rvisor-warden with Ubuntu python3");

    assert!(
        status.success(),
        "rvisor-warden exited {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("PYTHON_E2E_OK"),
        "missing PYTHON_E2E_OK in stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let ephem_oid = parse_u64_field(&stdout, "EPHEM_OID=");
    let ephem_lock_token = parse_u64_field(&stdout, "EPHEM_LOCK_TOKEN=");

    // Verify persisted state on the host via Rust DataClient.
    let mut client = DataClient::connect_unix(&sock).expect("connect host DataClient");

    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "py-e2e",
            "py-dict",
        ))
        .expect("open py-dict");
    assert!(!dict.created, "py-dict must already exist from guest");
    let got = client
        .dict_get(
            dict.object_id,
            &[
                b"hello".as_slice(),
                b"cas-key".as_slice(),
                b"scratch".as_slice(),
            ],
            false,
        )
        .expect("dict_get");
    assert_eq!(
        got[0].as_ref().map(|e| e.value.as_slice()),
        Some(b"from-ubuntu-python".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|e| e.value.as_slice()),
        Some(b"v2".as_slice())
    );
    assert!(got[2].is_none(), "scratch key must have been deleted");

    let ring = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "py-e2e",
            "py-ring",
        ))
        .expect("open py-ring");
    assert!(!ring.created, "py-ring must already exist from guest");
    let fetched = client
        .ring_fetch(ring.object_id, "host-verifier", 0, 16, 65_536, 0)
        .expect("ring_fetch");
    assert_eq!(fetched.items.len(), 4);
    for (i, item) in fetched.items.iter().enumerate() {
        assert_eq!(item.seq, i as u64);
        assert_eq!(item.payload, format!("msg-{i}").into_bytes());
    }

    let counter = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "py-e2e",
            "py-counter",
        ))
        .expect("open py-counter");
    assert!(!counter.created, "py-counter must already exist from guest");
    assert_eq!(
        client
            .counter_get(counter.object_id, false)
            .expect("counter_get"),
        42
    );

    // Wait for short-TTL session & lock expiry to prove abandoned ephemeral state is reaped.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut ephem_gone = false;
    while Instant::now() < deadline {
        match client.dict_get(ephem_oid, &[b"ephem-k"], false) {
            Err(DataError::NotFound(_)) => {
                ephem_gone = true;
                break;
            }
            Ok(_) => thread::sleep(Duration::from_millis(50)),
            Err(e) => panic!("unexpected error checking ephemeral dict {ephem_oid}: {e}"),
        }
    }
    assert!(
        ephem_gone,
        "ephemeral dict {ephem_oid} was not reaped after guest session expired"
    );

    let ephem_lock = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "py-e2e",
            "py-ephemeral-lock",
        ))
        .expect("open py-ephemeral-lock");
    let mut host_token = None;
    let lock_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < lock_deadline {
        match client.lock_acquire(
            ephem_lock.object_id,
            "host-verifier",
            LockMode::Exclusive,
            5_000,
            0,
        ) {
            Ok(resp) => {
                host_token = Some(resp.fencing_token);
                let _ =
                    client.lock_release(ephem_lock.object_id, "host-verifier", resp.fencing_token);
                break;
            }
            Err(DataError::LockContended { .. } | DataError::Timeout(_)) => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("unexpected error acquiring py-ephemeral-lock: {e}"),
        }
    }
    let host_token = host_token.expect("host could not acquire abandoned py-ephemeral-lock");
    assert!(
        host_token > ephem_lock_token,
        "expected host fencing token {host_token} > guest token {ephem_lock_token}"
    );

    server.shutdown();
}

#[test]
fn ubuntu_python_sdk_namespace_isolation_and_worker_relay() {
    let Some(warden) = check_prerequisites() else {
        return;
    };

    let staged = StagedPythonRootfs::build("rvisor-py-ns-root").expect("stage python3 rootfs");
    staged
        .write_app_script("guest_ns.py", GUEST_NS_SCRIPT)
        .expect("write guest_ns.py");
    staged
        .write_app_script("guest_relay.py", GUEST_RELAY_SCRIPT)
        .expect("write guest_relay.py");

    let tmp = temp_dir("rvisor-py-ns-sock");
    let data_sock = tmp.path().join("data.sock");
    let relay_sock = tmp.path().join("worker-relay.sock");

    let server = DataServer::bind(
        ListenEndpoint::Unix(data_sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind DataServer")
    .spawn();
    let relay = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create WorkerDataDaemon")
        .start_unix(&relay_sock)
        .expect("start WorkerDataDaemon");

    let root = staged.root();
    let (res_a, res_b, res_relay) = thread::scope(|s| {
        let h_a = s.spawn(|| {
            run_bounded_status(
                Command::new(&warden)
                    .args(["--platform", "auto", "--rootfs"])
                    .arg(root)
                    .arg("--data-socket")
                    .arg(&data_sock)
                    .args([
                        "--data-namespace",
                        "tenant-alpha",
                        "--run",
                        "/usr/bin/python3",
                        "--",
                        "-I",
                        "-B",
                        "/app/guest_ns.py",
                        "tenant-alpha",
                        "tenant-beta",
                        "alpha-secret",
                    ]),
                WARDEN_TIMEOUT,
            )
        });
        let h_b = s.spawn(|| {
            run_bounded_status(
                Command::new(&warden)
                    .args(["--platform", "auto", "--rootfs"])
                    .arg(root)
                    .arg("--data-socket")
                    .arg(&data_sock)
                    .args([
                        "--data-namespace",
                        "tenant-beta",
                        "--run",
                        "/usr/bin/python3",
                        "--",
                        "-I",
                        "-B",
                        "/app/guest_ns.py",
                        "tenant-beta",
                        "tenant-alpha",
                        "beta-secret",
                    ]),
                WARDEN_TIMEOUT,
            )
        });
        let h_relay = s.spawn(|| {
            run_bounded_status(
                Command::new(&warden)
                    .args(["--platform", "auto", "--rootfs"])
                    .arg(root)
                    .arg("--data-worker-socket")
                    .arg(&relay_sock)
                    .args([
                        "--job-id",
                        "job-0000000000000001",
                        "--data-namespace",
                        "tenant-relay",
                        "--run",
                        "/usr/bin/python3",
                        "--",
                        "-I",
                        "-B",
                        "/app/guest_relay.py",
                        "tenant-relay",
                        "tenant-alpha",
                    ]),
                WARDEN_TIMEOUT,
            )
        });
        (
            h_a.join().expect("join sandbox A"),
            h_b.join().expect("join sandbox B"),
            h_relay.join().expect("join sandbox relay"),
        )
    });

    let (st_a, out_a, err_a) = res_a.expect("run sandbox A");
    assert!(
        st_a.success() && out_a.contains("PYTHON_NS_OK ns=tenant-alpha"),
        "sandbox A failed ({st_a})\nstdout:\n{out_a}\nstderr:\n{err_a}"
    );
    let (st_b, out_b, err_b) = res_b.expect("run sandbox B");
    assert!(
        st_b.success() && out_b.contains("PYTHON_NS_OK ns=tenant-beta"),
        "sandbox B failed ({st_b})\nstdout:\n{out_b}\nstderr:\n{err_b}"
    );
    let (st_r, out_r, err_r) = res_relay.expect("run worker-relay sandbox");
    assert!(
        st_r.success() && out_r.contains("PYTHON_RELAY_OK ns=tenant-relay"),
        "worker-relay sandbox failed ({st_r})\nstdout:\n{out_r}\nstderr:\n{err_r}"
    );

    // Host verifies both tenants' isolated Dicts on DataServer.
    let mut client = DataClient::connect_unix(&data_sock).expect("connect host DataClient");
    let alpha_dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-alpha",
            "shared-kv",
        ))
        .expect("open tenant-alpha/shared-kv");
    let beta_dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-beta",
            "shared-kv",
        ))
        .expect("open tenant-beta/shared-kv");
    assert_ne!(alpha_dict.object_id, beta_dict.object_id);

    let alpha_val = client
        .dict_get(alpha_dict.object_id, &[b"secret"], false)
        .expect("get alpha secret");
    let beta_val = client
        .dict_get(beta_dict.object_id, &[b"secret"], false)
        .expect("get beta secret");
    assert_eq!(
        alpha_val[0].as_ref().map(|e| e.value.as_slice()),
        Some(b"alpha-secret".as_slice())
    );
    assert_eq!(
        beta_val[0].as_ref().map(|e| e.value.as_slice()),
        Some(b"beta-secret".as_slice())
    );

    relay.shutdown();
    server.shutdown();
}

const GUEST_RELAY_HYBRID_SCRIPT: &str = r#"import os
import sys

if "/app" not in sys.path:
    sys.path.insert(0, "/app")

os.environ.pop("RVISOR_DATA_URL", None)

from rvisor import Counter, DataError, Dict, Lock, Queue, Ring
from rvisor.data import ABSENT
from rvisor.data_client import StatusCode, resolve_data_url

my_ns = sys.argv[1]
other_ns = sys.argv[2]

url = resolve_data_url()
assert url == "file:///run/rvisor/data", f"expected file:///run/rvisor/data, got {url!r}"

# 1. Local shm Ring over WorkerRelayDataFile
ring = Ring("hybrid-ring", namespace=my_ns, codec="bytes")
want_ring = [b"local-0", b"local-1", b"local-2"]
for i, payload in enumerate(want_ring):
    seq = ring.append(payload)
    assert seq == i, f"expected ring seq {i}, got {seq}"
entries = ring.read(from_seq=0, max_items=16, timeout=0.0)
assert [e.value for e in entries] == want_ring, f"ring mismatch: {entries}"

# 2. Local shm Queue over WorkerRelayDataFile
queue = Queue("hybrid-queue", namespace=my_ns, codec="bytes")
queue.put(b"task-1")
queue.put(b"task-2")
m1 = queue.get(timeout=0.0)
m2 = queue.get(timeout=0.0)
assert m1 is not None and m1.value == b"task-1"
assert m2 is not None and m2.value == b"task-2"
assert m1.ack() == 1
assert m2.ack() == 1

# 3. Upstream regional Dict (Put/Get/CAS) transparently via WorkerDataDaemon -> rvisor-infra-data
d = Dict("hybrid-dict", namespace=my_ns, codec="bytes")
d.put("greeting", b"hello-hybrid")
assert d.get("greeting") == b"hello-hybrid"
cas1 = d.cas("state", ABSENT, b"v1")
assert cas1.swapped, f"expected cas1 swap, got {cas1}"
cas2 = d.cas("state", b"v1", b"v2")
assert cas2.swapped, f"expected cas2 swap, got {cas2}"
assert d.get("state") == b"v2"

# 4. Upstream regional Counter transparently via WorkerDataDaemon -> rvisor-infra-data
c = Counter("hybrid-counter", namespace=my_ns)
assert c.add(10) == 10
assert c.add(32) == 42
assert c.get() == 42

# 5. Upstream regional Lock transparently via WorkerDataDaemon -> rvisor-infra-data
lk = Lock("hybrid-lock", namespace=my_ns, ttl=10.0)
h1 = lk.acquire(timeout=2.0)
assert h1.fencing_token > 0
h1.release()
h2 = lk.acquire(timeout=2.0)
assert h2.fencing_token > h1.fencing_token
h2.release()

# 6. Cross-namespace rejection on BOTH local shm Ring and upstream Dict
for kind_name, fn in [
    ("Ring", lambda: Ring("hybrid-ring", namespace=other_ns, codec="bytes")),
    ("Dict", lambda: Dict("hybrid-dict", namespace=other_ns, codec="bytes")),
]:
    try:
        fn()
    except DataError as exc:
        assert exc.status_code == int(StatusCode.UNAUTHORIZED), (
            f"expected UNAUTHORIZED (12) for {kind_name}, got {exc.status_code}: {exc}"
        )
    else:
        raise AssertionError(f"expected UNAUTHORIZED for cross-namespace {kind_name}")

print(f"PYTHON_RELAY_HYBRID_OK ns={my_ns}", flush=True)
"#;

#[test]
fn ubuntu_python_sdk_worker_relay_hybrid_all_primitives() {
    let Some(warden) = check_prerequisites() else {
        return;
    };

    let staged = StagedPythonRootfs::build("rvisor-py-hybrid-root").expect("stage python3 rootfs");
    staged
        .write_app_script("guest_relay_hybrid.py", GUEST_RELAY_HYBRID_SCRIPT)
        .expect("write guest_relay_hybrid.py");

    let tmp = temp_dir("rvisor-py-hybrid-sock");
    let upstream_sock = tmp.path().join("infra-data.sock");
    let relay_sock = tmp.path().join("worker-relay.sock");

    let server = DataServer::bind(
        ListenEndpoint::Unix(upstream_sock.clone()),
        Arc::new(DataService::in_memory()),
    )
    .expect("bind DataServer")
    .spawn();

    let upstream_relay = Arc::new(
        SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Unix(upstream_sock.clone())])
            .expect("SocketDataUpstreamRelay"),
    );
    let relay = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("create WorkerDataDaemon")
        .with_upstream_relay(upstream_relay as Arc<dyn UpstreamDataRelay>)
        .start_unix(&relay_sock)
        .expect("start WorkerDataDaemon");

    let (status, stdout, stderr) = run_bounded_status(
        Command::new(&warden)
            .args(["--platform", "systrap", "--rootfs"])
            .arg(staged.root())
            .arg("--data-worker-socket")
            .arg(&relay_sock)
            .args([
                "--job-id",
                "job-0000000000000002",
                "--data-namespace",
                "tenant-hybrid",
                "--run",
                "/usr/bin/python3",
                "--",
                "-I",
                "-B",
                "/app/guest_relay_hybrid.py",
                "tenant-hybrid",
                "tenant-other",
            ]),
        WARDEN_TIMEOUT,
    )
    .expect("run rvisor-warden with Ubuntu python3 over hybrid worker relay");

    assert!(
        status.success(),
        "rvisor-warden exited {status}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("PYTHON_RELAY_HYBRID_OK ns=tenant-hybrid"),
        "missing PYTHON_RELAY_HYBRID_OK in stdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // Verify local ephemeral Ring & Queue stayed on zero-hop WorkerDataDaemon shm.
    let dstats = relay.stats();
    assert_eq!(dstats.local_rings, 1, "expected 1 local shm ring");
    assert_eq!(dstats.local_queues, 1, "expected 1 local shm queue");

    // Verify upstream Dict and Counter state persisted on rvisor-infra-data.
    let mut client = DataClient::connect_unix(&upstream_sock).expect("connect host DataClient");
    let dict = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-hybrid",
            "hybrid-dict",
        ))
        .expect("open hybrid-dict");
    assert!(!dict.created, "hybrid-dict must already exist from guest");
    let got = client
        .dict_get(
            dict.object_id,
            &[b"greeting".as_slice(), b"state".as_slice()],
            false,
        )
        .expect("dict_get");
    assert_eq!(
        got[0].as_ref().map(|e| e.value.as_slice()),
        Some(b"hello-hybrid".as_slice())
    );
    assert_eq!(
        got[1].as_ref().map(|e| e.value.as_slice()),
        Some(b"v2".as_slice())
    );

    let counter = client
        .create_or_open(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "tenant-hybrid",
            "hybrid-counter",
        ))
        .expect("open hybrid-counter");
    assert!(
        !counter.created,
        "hybrid-counter must already exist from guest"
    );
    assert_eq!(
        client
            .counter_get(counter.object_id, false)
            .expect("counter_get"),
        42
    );

    relay.shutdown();
    server.shutdown();
}
