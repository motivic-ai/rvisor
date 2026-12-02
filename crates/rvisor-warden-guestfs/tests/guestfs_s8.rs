#![forbid(unsafe_code)]

//! Compatibility and integration tests for Package S8 (`rvisor-warden-guestfs`).
//!
//! Mounts [`GuestFs`] onto [`rvisor_kernel_fs::Vfs`] at `/run/rvisor`, drives every
//! file via `Vfs` open/read/write/lseek/pread/poll/readdir/stat/close, and parses the
//! exact wire bytes produced by `GuestFs` through `rvisor-guest`'s real parsers.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Barrier, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use rvisor_guest::HoldRequest as GuestHoldRequest;
use rvisor_guest::events::Events as GuestEvents;
use rvisor_guest::maintenance::{
    MaintenanceKind as GuestMaintenanceKind, parse_maintenance as guest_parse_maintenance,
};
use rvisor_guest::meta::{
    SandboxInfo as GuestSandboxInfo, parse_job_id as guest_parse_job_id,
    parse_job_tier as guest_parse_job_tier,
};
use rvisor_guest::transaction::{
    ForkRequest as GuestForkRequest, Role as GuestRole, SnapshotRequest as GuestSnapshotRequest,
    TransactionResult as GuestTransactionResult,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SIGKILL, SIGSTOP, SIGTERM, SIGUSR1, SIGUSR2, SigSet};
use rvisor_kernel_core::kind::{FsContext, ThreadGroup};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host, with_scoped_host};
use rvisor_kernel_fs::{
    FdTable, MemFs, MountFlags, OpenFlags, PollEvents, ReadinessListener, S_ALLPERMS, S_IFDIR,
    S_IFMT, S_IFREG, SeekFrom, Vfs,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{TaskHandleSet, TaskTables};
use rvisor_protocol::{JobId, JobTier};
use rvisor_warden_guestfs::{
    DEFAULT_MOUNT_PATH, EventKey, FnTxBackend, GuestFs, GuestFsConfig, GuestSignalSink, Lifetime,
    MaintenanceKind, TxOutcome, TxRequest, TxResponse, TxSubmission, format_job_tier,
    with_calling_thread_group, with_calling_uid,
};

// ---------------------------------------------------------------------------
// 100% safe Rule-H1 controllable-clock TestHost (`#![forbid(unsafe_code)]`)
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct ControllableTestHost {
    next_id: AtomicU64,
    monotonic_ns: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
}

impl ControllableTestHost {
    fn new(initial_monotonic_ns: u64) -> Self {
        Self {
            next_id: AtomicU64::new(1),
            monotonic_ns: AtomicU64::new(initial_monotonic_ns),
            regions: Mutex::new(HashMap::new()),
        }
    }

    fn set_monotonic_ns(&self, ns: u64) {
        self.monotonic_ns.store(ns, Ordering::Release);
    }

    fn advance_ms(&self, ms: u64) -> u64 {
        let delta = ms.saturating_mul(1_000_000);
        self.monotonic_ns.fetch_add(delta, Ordering::AcqRel) + delta
    }
}

impl Host for ControllableTestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(17).wrapping_add(3);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.monotonic_ns.load(Ordering::Acquire)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn global_test_host() -> &'static ControllableTestHost {
    static HOST: OnceLock<ControllableTestHost> = OnceLock::new();
    let h = HOST.get_or_init(|| ControllableTestHost::new(1_000_000_000));
    let _ = init_host(h);
    h
}

struct MountedGuestFs {
    domain: Arc<QuiescenceDomain>,
    vfs: Arc<Vfs>,
    _root_mem: MemFs,
    thread: RegisteredThread,
    ctx: Handle<FsContext>,
    fds: Arc<FdTable>,
    guestfs: Arc<GuestFs>,
}

impl MountedGuestFs {
    fn new(config: GuestFsConfig) -> Self {
        let _ = global_test_host();
        let domain = QuiescenceDomain::new();
        let thread = domain.register();
        let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        vfs.mkdir(&thread, ctx, b"/run", 0o755).unwrap();
        vfs.mkdir(&thread, ctx, DEFAULT_MOUNT_PATH, 0o755).unwrap();

        let (guestfs, _mount) = GuestFs::mount_default(&vfs, &thread, ctx, config).unwrap();
        let fds = FdTable::with_default_limit();
        Self {
            domain,
            vfs,
            _root_mem: root_mem,
            thread,
            ctx,
            fds,
            guestfs,
        }
    }

    fn read_all_fd(&self, fd: u32) -> String {
        let mut out = Vec::new();
        let mut chunk = [0u8; 64];
        loop {
            let n = self
                .vfs
                .read(&self.thread, &self.fds, fd, &mut chunk)
                .unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(out).expect("guestfs output is valid UTF-8")
    }

    fn read_path(&self, path: &[u8]) -> String {
        let fd = self
            .vfs
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                path,
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        let text = self.read_all_fd(fd);
        self.vfs.close(&self.thread, &self.fds, fd).unwrap();
        text
    }
}

impl Drop for MountedGuestFs {
    fn drop(&mut self) {
        self.vfs.close_all_fds(&self.thread, &self.fds);
        self.vfs.unpin_fs_context(&self.thread, self.ctx);
    }
}

struct RecordingListener {
    events: AtomicU32,
    calls: AtomicUsize,
}

impl ReadinessListener for RecordingListener {
    fn on_ready(&self, events: PollEvents) {
        self.events.fetch_or(events.bits(), Ordering::AcqRel);
        self.calls.fetch_add(1, Ordering::AcqRel);
    }
}

// ---------------------------------------------------------------------------
// 1. `/run/rvisor/events`: counters, POLLPRI|POLLERR edge delivery, EOF rules
// ---------------------------------------------------------------------------

#[test]
fn events_counters_pollpri_pollerr_edge_delivery_and_eof_semantics() {
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 10),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let ev_fd1 = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let ev_fd2 = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/events",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();

    // Freshly opened FD sees current generation -> no pending POLLPRI|POLLERR edge.
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd1).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd2).unwrap(),
        PollEvents::EMPTY
    );

    // Deterministic initial wire output parses cleanly through `rvisor-guest`.
    let initial = fx.read_all_fd(ev_fd1);
    assert_eq!(initial, "cloned 0\nresumed 0\nmaintenance 0\n");
    let parsed0 = GuestEvents::parse(&initial, Path::new("/run/rvisor/events")).unwrap();
    assert_eq!(parsed0.cloned(), 0);
    assert_eq!(parsed0.resumed(), 0);
    assert_eq!(parsed0.maintenance(), 0);

    // Subscribe a readiness listener and verify AttrNotifier delivers POLLPRI|POLLERR.
    let listener = Arc::new(RecordingListener {
        events: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let token = fx
        .vfs
        .register_waiter(
            &fx.thread,
            &fx.fds,
            ev_fd1,
            Arc::clone(&listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    // Clone restore occurs BEFORE tasks re-enter `poll` -> edge MUST be immediately delivered!
    assert_eq!(fx.guestfs.record_clone(), 1);
    assert_eq!(listener.calls.load(Ordering::Acquire), 1);
    assert_eq!(
        PollEvents(listener.events.load(Ordering::Acquire)),
        PollEvents::PRI | PollEvents::ERR
    );
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd1).unwrap(),
        PollEvents::PRI | PollEvents::ERR
    );
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd2).unwrap(),
        PollEvents::PRI | PollEvents::ERR
    );

    // Multi-chunk read from offset 0: refresh happens on offset 0, NOT on continuation or EOF!
    assert_eq!(
        fx.vfs
            .lseek(&fx.thread, &fx.fds, ev_fd1, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let mut small = [0u8; 4];
    let n0 = fx
        .vfs
        .read(&fx.thread, &fx.fds, ev_fd1, &mut small)
        .unwrap();
    assert_eq!(&small[..n0], b"clon");
    // Offset-0 read cleared ev_fd1's pending edge, while ev_fd2 STILL has its pending edge!
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd1).unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd2).unwrap(),
        PollEvents::PRI | PollEvents::ERR
    );

    // Bump `resumed` while ev_fd1 is mid-read (between offset-0 read and EOF read!).
    let seq_before = fx.guestfs.events_notifier().sequence();
    let g_clone = Arc::clone(&fx.guestfs);
    let bumper = thread::spawn(move || g_clone.record_resume());
    let new_seq = fx
        .guestfs
        .events_notifier()
        .wait_since(seq_before, Some(Duration::from_secs(2)))
        .expect("events notifier must wake wait_since");
    assert_eq!(bumper.join().unwrap(), 1);
    assert!(new_seq > seq_before);

    // Finish reading remaining bytes + trailing EOF read on ev_fd1.
    let mut assembled = small[..n0].to_vec();
    loop {
        let n = fx
            .vfs
            .read(&fx.thread, &fx.fds, ev_fd1, &mut small)
            .unwrap();
        if n == 0 {
            break;
        }
        assembled.extend_from_slice(&small[..n]);
    }
    // Continuation chunks come from the untorn offset-0 snapshot (`resumed 0`).
    assert_eq!(assembled, b"cloned 1\nresumed 0\nmaintenance 0\n");
    // Extra EOF read, EOF pread, and 0-byte read at offset 0 MUST NOT clear the new `resumed` edge!
    assert_eq!(
        fx.vfs
            .read(&fx.thread, &fx.fds, ev_fd1, &mut small)
            .unwrap(),
        0
    );
    assert_eq!(
        fx.vfs
            .pread(&fx.thread, &fx.fds, ev_fd1, 1024, &mut small)
            .unwrap(),
        0
    );
    assert_eq!(
        fx.vfs
            .pread(&fx.thread, &fx.fds, ev_fd1, 0, &mut [])
            .unwrap(),
        0
    );
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd1).unwrap(),
        PollEvents::PRI | PollEvents::ERR
    );

    // `pread` at offset 0 refreshes ev_fd1 and clears the edge!
    let mut full = [0u8; 128];
    let n = fx
        .vfs
        .pread(&fx.thread, &fx.fds, ev_fd1, 0, &mut full)
        .unwrap();
    let text = core::str::from_utf8(&full[..n]).unwrap();
    assert_eq!(text, "cloned 1\nresumed 1\nmaintenance 0\n");
    let parsed1 = GuestEvents::parse(text, Path::new("/run/rvisor/events")).unwrap();
    let delta = parsed1.diff(&parsed0);
    assert_eq!(delta.cloned_delta(), 1);
    assert_eq!(delta.resumed_delta(), 1);
    assert_eq!(delta.maintenance_delta(), 0);
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, ev_fd1).unwrap(),
        PollEvents::EMPTY
    );

    // Cleanly unregister waiter and close both FDs -> zero leaked per-open state.
    fx.vfs
        .unregister_waiter(&fx.thread, &fx.fds, ev_fd1, token)
        .unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, ev_fd1).unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, ev_fd2).unwrap();
    assert_eq!(fx.guestfs.active_events_open_count(), 0);
    assert_eq!(fx.vfs.attr_store().active_open_count(), 0);
}

// ---------------------------------------------------------------------------
// 2. `/run/rvisor/maintenance`: dynamic Rule-H1 clock countdown & expiration
// ---------------------------------------------------------------------------

#[test]
fn maintenance_dynamic_remaining_ms_via_host_clock_and_expiration() {
    static MAINT_HOST: OnceLock<ControllableTestHost> = OnceLock::new();
    let clock = MAINT_HOST.get_or_init(|| ControllableTestHost::new(10_000_000_000));
    clock.set_monotonic_ns(10_000_000_000); // t = 10s

    with_scoped_host(clock, || {
        let fx = MountedGuestFs::new(GuestFsConfig::new(
            JobId::new(2, 55),
            "ubuntu-slim",
            "us-west-2",
            JobTier::Spot,
        ));

        // Empty initially.
        let empty = fx.read_path(b"/run/rvisor/maintenance");
        assert!(empty.is_empty());
        assert!(
            guest_parse_maintenance(&empty, Path::new("/run/rvisor/maintenance"))
                .unwrap()
                .is_empty()
        );

        // Invalid event ID rejected with EINVAL.
        assert_eq!(
            fx.guestfs
                .publish_maintenance("bad id", MaintenanceKind::Migrate, 20_000_000_000)
                .unwrap_err(),
            Errno::EINVAL
        );

        // Publish multiple simultaneous events (`migrate` + `renumber` + `pause` + `terminate`).
        assert_eq!(
            fx.guestfs
                .publish_maintenance("m-1", MaintenanceKind::Migrate, 25_000_000_000)
                .unwrap(),
            1
        );
        assert_eq!(
            fx.guestfs
                .publish_maintenance("m-2", MaintenanceKind::Renumber, 70_000_000_000)
                .unwrap(),
            2
        );
        assert_eq!(
            fx.guestfs
                .publish_maintenance("m-3", MaintenanceKind::Pause, 30_000_000_000)
                .unwrap(),
            3
        );
        assert_eq!(
            fx.guestfs
                .publish_maintenance("m-4", MaintenanceKind::Terminate, 40_000_000_000)
                .unwrap(),
            4
        );

        // Verify `events` counter bumped to 4.
        let ev_text = fx.read_path(b"/run/rvisor/events");
        let parsed_ev = GuestEvents::parse(&ev_text, Path::new("/run/rvisor/events")).unwrap();
        assert_eq!(parsed_ev.maintenance(), 4);

        let fd = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/maintenance",
                OpenFlags::RDONLY,
                0,
            )
            .unwrap();
        let raw1 = fx.read_all_fd(fd);
        let list1 = guest_parse_maintenance(&raw1, Path::new("/run/rvisor/maintenance")).unwrap();
        assert_eq!(list1.len(), 4);
        assert_eq!(list1[0].id, "m-1");
        assert_eq!(list1[0].kind, GuestMaintenanceKind::Migrate);
        assert_eq!(list1[0].remaining_ms, 15_000);
        assert_eq!(list1[1].id, "m-2");
        assert_eq!(list1[1].kind, GuestMaintenanceKind::Renumber);
        assert_eq!(list1[1].remaining_ms, 60_000);
        assert_eq!(list1[2].id, "m-3");
        assert_eq!(list1[2].kind, GuestMaintenanceKind::Pause);
        assert_eq!(list1[2].remaining_ms, 20_000);
        assert_eq!(list1[3].id, "m-4");
        assert_eq!(list1[3].kind, GuestMaintenanceKind::Terminate);
        assert_eq!(list1[3].remaining_ms, 30_000);

        // Advance host monotonic clock by 5,000 ms -> remaining_ms decreases dynamically!
        clock.advance_ms(5_000);
        fx.vfs
            .lseek(&fx.thread, &fx.fds, fd, SeekFrom::Start(0))
            .unwrap();
        let raw2 = fx.read_all_fd(fd);
        let list2 = guest_parse_maintenance(&raw2, Path::new("/run/rvisor/maintenance")).unwrap();
        assert_eq!(list2[0].remaining_ms, 10_000);
        assert_eq!(list2[1].remaining_ms, 55_000);
        assert_eq!(list2[2].remaining_ms, 15_000);
        assert_eq!(list2[3].remaining_ms, 25_000);

        // Advance host clock past m-1 (25s) and m-3 (30s) -> both expired and pruned!
        clock.set_monotonic_ns(30_000_000_000);
        fx.vfs
            .lseek(&fx.thread, &fx.fds, fd, SeekFrom::Start(0))
            .unwrap();
        let raw3 = fx.read_all_fd(fd);
        let list3 = guest_parse_maintenance(&raw3, Path::new("/run/rvisor/maintenance")).unwrap();
        assert_eq!(list3.len(), 2);
        assert_eq!(list3[0].id, "m-2");
        assert_eq!(list3[0].remaining_ms, 40_000);
        assert_eq!(list3[1].id, "m-4");
        assert_eq!(list3[1].remaining_ms, 10_000);

        // Clear remaining events -> file becomes empty.
        assert!(fx.guestfs.clear_maintenance("m-2"));
        assert!(fx.guestfs.clear_maintenance("m-4"));
        assert!(!fx.guestfs.clear_maintenance("m-4"));
        fx.vfs
            .lseek(&fx.thread, &fx.fds, fd, SeekFrom::Start(0))
            .unwrap();
        assert!(fx.read_all_fd(fd).is_empty());

        fx.vfs.close(&fx.thread, &fx.fds, fd).unwrap();
    });
}

// ---------------------------------------------------------------------------
// 3. `/run/rvisor/hold`: open-FD scoping, `ack`, `dup`, and auto-release
// ---------------------------------------------------------------------------

#[test]
fn hold_registration_ack_dup_and_auto_release_on_close() {
    static HOLD_HOST: OnceLock<ControllableTestHost> = OnceLock::new();
    let clock = HOLD_HOST.get_or_init(|| ControllableTestHost::new(100_000_000_000));
    clock.set_monotonic_ns(100_000_000_000); // t = 100s

    with_scoped_host(clock, || {
        let fx = MountedGuestFs::new(GuestFsConfig::new(
            JobId::new(3, 77),
            "ubuntu-slim",
            "us-east-1",
            JobTier::Spot,
        ));

        // Publish active maintenance notices: migrate (+30s) and tight terminate (+2s).
        fx.guestfs
            .publish_maintenance("evt-mig", MaintenanceKind::Migrate, 130_000_000_000)
            .unwrap();
        fx.guestfs
            .publish_maintenance("evt-term", MaintenanceKind::Terminate, 102_000_000_000)
            .unwrap();

        let h1 = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/hold",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        let h2 = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/hold",
                OpenFlags::WRONLY,
                0,
            )
            .unwrap();
        let h3 = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/hold",
                OpenFlags::WRONLY,
                0,
            )
            .unwrap();

        // Validation: ack before registering a hold, unknown kind, bad ms, or empty write -> EINVAL.
        assert_eq!(
            fx.vfs
                .write(&fx.thread, &fx.fds, h1, b"ack evt-mig\n")
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            fx.vfs
                .write(&fx.thread, &fx.fds, h1, b"unknown 1000\n")
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            fx.vfs
                .write(&fx.thread, &fx.fds, h1, b"migrate notanumber\n")
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            fx.vfs.write(&fx.thread, &fx.fds, h1, b"   \n").unwrap_err(),
            Errno::EINVAL
        );

        // Register holds using the exact wire format of `rvisor_guest::HoldRequest`.
        let req1 =
            GuestHoldRequest::for_kind(GuestMaintenanceKind::Migrate, Duration::from_secs(5));
        let wire1 = format!("{} {}\n", req1.event_kind, req1.max_ms);
        assert_eq!(wire1, "migrate 5000\n");
        fx.vfs
            .write(&fx.thread, &fx.fds, h1, wire1.as_bytes())
            .unwrap();
        fx.vfs
            .write(&fx.thread, &fx.fds, h2, b"migrate 12000\n")
            .unwrap();
        fx.vfs
            .write(&fx.thread, &fx.fds, h3, b"terminate 10000\n")
            .unwrap();

        assert_eq!(
            fx.guestfs.active_holds_for(MaintenanceKind::Migrate).len(),
            2
        );
        assert_eq!(
            fx.guestfs
                .active_holds_for(MaintenanceKind::Terminate)
                .len(),
            1
        );
        assert!(!fx.guestfs.all_holds_acked("evt-mig"));
        assert!(!fx.guestfs.all_holds_acked("evt-term"));
        assert_eq!(
            fx.guestfs.max_hold_deadline_ns(MaintenanceKind::Migrate),
            Some(112_000_000_000) // published (100s) + max(5s, 12s) = 112s
        );
        // Terminate hold requested 10s, but event deadline is +2s -> capped at 102s!
        assert_eq!(
            fx.guestfs.max_hold_deadline_ns(MaintenanceKind::Terminate),
            Some(102_000_000_000)
        );

        // Ack `evt-mig` on h1 -> still waiting on h2!
        fx.vfs
            .write(&fx.thread, &fx.fds, h1, b"ack evt-mig\n")
            .unwrap();
        assert!(!fx.guestfs.all_holds_acked("evt-mig"));
        assert_eq!(fx.read_all_fd(h1), "migrate 5000\nack evt-mig\n");

        // Dup h2 -> closing h2 alone does NOT release the hold while h2_dup stays open!
        let h2_dup = fx.vfs.dup(&fx.thread, &fx.fds, h2).unwrap();
        fx.vfs.close(&fx.thread, &fx.fds, h2).unwrap();
        assert_eq!(
            fx.guestfs.active_holds_for(MaintenanceKind::Migrate).len(),
            2
        );
        assert!(!fx.guestfs.all_holds_acked("evt-mig"));

        // Closing h2_dup releases h2's hold automatically (simulating process death)!
        fx.vfs.close(&fx.thread, &fx.fds, h2_dup).unwrap();
        assert_eq!(
            fx.guestfs.active_holds_for(MaintenanceKind::Migrate).len(),
            1
        );
        assert!(fx.guestfs.all_holds_acked("evt-mig"));
        assert_eq!(
            fx.guestfs.max_hold_deadline_ns(MaintenanceKind::Migrate),
            None
        );

        // Simulate process exit closing all remaining FDs -> all holds released cleanly!
        fx.vfs.close_all_fds(&fx.thread, &fx.fds);
        assert_eq!(fx.guestfs.active_hold_count(), 0);
        assert!(fx.guestfs.all_holds_acked("evt-term"));
        assert_eq!(
            fx.guestfs.max_hold_deadline_ns(MaintenanceKind::Terminate),
            None
        );
    });
}

// ---------------------------------------------------------------------------
// 4. `/run/rvisor/meta/*`: job_id, template, region, tier & clone identity rewrite
// ---------------------------------------------------------------------------

#[test]
fn meta_files_wire_compatibility_and_atomic_clone_identity_rewrite() {
    let orig_job = JobId::new(7, 42);
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        orig_job,
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    // Read `/run/rvisor/meta` directory entries and assemble a real `rvisor_guest::SandboxInfo`!
    let dir_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/meta",
            OpenFlags::RDONLY | OpenFlags::DIRECTORY,
            0,
        )
        .unwrap();
    let entries = fx.vfs.readdir(&fx.thread, &fx.fds, dir_fd, 32).unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, dir_fd).unwrap();

    let mut meta_map = BTreeMap::new();
    for entry in entries {
        let name = core::str::from_utf8(&entry.name).unwrap();
        if name == "." || name == ".." {
            continue;
        }
        let path = format!("/run/rvisor/meta/{name}");
        let raw = fx.read_path(path.as_bytes());
        assert!(
            raw.ends_with('\n'),
            "meta file `{name}` must end with newline, got `{raw:?}`"
        );
        meta_map.insert(name.to_owned(), raw.trim().to_owned());
    }

    assert_eq!(meta_map.len(), 4);
    assert_eq!(meta_map.get("tier").map(String::as_str), Some("on-demand"));
    for tier in [JobTier::OnDemand, JobTier::Spot, JobTier::Batch] {
        assert_eq!(guest_parse_job_tier(format_job_tier(tier)), Some(tier));
    }

    let events = GuestEvents::parse(
        &fx.read_path(b"/run/rvisor/events"),
        Path::new("/run/rvisor/events"),
    )
    .unwrap();
    let maintenance = guest_parse_maintenance(
        &fx.read_path(b"/run/rvisor/maintenance"),
        Path::new("/run/rvisor/maintenance"),
    )
    .unwrap();
    let info = GuestSandboxInfo::new(meta_map, events, maintenance);

    assert_eq!(info.job_id.as_deref(), Some("job-003g00000000001a"));
    assert_eq!(info.parsed_job_id(), Some(orig_job));
    assert_eq!(info.template.as_deref(), Some("ubuntu-slim"));
    assert_eq!(info.region.as_deref(), Some("us-east-1"));
    assert_eq!(info.tier.as_deref(), Some("on-demand"));
    assert_eq!(info.job_tier(), Some(JobTier::OnDemand));
    assert_eq!(guest_parse_job_tier("general"), None);

    // Keep an open FD on `meta/job_id`, perform atomic clone identity rewrite, and re-read!
    let job_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/meta/job_id",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    assert_eq!(fx.read_all_fd(job_fd), "job-003g00000000001a\n");

    let cloned_job = JobId::new(11, 9001);
    fx.guestfs
        .apply_clone_identity(cloned_job, Some("eu-west-1".into()), Some(JobTier::Spot));

    fx.vfs
        .lseek(&fx.thread, &fx.fds, job_fd, SeekFrom::Start(0))
        .unwrap();
    let new_job_raw = fx.read_all_fd(job_fd);
    assert_eq!(new_job_raw, "job-005g0000000008s9\n");
    assert_eq!(guest_parse_job_id(new_job_raw.trim()), Some(cloned_job));
    fx.vfs.close(&fx.thread, &fx.fds, job_fd).unwrap();

    assert_eq!(fx.read_path(b"/run/rvisor/meta/region"), "eu-west-1\n");
    let new_tier_raw = fx.read_path(b"/run/rvisor/meta/tier");
    assert_eq!(new_tier_raw, "spot\n");
    assert_eq!(
        guest_parse_job_tier(new_tier_raw.trim()),
        Some(JobTier::Spot)
    );
}

// ---------------------------------------------------------------------------
// 5. `/run/rvisor/snapshot` & `/run/rvisor/fork`: single-shot EBUSY & clone resolution
// ---------------------------------------------------------------------------

#[test]
fn snapshot_and_fork_transactions_ebusy_and_parent_vs_clone_resolution() {
    let parent_job = JobId::new(4, 100);
    let clone_job = JobId::new(4, 200);

    // Part A: Synchronous `snapshot` transaction proving lock-drop during callback,
    // exact `rvisor-guest` wire round-trip, and single-use `EBUSY`.
    let fx_snap = MountedGuestFs::new(GuestFsConfig::new(
        parent_job,
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let entered_cb = Arc::new(Barrier::new(2));
    let release_cb = Arc::new(Barrier::new(2));
    let cb_calls = Arc::new(AtomicUsize::new(0));
    let b_enter = Arc::clone(&entered_cb);
    let b_release = Arc::clone(&release_cb);
    let cb_ctr = Arc::clone(&cb_calls);

    fx_snap
        .guestfs
        .set_tx_backend(FnTxBackend::new(move |sub: TxSubmission| {
            cb_ctr.fetch_add(1, Ordering::AcqRel);
            match &sub.request {
                TxRequest::Snapshot(req) => {
                    assert_eq!(req.mode.as_deref(), Some("durable"));
                    assert_eq!(req.options.get("label").map(String::as_str), Some("ckpt1"));
                }
                other => panic!("expected Snapshot request, got {other:?}"),
            }
            // Pause on barriers so a concurrent writer proves `AttrFileStore` mutex is NOT held!
            b_enter.wait();
            b_release.wait();
            Ok(TxOutcome::Ready(
                TxResponse::parent()
                    .with_snapshot_id("snap-42")
                    .with_manifest_digest("sha256:deadbeef")
                    .with_job_id(parent_job),
            ))
        }));

    let snap_fd = fx_snap
        .vfs
        .open(
            &fx_snap.thread,
            fx_snap.ctx,
            &fx_snap.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Reading before write returns 0 bytes; invalid writes return EINVAL without consuming slot.
    let mut probe = [0u8; 32];
    assert_eq!(
        fx_snap
            .vfs
            .read(&fx_snap.thread, &fx_snap.fds, snap_fd, &mut probe)
            .unwrap(),
        0
    );
    assert_eq!(
        fx_snap
            .vfs
            .write(&fx_snap.thread, &fx_snap.fds, snap_fd, b"action fork\n")
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(
        fx_snap
            .vfs
            .write(&fx_snap.thread, &fx_snap.fds, snap_fd, b"malformed\n")
            .unwrap_err(),
        Errno::EINVAL
    );
    assert_eq!(cb_calls.load(Ordering::Acquire), 0);

    // Exact wire payload generated by `rvisor_guest::SnapshotRequest`.
    let snap_wire = GuestSnapshotRequest::with_mode("durable")
        .option("label", "ckpt1")
        .format_wire()
        .unwrap();
    let dom_w = Arc::clone(&fx_snap.domain);
    let vfs_w = Arc::clone(&fx_snap.vfs);
    let fds_w = Arc::clone(&fx_snap.fds);
    let wire_bytes = snap_wire.into_bytes();
    let wire_len = wire_bytes.len();
    let writer = thread::spawn(move || {
        let rt = dom_w.register();
        vfs_w.write(&rt, &fds_w, snap_fd, &wire_bytes)
    });

    entered_cb.wait();
    // Concurrent write while backend is executing MUST return EBUSY immediately (no deadlock!).
    assert_eq!(
        fx_snap
            .vfs
            .write(&fx_snap.thread, &fx_snap.fds, snap_fd, b"action snapshot\n")
            .unwrap_err(),
        Errno::EBUSY
    );
    release_cb.wait();
    assert_eq!(writer.join().unwrap().unwrap(), wire_len);
    assert_eq!(cb_calls.load(Ordering::Acquire), 1);

    // Seek to 0 (matching `rvisor-guest`), read response, parse via `TransactionResult::parse`!
    assert_eq!(
        fx_snap
            .vfs
            .lseek(&fx_snap.thread, &fx_snap.fds, snap_fd, SeekFrom::Start(0))
            .unwrap(),
        0
    );
    let snap_resp = fx_snap.read_all_fd(snap_fd);
    let parsed_snap =
        GuestTransactionResult::parse(&snap_resp, Path::new("/run/rvisor/snapshot")).unwrap();
    assert_eq!(parsed_snap.role, GuestRole::Parent);
    assert!(parsed_snap.is_parent());
    assert_eq!(parsed_snap.snapshot_id.as_deref(), Some("snap-42"));
    assert_eq!(
        parsed_snap.manifest_digest.as_deref(),
        Some("sha256:deadbeef")
    );
    assert_eq!(
        parsed_snap
            .extra
            .get("job_id")
            .and_then(|s| guest_parse_job_id(s)),
        Some(parent_job)
    );

    // Seeking to 0 and re-reading returns the same result without re-executing; second write -> EBUSY!
    fx_snap
        .vfs
        .lseek(&fx_snap.thread, &fx_snap.fds, snap_fd, SeekFrom::Start(0))
        .unwrap();
    assert_eq!(fx_snap.read_all_fd(snap_fd), snap_resp);
    assert_eq!(
        fx_snap
            .vfs
            .write(&fx_snap.thread, &fx_snap.fds, snap_fd, b"action snapshot\n")
            .unwrap_err(),
        Errno::EBUSY
    );
    assert_eq!(cb_calls.load(Ordering::Acquire), 1);
    fx_snap
        .vfs
        .close(&fx_snap.thread, &fx_snap.fds, snap_fd)
        .unwrap();
    assert_eq!(fx_snap.guestfs.active_tx_entry_count(), 0);

    // Part B: Deferred `fork` transaction -> parent resolves as `parent`, clone resolves as `clone`!
    let fx_parent = MountedGuestFs::new(GuestFsConfig::new(
        parent_job,
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));
    let fx_clone = MountedGuestFs::new(GuestFsConfig::new(
        parent_job,
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let fork_wire = GuestForkRequest::new()
        .option("generation", "2")
        .format_wire()
        .unwrap();

    // Parent: submit pending fork transaction, test NONBLOCK -> EAGAIN, then block and complete as parent!
    let p_nb_fd = fx_parent
        .vfs
        .open(
            &fx_parent.thread,
            fx_parent.ctx,
            &fx_parent.fds,
            b"/run/rvisor/fork",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    fx_parent
        .vfs
        .write(
            &fx_parent.thread,
            &fx_parent.fds,
            p_nb_fd,
            fork_wire.as_bytes(),
        )
        .unwrap();
    assert_eq!(
        fx_parent
            .vfs
            .poll_readiness(&fx_parent.thread, &fx_parent.fds, p_nb_fd)
            .unwrap(),
        PollEvents::EMPTY
    );
    assert_eq!(
        fx_parent
            .vfs
            .read(&fx_parent.thread, &fx_parent.fds, p_nb_fd, &mut probe)
            .unwrap_err(),
        Errno::EAGAIN
    );
    assert_eq!(
        fx_parent
            .vfs
            .write(
                &fx_parent.thread,
                &fx_parent.fds,
                p_nb_fd,
                fork_wire.as_bytes()
            )
            .unwrap_err(),
        Errno::EBUSY
    );

    let p_pending = fx_parent.guestfs.pending_transactions();
    assert_eq!(p_pending.len(), 1);
    let p_tx_gen = p_pending[0].tx_gen;
    assert_eq!(p_pending[0].submitted_epoch, 0);

    assert!(
        fx_parent.guestfs.complete_transaction(
            p_tx_gen,
            TxResponse::parent()
                .with_snapshot_id("fork-snap-9")
                .with_job_id(parent_job)
        )
    );
    assert_eq!(
        fx_parent
            .vfs
            .poll_readiness(&fx_parent.thread, &fx_parent.fds, p_nb_fd)
            .unwrap(),
        PollEvents::IN
    );
    let p_resp = fx_parent.read_all_fd(p_nb_fd);
    let parsed_p = GuestTransactionResult::parse(&p_resp, Path::new("/run/rvisor/fork")).unwrap();
    assert!(parsed_p.is_parent());
    assert_eq!(parsed_p.snapshot_id.as_deref(), Some("fork-snap-9"));
    assert_eq!(
        parsed_p.extra.get("job_id").map(String::as_str),
        Some(parent_job.to_string().as_str())
    );
    fx_parent
        .vfs
        .close(&fx_parent.thread, &fx_parent.fds, p_nb_fd)
        .unwrap();

    // Clone: submit pending fork at epoch 0, verify strictly non-blocking EAGAIN inside FileOps::read,
    // wait offline on `tx_notifier()`, and resolve via `on_clone_restore`!
    let c_fd = fx_clone
        .vfs
        .open(
            &fx_clone.thread,
            fx_clone.ctx,
            &fx_clone.fds,
            b"/run/rvisor/fork",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    // Pre-write readiness MUST include IN | OUT so poll-gated reads observe immediate 0-byte EOF.
    assert_eq!(
        fx_clone
            .vfs
            .poll_readiness(&fx_clone.thread, &fx_clone.fds, c_fd)
            .unwrap(),
        PollEvents::IN | PollEvents::OUT
    );
    fx_clone
        .vfs
        .write(&fx_clone.thread, &fx_clone.fds, c_fd, fork_wire.as_bytes())
        .unwrap();

    // Pending read on a blocking (non-O_NONBLOCK) FD MUST still return EAGAIN immediately
    // without parking while holding an OnlinePin!
    assert_eq!(
        fx_clone
            .vfs
            .read(&fx_clone.thread, &fx_clone.fds, c_fd, &mut probe)
            .unwrap_err(),
        Errno::EAGAIN
    );

    // Same epoch (0) is fenced (move/upgrade does NOT resolve a pending fork as clone!).
    assert_eq!(
        fx_clone
            .guestfs
            .resolve_pending_fork_for_clone(clone_job, 0),
        0
    );

    let tx_seq_before = fx_clone.guestfs.tx_notifier().sequence();
    let dom_r = Arc::clone(&fx_clone.domain);
    let vfs_r = Arc::clone(&fx_clone.vfs);
    let fds_r = Arc::clone(&fx_clone.fds);
    let g_r = Arc::clone(&fx_clone.guestfs);
    let reader = thread::spawn(move || {
        let mut rt = dom_r.register();
        // Wait strictly offline on `tx_notifier()` (matching `rvisor-kernel-sys` interruptible wait).
        rt.while_offline(|| {
            g_r.tx_notifier()
                .wait_since(tx_seq_before, Some(Duration::from_secs(2)))
                .expect("tx_notifier must wake on clone resolution");
        });
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            let n = vfs_r.read(&rt, &fds_r, c_fd, &mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8(out).unwrap()
    });

    // Fire clone restore at epoch 1 -> wakes offline waiter via `tx_notifier()`!
    let (resolved, cloned_count) = fx_clone.guestfs.on_clone_restore(clone_job, 1, None, None);
    assert_eq!(resolved, 1);
    assert_eq!(cloned_count, 1);

    let c_resp = reader.join().unwrap();
    let parsed_c = GuestTransactionResult::parse(&c_resp, Path::new("/run/rvisor/fork")).unwrap();
    assert!(parsed_c.is_clone());
    assert_eq!(parsed_c.role, GuestRole::Clone);
    assert_eq!(
        parsed_c
            .extra
            .get("job_id")
            .and_then(|s| guest_parse_job_id(s)),
        Some(clone_job)
    );
    assert_eq!(parsed_c.extra.get("epoch").map(String::as_str), Some("1"));

    // Unwound/retried write on the restored clone FD MUST still fail with EBUSY!
    assert_eq!(
        fx_clone
            .vfs
            .write(&fx_clone.thread, &fx_clone.fds, c_fd, fork_wire.as_bytes())
            .unwrap_err(),
        Errno::EBUSY
    );
    // `meta/job_id` was atomically updated to `clone_job` too!
    assert_eq!(
        fx_clone.read_path(b"/run/rvisor/meta/job_id"),
        format!("{}\n", clone_job)
    );
    fx_clone
        .vfs
        .close(&fx_clone.thread, &fx_clone.fds, c_fd)
        .unwrap();
    assert_eq!(fx_clone.guestfs.active_tx_entry_count(), 0);
}

// ---------------------------------------------------------------------------
// 6. `/run/rvisor/signal`: per-ThreadGroup catchable signal, TaskTables delivery & execve clear
// ---------------------------------------------------------------------------

struct RecordingSignalSink {
    raised: Mutex<Vec<(Handle<ThreadGroup>, EventKey, i32)>>,
}

impl GuestSignalSink for RecordingSignalSink {
    fn raise_group_signal(&self, tg: Handle<ThreadGroup>, event: EventKey, signo: i32) {
        self.raised.lock().unwrap().push((tg, event, signo));
    }
}

#[test]
fn signal_registration_per_thread_group_delivery_execve_clear_and_uncatchable_rejection() {
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(5, 1),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let tasks = TaskTables::new(Arc::clone(&fx.domain)).unwrap();
    let init1 = tasks
        .spawn_init_process(&fx.thread, TaskHandleSet::default())
        .unwrap();
    let init2 = tasks
        .clone_process(
            init1.thread_group,
            false,
            SigSet::EMPTY,
            &fx.thread,
            TaskHandleSet::default(),
        )
        .unwrap();

    let sig_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/signal",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();

    // Uncatchable signals (SIGKILL/SIGSTOP) and malformed lines MUST fail with EINVAL.
    with_calling_thread_group(init1.thread_group, || {
        for bad in [
            b"cloned SIGKILL\n".as_slice(),
            b"cloned 9\n".as_slice(),
            b"resumed SIGSTOP\n".as_slice(),
            b"resumed 19\n".as_slice(),
            b"cloned 99\n".as_slice(),
            b"bogus SIGUSR1\n".as_slice(),
            b"cloned\n".as_slice(),
            b"   \n".as_slice(),
        ] {
            assert_eq!(
                fx.vfs.write(&fx.thread, &fx.fds, sig_fd, bad).unwrap_err(),
                Errno::EINVAL,
                "expected EINVAL for {:?}",
                core::str::from_utf8(bad)
            );
        }
        assert_eq!(
            fx.guestfs
                .register_event_signal(init1.thread_group, EventKey::Cloned, SIGKILL)
                .unwrap_err(),
            Errno::EINVAL
        );
        assert_eq!(
            fx.guestfs
                .register_event_signal(init1.thread_group, EventKey::Maintenance, SIGSTOP)
                .unwrap_err(),
            Errno::EINVAL
        );

        // Register catchable signals for tg1 via `/run/rvisor/signal`.
        fx.vfs
            .write(
                &fx.thread,
                &fx.fds,
                sig_fd,
                b"cloned SIGUSR1\nmaintenance 15\n",
            )
            .unwrap();
        assert_eq!(
            fx.read_all_fd(sig_fd),
            format!("cloned {SIGUSR1}\nmaintenance {SIGTERM}\n")
        );
    });

    // tg2 registers an independent signal and does NOT see tg1's registrations.
    with_calling_thread_group(init2.thread_group, || {
        fx.vfs
            .lseek(&fx.thread, &fx.fds, sig_fd, SeekFrom::Start(0))
            .unwrap();
        assert!(fx.read_all_fd(sig_fd).is_empty());

        fx.vfs
            .write(&fx.thread, &fx.fds, sig_fd, b"cloned SIGUSR2\n")
            .unwrap();
        fx.vfs
            .lseek(&fx.thread, &fx.fds, sig_fd, SeekFrom::Start(0))
            .unwrap();
        assert_eq!(fx.read_all_fd(sig_fd), format!("cloned {SIGUSR2}\n"));
    });

    // Install signal sink and fire `record_clone()` + deliver into `TaskTables`!
    let sink = Arc::new(RecordingSignalSink {
        raised: Mutex::new(Vec::new()),
    });
    fx.guestfs
        .set_signal_sink(Some(Arc::clone(&sink) as Arc<dyn GuestSignalSink>));

    fx.guestfs.record_clone();
    let raised = sink.raised.lock().unwrap().clone();
    assert_eq!(raised.len(), 2);
    assert!(raised.contains(&(init1.thread_group, EventKey::Cloned, SIGUSR1)));
    assert!(raised.contains(&(init2.thread_group, EventKey::Cloned, SIGUSR2)));

    let queued = fx
        .guestfs
        .deliver_event_signals(&tasks, &fx.thread, EventKey::Cloned);
    assert_eq!(queued, 2);

    let owner1 = init1.owner;
    let owner2 = init2.owner;
    let d1 = tasks
        .dequeue_deliverable_signal(&owner1, &fx.thread)
        .expect("tg1 must receive SIGUSR1");
    assert_eq!(d1.signo, SIGUSR1);
    assert_eq!(d1.info.code, SI_KERNEL);

    let d2 = tasks
        .dequeue_deliverable_signal(&owner2, &fx.thread)
        .expect("tg2 must receive SIGUSR2");
    assert_eq!(d2.signo, SIGUSR2);
    assert_eq!(d2.info.code, SI_KERNEL);

    // `execve` on tg1 clears ONLY tg1's registrations; tg2 keeps its registration!
    fx.guestfs.on_execve(init1.thread_group);
    assert!(
        fx.guestfs
            .registered_signals_for(init1.thread_group)
            .is_empty()
    );
    assert_eq!(
        fx.guestfs.registered_signals_for(init2.thread_group),
        vec![(EventKey::Cloned, SIGUSR2)]
    );

    let queued_after_exec = fx
        .guestfs
        .deliver_event_signals(&tasks, &fx.thread, EventKey::Cloned);
    assert_eq!(queued_after_exec, 1);
    assert!(
        tasks
            .dequeue_deliverable_signal(&owner1, &fx.thread)
            .is_none()
    );
    assert_eq!(
        tasks
            .dequeue_deliverable_signal(&owner2, &fx.thread)
            .unwrap()
            .signo,
        SIGUSR2
    );

    // Cleanly close FD and park task owners before drop.
    fx.vfs.close(&fx.thread, &fx.fds, sig_fd).unwrap();
    let _ = tasks.park_owner(owner1);
    let _ = tasks.park_owner(owner2);
}

// ---------------------------------------------------------------------------
// 7. `/run/rvisor/lifetime` & root-only permissions across all files
// ---------------------------------------------------------------------------

#[test]
fn lifetime_attribute_and_permissions_enforcement() {
    let fx = MountedGuestFs::new(
        GuestFsConfig::new(
            JobId::new(9, 12),
            "ubuntu-slim",
            "us-east-1",
            JobTier::OnDemand,
        )
        .with_lifetime(Lifetime::Seconds(3600)),
    );

    // Verify exact inode modes and root ownership (`uid = 0, gid = 0`) on EVERY path!
    let meta_dir_st = fx
        .vfs
        .stat(&fx.thread, fx.ctx, b"/run/rvisor/meta")
        .unwrap();
    assert_eq!(meta_dir_st.mode & S_IFMT, S_IFDIR);
    assert_eq!(meta_dir_st.mode & S_ALLPERMS, 0o555);
    assert_eq!((meta_dir_st.uid, meta_dir_st.gid), (0, 0));

    for ro_path in [
        b"/run/rvisor/events".as_slice(),
        b"/run/rvisor/maintenance".as_slice(),
        b"/run/rvisor/meta/job_id".as_slice(),
        b"/run/rvisor/meta/template".as_slice(),
        b"/run/rvisor/meta/region".as_slice(),
        b"/run/rvisor/meta/tier".as_slice(),
    ] {
        let st = fx.vfs.stat(&fx.thread, fx.ctx, ro_path).unwrap();
        assert_eq!(st.mode & S_IFMT, S_IFREG);
        assert_eq!(
            st.mode & S_ALLPERMS,
            0o444,
            "expected 0o444 on {:?}",
            core::str::from_utf8(ro_path)
        );
        assert_eq!((st.uid, st.gid), (0, 0));

        // Read-only files reject writable opens with EACCES.
        assert_eq!(
            fx.vfs
                .open(&fx.thread, fx.ctx, &fx.fds, ro_path, OpenFlags::WRONLY, 0)
                .unwrap_err(),
            Errno::EACCES
        );
        assert_eq!(
            fx.vfs
                .open(&fx.thread, fx.ctx, &fx.fds, ro_path, OpenFlags::RDWR, 0)
                .unwrap_err(),
            Errno::EACCES
        );
    }

    for root_only_path in [
        b"/run/rvisor/hold".as_slice(),
        b"/run/rvisor/snapshot".as_slice(),
        b"/run/rvisor/fork".as_slice(),
        b"/run/rvisor/lifetime".as_slice(),
    ] {
        let st = fx.vfs.stat(&fx.thread, fx.ctx, root_only_path).unwrap();
        assert_eq!(st.mode & S_IFMT, S_IFREG);
        assert_eq!(
            st.mode & S_ALLPERMS,
            0o600,
            "expected 0o600 on {:?}",
            core::str::from_utf8(root_only_path)
        );
        assert_eq!((st.uid, st.gid), (0, 0));

        // Non-root (uid 1000) MUST be denied with EACCES!
        with_calling_uid(1000, || {
            assert_eq!(
                fx.vfs
                    .open(
                        &fx.thread,
                        fx.ctx,
                        &fx.fds,
                        root_only_path,
                        OpenFlags::RDONLY,
                        0,
                    )
                    .unwrap_err(),
                Errno::EACCES
            );
            assert_eq!(
                fx.vfs
                    .open(
                        &fx.thread,
                        fx.ctx,
                        &fx.fds,
                        root_only_path,
                        OpenFlags::RDWR,
                        0,
                    )
                    .unwrap_err(),
                Errno::EACCES
            );
        });
    }

    // Non-root CAN read `0o444` files (`events`, `maintenance`, `meta/*`) and open `signal`.
    with_calling_uid(1000, || {
        assert_eq!(
            fx.read_path(b"/run/rvisor/meta/job_id"),
            "job-004g00000000000c\n"
        );
        assert_eq!(
            fx.read_path(b"/run/rvisor/events"),
            "cloned 0\nresumed 0\nmaintenance 0\n"
        );
        let sfd = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/signal",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        fx.vfs.close(&fx.thread, &fx.fds, sfd).unwrap();
    });

    // Test `/run/rvisor/lifetime` read, write (`O_WRONLY | O_TRUNC`), `max`, and EINVAL cases!
    assert_eq!(fx.read_path(b"/run/rvisor/lifetime"), "3600\n");

    let lt_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/lifetime",
            OpenFlags::WRONLY | OpenFlags::TRUNC,
            0,
        )
        .unwrap();
    assert_eq!(
        fx.vfs.write(&fx.thread, &fx.fds, lt_fd, b"45\n").unwrap(),
        3
    );
    fx.vfs.close(&fx.thread, &fx.fds, lt_fd).unwrap();
    assert_eq!(fx.guestfs.lifetime(), Lifetime::Seconds(45));
    assert_eq!(fx.read_path(b"/run/rvisor/lifetime"), "45\n");

    let lt_rw = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/lifetime",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    for bad in [
        b"".as_slice(),
        b"   \n".as_slice(),
        b"-5\n".as_slice(),
        b"abc\n".as_slice(),
        b"10\n20\n".as_slice(),
        b"10 20\n".as_slice(),
        b"10\0\n".as_slice(),
    ] {
        assert_eq!(
            fx.vfs.write(&fx.thread, &fx.fds, lt_rw, bad).unwrap_err(),
            Errno::EINVAL,
            "expected EINVAL for lifetime payload {bad:?}"
        );
    }
    // Value remained unchanged after rejected writes.
    assert_eq!(fx.guestfs.lifetime(), Lifetime::Seconds(45));

    fx.vfs.write(&fx.thread, &fx.fds, lt_rw, b"max\n").unwrap();
    assert_eq!(fx.guestfs.lifetime(), Lifetime::Max);
    assert_eq!(fx.read_all_fd(lt_rw), "max\n");
    fx.vfs.close(&fx.thread, &fx.fds, lt_rw).unwrap();

    // Verify zero open-state leaks in AttrFileStore after all tests!
    assert_eq!(fx.vfs.attr_store().active_open_count(), 0);
}

// ---------------------------------------------------------------------------
// 8. Transaction failure, SEEK_END length, and clone metadata propagation
// ---------------------------------------------------------------------------

#[test]
fn transaction_failure_seek_end_and_clone_snapshot_metadata() {
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(8, 1),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    // Pending fork failed asynchronously -> reader receives Err(EIO) & POLLERR.
    let fail_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/fork",
            OpenFlags::RDWR | OpenFlags::NONBLOCK,
            0,
        )
        .unwrap();
    fx.vfs
        .write(&fx.thread, &fx.fds, fail_fd, b"action fork\n")
        .unwrap();
    let tx_gen = fx.guestfs.pending_transactions()[0].tx_gen;
    assert!(fx.guestfs.fail_transaction(tx_gen, Errno::EIO));
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, fail_fd).unwrap(),
        PollEvents::IN | PollEvents::ERR
    );
    let mut buf = [0u8; 64];
    assert_eq!(
        fx.vfs
            .read(&fx.thread, &fx.fds, fail_fd, &mut buf)
            .unwrap_err(),
        Errno::EIO
    );
    fx.vfs.close(&fx.thread, &fx.fds, fail_fd).unwrap();

    // Pending snapshot resolved via `resolve_pending_transactions_for_clone` carries
    // snapshot_id + manifest_digest and reports exact length via `SeekFrom::End(0)`.
    let snap_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    fx.vfs
        .write(
            &fx.thread,
            &fx.fds,
            snap_fd,
            b"action snapshot\nmode fork\n",
        )
        .unwrap();
    assert_eq!(
        fx.vfs
            .lseek(&fx.thread, &fx.fds, snap_fd, SeekFrom::End(0))
            .unwrap(),
        0
    );

    let clone_id = JobId::new(8, 99);
    let resolved = fx.guestfs.resolve_pending_transactions_for_clone(
        clone_id,
        3,
        Some("snap-clone-3".into()),
        Some("sha256:cafebabe".into()),
    );
    assert_eq!(resolved, 1);

    let end_len = fx
        .vfs
        .lseek(&fx.thread, &fx.fds, snap_fd, SeekFrom::End(0))
        .unwrap();
    assert!(end_len > 0);
    fx.vfs
        .lseek(&fx.thread, &fx.fds, snap_fd, SeekFrom::Start(0))
        .unwrap();
    let raw = fx.read_all_fd(snap_fd);
    assert_eq!(raw.len() as u64, end_len);

    let parsed = GuestTransactionResult::parse(&raw, Path::new("/run/rvisor/snapshot")).unwrap();
    assert!(parsed.is_clone());
    assert_eq!(parsed.snapshot_id.as_deref(), Some("snap-clone-3"));
    assert_eq!(parsed.manifest_digest.as_deref(), Some("sha256:cafebabe"));
    assert_eq!(
        parsed
            .extra
            .get("job_id")
            .and_then(|s| guest_parse_job_id(s)),
        Some(clone_id)
    );
    assert_eq!(parsed.extra.get("epoch").map(String::as_str), Some("3"));

    fx.vfs.close(&fx.thread, &fx.fds, snap_fd).unwrap();
    assert_eq!(fx.guestfs.active_tx_entry_count(), 0);
    assert_eq!(fx.vfs.attr_store().active_open_count(), 0);
}

// ---------------------------------------------------------------------------
// 9. Multi-threaded concurrency stress across events, holds, meta & transactions
// ---------------------------------------------------------------------------

#[test]
fn concurrent_guestfs_readers_writers_holds_and_clones_zero_leaks() {
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 1),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let tx_seq = Arc::new(AtomicU64::new(1));
    let tx_seq_cb = Arc::clone(&tx_seq);
    fx.guestfs.set_tx_backend(FnTxBackend::new(move |_sub| {
        let id = tx_seq_cb.fetch_add(1, Ordering::AcqRel);
        Ok(TxOutcome::Ready(
            TxResponse::parent().with_snapshot_id(format!("snap-{id}")),
        ))
    }));

    let bar = Arc::new(Barrier::new(5));
    let mut joins = Vec::new();

    // Thread 1: repeatedly bumps clone/resume events & rewrites clone job IDs.
    {
        let g = Arc::clone(&fx.guestfs);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            b.wait();
            for i in 1..=60u64 {
                g.apply_clone_identity(JobId::new(1, i), None, None);
                g.record_clone();
                if i % 3 == 0 {
                    g.record_resume();
                }
            }
        }));
    }

    // Thread 2: opens/reads/polls `/run/rvisor/events` & `/run/rvisor/meta/job_id`.
    {
        let dom = Arc::clone(&fx.domain);
        let vfs = Arc::clone(&fx.vfs);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let rt = dom.register();
            let my_ctx = vfs.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            let ev_fd = vfs
                .open(
                    &rt,
                    my_ctx,
                    &my_fds,
                    b"/run/rvisor/events",
                    OpenFlags::RDONLY,
                    0,
                )
                .unwrap();
            let job_fd = vfs
                .open(
                    &rt,
                    my_ctx,
                    &my_fds,
                    b"/run/rvisor/meta/job_id",
                    OpenFlags::RDONLY,
                    0,
                )
                .unwrap();
            b.wait();
            let mut buf = [0u8; 128];
            let mut last_cloned = 0u64;
            for _ in 0..80 {
                let _ = vfs.poll_readiness(&rt, &my_fds, ev_fd).unwrap();
                vfs.lseek(&rt, &my_fds, ev_fd, SeekFrom::Start(0)).unwrap();
                let n = vfs.read(&rt, &my_fds, ev_fd, &mut buf).unwrap();
                let parsed = GuestEvents::parse(
                    core::str::from_utf8(&buf[..n]).unwrap(),
                    Path::new("/run/rvisor/events"),
                )
                .unwrap();
                assert!(parsed.cloned() >= last_cloned);
                last_cloned = parsed.cloned();

                vfs.lseek(&rt, &my_fds, job_fd, SeekFrom::Start(0)).unwrap();
                let jn = vfs.read(&rt, &my_fds, job_fd, &mut buf).unwrap();
                let job_str = core::str::from_utf8(&buf[..jn]).unwrap().trim();
                assert!(guest_parse_job_id(job_str).is_some());
            }
            vfs.close_all_fds(&rt, &my_fds);
            vfs.unpin_fs_context(&rt, my_ctx);
        }));
    }

    // Thread 3: acquires, acks, and closes holds in a loop.
    {
        let dom = Arc::clone(&fx.domain);
        let vfs = Arc::clone(&fx.vfs);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let rt = dom.register();
            let my_ctx = vfs.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            b.wait();
            for i in 0..50u64 {
                let fd = vfs
                    .open(
                        &rt,
                        my_ctx,
                        &my_fds,
                        b"/run/rvisor/hold",
                        OpenFlags::WRONLY,
                        0,
                    )
                    .unwrap();
                vfs.write(&rt, &my_fds, fd, b"migrate 5000\n").unwrap();
                let ack = format!("ack evt-{i}\n");
                vfs.write(&rt, &my_fds, fd, ack.as_bytes()).unwrap();
                vfs.close(&rt, &my_fds, fd).unwrap();
            }
            vfs.unpin_fs_context(&rt, my_ctx);
        }));
    }

    // Thread 4: executes single-shot snapshot transactions in a loop.
    {
        let dom = Arc::clone(&fx.domain);
        let vfs = Arc::clone(&fx.vfs);
        let b = Arc::clone(&bar);
        joins.push(thread::spawn(move || {
            let rt = dom.register();
            let my_ctx = vfs.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            b.wait();
            let mut buf = [0u8; 128];
            for _ in 0..40 {
                let fd = vfs
                    .open(
                        &rt,
                        my_ctx,
                        &my_fds,
                        b"/run/rvisor/snapshot",
                        OpenFlags::RDWR,
                        0,
                    )
                    .unwrap();
                vfs.write(&rt, &my_fds, fd, b"action snapshot\n").unwrap();
                assert_eq!(
                    vfs.write(&rt, &my_fds, fd, b"action snapshot\n")
                        .unwrap_err(),
                    Errno::EBUSY
                );
                let n = vfs.read(&rt, &my_fds, fd, &mut buf).unwrap();
                let parsed = GuestTransactionResult::parse(
                    core::str::from_utf8(&buf[..n]).unwrap(),
                    Path::new("/run/rvisor/snapshot"),
                )
                .unwrap();
                assert!(parsed.is_parent());
                assert!(parsed.snapshot_id.is_some());
                vfs.close(&rt, &my_fds, fd).unwrap();
            }
            vfs.unpin_fs_context(&rt, my_ctx);
        }));
    }

    bar.wait();
    for j in joins {
        j.join().unwrap();
    }

    assert_eq!(fx.guestfs.events_snapshot().cloned, 60);
    assert_eq!(fx.guestfs.events_snapshot().resumed, 20);
    assert_eq!(fx.guestfs.active_hold_count(), 0);
    assert_eq!(fx.guestfs.active_events_open_count(), 0);
    assert_eq!(fx.guestfs.active_tx_entry_count(), 0);
    assert_eq!(fx.vfs.attr_store().active_open_count(), 0);
}

// ---------------------------------------------------------------------------
// 10. PR #143 audit regressions: non-blocking tx read + poll_open pre-write IN,
//     submit_open epoch-fence & panic unwind rollback, hold_notifier on kind/max_ms
//     updates, and Handle::INVALID rejection + atomic batch apply in `/run/rvisor/signal`
// ---------------------------------------------------------------------------

#[test]
fn audit_pr143_tx_nonblocking_unwind_epoch_fence_hold_notify_and_invalid_tg() {
    // 1. Pre-write `poll_readiness` includes `IN | OUT`, pending `FileOps::read` returns `EAGAIN`
    //    without blocking, and explicit `wait_transaction_result` works outside `FileOps`!
    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(12, 1),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));

    let tx_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, tx_fd).unwrap(),
        PollEvents::IN | PollEvents::OUT
    );
    let mut buf = [0u8; 64];
    assert_eq!(
        fx.vfs.read(&fx.thread, &fx.fds, tx_fd, &mut buf).unwrap(),
        0
    );

    fx.vfs
        .write(&fx.thread, &fx.fds, tx_fd, b"action snapshot\n")
        .unwrap();
    assert_eq!(
        fx.vfs.poll_readiness(&fx.thread, &fx.fds, tx_fd).unwrap(),
        PollEvents::EMPTY
    );
    // Blocking FD (no O_NONBLOCK) still returns EAGAIN immediately while pending!
    assert_eq!(
        fx.vfs
            .read(&fx.thread, &fx.fds, tx_fd, &mut buf)
            .unwrap_err(),
        Errno::EAGAIN
    );
    let pending = fx.guestfs.pending_transactions();
    assert_eq!(pending.len(), 1);
    let open_id = pending[0].open_id;
    let tx_gen = pending[0].tx_gen;

    // Explicit host/test helper `wait_transaction_result` times out with ETIMEDOUT while pending,
    // and wakes cleanly when completed from another thread.
    static WAIT_HOST: OnceLock<ControllableTestHost> = OnceLock::new();
    let wait_clock = WAIT_HOST.get_or_init(|| ControllableTestHost::new(50_000_000_000));
    wait_clock.set_monotonic_ns(50_000_000_000);
    with_scoped_host(wait_clock, || {
        assert_eq!(
            fx.guestfs
                .wait_transaction_result(open_id, Some(Duration::ZERO))
                .unwrap_err(),
            Errno::ETIMEDOUT
        );
    });

    let g_comp = Arc::clone(&fx.guestfs);
    let completer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(5));
        assert!(g_comp.complete_transaction(
            tx_gen,
            TxResponse::parent().with_snapshot_id("wait-helper-ok")
        ));
    });
    let waited = fx
        .guestfs
        .wait_transaction_result(open_id, None)
        .expect("wait_transaction_result must wake on complete_transaction");
    completer.join().unwrap();
    let parsed = GuestTransactionResult::parse(
        core::str::from_utf8(&waited).unwrap(),
        Path::new("/run/rvisor/snapshot"),
    )
    .unwrap();
    assert_eq!(parsed.snapshot_id.as_deref(), Some("wait-helper-ok"));
    fx.vfs.close(&fx.thread, &fx.fds, tx_fd).unwrap();

    // 2a. `submit_open` panic/unwind rollback keeps `TxStateStore` and `AttrFileStore` in sync!
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    fx.guestfs.set_tx_backend(FnTxBackend::new(move |_sub| {
        let n = calls_cb.fetch_add(1, Ordering::AcqRel);
        if n == 0 {
            panic!("deliberate backend panic to test SubmitRollbackGuard");
        }
        Ok(TxOutcome::Ready(
            TxResponse::parent().with_snapshot_id("recovered-after-panic"),
        ))
    }));

    let unwind_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let seq_before_panic = fx.guestfs.tx_notifier().sequence();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = fx
            .vfs
            .write(&fx.thread, &fx.fds, unwind_fd, b"action snapshot\n");
    }));
    assert!(panicked.is_err());
    assert_eq!(fx.guestfs.active_tx_entry_count(), 0);
    assert!(fx.guestfs.pending_transactions().is_empty());
    assert!(fx.guestfs.tx_notifier().sequence() > seq_before_panic);
    assert_eq!(
        fx.vfs
            .poll_readiness(&fx.thread, &fx.fds, unwind_fd)
            .unwrap(),
        PollEvents::IN | PollEvents::OUT
    );

    // Retrying on the SAME open FD succeeds because both stores rolled back cleanly!
    fx.vfs
        .write(&fx.thread, &fx.fds, unwind_fd, b"action snapshot\n")
        .unwrap();
    let recovered = fx.read_all_fd(unwind_fd);
    let parsed_rec =
        GuestTransactionResult::parse(&recovered, Path::new("/run/rvisor/snapshot")).unwrap();
    assert_eq!(
        parsed_rec.snapshot_id.as_deref(),
        Some("recovered-after-panic")
    );
    fx.vfs.close(&fx.thread, &fx.fds, unwind_fd).unwrap();

    // 2b. Epoch-fence race stress: concurrent `submit_open` vs `resolve_pending_for_clone`
    //     never leaves a stale-epoch (`submitted_epoch < current_epoch`) pending entry!
    let fx_race = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(12, 2),
        "ubuntu-slim",
        "us-east-1",
        JobTier::OnDemand,
    ));
    let race_bar = Arc::new(Barrier::new(3));
    let mut race_joins = Vec::new();
    {
        let dom = Arc::clone(&fx_race.domain);
        let vfs = Arc::clone(&fx_race.vfs);
        let b = Arc::clone(&race_bar);
        race_joins.push(thread::spawn(move || {
            let rt = dom.register();
            let my_ctx = vfs.create_root_fs_context(&rt, 0o022).unwrap();
            let my_fds = FdTable::with_default_limit();
            b.wait();
            for _ in 0..80 {
                let fd = vfs
                    .open(
                        &rt,
                        my_ctx,
                        &my_fds,
                        b"/run/rvisor/fork",
                        OpenFlags::RDWR,
                        0,
                    )
                    .unwrap();
                vfs.write(&rt, &my_fds, fd, b"action fork\n").unwrap();
                vfs.close(&rt, &my_fds, fd).unwrap();
            }
            vfs.unpin_fs_context(&rt, my_ctx);
        }));
    }
    {
        let g = Arc::clone(&fx_race.guestfs);
        let b = Arc::clone(&race_bar);
        race_joins.push(thread::spawn(move || {
            b.wait();
            for ep in 1..=80u64 {
                let _ = g.resolve_pending_fork_for_clone(JobId::new(12, 100 + ep), ep);
                for p in g.pending_transactions() {
                    assert!(
                        p.submitted_epoch >= ep,
                        "stale-epoch pending tx leaked past epoch {ep}: {p:?}"
                    );
                }
            }
        }));
    }
    race_bar.wait();
    for j in race_joins {
        j.join().unwrap();
    }
    assert_eq!(fx_race.guestfs.active_tx_entry_count(), 0);

    // 3. `HoldState::apply_commands` wakes `hold_notifier()` on kind and max_ms replacement!
    fx.guestfs
        .publish_maintenance("m-hold", MaintenanceKind::Migrate, u64::MAX)
        .unwrap();
    let hold_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/hold",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let hold_listener = Arc::new(RecordingListener {
        events: AtomicU32::new(0),
        calls: AtomicUsize::new(0),
    });
    let hold_tok = fx
        .vfs
        .register_waiter(
            &fx.thread,
            &fx.fds,
            hold_fd,
            Arc::clone(&hold_listener) as Arc<dyn ReadinessListener>,
        )
        .unwrap();

    // Initial registration wakes hold_notifier.
    let s0 = fx.guestfs.hold_notifier().sequence();
    fx.vfs
        .write(&fx.thread, &fx.fds, hold_fd, b"migrate 12000\n")
        .unwrap();
    let s1 = fx.guestfs.hold_notifier().sequence();
    assert_eq!(s1, s0 + 1);
    assert_eq!(hold_listener.calls.load(Ordering::Acquire), 1);

    // Identical no-op re-registration does NOT spuriously wake.
    fx.vfs
        .write(&fx.thread, &fx.fds, hold_fd, b"migrate 12000\n")
        .unwrap();
    assert_eq!(fx.guestfs.hold_notifier().sequence(), s1);

    // Shortening `max_ms` wakes hold_notifier immediately!
    fx.vfs
        .write(&fx.thread, &fx.fds, hold_fd, b"migrate 2000\n")
        .unwrap();
    let s2 = fx.guestfs.hold_notifier().sequence();
    assert_eq!(s2, s1 + 1);
    assert_eq!(fx.guestfs.max_hold_ms(MaintenanceKind::Migrate), Some(2000));

    // Switching `kind` away from `migrate` wakes hold_notifier and unblocks `all_holds_acked("m-hold")`!
    let g_hold = Arc::clone(&fx.guestfs);
    let waiter = thread::spawn(move || {
        g_hold
            .hold_notifier()
            .wait_since(s2, Some(Duration::from_secs(2)))
            .expect("hold_notifier must wake when hold kind switches")
    });
    fx.vfs
        .write(&fx.thread, &fx.fds, hold_fd, b"pause 2000\n")
        .unwrap();
    let s3 = waiter.join().unwrap();
    assert_eq!(s3, s2 + 1);
    assert!(
        fx.guestfs
            .active_holds_for(MaintenanceKind::Migrate)
            .is_empty()
    );
    assert!(fx.guestfs.all_holds_acked("m-hold"));

    fx.vfs
        .unregister_waiter(&fx.thread, &fx.fds, hold_fd, hold_tok)
        .unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, hold_fd).unwrap();

    // 4. `SignalRegistry` rejects `Handle::INVALID` with `ESRCH` and applies multi-line writes atomically!
    assert_eq!(
        fx.guestfs
            .register_event_signal(Handle::INVALID, EventKey::Cloned, SIGUSR1)
            .unwrap_err(),
        Errno::ESRCH
    );
    assert_eq!(
        fx.guestfs
            .register_event_signal(Handle::INVALID, EventKey::Cloned, 0)
            .unwrap_err(),
        Errno::ESRCH
    );
    let sig_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/signal",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    // Default calling context has `Handle::INVALID` -> write MUST fail with ESRCH and insert nothing!
    assert_eq!(
        fx.vfs
            .write(&fx.thread, &fx.fds, sig_fd, b"cloned SIGUSR1\n")
            .unwrap_err(),
        Errno::ESRCH
    );
    assert!(fx.guestfs.signals_to_raise_for(EventKey::Cloned).is_empty());

    // Multi-line write with a bad second line must NOT partially apply the first line!
    let tasks = TaskTables::new(Arc::clone(&fx.domain)).unwrap();
    let proc_init = tasks
        .spawn_init_process(&fx.thread, TaskHandleSet::default())
        .unwrap();
    with_calling_thread_group(proc_init.thread_group, || {
        assert_eq!(
            fx.vfs
                .write(
                    &fx.thread,
                    &fx.fds,
                    sig_fd,
                    b"cloned SIGUSR1\nmaintenance SIGKILL\n",
                )
                .unwrap_err(),
            Errno::EINVAL
        );
        assert!(
            fx.guestfs
                .registered_signals_for(proc_init.thread_group)
                .is_empty()
        );
    });
    fx.vfs.close(&fx.thread, &fx.fds, sig_fd).unwrap();
    let _ = tasks.park_owner(proc_init.owner);
    assert_eq!(fx.vfs.attr_store().active_open_count(), 0);
}

#[test]
fn export_restore_signals_holds_and_tx_resolution_resume_vs_clone() {
    use rvisor_warden_guestfs::{GuestFsOpenFd, GuestFsSnapshotState};

    struct RecordingSink(Mutex<Vec<(Handle<ThreadGroup>, EventKey, i32)>>);
    impl GuestSignalSink for RecordingSink {
        fn raise_group_signal(&self, tg: Handle<ThreadGroup>, event: EventKey, signo: i32) {
            self.0.lock().unwrap().push((tg, event, signo));
        }
    }

    let orig_job = JobId::new(9, 100);
    let fx = MountedGuestFs::new(
        GuestFsConfig::new(orig_job, "tpl", "us-east", JobTier::OnDemand).with_sandbox_epoch(2),
    );
    let tg1 = Handle::<ThreadGroup>::from_raw_parts(1, 1);

    with_calling_thread_group(tg1, || {
        let sig_fd = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/signal",
                OpenFlags::RDWR,
                0,
            )
            .unwrap();
        fx.vfs
            .write(
                &fx.thread,
                &fx.fds,
                sig_fd,
                b"resumed SIGUSR1\ncloned SIGUSR2\n",
            )
            .unwrap();
        fx.vfs.close(&fx.thread, &fx.fds, sig_fd).unwrap();
    });

    let hold_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/hold",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    fx.vfs
        .write(&fx.thread, &fx.fds, hold_fd, b"pause 5000\n")
        .unwrap();

    let snap_fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    fx.vfs
        .write(
            &fx.thread,
            &fx.fds,
            snap_fd,
            b"action snapshot\nmode full\n",
        )
        .unwrap();

    let (hold_open_id, snap_open_id) = {
        let pin = fx.thread.pin();
        let fds_list = fx.fds.list_open_fds();
        let hold_open_id = fx
            .vfs
            .file_table()
            .meta_lockfree(&pin, fds_list[0].1)
            .unwrap()
            .backend_id;
        let snap_open_id = fx
            .vfs
            .file_table()
            .meta_lockfree(&pin, fds_list[1].1)
            .unwrap()
            .backend_id;
        (hold_open_id, snap_open_id)
    };

    let open_fds = vec![
        GuestFsOpenFd {
            fd: hold_fd,
            rel_path: "hold".into(),
            open_flags: OpenFlags::RDWR.bits(),
            cloexec: false,
            offset: 0,
            desc_id: 1,
            attr_open_id: Some(hold_open_id),
        },
        GuestFsOpenFd {
            fd: snap_fd,
            rel_path: "snapshot".into(),
            open_flags: OpenFlags::RDWR.bits(),
            cloexec: false,
            offset: 0,
            desc_id: 2,
            attr_open_id: Some(snap_open_id),
        },
    ];
    let exported = fx
        .guestfs
        .export_snapshot_state(open_fds, |tg| (tg == tg1).then_some(1));
    let wire = exported.encode_bytes();
    let decoded = GuestFsSnapshotState::decode_bytes(&wire).unwrap();
    assert_eq!(decoded.signals.len(), 2);
    assert_eq!(decoded.holds.len(), 1);
    assert_eq!(decoded.transactions.len(), 1);

    // --- Restore in Resume mode ---
    let fx_r = MountedGuestFs::new(
        GuestFsConfig::new(orig_job, "tpl", "us-east", JobTier::OnDemand).with_sandbox_epoch(2),
    );
    let sink_r = Arc::new(RecordingSink(Mutex::new(Vec::new())));
    fx_r.guestfs.set_signal_sink(Some(Arc::clone(&sink_r) as _));

    let r_hold_fd = fx_r
        .vfs
        .open(
            &fx_r.thread,
            fx_r.ctx,
            &fx_r.fds,
            b"/run/rvisor/hold",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let r_snap_fd = fx_r
        .vfs
        .open(
            &fx_r.thread,
            fx_r.ctx,
            &fx_r.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let (r_hold_oid, r_snap_oid) = {
        let pin = fx_r.thread.pin();
        let r_list = fx_r.fds.list_open_fds();
        let r_hold_oid = fx_r
            .vfs
            .file_table()
            .meta_lockfree(&pin, r_list[0].1)
            .unwrap()
            .backend_id;
        let r_snap_oid = fx_r
            .vfs
            .file_table()
            .meta_lockfree(&pin, r_list[1].1)
            .unwrap()
            .backend_id;
        (r_hold_oid, r_snap_oid)
    };
    let mut oid_map = HashMap::new();
    oid_map.insert(hold_open_id, r_hold_oid);
    oid_map.insert(snap_open_id, r_snap_oid);

    let tg_r = Handle::<ThreadGroup>::from_raw_parts(2, 1);
    let tx_oids = fx_r
        .guestfs
        .restore_snapshot_state(&decoded, &oid_map, |tgid| (tgid == 1).then_some(tg_r))
        .unwrap();
    for oid in tx_oids {
        fx_r.vfs.attr_store().mark_transaction_done(oid);
    }

    assert_eq!(fx_r.guestfs.active_hold_count(), 1);
    assert_eq!(fx_r.guestfs.max_hold_ms(MaintenanceKind::Pause), Some(5000));
    assert_eq!(
        fx_r.guestfs.resolve_pending_for_resume(
            orig_job,
            Some("snap-1".into()),
            Some("digest-1".into()),
        ),
        1
    );
    assert_eq!(fx_r.guestfs.record_resume(), 1);
    assert_eq!(
        *sink_r.0.lock().unwrap(),
        vec![(tg_r, EventKey::Resumed, SIGUSR1)]
    );

    let text = fx_r.read_all_fd(r_snap_fd);
    let parsed = GuestTransactionResult::parse(&text, Path::new("/run/rvisor/snapshot")).unwrap();
    assert_eq!(parsed.role, GuestRole::Parent);
    assert_eq!(
        parsed.extra.get("outcome").map(String::as_str),
        Some("resumed")
    );
    assert_eq!(
        fx_r.vfs
            .write(&fx_r.thread, &fx_r.fds, r_snap_fd, b"action snapshot\n")
            .unwrap_err(),
        Errno::EBUSY
    );
    fx_r.vfs.close(&fx_r.thread, &fx_r.fds, r_hold_fd).unwrap();
    assert_eq!(fx_r.guestfs.active_hold_count(), 0);
    fx_r.vfs.close(&fx_r.thread, &fx_r.fds, r_snap_fd).unwrap();

    // --- Restore in Clone mode ---
    let clone_job = JobId::new(9, 200);
    let fx_c = MountedGuestFs::new(
        GuestFsConfig::new(clone_job, "tpl", "us-east", JobTier::OnDemand).with_sandbox_epoch(3),
    );
    let sink_c = Arc::new(RecordingSink(Mutex::new(Vec::new())));
    fx_c.guestfs.set_signal_sink(Some(Arc::clone(&sink_c) as _));

    let c_hold_fd = fx_c
        .vfs
        .open(
            &fx_c.thread,
            fx_c.ctx,
            &fx_c.fds,
            b"/run/rvisor/hold",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let c_snap_fd = fx_c
        .vfs
        .open(
            &fx_c.thread,
            fx_c.ctx,
            &fx_c.fds,
            b"/run/rvisor/snapshot",
            OpenFlags::RDWR,
            0,
        )
        .unwrap();
    let (c_hold_oid, c_snap_oid) = {
        let pin = fx_c.thread.pin();
        let c_list = fx_c.fds.list_open_fds();
        let c_hold_oid = fx_c
            .vfs
            .file_table()
            .meta_lockfree(&pin, c_list[0].1)
            .unwrap()
            .backend_id;
        let c_snap_oid = fx_c
            .vfs
            .file_table()
            .meta_lockfree(&pin, c_list[1].1)
            .unwrap()
            .backend_id;
        (c_hold_oid, c_snap_oid)
    };
    let mut c_map = HashMap::new();
    c_map.insert(hold_open_id, c_hold_oid);
    c_map.insert(snap_open_id, c_snap_oid);

    let tg_c = Handle::<ThreadGroup>::from_raw_parts(3, 1);
    let _ = fx_c
        .guestfs
        .restore_snapshot_state(&decoded, &c_map, |tgid| (tgid == 1).then_some(tg_c))
        .unwrap();
    assert_eq!(
        fx_c.guestfs.resolve_pending_transactions_for_clone(
            clone_job,
            3,
            Some("snap-1".into()),
            Some("digest-1".into()),
        ),
        1
    );
    assert_eq!(fx_c.guestfs.record_clone(), 1);
    assert_eq!(
        *sink_c.0.lock().unwrap(),
        vec![(tg_c, EventKey::Cloned, SIGUSR2)]
    );

    let text_c = fx_c.read_all_fd(c_snap_fd);
    let parsed_c =
        GuestTransactionResult::parse(&text_c, Path::new("/run/rvisor/snapshot")).unwrap();
    assert_eq!(parsed_c.role, GuestRole::Clone);
    assert_eq!(
        parsed_c.extra.get("outcome").map(String::as_str),
        Some("cloned")
    );

    fx_c.vfs.close(&fx_c.thread, &fx_c.fds, c_hold_fd).unwrap();
    fx_c.vfs.close(&fx_c.thread, &fx_c.fds, c_snap_fd).unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, hold_fd).unwrap();
    fx.vfs.close(&fx.thread, &fx.fds, snap_fd).unwrap();
}

#[test]
fn restore_snapshot_state_rejects_mismatched_open_id_binding() {
    use rvisor_warden_guestfs::{GuestFsOpenFd, GuestFsSnapshotState, SavedHold};
    use std::collections::BTreeSet;

    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 77),
        "tpl",
        "us-east",
        JobTier::OnDemand,
    ));
    let mismatched = GuestFsSnapshotState {
        holds: vec![SavedHold {
            open_id: 42,
            kind: MaintenanceKind::Pause,
            max_ms: 1000,
            acked_events: BTreeSet::new(),
        }],
        open_fds: vec![GuestFsOpenFd {
            fd: 3,
            rel_path: "events".into(),
            open_flags: OpenFlags::RDONLY.bits(),
            cloexec: false,
            offset: 0,
            desc_id: 1,
            attr_open_id: Some(42),
        }],
        ..GuestFsSnapshotState::default()
    };
    let mut oid_map = HashMap::new();
    oid_map.insert(42, 100);
    assert_eq!(
        fx.guestfs
            .restore_snapshot_state(&mismatched, &oid_map, |_| None),
        Err(Errno::EINVAL)
    );
    assert_eq!(fx.guestfs.active_hold_count(), 0);
}

#[test]
fn add_custom_node_validates_kind_and_name_and_dispatches_file_ops() {
    use rvisor_kernel_fs::{FileKind, FileOpContext, FileOps, S_IFCHR, S_IFMT, Stat, makedev};
    use rvisor_warden_guestfs::CustomNodeSpec;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EchoOps {
        tag: u8,
        opens: AtomicUsize,
        releases: AtomicUsize,
    }

    impl EchoOps {
        fn new(tag: u8) -> Arc<Self> {
            Arc::new(Self {
                tag,
                opens: AtomicUsize::new(0),
                releases: AtomicUsize::new(0),
            })
        }
    }

    impl FileOps for EchoOps {
        fn on_open(
            &self,
            _thread: &RegisteredThread,
            inode_backend_id: u64,
            _flags: OpenFlags,
        ) -> Result<(u64, u64), Errno> {
            let id = self.opens.fetch_add(1, Ordering::Relaxed) as u64 + 1;
            Ok((inode_backend_id, id))
        }

        fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
            if buf.is_empty() {
                return Ok(0);
            }
            buf[0] = self.tag;
            if buf.len() >= 2 {
                buf[1] = ctx.backend_aux as u8;
                Ok(2)
            } else {
                Ok(1)
            }
        }

        fn write(&self, _ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
            Ok(data.len())
        }

        fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
            ctx.fs.ok_or(Errno::EBADF)?.stat_inode(ctx.inode)
        }

        fn release(&self, _ctx: &FileOpContext<'_>) {
            self.releases.fetch_add(1, Ordering::Relaxed);
        }
    }

    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 2),
        "tmpl",
        "reg",
        JobTier::OnDemand,
    ));
    let ops_a = EchoOps::new(b'A');
    let ops_b = EchoOps::new(b'B');
    let kind = FileKind(FileKind::CUSTOM_BASE + 24);
    let rdev = makedev(240, 0);

    let spec = CustomNodeSpec {
        mode: 0o666,
        rdev,
        kind,
    };

    // Rejects non-custom FileKind.
    assert_eq!(
        fx.guestfs.add_custom_node(
            &fx.vfs,
            &fx.thread,
            b"badkind",
            CustomNodeSpec {
                kind: FileKind::ATTR,
                ..spec
            },
            Arc::clone(&ops_a) as Arc<dyn FileOps>,
        ),
        Err(Errno::EINVAL)
    );

    // Rejects invalid names.
    for bad in [&b""[..], b".", b"..", b"sub/data", b"/data"] {
        assert_eq!(
            fx.guestfs.add_custom_node(
                &fx.vfs,
                &fx.thread,
                bad,
                spec,
                Arc::clone(&ops_a) as Arc<dyn FileOps>,
            ),
            Err(Errno::EINVAL),
            "name {bad:?} should fail with EINVAL"
        );
    }

    // Install `/run/rvisor/data`.
    fx.guestfs
        .add_custom_node(
            &fx.vfs,
            &fx.thread,
            b"data",
            spec,
            Arc::clone(&ops_a) as Arc<dyn FileOps>,
        )
        .expect("add /run/rvisor/data");

    // Duplicate name fails with EEXIST and does NOT overwrite the registered FileOps.
    assert_eq!(
        fx.guestfs.add_custom_node(
            &fx.vfs,
            &fx.thread,
            b"data",
            spec,
            Arc::clone(&ops_b) as Arc<dyn FileOps>,
        ),
        Err(Errno::EEXIST)
    );
    // Colliding with a built-in GuestFs file also fails with EEXIST.
    assert_eq!(
        fx.guestfs.add_custom_node(
            &fx.vfs,
            &fx.thread,
            b"events",
            CustomNodeSpec {
                kind: FileKind(FileKind::CUSTOM_BASE + 25),
                ..spec
            },
            Arc::clone(&ops_b) as Arc<dyn FileOps>,
        ),
        Err(Errno::EEXIST)
    );

    let fd = fx
        .vfs
        .open(
            &fx.thread,
            fx.ctx,
            &fx.fds,
            b"/run/rvisor/data",
            OpenFlags::RDWR,
            0,
        )
        .expect("open /run/rvisor/data");
    let st = fx.vfs.fstat(&fx.thread, &fx.fds, fd).expect("fstat");
    assert_eq!(st.mode & S_IFMT, S_IFCHR);
    assert_eq!(st.mode & 0o777, 0o666);
    assert_eq!(st.rdev, rdev);

    let mut buf = [0u8; 2];
    assert_eq!(fx.vfs.read(&fx.thread, &fx.fds, fd, &mut buf), Ok(2));
    assert_eq!(buf, [b'A', 1]);
    assert_eq!(ops_a.opens.load(Ordering::Relaxed), 1);
    assert_eq!(ops_b.opens.load(Ordering::Relaxed), 0);

    fx.vfs.close(&fx.thread, &fx.fds, fd).expect("close");
    assert_eq!(ops_a.releases.load(Ordering::Relaxed), 1);
}

#[test]
fn ready_node_semantics_sink_and_snapshot_round_trip() {
    use rvisor_kernel_fs::SeekFrom;
    use rvisor_kernel_table::held_lock_count;
    use rvisor_warden_guestfs::{GuestFsSnapshotState, GuestReadySink};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReadySink {
        calls: AtomicUsize,
        locks_held_on_wake: AtomicUsize,
    }

    impl GuestReadySink for CountingReadySink {
        fn on_ready(&self) {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.locks_held_on_wake
                .store(held_lock_count(), Ordering::Release);
        }
    }

    let fx = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 90),
        "tpl",
        "us-east",
        JobTier::OnDemand,
    ));

    let sink = Arc::new(CountingReadySink {
        calls: AtomicUsize::new(0),
        locks_held_on_wake: AtomicUsize::new(usize::MAX),
    });
    assert!(!fx.guestfs.is_ready());
    assert!(!fx.guestfs.set_ready_sink(Some(Arc::clone(&sink) as _)));

    // Mode 0o666: readable and writable by non-root callers.
    with_calling_uid(1000, || {
        let fd = fx
            .vfs
            .open(
                &fx.thread,
                fx.ctx,
                &fx.fds,
                b"/run/rvisor/ready",
                OpenFlags::RDWR,
                0,
            )
            .expect("open /run/rvisor/ready");
        let st = fx.vfs.fstat(&fx.thread, &fx.fds, fd).expect("fstat");
        assert_eq!(st.mode & 0o777, 0o666);

        let mut buf = [0u8; 16];
        let n = fx.vfs.read(&fx.thread, &fx.fds, fd, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"0\n");

        // Invalid payloads return EINVAL and leave state unset.
        for bad in [
            b"".as_slice(),
            b"\n",
            b"0",
            b"0\n",
            b"2",
            b"11",
            b"1\n\n",
            b" 1\n",
            b"1 \n",
            b"1\r\n",
            b"true\n",
            &[0xff],
        ] {
            assert_eq!(
                fx.vfs.write(&fx.thread, &fx.fds, fd, bad),
                Err(Errno::EINVAL),
                "expected EINVAL for {bad:?}"
            );
        }
        assert!(!fx.guestfs.is_ready());
        assert_eq!(sink.calls.load(Ordering::Acquire), 0);

        // Writing "1" declares readiness and fires the sink once outside locks.
        assert_eq!(fx.vfs.write(&fx.thread, &fx.fds, fd, b"1"), Ok(1));
        assert!(fx.guestfs.is_ready());
        assert_eq!(sink.calls.load(Ordering::Acquire), 1);
        assert_eq!(sink.locks_held_on_wake.load(Ordering::Acquire), 0);

        // Re-reading at offset 0 returns "1\n".
        fx.vfs
            .lseek(&fx.thread, &fx.fds, fd, SeekFrom::Start(0))
            .unwrap();
        let n = fx.vfs.read(&fx.thread, &fx.fds, fd, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"1\n");

        // Second write with trailing newline is sticky and idempotent (no second wake).
        assert_eq!(fx.vfs.write(&fx.thread, &fx.fds, fd, b"1\n"), Ok(2));
        assert!(fx.guestfs.is_ready());
        assert_eq!(sink.calls.load(Ordering::Acquire), 1);

        // Invalid payload after ready still returns EINVAL without clearing state.
        assert_eq!(
            fx.vfs.write(&fx.thread, &fx.fds, fd, b"0\n"),
            Err(Errno::EINVAL)
        );
        assert!(fx.guestfs.is_ready());

        fx.vfs.close(&fx.thread, &fx.fds, fd).unwrap();
    });

    // Installing a sink after readiness was already declared reports `true`.
    assert!(fx.guestfs.set_ready_sink(None));

    // Export and restore into a fresh GuestFs preserves ready=true without firing its sink.
    let exported = fx.guestfs.export_snapshot_state(Vec::new(), |_| None);
    assert!(exported.ready);
    assert!(!exported.is_empty());
    let decoded = GuestFsSnapshotState::decode_bytes(&exported.encode_bytes()).unwrap();
    assert!(decoded.ready);

    let fx2 = MountedGuestFs::new(GuestFsConfig::new(
        JobId::new(1, 91),
        "tpl",
        "us-east",
        JobTier::OnDemand,
    ));
    let sink2 = Arc::new(CountingReadySink {
        calls: AtomicUsize::new(0),
        locks_held_on_wake: AtomicUsize::new(usize::MAX),
    });
    assert!(!fx2.guestfs.set_ready_sink(Some(Arc::clone(&sink2) as _)));
    fx2.guestfs
        .restore_snapshot_state(&decoded, &HashMap::new(), |_| None)
        .unwrap();
    assert!(fx2.guestfs.is_ready());
    assert_eq!(sink2.calls.load(Ordering::Acquire), 0);

    let fd2 = fx2
        .vfs
        .open(
            &fx2.thread,
            fx2.ctx,
            &fx2.fds,
            b"/run/rvisor/ready",
            OpenFlags::RDONLY,
            0,
        )
        .unwrap();
    let mut buf = [0u8; 8];
    let n = fx2.vfs.read(&fx2.thread, &fx2.fds, fd2, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"1\n");
    fx2.vfs.close(&fx2.thread, &fx2.fds, fd2).unwrap();
}
