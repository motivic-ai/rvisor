#![forbid(unsafe_code)]
#![allow(dead_code)]

//! Shared Rule-H1 test host and VFS test environment for M2 IPC, PTY, devfs, and tmpfs tests.

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use rvisor_kernel_core::kind::{FsContext, Task};
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, MemFs, MountFlags, Vfs};
use rvisor_kernel_table::{Handle, PrivateOwner, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::{SpawnedTask, TaskHandleSet, TaskTables};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// 100% safe Rule-H1 TestHost tracking `fill_random` calls
// ---------------------------------------------------------------------------

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

pub struct M2TestHost {
    next_id: AtomicU64,
    fill_random_calls: AtomicUsize,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl M2TestHost {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            fill_random_calls: AtomicUsize::new(0),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }

    pub fn fill_random_calls(&self) -> usize {
        self.fill_random_calls.load(Ordering::Acquire)
    }
}

impl Host for M2TestHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0xA5u8; 4096]); pages].into_boxed_slice();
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
        let seq = self.fill_random_calls.fetch_add(1, Ordering::AcqRel) as u64 + 1;
        let mut s = seq.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
        for byte in buf.iter_mut() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            // Ensure non-zero pattern across any buffer length for test verification.
            *byte = (s as u8) | 0x01;
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_760_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

pub fn test_host() -> &'static M2TestHost {
    static HOST: OnceLock<M2TestHost> = OnceLock::new();
    let h = HOST.get_or_init(M2TestHost::new);
    let _ = init_host(h);
    h
}

pub struct TestEnv {
    pub domain: Arc<QuiescenceDomain>,
    pub tasks: Arc<TaskTables>,
    pub vfs: Arc<Vfs>,
    pub _root_mem: MemFs,
    pub thread: RegisteredThread,
    pub fs_ctx: Handle<FsContext>,
    pub fds: Arc<FdTable>,
}

impl TestEnv {
    pub fn new() -> Self {
        let _ = test_host();
        let domain = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&domain)).unwrap());
        let vfs = Vfs::with_tasks(Arc::clone(&tasks)).unwrap();
        let thread = domain.register();
        let root_mem =
            MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, root_mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        let fs_ctx = vfs.create_root_fs_context(&thread, 0o022).unwrap();
        let fds = FdTable::with_default_limit();
        Self {
            domain,
            tasks,
            vfs,
            _root_mem: root_mem,
            thread,
            fs_ctx,
            fds,
        }
    }

    pub fn spawn_task(&self) -> SpawnedTask {
        self.tasks
            .spawn_init_process(&self.thread, TaskHandleSet::default())
            .unwrap()
    }

    pub fn spawn_worker_task(&self) -> (Handle<Task>, PrivateOwner<Task>) {
        let sp = self
            .tasks
            .spawn_init_process(&self.thread, TaskHandleSet::default())
            .unwrap();
        (sp.task, sp.owner)
    }
}

/// Wait until a task enters `WaitKind::Interruptible` (with generous upper bound so CI never flakes).
pub fn wait_until_blocked(tasks: &TaskTables, task: Handle<Task>) {
    for _ in 0..2_000 {
        if tasks.waiters().is_in_interruptible_wait(task) {
            return;
        }
        thread::sleep(Duration::from_millis(1));
    }
    panic!("task {task:?} did not enter interruptible wait in time");
}
