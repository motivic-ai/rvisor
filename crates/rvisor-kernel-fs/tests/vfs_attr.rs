#![forbid(unsafe_code)]

//! Package F1 attribute-file framework (`show`, `store`, `TransactionAttr`, `AttrNotifier`) tests.

mod vfs_common;

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_fs::{
    AttrContext, AttrNotifier, AttrReadMode, AttrTree, EventCounterAttr, FdTable, MountFlags,
    OpenFlags, PollEvents, ReadOnlyAttr, ReadWriteAttr, ReadinessListener, SeekFrom,
    TransactionAttr,
};
use rvisor_kernel_table::GlobalLock;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use vfs_common::{setup_vfs, test_host};

struct RecordingListener {
    notified: AtomicU32,
    calls: AtomicUsize,
}

impl ReadinessListener for RecordingListener {
    fn on_ready(&self, events: PollEvents) {
        self.notified.fetch_or(events.bits(), Ordering::AcqRel);
        self.calls.fetch_add(1, Ordering::AcqRel);
    }
}

#[test]
fn attribute_file_framework_show_store_transaction_and_notify() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/proc", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/run", 0o755).unwrap();
    vfs.mkdir(&thread, ctx, b"/run/rvisor", 0o755).unwrap();

    // Mount synthetic `/proc` tree (models procfs / sysfs / cgroupfs / `/proc/net`).
    let proc_tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "procfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    // 1. ReadOnlyAttr with dynamic state (multi-chunk read + seek-to-0 refresh!).
    let uptime_ticks = Arc::new(AtomicU64::new(100));
    let uptime_ref = Arc::clone(&uptime_ticks);
    let uptime_attr = ReadOnlyAttr::with_mode(
        0o444,
        AttrReadMode::FreshOnOffsetZero,
        move |_ctx: &AttrContext, out: &mut Vec<u8>| {
            let t = uptime_ref.load(Ordering::Acquire);
            out.extend_from_slice(format!("uptime={t}\n").as_bytes());
            Ok(())
        },
    );
    proc_tree
        .add_file(&thread, b"/uptime", uptime_attr)
        .unwrap();

    // 2. ReadWriteAttr (`show` + `store` validation + mutation).
    let sysctl_val = Arc::new(AtomicU64::new(1));
    let sv_r = Arc::clone(&sysctl_val);
    let sv_w = Arc::clone(&sysctl_val);
    let ip_forward_attr = ReadWriteAttr::new(
        0o644,
        move |_ctx, out| {
            out.extend_from_slice(format!("{}\n", sv_r.load(Ordering::Acquire)).as_bytes());
            Ok(())
        },
        move |_ctx, data| {
            let s = core::str::from_utf8(data)
                .map_err(|_| Errno::EINVAL)?
                .trim();
            let v: u64 = s.parse().map_err(|_| Errno::EINVAL)?;
            if v > 1 {
                return Err(Errno::EINVAL);
            }
            sv_w.store(v, Ordering::Release);
            Ok(data.len())
        },
    );
    proc_tree
        .add_file(&thread, b"/sys/net/ipv4/ip_forward", ip_forward_attr)
        .unwrap();

    vfs.mount_at(
        &thread,
        ctx,
        b"/proc",
        proc_tree.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    // Mount `/run/rvisor` guestfs tree (TransactionAttr knob + EventCounterAttr notifier!).
    let guest_tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "guestfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    let snap_exec_count = Arc::new(AtomicUsize::new(0));
    let snap_ctr = Arc::clone(&snap_exec_count);
    let snapshot_knob = TransactionAttr::new(0o600, move |_ctx, data| {
        let req = core::str::from_utf8(data)
            .map_err(|_| Errno::EINVAL)?
            .trim();
        if req.is_empty() {
            return Err(Errno::EINVAL);
        }
        let id = snap_ctr.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(format!("ok:{req}:snap-{id}\n").into_bytes())
    });
    guest_tree
        .add_file(&thread, b"/snapshot", snapshot_knob)
        .unwrap();

    let events_attr = EventCounterAttr::new("cloned");
    guest_tree
        .add_file(&thread, b"/events", Arc::clone(&events_attr) as _)
        .unwrap();

    vfs.mount_at(
        &thread,
        ctx,
        b"/run/rvisor",
        guest_tree.filesystem(),
        MountFlags::EMPTY,
    )
    .unwrap();

    let fds = FdTable::with_default_limit();

    // Test 1: Multi-chunk read of `/proc/uptime`, then mutate and seek to 0 for fresh snapshot!
    let up_fd = vfs
        .open(&thread, ctx, &fds, b"/proc/uptime", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut chunk = [0u8; 4];
    let mut assembled = Vec::new();
    loop {
        let n = vfs.read(&thread, &fds, up_fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        // Mutating mid-read must NOT tear the in-progress continuation snapshot!
        uptime_ticks.store(250, Ordering::Release);
        assembled.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(assembled, b"uptime=100\n");

    // Seek back to 0 -> regenerates fresh value `250`!
    assert_eq!(
        vfs.lseek(&thread, &fds, up_fd, SeekFrom::Start(0)).unwrap(),
        0
    );
    let mut full = [0u8; 32];
    let n = vfs.read(&thread, &fds, up_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"uptime=250\n");
    vfs.close(&thread, &fds, up_fd).unwrap();

    // Test 2: ReadWriteAttr `/proc/sys/net/ipv4/ip_forward` validation + store + show!
    let fwd_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/proc/sys/net/ipv4/ip_forward",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let n = vfs.read(&thread, &fds, fwd_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"1\n");
    assert_eq!(
        vfs.write(&thread, &fds, fwd_fd, b"invalid").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        vfs.write(&thread, &fds, fwd_fd, b"9\n").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(vfs.write(&thread, &fds, fwd_fd, b"0\n").unwrap(), 2);
    assert_eq!(
        vfs.lseek(&thread, &fds, fwd_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, fwd_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"0\n");
    vfs.close(&thread, &fds, fwd_fd).unwrap();

    // Test 3: TransactionAttr `/run/rvisor/snapshot` executes AT MOST ONCE per open FD!
    let tx_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    // Reading before write returns 0 bytes (nothing committed yet).
    assert_eq!(vfs.read(&thread, &fds, tx_fd, &mut full).unwrap(), 0);
    // Invalid write does NOT consume the transaction slot.
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"   ").unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 0);

    // Valid write executes transaction ONCE!
    assert_eq!(vfs.write(&thread, &fds, tx_fd, b"ckpt-a\n").unwrap(), 7);
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);

    // Read response in small chunks.
    let mut tx_out = Vec::new();
    loop {
        let n = vfs.read(&thread, &fds, tx_fd, &mut chunk).unwrap();
        if n == 0 {
            break;
        }
        tx_out.extend_from_slice(&chunk[..n]);
    }
    assert_eq!(tx_out, b"ok:ckpt-a:snap-1\n");

    // Seek back to 0 and re-read: returns the SAME response without re-executing!
    assert_eq!(
        vfs.lseek(&thread, &fds, tx_fd, SeekFrom::Start(0)).unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, tx_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"ok:ckpt-a:snap-1\n");
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);

    // Second write on the SAME open FD MUST fail with EBUSY and NEVER re-trigger!
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"ckpt-retry\n")
            .unwrap_err(),
        Errno::EBUSY
    );
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 1);
    vfs.close(&thread, &fds, tx_fd).unwrap();

    // Opening a brand-new FD executes a fresh independent transaction!
    let tx_fd2 = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(vfs.write(&thread, &fds, tx_fd2, b"ckpt-b").unwrap(), 6);
    assert_eq!(snap_exec_count.load(Ordering::Acquire), 2);
    let n = vfs.read(&thread, &fds, tx_fd2, &mut full).unwrap();
    assert_eq!(&full[..n], b"ok:ckpt-b:snap-2\n");
    vfs.close(&thread, &fds, tx_fd2).unwrap();

    // Test 4: EventCounterAttr + AttrNotifier (`notify`, `poll_readiness`, `register_waiter`, `wait_since`)!
    let ev_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/run/rvisor/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::EMPTY
    );

    let listener = Arc::new(RecordingListener {
        notified: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let tok = vfs
        .register_waiter(
            &thread,
            &fds,
            ev_fd,
            Arc::clone(&listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    let seen_seq = events_attr.event_notifier().sequence();
    let ev_clone = Arc::clone(&events_attr);
    let bumper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        ev_clone.bump()
    });

    let new_seq = events_attr
        .event_notifier()
        .wait_since(seen_seq, Some(Duration::from_secs(2)))
        .expect("notifier wait_since must wake on bump()");
    assert_eq!(bumper.join().unwrap(), 1);
    assert!(new_seq > seen_seq);
    assert_eq!(listener.calls.load(Ordering::Acquire), 1);
    assert_eq!(
        PollEvents(listener.notified.load(Ordering::Acquire)),
        PollEvents::IN | PollEvents::PRI
    );
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::IN | PollEvents::PRI
    );

    let n = vfs.read(&thread, &fds, ev_fd, &mut full).unwrap();
    assert_eq!(&full[..n], b"cloned 1\n");

    events_attr.clear_readiness();
    assert_eq!(
        vfs.poll_readiness(&thread, &fds, ev_fd).unwrap(),
        PollEvents::EMPTY
    );
    vfs.unregister_waiter(&thread, &fds, ev_fd, tok).unwrap();
    vfs.close(&thread, &fds, ev_fd).unwrap();

    // Directory listing on `/proc` includes `.`, `..`, `uptime`, `sys`.
    let dir_fd = vfs
        .open(
            &thread,
            ctx,
            &fds,
            b"/proc",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let ents = vfs.readdir(&thread, &fds, dir_fd, 16).unwrap();
    let names: Vec<&[u8]> = ents.iter().map(|e| e.name.as_slice()).collect();
    assert!(names.contains(&b".".as_slice()));
    assert!(names.contains(&b"..".as_slice()));
    assert!(names.contains(&b"uptime".as_slice()));
    assert!(names.contains(&b"sys".as_slice()));
    // Second readdir at EOF returns empty!
    assert!(vfs.readdir(&thread, &fds, dir_fd, 16).unwrap().is_empty());
    vfs.close(&thread, &fds, dir_fd).unwrap();

    vfs.unpin_fs_context(&thread, ctx);
}
#[test]
fn audit_5_attr_snapshot_on_open_and_transaction_drops_lock_during_transact() {
    let (domain, vfs, _root_mem, thread, ctx) = setup_vfs();
    vfs.mkdir(&thread, ctx, b"/attr", 0o755).unwrap();
    let tree = AttrTree::new(
        Arc::clone(&domain),
        &thread,
        "attrfs",
        Arc::clone(vfs.attr_store()),
    )
    .unwrap();

    // 1. SnapshotOnOpen: captured ONCE per open FD, NEVER regenerated on lseek(0)/read/pread!
    let live_val = Arc::new(AtomicU64::new(10));
    let val_ref = Arc::clone(&live_val);
    let snap_attr =
        ReadOnlyAttr::with_mode(0o444, AttrReadMode::SnapshotOnOpen, move |_ctx, out| {
            out.extend_from_slice(format!("snap={}\n", val_ref.load(Ordering::Acquire)).as_bytes());
            Ok(())
        });
    tree.add_file(&thread, b"/snap", snap_attr).unwrap();

    // 2. TransactionAttr that pauses mid-`transact` on barriers so another thread can prove
    //    `open_arc` lock is DROPPED during `transact` (concurrent write gets EBUSY immediately!).
    let entered_tx = Arc::new(Barrier::new(2));
    let release_tx = Arc::new(Barrier::new(2));
    let b_enter = Arc::clone(&entered_tx);
    let b_release = Arc::clone(&release_tx);
    let tx_calls = Arc::new(AtomicUsize::new(0));
    let tx_ctr = Arc::clone(&tx_calls);
    let slow_tx = TransactionAttr::new(0o600, move |_ctx, data| {
        tx_ctr.fetch_add(1, Ordering::AcqRel);
        b_enter.wait();
        b_release.wait();
        let mut resp = b"tx:".to_vec();
        resp.extend_from_slice(data);
        Ok(resp)
    });
    tree.add_file(&thread, b"/slow_tx", slow_tx).unwrap();

    vfs.mount_at(&thread, ctx, b"/attr", tree.filesystem(), MountFlags::EMPTY)
        .unwrap();
    let fds = FdTable::with_default_limit();

    // Test SnapshotOnOpen via read -> mutate -> lseek(0) + read -> pread(0).
    let fd1 = vfs
        .open(&thread, ctx, &fds, b"/attr/snap", OpenFlags::RDONLY, 0)
        .unwrap();
    let mut buf = [0u8; 32];
    let n = vfs.read(&thread, &fds, fd1, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");

    // Mutate underlying value AFTER first read.
    live_val.store(999, Ordering::Release);

    // Seeking to 0 and reading again MUST return the original snapshot `snap=10\n`!
    assert_eq!(
        vfs.lseek(&thread, &fds, fd1, SeekFrom::Start(0)).unwrap(),
        0
    );
    let n = vfs.read(&thread, &fds, fd1, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");

    // `pread` at offset 0 AND non-zero offset MUST ALSO return the original snapshot!
    let n = vfs.pread(&thread, &fds, fd1, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=10\n");
    let n = vfs.pread(&thread, &fds, fd1, 5, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"10\n");
    vfs.close(&thread, &fds, fd1).unwrap();

    // Second open FD starting with `pread(0)` caches `snap=999\n` once, ignoring later mutation!
    let fd2 = vfs
        .open(&thread, ctx, &fds, b"/attr/snap", OpenFlags::RDONLY, 0)
        .unwrap();
    let n = vfs.pread(&thread, &fds, fd2, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    live_val.store(1234, Ordering::Release);
    let n = vfs.read(&thread, &fds, fd2, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    let n = vfs.pread(&thread, &fds, fd2, 0, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"snap=999\n");
    vfs.close(&thread, &fds, fd2).unwrap();

    // Test TransactionAttr non-blocking concurrent EBUSY while `transact` is InProgress!
    let tx_fd = vfs
        .open(&thread, ctx, &fds, b"/attr/slow_tx", OpenFlags::RDWR, 0)
        .unwrap();
    let dom1 = Arc::clone(&domain);
    let v1 = Arc::clone(&vfs);
    let fds1 = Arc::clone(&fds);
    let t_writer = thread::spawn(move || {
        let rt = dom1.register();
        v1.write(&rt, &fds1, tx_fd, b"first")
    });

    // Wait until `t_writer` is INSIDE `node.transact(...)`.
    entered_tx.wait();
    // If `open_arc` were still locked across `transact`, either of these calls would DEADLOCK!
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"second").unwrap_err(),
        Errno::EBUSY
    );
    assert_eq!(vfs.read(&thread, &fds, tx_fd, &mut buf).unwrap(), 0);

    // Release `t_writer` to finish committing.
    release_tx.wait();
    assert_eq!(t_writer.join().unwrap().unwrap(), 5);
    assert_eq!(tx_calls.load(Ordering::Acquire), 1);

    let n = vfs.read(&thread, &fds, tx_fd, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"tx:first");
    assert_eq!(
        vfs.write(&thread, &fds, tx_fd, b"third").unwrap_err(),
        Errno::EBUSY
    );
    vfs.close(&thread, &fds, tx_fd).unwrap();

    // Verify all per-open attribute states were cleanly released (no leak!).
    assert_eq!(vfs.attr_store().active_open_count(), 0);
    vfs.unpin_fs_context(&thread, ctx);
}

// ---------------------------------------------------------------------------
// 16. Audit #6 regression: AttrNotifier lock-order enforcement & no lost wakeups
// ---------------------------------------------------------------------------

#[test]
fn audit_6_attr_notifier_lock_order_and_monotonic_wakeups() {
    let _ = test_host();
    let notifier = Arc::new(AttrNotifier::new(PollEvents::EMPTY));
    let listener = Arc::new(RecordingListener {
        notified: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let _tok = notifier.subscribe(Arc::clone(&listener) as Arc<dyn ReadinessListener>);

    // 1. Synchronous `notify()` while holding ANY kernel lock MUST panic (Hazard O:D6.2)!
    let test_lock = GlobalLock::new(LockLevel::FdTable);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = test_lock.write();
        let _ = notifier.notify(PollEvents::IN);
    }));
    assert!(
        panicked.is_err(),
        "AttrNotifier::notify must panic when called while holding a kernel lock"
    );

    // 2. `notify_deferred()` is safe under a kernel lock; `dispatch()` runs after dropping it!
    let deferred = {
        let _guard = test_lock.write();
        let (seq, deferred) = notifier.notify_deferred(PollEvents::IN | PollEvents::PRI);
        assert_eq!(seq, 1);
        assert_eq!(listener.calls.load(Ordering::Acquire), 0);
        deferred
    };
    deferred.dispatch();
    assert_eq!(listener.calls.load(Ordering::Acquire), 1);

    // 3. Concurrent out-of-order `notify()` stress vs `wait_since()` (zero lost wakeups,
    //    and Rule H1 `Host::monotonic_nanos()` timeout works cleanly!).
    assert_eq!(
        notifier.wait_since(notifier.sequence(), Some(Duration::from_millis(5))),
        None
    );

    let bar = Arc::new(Barrier::new(5)); // 4 notifiers + 1 waiter
    let mut joins = Vec::new();
    for _ in 0..4 {
        let n = Arc::clone(&notifier);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            b.wait();
            for _ in 0..50 {
                let _ = n.notify(PollEvents::IN);
            }
        }));
    }

    let base_seq = notifier.sequence();
    bar.wait();
    let mut seen = base_seq;
    let target = base_seq + 200;
    while seen < target {
        let next = notifier
            .wait_since(seen, Some(Duration::from_secs(2)))
            .expect("AttrNotifier::wait_since lost a wakeup under concurrent notify!");
        assert!(next > seen);
        seen = next;
    }
    for j in joins {
        j.join().unwrap();
    }
    assert_eq!(notifier.sequence(), target);
}
