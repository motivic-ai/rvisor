use std::fs;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{RuntimeFsWatchEvent, RuntimeFsWatchEventKind};
use tempfile::TempDir;

use super::WatchManager;
use crate::agent::fs::ops::ERRNO_ENOENT;

fn wait_for_event(
    rx: &mpsc::Receiver<RuntimeFsWatchEvent>,
    deadline: Instant,
    pred: impl Fn(&RuntimeFsWatchEvent) -> bool,
) -> RuntimeFsWatchEvent {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for expected watch event");
        let ev = rx
            .recv_timeout(rem)
            .expect("timed out waiting for watch event");
        if pred(&ev) {
            return ev;
        }
    }
}

#[test]
fn inotify_watch_create_modify_rename_delete_and_recursive() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    fs::create_dir(root.join("watched")).unwrap();

    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        let mut mgr = WatchManager::new(Some(root.clone()));
        let tx_bg = tx.clone();
        let watch_id = mgr
            .open_watch("/watched", true, 2, 0, scope, move |_ver, _epoch, ev| {
                tx_bg.send(ev).is_ok()
            })
            .unwrap();

        // Create, modify, rename, delete
        fs::write(root.join("watched/a.txt"), b"v1").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let created = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Created
                && e.path == "/watched/a.txt"
        });
        assert!(!created.is_dir);

        fs::write(root.join("watched/a.txt"), b"v2").unwrap();
        let modified = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Modified
                && e.path == "/watched/a.txt"
        });
        assert!(modified.seq > created.seq);

        fs::rename(root.join("watched/a.txt"), root.join("watched/b.txt")).unwrap();
        let renamed = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Renamed
                && e.path == "/watched/b.txt"
                && e.old_path.as_deref() == Some("/watched/a.txt")
        });
        assert!(renamed.seq > modified.seq);

        fs::remove_file(root.join("watched/b.txt")).unwrap();
        let deleted = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Deleted
                && e.path == "/watched/b.txt"
        });
        assert!(deleted.seq > renamed.seq);

        // Dynamic subdirectory watch when recursive = true
        fs::create_dir(root.join("watched/sub")).unwrap();
        let dir_ev = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Created
                && e.path == "/watched/sub"
                && e.is_dir
        });
        // Give the watcher thread a brief moment to attach the subdir watch before creating child.
        thread::sleep(Duration::from_millis(50));
        fs::write(root.join("watched/sub/nested.txt"), b"hi").unwrap();
        let nested_ev = wait_for_event(&rx, deadline, |e| {
            e.watch_id == watch_id
                && e.kind == RuntimeFsWatchEventKind::Created
                && e.path == "/watched/sub/nested.txt"
        });
        assert!(nested_ev.seq > dir_ev.seq);

        // Close watch and verify unknown watch_id returns -ENOENT
        mgr.close_watch(watch_id).unwrap();
        assert_eq!(mgr.close_watch(watch_id).unwrap_err().code, ERRNO_ENOENT);
        mgr.shutdown();
    });
}

#[test]
fn cross_watch_move_emits_deleted_and_created_and_ignored_evicts_wd() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_path_buf();
    fs::create_dir(root.join("a")).unwrap();
    fs::create_dir(root.join("b")).unwrap();
    fs::create_dir(root.join("a/temp_sub")).unwrap();
    fs::write(root.join("a/move_me.txt"), b"hello").unwrap();

    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        let mut mgr = WatchManager::new(Some(root.clone()));
        let tx_bg = tx.clone();
        let watch_a = mgr
            .open_watch("/a", true, 2, 0, scope, move |_ver, _epoch, ev| {
                tx_bg.send(ev).is_ok()
            })
            .unwrap();
        let watch_b = mgr
            .open_watch("/b", false, 2, 0, scope, move |_ver, _epoch, _ev| true)
            .unwrap();

        // Moving across distinct watches must emit Deleted on watch_a and Created on watch_b.
        fs::rename(root.join("a/move_me.txt"), root.join("b/move_me.txt")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_a_deleted = false;
        let mut saw_b_created = false;
        while !(saw_a_deleted && saw_b_created) {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for cross-watch move events"
            );
            let ev = rx.recv_timeout(rem).unwrap();
            if ev.watch_id == watch_a
                && ev.kind == RuntimeFsWatchEventKind::Deleted
                && ev.path == "/a/move_me.txt"
            {
                saw_a_deleted = true;
            }
            if ev.watch_id == watch_b
                && ev.kind == RuntimeFsWatchEventKind::Created
                && ev.path == "/b/move_me.txt"
            {
                saw_b_created = true;
            }
        }

        // Removing watched subdirectory triggers IN_IGNORED and evicts its WD cleanly.
        let before_wds = mgr
            .core
            .as_ref()
            .unwrap()
            .state
            .lock()
            .unwrap()
            .wd_paths
            .len();
        fs::remove_dir(root.join("a/temp_sub")).unwrap();
        let evict_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let cur_wds = mgr
                .core
                .as_ref()
                .unwrap()
                .state
                .lock()
                .unwrap()
                .wd_paths
                .len();
            if cur_wds < before_wds {
                break;
            }
            assert!(
                Instant::now() < evict_deadline,
                "expected IN_IGNORED to evict deleted subdir WD ({cur_wds} vs {before_wds})"
            );
            thread::sleep(Duration::from_millis(10));
        }

        mgr.shutdown();
    });
}
