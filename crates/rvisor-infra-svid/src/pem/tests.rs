use super::*;

use std::sync::atomic::{AtomicBool as TestAtomicBool, Ordering};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rustls::SignatureScheme;
use rustls::client::ResolvesClientCert;
use rustls::sign::CertifiedKey;

use crate::ca::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, TwoLoopAuthority,
};
use crate::identity::SvidRole;

fn pem_paths(dir: &tempfile::TempDir, trust_domain: &str) -> SvidPemPaths {
    SvidPemPaths::new(
        dir.path().join("svid.crt.pem"),
        dir.path().join("svid.key.pem"),
        dir.path().join("trust-bundle.pem"),
        trust_domain,
    )
}

struct EventState {
    signaled: bool,
    aborted: bool,
}

#[derive(Clone)]
struct AbortableEvent {
    inner: Arc<(Mutex<EventState>, Condvar)>,
}

impl AbortableEvent {
    fn new() -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(EventState {
                    signaled: false,
                    aborted: false,
                }),
                Condvar::new(),
            )),
        }
    }

    fn signal(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.signaled = true;
        cvar.notify_all();
    }

    fn abort(&self) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.aborted = true;
        cvar.notify_all();
    }

    fn wait_timeout(&self, timeout: Duration, label: &str) -> Result<bool, String> {
        let (lock, cvar) = &*self.inner;
        let deadline = Instant::now() + timeout;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.signaled {
                return Ok(true);
            }
            if state.aborted {
                return Ok(false);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(format!("timed out after {timeout:?} waiting for {label}"));
            };
            let (next, res) = cvar
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = next;
            if res.timed_out() && !state.signaled && !state.aborted {
                return Err(format!("timed out after {timeout:?} waiting for {label}"));
            }
        }
    }
}

struct AbortGuard {
    event: AbortableEvent,
    armed: bool,
}

impl AbortGuard {
    fn new(event: AbortableEvent) -> Self {
        Self { event, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for AbortGuard {
    fn drop(&mut self) {
        if self.armed {
            self.event.abort();
        }
    }
}

fn active_certified_key(resolver: &RotatingSvidStore) -> Arc<CertifiedKey> {
    ResolvesClientCert::resolve(resolver, &[], &[SignatureScheme::ED25519])
        .expect("resolver must return active Ed25519 CertifiedKey")
}

#[test]
fn concurrent_reloads_keep_leaf_and_bundle_from_same_generation() {
    const WAIT_TIMEOUT: Duration = Duration::from_secs(5);
    const HOLD_WINDOW: Duration = Duration::from_millis(50);

    let td = "rvisor.test";
    let now = now_unix_secs();
    let now_u64 = now as u64;

    // Two distinct CAs under the same trust domain so a leaf from CA A only verifies against
    // bundle A and a leaf from CA B only verifies against bundle B.
    let ca_a = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA A");
    let ca_b = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA B");

    let id_a = SvidId::from_role(td, &SvidRole::api("us-west", "api-a")).expect("id_a");
    let id_b = SvidId::from_role(td, &SvidRole::api("us-west", "api-b")).expect("id_b");
    let leaf_a = ca_a
        .issue_leaf(&id_a, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_a");
    let leaf_b = ca_b
        .issue_leaf(&id_b, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_b");
    let bundle_a = ca_a.trust_bundle_store().current();
    let bundle_b = ca_b.trust_bundle_store().current();
    let root_serial_a = bundle_a.anchors()[0].serial.clone();
    let root_serial_b = bundle_b.anchors()[0].serial.clone();
    assert_ne!(root_serial_a, root_serial_b);

    let dir = tempfile::Builder::new()
        .prefix("rvisor-svid-pem-unit-concurrent-")
        .tempdir()
        .expect("create temp dir");
    let paths = pem_paths(&dir, td);
    write_svid_pem_files(&paths, &leaf_a, &bundle_a).expect("write initial gen A");
    let loaded = load_svid_from_pem_files_at(&paths, now_u64).expect("load initial gen A");
    let bundle_before_t1 = loaded.trust_bundle.current();

    let t1_paused = AbortableEvent::new();
    let release_t1 = AbortableEvent::new();
    let mut release_guard = AbortGuard::new(release_t1.clone());
    let paused_once = Arc::new(TestAtomicBool::new(false));

    let paused_once_hook = Arc::clone(&paused_once);
    let t1_paused_hook = t1_paused.clone();
    let release_t1_hook = release_t1.clone();
    let reloader = PemSvidReloader::from_loaded(paths.clone(), &loaded)
        .with_after_trust_bundle_update_hook(move || {
            if paused_once_hook.swap(true, Ordering::AcqRel) {
                return;
            }
            t1_paused_hook.signal();
            release_t1_hook
                .wait_timeout(WAIT_TIMEOUT, "test to release reload 1")
                .expect("reload 1 pause wait failed");
        });

    // Start reload 1 on generation A and pause it between trust_bundle.update and
    // resolver.update.
    let (t1_done_tx, t1_done_rx) = mpsc::channel();
    let t1_paused_guard = t1_paused.clone();
    let r1 = reloader.clone();
    let t1 = thread::spawn(move || {
        let mut guard = AbortGuard::new(t1_paused_guard);
        let res = r1.reload_now_at(now_u64);
        guard.disarm();
        let _ = t1_done_tx.send(res);
    });

    match t1_paused.wait_timeout(WAIT_TIMEOUT, "reload 1 to pause between store updates") {
        Ok(true) => {}
        Ok(false) => {
            let err = t1.join().err();
            panic!("reload 1 exited or panicked before pausing between store updates: {err:?}");
        }
        Err(msg) => panic!("{msg}"),
    }

    // Reload 1 has finished reading generation A and updated trust_bundle to generation A.
    assert!(
        !Arc::ptr_eq(&bundle_before_t1, &reloader.trust_bundle().current()),
        "reload 1 must have updated trust_bundle before pausing"
    );
    assert_eq!(
        reloader.trust_bundle().current().anchors()[0]
            .serial
            .as_slice(),
        root_serial_a.as_slice()
    );

    // Write generation B atomically while reload 1 is paused, then start reload 2.
    write_svid_pem_files(&paths, &leaf_b, &bundle_b).expect("write gen B");

    let (t2_started_tx, t2_started_rx) = mpsc::channel();
    let (t2_done_tx, t2_done_rx) = mpsc::channel();
    let r2 = reloader.clone();
    let t2 = thread::spawn(move || {
        let _ = t2_started_tx.send(());
        let res = r2.reload_if_changed_at(now_u64);
        let _ = t2_done_tx.send(res);
    });

    t2_started_rx
        .recv_timeout(WAIT_TIMEOUT)
        .expect("timed out waiting for reload 2 thread to start");

    // While reload 1 is paused between store updates, reload 2 must block and neither store
    // may advance to generation B.
    let t2_early_result = match t2_done_rx.recv_timeout(HOLD_WINDOW) {
        Ok(res) => Some(res),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            release_t1.signal();
            release_guard.disarm();
            let t2_panic = t2.join().err();
            panic!("reload 2 panicked while reload 1 was paused: {t2_panic:?}");
        }
    };
    let bundle_while_paused = reloader.trust_bundle().current();
    let svid_while_paused = reloader.resolver().current_svid_id();

    // Always release reload 1 before asserting so no thread can be left blocked.
    release_t1.signal();
    release_guard.disarm();

    let t1_res = match t1_done_rx.recv_timeout(WAIT_TIMEOUT) {
        Ok(res) => res,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            panic!("timed out waiting for reload 1 to finish after release");
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            let t1_panic = t1.join().err();
            panic!("reload 1 panicked after release: {t1_panic:?}");
        }
    };
    t1.join().expect("join reload 1 thread");

    let t2_res = match t2_early_result {
        Some(res) => {
            t2.join().expect("join reload 2 thread");
            panic!(
                "reload 2 completed while reload 1 was paused between store updates: {res:?} \
                 (final bundle root is B: {}, final leaf is B: {})",
                reloader.trust_bundle().current().anchors()[0].serial == root_serial_b,
                reloader.resolver().current_svid_id() == id_b,
            );
        }
        None => {
            let res = match t2_done_rx.recv_timeout(WAIT_TIMEOUT) {
                Ok(res) => res,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("timed out waiting for reload 2 to finish after reload 1 released");
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let t2_panic = t2.join().err();
                    panic!("reload 2 panicked after reload 1 released: {t2_panic:?}");
                }
            };
            t2.join().expect("join reload 2 thread");
            res
        }
    };

    assert_eq!(
        bundle_while_paused.anchors()[0].serial.as_slice(),
        root_serial_a.as_slice(),
        "trust bundle changed to generation B while reload 1 was paused"
    );
    assert_eq!(
        svid_while_paused, id_a,
        "leaf resolver changed to generation B while reload 1 was paused"
    );

    assert_eq!(t1_res.expect("reload 1 must succeed"), id_a);
    assert_eq!(
        t2_res.expect("reload 2 must succeed"),
        PemReloadOutcome::Swapped(id_b.clone())
    );

    // Both stores must now hold generation B and verify coherently (never a mix of A and B).
    let ck = active_certified_key(reloader.resolver());
    let active_id = reloader.resolver().current_svid_id();
    let final_bundle = reloader.trust_bundle().current();
    assert_eq!(final_bundle.anchors().len(), 1);
    let intermediates: Vec<&[u8]> = ck.cert[1..].iter().map(|c| c.as_ref()).collect();
    let verified_id = final_bundle
        .verify_leaf_chain(ck.cert[0].as_ref(), &intermediates, now)
        .expect("active leaf and active trust bundle must come from the same CA generation");
    assert_eq!(verified_id, id_b);
    assert_eq!(active_id, id_b);
    assert_eq!(
        final_bundle.anchors()[0].serial.as_slice(),
        root_serial_b.as_slice()
    );
    assert_eq!(reloader.reloads_succeeded(), 2);
    assert_eq!(reloader.reloads_failed(), 0);
}
