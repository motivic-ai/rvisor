use super::{
    FsWatchEventKind, FsWatchRegistry, MAX_WATCH_CAPACITY, MIN_WATCH_CAPACITY, WatchRecvError,
    normalize_watch_path, path_matches_watch,
};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn normalize_watch_path_handles_slashes() {
    assert_eq!(normalize_watch_path("/"), "/");
    assert_eq!(normalize_watch_path("///"), "/");
    assert_eq!(normalize_watch_path(""), "/");
    assert_eq!(normalize_watch_path("app/config.json"), "/app/config.json");
    assert_eq!(normalize_watch_path("/app//sub///"), "/app/sub");
}

#[test]
fn path_matching_rules_non_recursive_and_recursive() {
    // Exact match: both modes.
    assert!(path_matches_watch("/a", "/a", false));
    assert!(path_matches_watch("/a", "/a", true));
    assert!(path_matches_watch("/", "/", false));
    assert!(path_matches_watch("/", "/", true));

    // Direct child: both modes.
    assert!(path_matches_watch("/a", "/a/b", false));
    assert!(path_matches_watch("/a", "/a/b", true));
    assert!(path_matches_watch("/", "/foo", false));
    assert!(path_matches_watch("/", "/foo", true));

    // Deeper descendant: recursive only.
    assert!(!path_matches_watch("/a", "/a/b/c", false));
    assert!(path_matches_watch("/a", "/a/b/c", true));
    assert!(!path_matches_watch("/", "/foo/bar", false));
    assert!(path_matches_watch("/", "/foo/bar", true));

    // Prefix collision must NOT match.
    assert!(!path_matches_watch("/app", "/app2", false));
    assert!(!path_matches_watch("/app", "/app2/file", true));
    assert!(!path_matches_watch("/app", "/other", true));
}

#[test]
fn fast_path_and_raii_drop_cleanup() {
    let reg = Arc::new(FsWatchRegistry::new());
    assert!(!reg.has_watchers());
    assert_eq!(reg.active_count(), 0);

    {
        let sub1 = reg.subscribe("/app", false, 64);
        let sub2 = reg.subscribe("/tmp", true, 64);
        assert!(reg.has_watchers());
        assert_eq!(reg.active_count(), 2);
        drop(sub1);
        assert!(reg.has_watchers());
        assert_eq!(reg.active_count(), 1);
        drop(sub2);
    }

    assert!(!reg.has_watchers());
    assert_eq!(reg.active_count(), 0);
}

#[test]
fn capacity_clamping_and_overflow_coalescing() {
    let reg = Arc::new(FsWatchRegistry::new());
    let small = reg.subscribe("/dir", true, 1);
    assert_eq!(small.capacity(), MIN_WATCH_CAPACITY);
    let large = reg.subscribe("/dir", true, 999_999);
    assert_eq!(large.capacity(), MAX_WATCH_CAPACITY);
    drop(large);

    // Emit more events than MIN_WATCH_CAPACITY (16) without reading.
    for i in 0..(MIN_WATCH_CAPACITY + 20) {
        reg.emit(FsWatchEventKind::Created, format!("/dir/f{i}"), None, false);
    }

    let mut received = Vec::new();
    while let Some(ev) = small.try_recv() {
        received.push(ev);
    }
    assert_eq!(received.len(), MIN_WATCH_CAPACITY + 1);
    for pair in received.windows(2) {
        assert!(pair[0].seq < pair[1].seq, "seq must be strictly monotonic");
    }
    assert_eq!(received.last().unwrap().kind, FsWatchEventKind::Overflow);
    assert_eq!(received.last().unwrap().path, "/dir");
}

#[test]
fn rename_matches_either_old_or_new_path() {
    let reg = Arc::new(FsWatchRegistry::new());
    let sub_a = reg.subscribe("/a", false, 32);
    let sub_b = reg.subscribe("/b", false, 32);
    let sub_c = reg.subscribe("/c", false, 32);

    reg.emit(
        FsWatchEventKind::Renamed,
        "/b/file.txt".to_owned(),
        Some("/a/file.txt".to_owned()),
        false,
    );

    let ev_a = sub_a.try_recv().expect("old_path watch should match");
    assert_eq!(ev_a.kind, FsWatchEventKind::Renamed);
    assert_eq!(ev_a.old_path.as_deref(), Some("/a/file.txt"));
    assert_eq!(ev_a.path, "/b/file.txt");

    let ev_b = sub_b.try_recv().expect("new path watch should match");
    assert_eq!(ev_b.seq, ev_a.seq);

    assert!(sub_c.try_recv().is_none());
}

#[test]
fn recv_timeout_and_close_wakes_blocked_reader() {
    let reg = Arc::new(FsWatchRegistry::new());
    let sub = reg.subscribe("/work", true, 32);

    assert_eq!(
        sub.recv_timeout(Duration::from_millis(15)),
        Err(WatchRecvError::Timeout)
    );

    let reg_tx = Arc::clone(&reg);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        reg_tx.emit(
            FsWatchEventKind::Modified,
            "/work/deep/file".to_owned(),
            None,
            false,
        );
    });

    let ev = sub
        .recv_timeout(Duration::from_secs(2))
        .expect("should wake on event");
    assert_eq!(ev.kind, FsWatchEventKind::Modified);
    assert_eq!(ev.path, "/work/deep/file");
    handle.join().unwrap();

    let reg_close = Arc::clone(&reg);
    let handle = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(15));
        reg_close.close_all();
    });
    assert_eq!(sub.recv(), None);
    handle.join().unwrap();
    assert!(!reg.has_watchers());
}
