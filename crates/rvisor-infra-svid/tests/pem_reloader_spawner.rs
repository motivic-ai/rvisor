#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use rustls::SignatureScheme;
use rustls::client::ResolvesClientCert;
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, ParsedCert,
    PemReloadOutcome, PemReloadTrigger, PemSvidError, PemSvidReloader, RotatingSvidStore, SvidId,
    SvidPemPaths, SvidRole, SvidRoleKind, TwoLoopAuthority, load_svid_from_pem_files,
    now_unix_secs, spawn_pem_reloader, write_svid_pem_files,
};

static TMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-svid-spawner-{prefix}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn paths(&self, trust_domain: &str) -> SvidPemPaths {
        SvidPemPaths::new(
            self.path.join("svid.crt.pem"),
            self.path.join("svid.key.pem"),
            self.path.join("trust-bundle.pem"),
            trust_domain,
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn active_leaf_serial(resolver: &RotatingSvidStore) -> Vec<u8> {
    let ck = ResolvesClientCert::resolve(resolver, &[], &[SignatureScheme::ED25519])
        .expect("active CertifiedKey");
    ParsedCert::from_der(ck.cert[0].as_ref())
        .expect("parse active leaf")
        .serial
}

fn send_sighup_to_self() {
    let status = Command::new("kill")
        .args(["-HUP", &std::process::id().to_string()])
        .status()
        .expect("invoke kill -HUP on self");
    assert!(status.success(), "kill -HUP failed: {status}");
}

fn recv_matching<T, F>(rx: &mpsc::Receiver<T>, timeout: Duration, mut pred: F) -> T
where
    F: FnMut(&T) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for expected reloader event");
        let item = rx
            .recv_timeout(remaining)
            .expect("timed out receiving reloader event");
        if pred(&item) {
            return item;
        }
    }
}

/// Isolated integration test binary containing only this spawner test so sending a real `SIGHUP`
/// to `std::process::id()` cannot interfere with any other test.
#[test]
fn spawner_drives_sighup_and_interval_with_prompt_drop() {
    let td = "rvisor.spawner";
    let now = now_unix_secs();
    let ca = TwoLoopAuthority::new(
        td,
        now - 120,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("init CA");

    let server_id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).expect("server id");
    let leaf_1 = ca
        .issue_leaf(&server_id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_1");
    let serial_1 = ParsedCert::from_der(leaf_1.cert_chain_der[0].as_ref())
        .expect("parse leaf_1")
        .serial;
    let bundle = ca.trust_bundle_store().current();

    let dir = TempDir::new("main");
    let paths = dir.paths(td);
    write_svid_pem_files(&paths, &leaf_1, &bundle).expect("write leaf_1");
    let loaded = load_svid_from_pem_files(&paths).expect("load leaf_1");
    let reloader =
        PemSvidReloader::from_loaded(paths.clone(), &loaded).with_expected_role(SvidRoleKind::Api);

    // Zero interval is rejected.
    assert!(matches!(
        spawn_pem_reloader(reloader.clone(), Some(Duration::ZERO), |_, _| {}),
        Err(PemSvidError::InvalidConfig(_))
    ));

    let (tx, rx) = mpsc::channel::<(PemReloadTrigger, Result<PemReloadOutcome, String>)>();
    let handle = spawn_pem_reloader(
        reloader.clone(),
        Some(Duration::from_millis(50)),
        move |trigger, res| {
            let mapped = res.cloned().map_err(|e| e.to_string());
            let _ = tx.send((trigger, mapped));
        },
    )
    .expect("spawn pem reloader");

    // 1. Interval fires and reports Unchanged when files have not changed.
    let (trigger, outcome) = recv_matching(&rx, Duration::from_secs(5), |(t, r)| {
        *t == PemReloadTrigger::Interval && matches!(r, Ok(PemReloadOutcome::Unchanged))
    });
    assert_eq!(trigger, PemReloadTrigger::Interval);
    assert_eq!(outcome, Ok(PemReloadOutcome::Unchanged));
    assert_eq!(reloader.reloads_succeeded(), 0);
    assert_eq!(active_leaf_serial(reloader.resolver()), serial_1);

    // 2. Real SIGHUP to std::process::id() triggers an unconditional reload even when files are
    //    unchanged.
    send_sighup_to_self();
    let (trigger, outcome) = recv_matching(&rx, Duration::from_secs(5), |(t, _)| {
        *t == PemReloadTrigger::Sighup
    });
    assert_eq!(trigger, PemReloadTrigger::Sighup);
    assert_eq!(outcome, Ok(PemReloadOutcome::Swapped(server_id.clone())));
    assert_eq!(reloader.reloads_succeeded(), 1);

    // 3. Updating files on disk without any signal causes the interval trigger to swap.
    let leaf_2 = ca
        .issue_leaf(&server_id, now - 15, DEFAULT_LEAF_TTL_SECS)
        .expect("leaf_2");
    let serial_2 = ParsedCert::from_der(leaf_2.cert_chain_der[0].as_ref())
        .expect("parse leaf_2")
        .serial;
    assert_ne!(serial_1, serial_2);
    write_svid_pem_files(&paths, &leaf_2, &bundle).expect("write leaf_2");

    let (trigger, outcome) = recv_matching(&rx, Duration::from_secs(5), |(t, r)| {
        *t == PemReloadTrigger::Interval && matches!(r, Ok(PemReloadOutcome::Swapped(_)))
    });
    assert_eq!(trigger, PemReloadTrigger::Interval);
    assert_eq!(outcome, Ok(PemReloadOutcome::Swapped(server_id.clone())));
    assert_eq!(active_leaf_serial(reloader.resolver()), serial_2);
    assert_eq!(reloader.reloads_succeeded(), 2);

    // Subsequent interval tick with no further changes reports Unchanged.
    let _ = recv_matching(&rx, Duration::from_secs(5), |(t, r)| {
        *t == PemReloadTrigger::Interval && matches!(r, Ok(PemReloadOutcome::Unchanged))
    });

    // 4. Corrupt file triggers an Interval error event without disturbing the active leaf.
    fs::write(&paths.cert_chain, b"corrupt pem\n").expect("write corrupt pem");
    let (trigger, outcome) = recv_matching(&rx, Duration::from_secs(5), |(t, r)| {
        *t == PemReloadTrigger::Interval && r.is_err()
    });
    assert_eq!(trigger, PemReloadTrigger::Interval);
    assert!(outcome.is_err());
    assert_eq!(active_leaf_serial(reloader.resolver()), serial_2);

    handle.stop();

    // 5. Dropping the handle with a very long interval stops and joins promptly.
    write_svid_pem_files(&paths, &leaf_2, &bundle).expect("restore valid files");
    let long_handle = spawn_pem_reloader(reloader, Some(Duration::from_secs(3600)), |_, _| {})
        .expect("spawn long-interval reloader");
    let start = Instant::now();
    drop(long_handle);
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "dropping handle with 1h interval took too long: {elapsed:?}"
    );
}
