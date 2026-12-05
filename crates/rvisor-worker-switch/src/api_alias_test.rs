use super::*;
use crate::api_http::MAX_JSON_DEPTH;
use crate::switch::ManualClock;
use std::sync::{Condvar, Mutex};
use std::thread;

struct NullAliasFetch;
impl AliasFetch for NullAliasFetch {
    fn fetch(
        &self,
        _network_id: u64,
        _alias: &str,
    ) -> Result<Option<AliasRecord>, AliasFetchError> {
        Ok(None)
    }
}

fn sample_job() -> JobId {
    JobId::new(3, 42)
}

fn valid_alias_json(network_id: u64, alias: &str, tenant_id: ProjectId, job_id: JobId) -> String {
    format!(
        r#"{{"network_id":{network_id},"alias":"{alias}","tenant_id":{tenant_id},"job_id":"{job_id}"}}"#
    )
}

#[test]
fn config_validation_and_debug_redaction() {
    let loopback: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let secret = "super-secret-alias-token-12345";
    let cfg = ApiAliasClientConfig::new(loopback).with_bearer_token(secret);
    assert!(cfg.validate().is_ok());

    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains(secret), "bearer token leaked in Debug: {dbg}");
    assert!(
        dbg.contains("<redacted>"),
        "expected redaction marker: {dbg}"
    );

    let client = ApiAliasFetch::new(cfg).unwrap();
    let client_dbg = format!("{client:?}");
    assert!(
        !client_dbg.contains(secret),
        "bearer token leaked in client Debug: {client_dbg}"
    );

    // IPv6 loopback allowed.
    let v6: SocketAddr = "[::1]:8080".parse().unwrap();
    assert!(ApiAliasClientConfig::new(v6).validate().is_ok());

    // Zero timeouts / max_response_bytes rejected.
    let mut bad = ApiAliasClientConfig::new(loopback);
    bad.connect_timeout = Duration::ZERO;
    assert!(bad.validate().is_err());

    let mut bad = ApiAliasClientConfig::new(loopback);
    bad.io_timeout = Duration::ZERO;
    assert!(bad.validate().is_err());

    let mut bad = ApiAliasClientConfig::new(loopback);
    bad.max_response_bytes = 0;
    assert!(bad.validate().is_err());

    // Unspecified / multicast / broadcast / port 0 rejected.
    for addr_str in [
        "127.0.0.1:0",
        "0.0.0.0:8080",
        "[::]:8080",
        "[::ffff:0.0.0.0]:8080",
        "224.0.0.1:8080",
        "[ff02::1]:8080",
        "[::ffff:224.0.0.1]:8080",
        "255.255.255.255:8080",
        "[::ffff:255.255.255.255]:8080",
    ] {
        let addr: SocketAddr = addr_str.parse().unwrap();
        assert!(
            ApiAliasClientConfig::new(addr).validate().is_err(),
            "expected invalid base_addr: {addr_str}"
        );
    }

    // Control chars and empty bearer token rejected without leaking the token.
    for bad_tok in [
        "",
        "tok\r\nX-Inject: 1",
        "tok\nline",
        "tok\0nul",
        "tok\r",
        "tok\ttab",
        "tok\x7fdel",
    ] {
        let err = ApiAliasClientConfig::new(loopback)
            .with_bearer_token(bad_tok)
            .validate()
            .unwrap_err();
        if !bad_tok.is_empty() {
            assert!(
                !err.message().contains(bad_tok),
                "error leaked token: {}",
                err.message()
            );
        }
    }
}

#[test]
fn alias_normalization_validation_and_percent_encoding() {
    assert_eq!(normalize_and_validate_alias("DB-1").unwrap(), "db-1");
    assert_eq!(normalize_and_validate_alias("api.").unwrap(), "api");
    assert_eq!(
        normalize_and_validate_alias(&"a".repeat(63)).unwrap(),
        "a".repeat(63)
    );

    let too_long = "a".repeat(64);
    for (bad, expected_substr) in [
        ("", "empty"),
        (".", "empty"),
        (too_long.as_str(), "63"),
        ("-leading", "start or end"),
        ("trailing-", "start or end"),
        ("a.b", "invalid DNS label"),
        ("a/b", "invalid DNS label"),
        ("a?b=1", "invalid DNS label"),
        ("a&b=1", "invalid DNS label"),
        ("a b", "invalid DNS label"),
        ("a_b", "invalid DNS label"),
        ("db\r\nX: 1", "control"),
        ("db\n", "control"),
        ("db\x7f", "control"),
    ] {
        let err = normalize_and_validate_alias(bad).unwrap_err();
        assert!(
            err.message().contains(expected_substr),
            "for {bad:?} expected error containing {expected_substr:?}, got: {}",
            err.message()
        );
    }

    assert_eq!(percent_encode_query_value("db-1"), "db-1");
    assert_eq!(
        percent_encode_query_value("a b/c?d&e=f%g"),
        "a%20b%2Fc%3Fd%26e%3Df%25g"
    );
}

#[test]
fn parse_alias_record_valid_and_rejects_specific_errors() {
    let job = sample_job();

    // Standard response with all fields.
    let body = valid_alias_json(300, "db", 77, job);
    let rec = parse_alias_record(300, "db", body.as_bytes()).unwrap();
    assert_eq!(
        rec,
        AliasRecord {
            tenant_id: 77,
            job_id: job,
        }
    );

    // Case-insensitive alias match, extra unknown fields ignored, omitted optional `alias`.
    let body_upper = format!(
        r#"{{"network_id":300,"alias":"DB","tenant_id":77,"job_id":"{job}","extra":{{"x":[1,-2,3.5,true,null]}}}}"#
    );
    assert_eq!(
        parse_alias_record(300, "db", body_upper.as_bytes()).unwrap(),
        rec
    );
    let body_no_alias = format!(r#"{{"network_id":300,"tenant_id":77,"job_id":"{job}"}}"#);
    assert_eq!(
        parse_alias_record(300, "db", body_no_alias.as_bytes()).unwrap(),
        rec
    );

    // Mismatched network_id.
    let wrong_net = valid_alias_json(301, "db", 77, job);
    let err = parse_alias_record(300, "db", wrong_net.as_bytes()).unwrap_err();
    assert!(
        err.message()
            .contains("network_id 301 does not match requested 300"),
        "unexpected error: {}",
        err.message()
    );

    // Mismatched alias.
    let wrong_alias = valid_alias_json(300, "cache", 77, job);
    let err = parse_alias_record(300, "db", wrong_alias.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("does not match requested `db`"),
        "unexpected error: {}",
        err.message()
    );

    // Non-string alias field.
    let non_str_alias =
        format!(r#"{{"network_id":300,"alias":123,"tenant_id":77,"job_id":"{job}"}}"#);
    let err = parse_alias_record(300, "db", non_str_alias.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("field `alias` must be a string"),
        "unexpected error: {}",
        err.message()
    );

    // Invalid job_id format.
    let bad_job = r#"{"network_id":300,"alias":"db","tenant_id":77,"job_id":"not-a-job"}"#;
    let err = parse_alias_record(300, "db", bad_job.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("invalid job_id"),
        "unexpected error: {}",
        err.message()
    );

    // Zero sentinel job_id rejected.
    let zero_job = format!(
        r#"{{"network_id":300,"alias":"db","tenant_id":77,"job_id":"{}"}}"#,
        JobId::ZERO
    );
    let err = parse_alias_record(300, "db", zero_job.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("must not be zero"),
        "unexpected error: {}",
        err.message()
    );

    // Duplicate key on otherwise complete valid object.
    let dup_body = format!("{},\"tenant_id\":88}}", body.trim_end_matches('}'));
    let err = parse_alias_record(300, "db", dup_body.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("duplicate key"),
        "unexpected error: {}",
        err.message()
    );

    // Unescaped control char on otherwise complete valid object.
    let ctrl_body = format!("{},\"extra\":\"a\nb\"}}", body.trim_end_matches('}'));
    let err = parse_alias_record(300, "db", ctrl_body.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("control character"),
        "unexpected error: {}",
        err.message()
    );

    // Deep nesting rejected cleanly.
    let deep = format!(
        "{}1{}",
        "[".repeat(MAX_JSON_DEPTH + 10),
        "]".repeat(MAX_JSON_DEPTH + 10)
    );
    let err = parse_alias_record(300, "db", deep.as_bytes()).unwrap_err();
    assert!(
        err.message().contains("nesting depth"),
        "unexpected error: {}",
        err.message()
    );
}

#[test]
fn workers_zero_clamped_to_one_and_stop_is_idempotent() {
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingAliasDirectory::with_clock(
        Arc::new(NullAliasFetch),
        AliasResolverConfig {
            workers: 0,
            refresh_after: Duration::from_secs(120),
            max_stale: Duration::from_secs(30),
            ..AliasResolverConfig::default()
        },
        clock,
    );
    assert_eq!(dir.inner.worker_count(), 1);
    assert_eq!(
        dir.inner.config().refresh_after_ms,
        dir.inner.config().max_stale_ms
    );
    dir.stop();
    dir.stop();
    assert_eq!(dir.inner.worker_count(), 0);
    assert_eq!(dir.resolve_alias(1, 0, 10, "db"), None);
    assert_eq!(dir.stats().misses_enqueued, 0);
}

#[test]
fn max_entries_zero_stores_nothing_cleanly() {
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingAliasDirectory::with_clock(
        Arc::new(NullAliasFetch),
        AliasResolverConfig {
            max_entries: 0,
            ..AliasResolverConfig::default()
        },
        clock,
    );
    assert!(!dir.insert(
        10,
        "db",
        AliasRecord {
            tenant_id: 1,
            job_id: sample_job(),
        }
    ));
    assert_eq!(dir.stats().entries, 0);
}

#[test]
fn stop_and_replace_drop_hook_off_lock() {
    struct DropChecksUnlocked {
        dir: std::sync::Weak<ResolvingAliasDirectory>,
        _token: Arc<()>,
    }
    impl Drop for DropChecksUnlocked {
        fn drop(&mut self) {
            if let Some(dir) = self.dir.upgrade() {
                let _ = dir.stats();
            }
        }
    }

    let clock = Arc::new(ManualClock::new(1_000));
    let dir = Arc::new(ResolvingAliasDirectory::with_clock(
        Arc::new(NullAliasFetch),
        AliasResolverConfig::default(),
        clock,
    ));

    let token1 = Arc::new(());
    let guard1 = DropChecksUnlocked {
        dir: Arc::downgrade(&dir),
        _token: Arc::clone(&token1),
    };
    dir.set_on_resolved(Box::new(move |_, _| {
        let _keep = &guard1;
    }));
    assert_eq!(Arc::strong_count(&token1), 2);

    let token2 = Arc::new(());
    let guard2 = DropChecksUnlocked {
        dir: Arc::downgrade(&dir),
        _token: Arc::clone(&token2),
    };
    dir.set_on_resolved(Box::new(move |_, _| {
        let _keep = &guard2;
    }));
    assert_eq!(Arc::strong_count(&token1), 1);
    assert_eq!(Arc::strong_count(&token2), 2);

    dir.stop();
    assert_eq!(Arc::strong_count(&token2), 1);
}

#[test]
fn panicking_fetch_and_panicking_hook_keep_worker_alive() {
    struct PanicOnce {
        calls: Mutex<u32>,
        record: AliasRecord,
    }
    impl AliasFetch for PanicOnce {
        fn fetch(
            &self,
            _network_id: u64,
            _alias: &str,
        ) -> Result<Option<AliasRecord>, AliasFetchError> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            let first = *calls == 1;
            drop(calls);
            assert!(!first, "first fetch panics");
            Ok(Some(self.record))
        }
    }

    let rec = AliasRecord {
        tenant_id: 7,
        job_id: JobId::new(1, 77),
    };
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingAliasDirectory::with_clock(
        Arc::new(PanicOnce {
            calls: Mutex::new(0),
            record: rec,
        }),
        AliasResolverConfig {
            workers: 1,
            ..AliasResolverConfig::default()
        },
        Arc::clone(&clock) as Arc<dyn MonotonicClock>,
    );

    let (tx, rx) = std::sync::mpsc::channel();
    dir.set_on_resolved(Box::new(move |net, alias| {
        assert_ne!(alias, "panic-hook", "hook panics intentionally");
        let _ = tx.send((net, alias.to_owned()));
    }));

    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 10, "db"),
        AliasAnswer::Pending
    );
    let woke = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(woke, (10, "db".to_owned()));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while dir.stats().pending != 0 {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(dir.stats().fetches_failed, 1);

    // Advance past error backoff and re-query: surviving worker succeeds.
    clock.advance_ms(u64::try_from(DEFAULT_ALIAS_ERROR_BACKOFF.as_millis()).unwrap());
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 10, "db"),
        AliasAnswer::Pending
    );
    let woke2 = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(woke2, (10, "db".to_owned()));
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 10, "db"),
        AliasAnswer::Found(rec.job_id)
    );

    // Now trigger panicking hook; worker must survive and still store the entry.
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 10, "panic-hook"),
        AliasAnswer::Pending
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !(dir.stats().fetches_ok == 2 && dir.stats().pending == 0) {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(
        dir.resolve_alias_or_pending(7, 0, 10, "panic-hook"),
        AliasAnswer::Found(rec.job_id)
    );
}

#[test]
fn invalidate_during_in_flight_fetch_discards_stale_response() {
    struct GatedFetch {
        state: Mutex<(bool, bool)>,
        cvar: Condvar,
        record: AliasRecord,
    }
    impl AliasFetch for GatedFetch {
        fn fetch(
            &self,
            _network_id: u64,
            _alias: &str,
        ) -> Result<Option<AliasRecord>, AliasFetchError> {
            let mut st = self.state.lock().unwrap();
            st.0 = true;
            self.cvar.notify_all();
            while !st.1 {
                st = self.cvar.wait(st).unwrap();
            }
            Ok(Some(self.record))
        }
    }
    struct ReleaseGateOnDrop(Arc<GatedFetch>);
    impl Drop for ReleaseGateOnDrop {
        fn drop(&mut self) {
            let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            st.1 = true;
            self.0.cvar.notify_all();
        }
    }

    let gated = Arc::new(GatedFetch {
        state: Mutex::new((false, false)),
        cvar: Condvar::new(),
        record: AliasRecord {
            tenant_id: 1,
            job_id: sample_job(),
        },
    });
    let clock = Arc::new(ManualClock::new(1_000));
    let dir = ResolvingAliasDirectory::with_clock(
        Arc::clone(&gated) as Arc<dyn AliasFetch>,
        AliasResolverConfig::default(),
        clock,
    );
    let release_guard = ReleaseGateOnDrop(Arc::clone(&gated));

    assert_eq!(
        dir.resolve_alias_or_pending(1, 0, 42, "db"),
        AliasAnswer::Pending
    );
    {
        let mut st = gated.state.lock().unwrap();
        while !st.0 {
            st = gated.cvar.wait(st).unwrap();
        }
    }

    assert!(!dir.invalidate(42, "db"));
    drop(release_guard);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while dir.stats().pending != 0 {
        assert!(std::time::Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(dir.stats().fetches_ok, 1);
    assert_eq!(dir.stats().entries, 0);
}
