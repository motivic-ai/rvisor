use super::*;

#[test]
fn last_error_reports_both_recorded_error_and_discarded_dir_ops() {
    ensure_unit_host();
    let quiescence = Arc::new(QuiescenceDomain::new());
    let thread = quiescence.register();

    let mount = Arc::new(
        SharedVolumeMount::mount(
            MountConfig::new(42, JobId::new(1, 1), PlacementEpoch(1)),
            StubDirRevokeTransport,
            StubBlobs,
            StubBlobs,
        )
        .unwrap(),
    );
    mount.acquire_dir_lease(ROOT_INODE).unwrap();
    mount.mkdir(ROOT_INODE, "lost_dir", 0o755, 0, 0).unwrap();
    let _ = mount.flush_dir_batch(ROOT_INODE);

    let vol_fs = VolumeFs::new_with_options(
        Arc::clone(&quiescence),
        &thread,
        mount,
        VolumeFsConfig::compact(),
        VolumeFsRegistry::new(),
    )
    .unwrap();

    vol_fs
        .state
        .record_error(VolumeClientError::InconsistentState(
            "recorded local invariant error".into(),
        ));

    let peek = vol_fs
        .last_error()
        .expect("last_error() must return combined error");
    let peek_msg = peek.to_string();
    assert!(
        peek_msg.contains("recorded local invariant error")
            && peek_msg.contains("discarded")
            && peek_msg.contains("; "),
        "last_error() must report both recorded error and discard joined with '; ', got: {peek_msg}"
    );

    // Non-destructive: calling last_error() again returns the same combined error.
    assert_eq!(vol_fs.last_error(), Some(peek.clone()));

    // take_last_error() returns the exact same combined error and clears both.
    assert_eq!(vol_fs.take_last_error(), Some(peek));
    assert!(vol_fs.last_error().is_none());
}

// -----------------------------------------------------------------------
// Backing-level unit tests for lookup / rename / revalidate / free
// -----------------------------------------------------------------------

#[test]
fn recall_during_create_does_not_resurrect_the_unpublished_cache_entry() {
    let transport = UnitMockTransport::new();
    let mount = |id| {
        Arc::new(
            SharedVolumeMount::mount(
                MountConfig::new(501, JobId::new(1, id), PlacementEpoch(1)),
                transport.clone(),
                StubBlobs,
                StubBlobs,
            )
            .unwrap(),
        )
    };
    let writer = mount(1);
    let other = mount(2);
    let epoch = writer.acquire_dir_lease(ROOT_INODE).unwrap();
    use std::sync::mpsc;
    use std::time::Duration;

    let (paused, at_cache) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *writer.before_cache_insert.lock().unwrap() = Some(Box::new(move || {
        paused.send(()).unwrap();
        resume.recv().unwrap();
    }));
    let creator = writer.clone();
    let create = std::thread::spawn(move || {
        creator
            .symlink(ROOT_INODE, "link", b"s", 0o777, 0, 0)
            .unwrap()
    });
    at_cache.recv_timeout(Duration::from_secs(5)).unwrap();
    let recalling = writer.clone();
    let (started, starting) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    let recall = std::thread::spawn(move || {
        started.send(()).unwrap();
        recalling.handle_dir_recall(ROOT_INODE, epoch).unwrap();
        done.send(()).unwrap();
        other.unlink(ROOT_INODE, "link", false).unwrap();
    });
    starting.recv_timeout(Duration::from_secs(5)).unwrap();
    let blocked = finished.recv_timeout(Duration::from_millis(200));
    release.send(()).unwrap();
    let link = create.join().unwrap();
    recall.join().unwrap();
    assert_eq!(blocked, Err(mpsc::RecvTimeoutError::Timeout));
    finished.try_recv().unwrap();
    assert!(matches!(
        writer.getattr(link.inode),
        Err(VolumeClientError::NotFound(_))
    ));
}

#[test]
fn discarded_lookup_during_rename_keeps_live_owner_and_frees_cleanly() {
    let UnitBackingFixture {
        state,
        backing,
        quiescence,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h1 = Handle::<Inode>::from_raw_parts(1, 1);

    let entry = create_live_regular(&backing, &thread, b"old.txt", h1);
    backing
        .rename_entry_in_backing(&thread, ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", 0)
        .unwrap();

    // Discarded cold lookup for `new.txt` while `entry_meta` still records `old.txt`:
    // no `on_inode_materialized` follows.
    let (looked_up, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"new.txt")
        .unwrap()
        .expect("moved entry visible under new name");
    assert_eq!(looked_up.ino, entry.ino);
    backing.on_lookup_complete(&thread, looked_up.ino, looked_up.file_kind);
    {
        let guard = state.table.read().unwrap();
        let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
        assert_eq!(meta.inode, Some(h1));
        assert_eq!(meta.name, "old.txt");
        assert!(guard.pending_lookups.is_empty());
    }

    backing.on_entry_renamed(
        ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", entry.ino, None, false,
    );
    {
        let guard = state.table.read().unwrap();
        let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
        assert_eq!(meta.inode, Some(h1));
        assert_eq!(meta.name, "new.txt");
    }

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h1,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
}

#[test]
fn discarded_lookup_on_dir_lease_file_before_and_after_batch_flush() {
    let UnitBackingFixture {
        transport,
        mount,
        state,
        backing,
        quiescence,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();

    mount.acquire_dir_lease(ROOT_INODE).unwrap();

    // Subcase A: before batch flush (still unpublished, zero PublishDirBatch RPCs).
    // Writing updates the file's effective_attr in the dir-lease local overlay, so a
    // discarded lookup of the same name sees changed attributes with zero RPCs.
    let h1 = Handle::<Inode>::from_raw_parts(1, 1);
    let entry_a = create_live_regular(&backing, &thread, b"local_a.txt", h1);
    assert!(
        entry_a.ino < LOCAL_INO_BASE,
        "create_entry_in_backing uses the dir-lease reserved volume inode number"
    );
    assert!(mount.is_unpublished_dir_file(entry_a.ino));
    assert_eq!(transport.publish_dir_batch_calls(), 0);

    let oh = mount
        .open(
            entry_a.ino,
            VolOpenFlags {
                read: true,
                write: true,
                truncate: false,
                append: false,
                requested_lease: None,
            },
        )
        .unwrap();
    mount.write(oh, 0, b"unpublished-bytes").unwrap();
    mount.close(oh).unwrap();
    assert_eq!(transport.publish_dir_batch_calls(), 0);

    let (looked_a, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"local_a.txt")
        .unwrap()
        .expect("unpublished dir-lease file found locally");
    assert_eq!(looked_a.ino, entry_a.ino);
    assert_eq!(looked_a.size, 17);
    assert_eq!(transport.publish_dir_batch_calls(), 0);
    backing.on_lookup_complete(&thread, looked_a.ino, looked_a.file_kind);

    backing.on_inode_free_with_thread(
        &thread,
        entry_a.ino,
        h1,
        VOLUME_FILE_KIND,
        entry_a.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry_a.ino, entry_a.ino, entry_a.backend_id);

    // Subcase B: created under dir lease, still unpublished when rename begins
    // (`mount.rename` flushes the batch before issuing Rename), then discarded lookup.
    let h2 = Handle::<Inode>::from_raw_parts(2, 1);
    let entry_b = create_live_regular(&backing, &thread, b"local_b.txt", h2);
    assert!(mount.is_unpublished_dir_file(entry_b.ino));

    backing
        .rename_entry_in_backing(
            &thread,
            ROOT_INODE,
            b"local_b.txt",
            ROOT_INODE,
            b"local_b_new.txt",
            0,
        )
        .unwrap();
    let (looked_b, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"local_b_new.txt")
        .unwrap()
        .expect("renamed dir-lease file found");
    assert_eq!(looked_b.ino, entry_b.ino);
    backing.on_lookup_complete(&thread, looked_b.ino, looked_b.file_kind);

    backing.on_entry_renamed(
        ROOT_INODE,
        b"local_b.txt",
        ROOT_INODE,
        b"local_b_new.txt",
        entry_b.ino,
        None,
        false,
    );
    backing.on_inode_free_with_thread(
        &thread,
        entry_b.ino,
        h2,
        VOLUME_FILE_KIND,
        entry_b.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry_b.ino, entry_b.ino, entry_b.backend_id);

    // Subcase C: created under dir lease, explicitly flushed first, then rename +
    // discarded lookup.
    let h3 = Handle::<Inode>::from_raw_parts(3, 1);
    let entry_c = create_live_regular(&backing, &thread, b"local_c.txt", h3);
    assert!(mount.is_unpublished_dir_file(entry_c.ino));
    mount.flush_dir_batch(ROOT_INODE).unwrap();
    assert!(!mount.is_unpublished_dir_file(entry_c.ino));

    backing
        .rename_entry_in_backing(
            &thread,
            ROOT_INODE,
            b"local_c.txt",
            ROOT_INODE,
            b"local_c_new.txt",
            0,
        )
        .unwrap();
    let (looked_c, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"local_c_new.txt")
        .unwrap()
        .expect("flushed dir-lease file found under new name");
    assert_eq!(looked_c.ino, entry_c.ino);
    backing.on_lookup_complete(&thread, looked_c.ino, looked_c.file_kind);

    backing.on_entry_renamed(
        ROOT_INODE,
        b"local_c.txt",
        ROOT_INODE,
        b"local_c_new.txt",
        entry_c.ino,
        None,
        false,
    );
    backing.on_inode_free_with_thread(
        &thread,
        entry_c.ino,
        h3,
        VOLUME_FILE_KIND,
        entry_c.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry_c.ino, entry_c.ino, entry_c.backend_id);
}

#[test]
fn on_entry_renamed_recovers_live_owner_when_record_cleared_by_evicted_race_inode() {
    let UnitBackingFixture {
        state,
        backing,
        quiescence,
        fs,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h1 = Handle::<Inode>::from_raw_parts(100, 1);

    let entry = create_live_regular(&backing, &thread, b"old.txt", h1);
    backing
        .rename_entry_in_backing(&thread, ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", 0)
        .unwrap();

    // A racing lookup materializes a second inode `h2` for the moved volume inode and
    // is evicted before `on_entry_renamed` runs, removing `entry_meta[ino]` while `h1`
    // remains the sole registered handle in `live_vol_inodes`.
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"new.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    let h2 = commit_lookup(&backing, &thread, &fs, &looked);
    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h2,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert!(
        !state
            .table
            .read()
            .unwrap()
            .entry_meta
            .contains_key(&entry.ino)
    );

    backing.on_entry_renamed(
        ROOT_INODE, b"old.txt", ROOT_INODE, b"new.txt", entry.ino, None, false,
    );
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .entry_meta
            .get(&entry.ino)
            .and_then(|m| m.inode),
        Some(h1)
    );

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h1,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
}

#[test]
fn lookup_after_revalidate_purge_hands_owner_to_new_inode_and_old_free_preserves_it() {
    let UnitBackingFixture {
        transport,
        state,
        backing,
        quiescence,
        fs,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h_old = Handle::<Inode>::from_raw_parts(100, 1);

    let entry = create_live_regular(&backing, &thread, b"reval.txt", h_old);

    // Simulate another mount modifying the same volume inode in place.
    transport.mutate_attr(entry.ino, |a| {
        a.size = 64;
        a.mtime_unix_ms += 10;
    });
    assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    // Kernel purges the dentry while `h_old` is still held open, then re-looks up
    // and materializes `h_new`.
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"reval.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    assert_eq!(looked.size, 64);
    let h_new = commit_lookup(&backing, &thread, &fs, &looked);
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .entry_meta
            .get(&entry.ino)
            .and_then(|m| m.inode),
        Some(h_new)
    );

    // Freeing the purged `h_old` must not disturb `h_new`'s record or backend maps.
    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h_old,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    {
        let guard = state.table.read().unwrap();
        let meta = guard
            .entry_meta
            .get(&entry.ino)
            .expect("new owner record preserved");
        assert_eq!(meta.inode, Some(h_new));
        assert_eq!(meta.attr.size, 64);
        assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
        assert_eq!(
            guard.backend_to_vol.get(&entry.backend_id),
            Some(&entry.ino)
        );
        assert_eq!(
            guard.vol_to_backend.get(&entry.ino),
            Some(&entry.backend_id)
        );
    }
    assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    // Freeing `h_new` cleans everything up.
    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h_new,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
}

#[test]
fn lookup_of_unchanged_entry_keeps_owner() {
    let UnitBackingFixture {
        state,
        backing,
        quiescence,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h1 = Handle::<Inode>::from_raw_parts(1, 1);

    let entry = create_live_regular(&backing, &thread, b"same.txt", h1);
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"same.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
    assert_eq!(
        state
            .table
            .read()
            .unwrap()
            .entry_meta
            .get(&entry.ino)
            .and_then(|m| m.inode),
        Some(h1)
    );

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h1,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, entry.backend_id);
}

#[test]
fn lookup_after_remote_attr_change_refreshes_attrs_and_keeps_owner() {
    let UnitBackingFixture {
        transport,
        state,
        backing,
        quiescence,
        fs,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h1 = Handle::<Inode>::from_raw_parts(100, 1);

    let entry = create_live_regular(&backing, &thread, b"remote.txt", h1);
    transport.mutate_attr(entry.ino, |a| {
        a.size = 42;
        a.mode = 0o600;
        a.mtime_unix_ms += 25;
    });

    // Discarded lookup (no `register_or_get_inode`) after another mount changed attrs
    // must leave the live `entry_meta` record untouched so `revalidate` still sees the
    // remote change and triggers a refresh on the next walk.
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"remote.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    assert_eq!(looked.size, 42);
    backing.on_lookup_complete(&thread, looked.ino, looked.file_kind);
    {
        let guard = state.table.read().unwrap();
        let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
        assert_eq!(meta.inode, Some(h1));
        assert_eq!(meta.attr.size, 0);
        assert_eq!(meta.attr.mode, 0o644);
        assert!(guard.pending_lookups.is_empty());
    }
    assert!(
        backing.revalidate(&thread, entry.ino) == Revalidated::Stale,
        "revalidate must still return false after a discarded lookup with changed attrs"
    );

    // Next walk accepts the lookup and refreshes `entry_meta` under `h2`.
    let (looked2, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"remote.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked2.size, 42);
    let h2 = commit_lookup(&backing, &thread, &fs, &looked2);
    {
        let guard = state.table.read().unwrap();
        let meta = guard.entry_meta.get(&entry.ino).expect("entry_meta live");
        assert_eq!(meta.inode, Some(h2));
        assert_eq!(meta.attr.size, 42);
        assert_eq!(meta.attr.mode, 0o600);
        assert!(guard.pending_lookups.is_empty());
    }
    assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h1,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );
    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h2,
        VOLUME_FILE_KIND,
        looked2.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, looked2.backend_id);
}

#[test]
fn lookup_after_revalidate_purge_survives_old_free_before_materialized_for_regular_file() {
    let UnitBackingFixture {
        transport,
        state,
        backing,
        quiescence,
        fs,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h_old = Handle::<Inode>::from_raw_parts(100, 1);

    let entry = create_live_regular(&backing, &thread, b"reval_reg.txt", h_old);

    transport.mutate_attr(entry.ino, |a| {
        a.size = 64;
        a.mtime_unix_ms += 10;
    });
    assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    // Kernel purges the stale dentry (`h_old` stays pinned), performs the backing
    // lookup, then `h_old`'s last pin drops BEFORE `register_or_get_inode(h_new)`.
    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"reval_reg.txt")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    assert_eq!(looked.size, 64);

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h_old,
        VOLUME_FILE_KIND,
        entry.backend_id,
        1,
    );

    let h_new = commit_lookup(&backing, &thread, &fs, &looked);

    {
        let guard = state.table.read().unwrap();
        let meta = guard
            .entry_meta
            .get(&entry.ino)
            .expect("entry_meta must exist for newly materialized regular file");
        assert_eq!(meta.inode, Some(h_new));
        assert_eq!(meta.vol_ino, entry.ino);
        assert_eq!(meta.attr.size, 64);
        assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
        assert_eq!(guard.vol_to_vfs.get(&entry.ino), Some(&vec![entry.ino]));
        let live = guard
            .live_vol_inodes
            .get(&entry.ino)
            .expect("live_vol_inodes must contain h_new");
        assert_eq!(live.len(), 1);
        assert!(live.contains_key(&h_new));
        assert_eq!(
            guard.backend_to_vol.get(&looked.backend_id),
            Some(&entry.ino),
            "backend_to_vol must resolve h_new's backend_id"
        );
        assert_eq!(
            guard.vol_to_backend.get(&entry.ino),
            Some(&looked.backend_id),
            "vol_to_backend must map vol_ino to h_new's backend_id"
        );
    }
    assert_eq!(state.resolve_backend_id(looked.backend_id), Some(entry.ino));
    assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    backing.on_inode_free_with_thread(
        &thread,
        entry.ino,
        h_new,
        VOLUME_FILE_KIND,
        looked.backend_id,
        1,
    );
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, looked.backend_id);
}

#[test]
fn revalidate_does_not_answer_fresh_over_a_record_changed_while_its_lookup_was_out() {
    let UnitBackingFixture {
        transport,
        state,
        backing,
        quiescence,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let entry = create_live_dir(
        &backing,
        &thread,
        b"d",
        Handle::<Inode>::from_raw_parts(100, 1),
    );
    let ino = entry.ino;
    let record = |state: &VolumeFsState| {
        let guard = state.table.read().unwrap();
        guard.entry_meta.get(&ino).unwrap().attr.clone()
    };

    // Another mount changed the directory, so the lookup's answer differs from the record;
    // while that answer is on its way, this mount's own `chmod 700` completes.
    transport.mutate_attr(ino, |a| a.mtime_unix_ms += 10);
    let (server, mount_state) = (Arc::clone(&transport), Arc::clone(&state));
    transport.after_next_lookup(move || {
        let mut chmodded = None;
        server.mutate_attr(ino, |a| {
            a.mode = 0o700;
            a.mtime_unix_ms += 1;
            chmodded = Some(a.clone());
        });
        mount_state.update_cached_attr_for_vol_ino(ino, &chmodded.unwrap());
    });
    assert_eq!(backing.revalidate(&thread, ino), Revalidated::Valid);
    assert_eq!(record(&state).mode, 0o700);
    assert_eq!(backing.revalidate(&thread, ino), Revalidated::Valid);

    // Removed while the lookup was out: there is nothing left to keep.
    transport.mutate_attr(ino, |a| a.mtime_unix_ms += 10);
    let mount_state = Arc::clone(&state);
    transport.after_next_lookup(move || {
        mount_state.table.write().unwrap().entry_meta.remove(&ino);
    });
    assert_eq!(backing.revalidate(&thread, ino), Revalidated::Stale);
}

#[test]
fn lookup_after_revalidate_purge_survives_old_free_before_materialized_for_directory() {
    let UnitBackingFixture {
        transport,
        state,
        backing,
        quiescence,
        fs,
        ..
    } = make_unit_backing();
    let thread = quiescence.register();
    let h_old = Handle::<Inode>::from_raw_parts(100, 1);

    let entry = create_live_dir(&backing, &thread, b"reval_dir", h_old);

    // An attribute change does not make a directory stale: the kernel gets the new values.
    transport.mutate_attr(entry.ino, |a| {
        a.mtime_unix_ms += 10;
        a.nlink += 1;
        a.mode = 0o700;
    });
    let Revalidated::Fresh(attrs) = backing.revalidate(&thread, entry.ino) else {
        panic!("a directory whose attributes changed must come back fresh");
    };
    assert_eq!((attrs.mode, attrs.nlink), (0o700, 3));
    assert_eq!(attrs.mtime_ns, attrs.ctime_ns);
    assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Valid);
    // A lookup that fails does.
    transport.fail_next_lookup_of(entry.ino);
    assert_eq!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    let (looked, _) = backing
        .lookup_with_thread(&thread, ROOT_INODE, b"reval_dir")
        .unwrap()
        .unwrap();
    assert_eq!(looked.ino, entry.ino);
    assert_eq!(looked.backend_id, 0);

    backing.on_inode_free_with_thread(&thread, entry.ino, h_old, FsFileKind::DIRECTORY, 0, 2);

    let h_new = commit_lookup(&backing, &thread, &fs, &looked);

    {
        let guard = state.table.read().unwrap();
        let meta = guard
            .entry_meta
            .get(&entry.ino)
            .expect("entry_meta must exist for newly materialized directory");
        assert_eq!(meta.inode, Some(h_new));
        assert_eq!(meta.vol_ino, entry.ino);
        assert_eq!(guard.vfs_to_vol.get(&entry.ino), Some(&entry.ino));
        assert_eq!(guard.vol_to_vfs.get(&entry.ino), Some(&vec![entry.ino]));
        let live = guard
            .live_vol_inodes
            .get(&entry.ino)
            .expect("live_vol_inodes must contain h_new");
        assert_eq!(live.len(), 1);
        assert!(live.contains_key(&h_new));
    }
    assert_ne!(backing.revalidate(&thread, entry.ino), Revalidated::Stale);

    backing.on_inode_free_with_thread(&thread, entry.ino, h_new, FsFileKind::DIRECTORY, 0, 2);
    assert_no_bookkeeping_for(&state, entry.ino, entry.ino, 0);
}
