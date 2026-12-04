use core::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};
use rvisor_kernel_fs::{AttrContext, AttrOps, OpenFlags};
use rvisor_kernel_table::Handle;

use super::{MaintenanceAttr, MaintenanceKind, MaintenanceState};

struct ClockHost {
    now_ns: AtomicU64,
}

impl ClockHost {
    fn new(now_ns: u64) -> &'static Self {
        Box::leak(Box::new(Self {
            now_ns: AtomicU64::new(now_ns),
        }))
    }
}

impl Host for ClockHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn alloc_backing(&self, _len: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, _region: RegionId) -> Result<(), HostError> {
        Err(HostError::Unsupported)
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Err(HostError::Unsupported)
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
        buf.fill(0);
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.now_ns.load(Ordering::Relaxed)
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

fn read_attr(attr: &MaintenanceAttr) -> String {
    let ctx = AttrContext {
        file: Handle::INVALID,
        inode: Handle::INVALID,
        ino: 1,
        open_id: 1,
        offset: 0,
        flags: OpenFlags::RDONLY,
        uid: 0,
        gid: 0,
    };
    let mut out = Vec::new();
    attr.show(&ctx, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn publish_without_reason_preserves_three_token_format() {
    let host = ClockHost::new(10_000_000_000);
    with_scoped_host(host, || {
        let state = MaintenanceState::new();
        let attr = MaintenanceAttr::new(state.clone());

        state
            .publish_with_reason(
                "maint-1",
                MaintenanceKind::Pause,
                10_000_000_000 + 2_500_000_000,
                None,
            )
            .unwrap();

        assert_eq!(read_attr(&attr), "maint-1 pause 2500\n");
        let active = state.active_snapshot_with_now().1;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].reason, None);
    });
}

#[test]
fn publish_with_reason_emits_fourth_token_and_updates_in_place() {
    let host = ClockHost::new(20_000_000_000);
    with_scoped_host(host, || {
        let state = MaintenanceState::new();
        let attr = MaintenanceAttr::new(state.clone());

        state
            .publish_with_reason(
                "terminate",
                MaintenanceKind::Terminate,
                20_000_000_000 + 5_000_000_000,
                Some("quota_exhausted".to_owned()),
            )
            .unwrap();
        assert_eq!(
            read_attr(&attr),
            "terminate terminate 5000 quota_exhausted\n"
        );

        // Tightening deadline updates existing entry rather than duplicating.
        state
            .publish_with_reason(
                "terminate",
                MaintenanceKind::Terminate,
                20_000_000_000 + 1_200_000_000,
                Some("quota_exhausted".to_owned()),
            )
            .unwrap();
        assert_eq!(
            read_attr(&attr),
            "terminate terminate 1200 quota_exhausted\n"
        );

        // Expired deadline removes the notice.
        state
            .publish_with_reason(
                "terminate",
                MaintenanceKind::Terminate,
                20_000_000_000,
                Some("quota_exhausted".to_owned()),
            )
            .unwrap();
        assert_eq!(read_attr(&attr), "");
    });
}

#[test]
fn publish_with_invalid_reason_rejected_with_einval() {
    let host = ClockHost::new(30_000_000_000);
    with_scoped_host(host, || {
        let state = MaintenanceState::new();
        for bad in ["", "has space", "line\nbreak", "tab\there"] {
            let err = state
                .publish_with_reason(
                    "terminate",
                    MaintenanceKind::Terminate,
                    30_000_000_000 + 1_000_000_000,
                    Some(bad.to_owned()),
                )
                .unwrap_err();
            assert_eq!(err, Errno::EINVAL, "reason {bad:?} should be rejected");
        }
    });
}
