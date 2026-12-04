use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex, OnceLock};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, enter_scoped_host};
use rvisor_kernel_table::{DeferredList, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;

use crate::epoll::EpollRegistry;

use super::store::remove_fifo;
use super::{PIPE_END_READ, PIPE_END_WRITE, PipeStore};

#[repr(C, align(4096))]
struct Page([AtomicU8; 4096]);

#[derive(Default)]
struct UnitHost {
    next: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<Page>>>,
}

impl Host for UnitHost {
    fn page_size(&self) -> usize {
        4096
    }
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages: Vec<Page> = (0..len.div_ceil(4096))
            .map(|_| Page([const { AtomicU8::new(0) }; 4096]))
            .collect();
        let (base, len) = (pages.as_ptr().expose_provenance(), pages.len() * 4096);
        let id = RegionId(self.next.fetch_add(1, Ordering::Relaxed) + 1);
        self.regions.lock().unwrap().insert(id, pages);
        Ok(HostRegion { id, base, len })
    }
    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }
    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }
    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }
    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }
    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        b: &mut [u64],
    ) -> Result<usize, HostError> {
        b.fill(0);
        Ok(0)
    }
    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }
    fn monotonic_nanos(&self) -> u64 {
        1_000
    }
    fn boottime_nanos(&self) -> u64 {
        1_000
    }
    fn realtime_nanos(&self) -> u64 {
        1_000
    }
    fn write_console(&self, _: &[u8]) {}
}

fn store() -> (Arc<PipeStore>, RegisteredThread) {
    let quiescence = QuiescenceDomain::new();
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
    let epoll = EpollRegistry::new(Arc::clone(&tasks));
    (PipeStore::new(tasks, epoll), quiescence.register())
}

/// An `open_end` between the last close deciding to destroy the pipe and the
/// destruction must not count an end on it.
#[test]
fn open_end_refuses_a_pipe_whose_last_end_closed() {
    static HOST: OnceLock<UnitHost> = OnceLock::new();
    let _host = enter_scoped_host(HOST.get_or_init(UnitHost::default));
    let (store, thread) = store();
    let id = store.create_pipe(&thread).unwrap();
    store.open_end(id, PIPE_END_READ, &thread).unwrap();
    let pipe = store.get(id).unwrap();
    let mut deferred = DeferredList::new();
    for end in [PIPE_END_READ, PIPE_END_READ, PIPE_END_WRITE] {
        pipe.close_end(end, &thread, &store.tasks, &mut deferred);
    }
    store.epoll.drain_deferred(&thread, &mut deferred);
    assert_eq!(
        store.open_end(id, PIPE_END_WRITE, &thread),
        Err(Errno::ENOENT)
    );
    store.destroy_pipe(id, &thread);
    assert_eq!(
        store.open_end(id, PIPE_END_WRITE, &thread),
        Err(Errno::ENOENT)
    );
}

#[test]
fn fifo_entry_is_removed_only_for_its_own_pipe() {
    let key = (7, 42);
    let mut fifos = HashMap::from([(key, 2u64)]);
    remove_fifo(&mut fifos, key, 1);
    assert_eq!(fifos.get(&key), Some(&2), "newer pipe of the inode kept");
    remove_fifo(&mut fifos, key, 2);
    assert!(fifos.is_empty());
}
