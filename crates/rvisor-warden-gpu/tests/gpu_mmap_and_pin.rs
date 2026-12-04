#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! Guest `mmap` of NVIDIA device files end to end: a static musl x86-64 guest on
//! `PtracePlatform` allocates and maps memory through the ABI-wired `NvidiaProxy` (real
//! 580.196.11 layouts) and maps the device files; each mapping is a host mapping, in the
//! stub at the guest address, of a descriptor the driver stand-in exports. A file in a
//! fresh temporary directory stands in for each broker descriptor's device memory
//! (registered with `register_device_for_test`), so the bytes the guest writes are read
//! back from it here.

#[path = "support/sandbox.rs"]
mod sandbox;

use std::collections::BTreeMap;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{ExtentRun, Prot};
use rvisor_kernel_platform::BackingRegistry;
use rvisor_kernel_sys::TaskExit;
use rvisor_warden_gpu::chardev::{DeviceRegistry, install_nvidia_devices_mappable};
use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, NvidiaProxy};
use rvisor_warden_gpu::object_tree::{RmClientHandle, RmObjectHandle, RmObjectKind};
use rvisor_warden_gpu::passthrough::{
    BrokerFdId, BrokerTransport, CapabilityMask, PassthroughError, TransientMapId, TransientMapping,
};

use sandbox::{PASS_MARKER, TempDir, compile_guest, run_guest};

// Must match `support/gpu_guest.rs`.
const MMAP_CLIENT: u32 = 0xC1D0_0001;
const MMAP_DEVICE: u32 = 0xC1D0_0002;
const SYS_VA: u64 = 0x3000_0000;
const VID_VA: u64 = 0x3100_0000;
const UVM_VA: u64 = 0x3200_0000;
const SYS_PAGES: u64 = 2;
const VID_PAGES: u64 = 3;
const UVM_PAGES: u64 = 2;
const PAGE: u64 = 4096;

const fn mmap_word(va: u64, page: u64) -> u64 {
    0x5EED_0000_0000_0000 | va | page
}

const DRIVER_VERSION: &str = "580.196.11";
const HOST_NODE: &str = "/dev/nvidia7";
const BROKER_FD_BASE: u32 = 0x5A5A_0000;
/// Big enough for the UVM offset; sparse.
const BACKING_LEN: u64 = 1 << 30;
const GUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Driver stand-in in the 580.196.11 layouts: every RM call succeeds as sent; each open
/// descriptor's "device memory" is a file in `dir`.
struct Driver {
    dir: TempDir,
    opened: Mutex<Vec<String>>,
    /// Open broker descriptor -> its backing file.
    open: Mutex<BTreeMap<u32, File>>,
    /// Inodes the registry still has registered; a descriptor must not close under them.
    live_inodes: Arc<Mutex<BTreeMap<u32, u64>>>,
    early_closes: Mutex<u32>,
    /// `("close" | "export", broker descriptor)` in the order they happened.
    events: Mutex<Vec<(&'static str, u32)>>,
    /// Active transient mappings: `TransientMapId -> (ExtentRun, Prot)`.
    transient_live: Mutex<BTreeMap<u64, (ExtentRun, Prot)>>,
    /// History of every transient mapping created.
    transient_ever: Mutex<Vec<(ExtentRun, Prot)>>,
    /// Sequence of `unmap_transient` calls.
    transient_unmapped: Mutex<Vec<u64>>,
    next_transient_id: Mutex<u64>,
}

impl Driver {
    fn new(live_inodes: Arc<Mutex<BTreeMap<u32, u64>>>) -> Self {
        Self {
            dir: TempDir::new("rvisor-gpu-mmap"),
            opened: Mutex::new(Vec::new()),
            open: Mutex::new(BTreeMap::new()),
            live_inodes,
            early_closes: Mutex::new(0),
            events: Mutex::new(Vec::new()),
            transient_live: Mutex::new(BTreeMap::new()),
            transient_ever: Mutex::new(Vec::new()),
            transient_unmapped: Mutex::new(Vec::new()),
            next_transient_id: Mutex::new(1),
        }
    }

    /// Broker descriptor of the `nth` open of `path`.
    fn fd_of(&self, path: &str, nth: usize) -> u32 {
        let opened = self.opened.lock().unwrap();
        let mut hits = (0..).zip(opened.iter()).filter(|(_, p)| *p == path);
        BROKER_FD_BASE + hits.nth(nth).expect("device was opened").0
    }

    fn open_count(&self) -> usize {
        self.open.lock().unwrap().len()
    }

    /// The backing file of broker descriptor `fd` (kept here after close for reading back).
    fn backing(&self, fd: u32) -> File {
        File::open(self.dir.path().join(fd.to_string())).unwrap()
    }
}

fn read_word(file: &File, offset: u64) -> u64 {
    let mut word = [0u8; 8];
    file.read_exact_at(&mut word, offset).unwrap();
    u64::from_le_bytes(word)
}

fn unused<T>() -> Result<T, PassthroughError> {
    Err(PassthroughError::InvalidArgument("unused".into()))
}

impl BrokerTransport for Driver {
    fn open_device(&self, path: &str, _flags: u32) -> Result<BrokerFdId, PassthroughError> {
        let mut opened = self.opened.lock().unwrap();
        opened.push(path.into());
        let fd = BROKER_FD_BASE + opened.len() as u32 - 1;
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.dir.path().join(fd.to_string()))
            .unwrap();
        file.set_len(BACKING_LEN).unwrap();
        self.open.lock().unwrap().insert(fd, file);
        Ok(BrokerFdId(fd))
    }

    fn close_fd(&self, fd: BrokerFdId) -> Result<(), PassthroughError> {
        let file = self.open.lock().unwrap().remove(&fd.0);
        let file = file.ok_or(PassthroughError::UnknownBrokerFd(fd))?;
        self.events.lock().unwrap().push(("close", fd.0));
        let ino = file.metadata().unwrap().ino();
        if self.live_inodes.lock().unwrap().values().any(|&i| i == ino) {
            *self.early_closes.lock().unwrap() += 1;
        }
        Ok(())
    }

    fn ioctl(
        &self,
        _fd: BrokerFdId,
        _request: u64,
        _arena_offset: u64,
        _block: &mut [u8],
    ) -> Result<i32, PassthroughError> {
        Ok(0)
    }

    fn import_fd(&self, _: u32) -> Result<BrokerFdId, PassthroughError> {
        unused()
    }

    fn export_fd(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        unused()
    }

    fn export_device_fd(&self, fd: BrokerFdId) -> Result<OwnedFd, PassthroughError> {
        let open = self.open.lock().unwrap();
        let file = open
            .get(&fd.0)
            .ok_or(PassthroughError::UnknownBrokerFd(fd))?;
        self.events.lock().unwrap().push(("export", fd.0));
        Ok(file.try_clone().unwrap().into())
    }

    fn map_transient(
        &self,
        extent: ExtentRun,
        prot: Prot,
    ) -> Result<TransientMapping, PassthroughError> {
        let mut next = self.next_transient_id.lock().unwrap();
        let id = *next;
        *next += 1;
        self.transient_live
            .lock()
            .unwrap()
            .insert(id, (extent, prot));
        self.transient_ever.lock().unwrap().push((extent, prot));
        Ok(TransientMapping {
            id: TransientMapId(id),
            broker_va: 0x0000_7E00_0000_0000 + id * 0x10_0000,
            len: extent.len,
        })
    }

    fn unmap_transient(&self, id: TransientMapId) -> Result<(), PassthroughError> {
        self.transient_live.lock().unwrap().remove(&id.0);
        self.transient_unmapped.lock().unwrap().push(id.0);
        Ok(())
    }

    fn arm_poll(&self, _: BrokerFdId, _: u32) -> Result<(), PassthroughError> {
        Ok(())
    }

    fn take_poll_latch(&self, _: BrokerFdId) -> Result<u32, PassthroughError> {
        Ok(0)
    }

    fn arena_base(&self) -> u64 {
        0x0000_7F00_0000_0000
    }

    fn arena_capacity(&self) -> usize {
        4 << 20
    }
}

/// The platform's registry, counting what is registered now and ever.
struct TestRegistry {
    platform: Arc<BackingRegistry>,
    live: Arc<Mutex<BTreeMap<u32, u64>>>,
    ever: Mutex<Vec<u32>>,
}

impl DeviceRegistry for TestRegistry {
    fn register(&self, fd: OwnedFd) -> Result<u32, Errno> {
        let ino = File::from(fd.try_clone().unwrap())
            .metadata()
            .unwrap()
            .ino();
        let id = self.platform.register_device_for_test(fd);
        self.live.lock().unwrap().insert(id, ino);
        self.ever.lock().unwrap().push(id);
        Ok(id)
    }

    fn unregister(&self, device_id: u32) {
        assert!(self.platform.unregister_device(device_id));
        assert!(self.live.lock().unwrap().remove(&device_id).is_some());
    }
}

fn proxy(driver: Driver) -> Arc<NvidiaProxy<Driver>> {
    let gpu = HostGpuConfig {
        host_minor: 7,
        host_gpu_id: 0x0B00,
        pci_domain: 0,
        pci_bus: 0x48,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2B85,
        model_name: "mock".into(),
        driver_version: DRIVER_VERSION.into(),
        uuid: GpuUuid::from_bytes([7; 16]),
        total_vram_bytes: 32 << 30,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    };
    let proxy = NvidiaProxy::with_driver_version_str(
        driver,
        vec![gpu],
        CapabilityMask::DEFAULT_COMPUTE,
        DRIVER_VERSION,
        false,
    )
    .unwrap();
    // Stands in for the guest's RM_ALLOC of its root client and device.
    proxy.with_object_tree_mut(|t| {
        let client = RmClientHandle(MMAP_CLIENT);
        t.create_client(client).unwrap();
        let device = RmObjectKind::Device {
            virtual_gpu_index: 0,
        };
        let (root, dev) = (RmObjectHandle(MMAP_CLIENT), RmObjectHandle(MMAP_DEVICE));
        t.alloc_object(client, root, dev, device).unwrap();
    });
    Arc::new(proxy)
}

#[test]
fn gpu_mmap_and_pin_guest_maps_device_files_and_teardown_leaks_nothing() {
    let elf = compile_guest();
    let live = Arc::new(Mutex::new(BTreeMap::new()));
    let proxy = proxy(Driver::new(Arc::clone(&live)));
    let registry = Arc::new(TestRegistry {
        platform: sandbox::platform_registry(),
        live: Arc::clone(&live),
        ever: Mutex::new(Vec::new()),
    });
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"mmap"],
        GUEST_TIMEOUT,
        |vfs, thread, dev| {
            let reg = Arc::clone(&registry) as Arc<dyn DeviceRegistry>;
            install_nvidia_devices_mappable(vfs, thread, dev, Arc::clone(&proxy), reg).unwrap();
        },
        |_| {},
    );
    eprintln!("guest stdout:\n{}", run.stdout);
    assert!(!run.timed_out, "guest timed out; stdout: {}", run.stdout);
    assert_eq!(run.exit, TaskExit::GroupExited(0), "stdout: {}", run.stdout);
    assert!(run.stdout.contains(PASS_MARKER), "stdout: {}", run.stdout);

    // Every byte the guest wrote landed in the descriptor the proxy approved, at the offset.
    let driver = proxy.passthrough().broker();
    let [sys, vid] = [0, 1].map(|nth| driver.backing(driver.fd_of(HOST_NODE, nth)));
    let uvm = driver.backing(driver.fd_of("/dev/nvidia-uvm", 0));
    for page in 0..SYS_PAGES {
        assert_eq!(read_word(&sys, page * PAGE), mmap_word(SYS_VA, page));
    }
    for page in 0..VID_PAGES {
        assert_eq!(read_word(&vid, page * PAGE), mmap_word(VID_VA, page));
    }
    for page in 0..UVM_PAGES {
        assert_eq!(
            read_word(&uvm, UVM_VA + page * PAGE),
            mmap_word(UVM_VA, page)
        );
    }
    // The page anonymous memory replaced kept what the guest had written to the device.
    assert_eq!(read_word(&sys, 0), mmap_word(SYS_VA, 0));

    // `vid` was closed while mapped: its broker descriptor went at its last `munmap`,
    // before the UVM file was first exported, not at teardown.
    let events = driver.events.lock().unwrap().clone();
    let at = |e: (&str, u32)| events.iter().position(|&x| x == e).unwrap();
    let vid_fd = driver.fd_of(HOST_NODE, 1);
    let uvm_fd = driver.fd_of("/dev/nvidia-uvm", 0);
    assert!(at(("close", vid_fd)) < at(("export", uvm_fd)), "{events:?}");
    // `sys` and its duplicate share one open file: two exports, one descriptor.
    let sys_fd = driver.fd_of(HOST_NODE, 0);
    assert_eq!(
        events.iter().filter(|&&e| e == ("export", sys_fd)).count(),
        2
    );

    // The third GPU file never had an mmap context, so nothing of it was handed out.
    let other = driver.backing(driver.fd_of(HOST_NODE, 2));
    assert_eq!(read_word(&other, 0), 0);

    // Teardown with `sys` and UVM still mapped: every registration and broker descriptor
    // is gone, and no descriptor was closed while the platform could still map it.
    assert!(live.lock().unwrap().is_empty(), "registrations leaked");
    let ever = registry.ever.lock().unwrap().clone();
    assert!(ever.len() >= 3, "sys, video and UVM mappings: {ever:?}");
    for id in ever {
        assert!(
            !registry.platform.unregister_device(id),
            "id {id} still registered"
        );
    }
    assert_eq!(driver.open_count(), 0, "broker descriptors leaked");
    assert_eq!(*driver.early_closes.lock().unwrap(), 0);
    assert!(proxy.passthrough().open_fds().is_empty());
}

#[test]
fn gpu_device_copy_read_write_syscalls_work_end_to_end() {
    let elf = compile_guest();
    let live = Arc::new(Mutex::new(BTreeMap::new()));
    let proxy = proxy(Driver::new(Arc::clone(&live)));
    let registry = Arc::new(TestRegistry {
        platform: sandbox::platform_registry(),
        live: Arc::clone(&live),
        ever: Mutex::new(Vec::new()),
    });
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"devcopy"],
        GUEST_TIMEOUT,
        |vfs, thread, dev| {
            let reg = Arc::clone(&registry) as Arc<dyn DeviceRegistry>;
            install_nvidia_devices_mappable(vfs, thread, dev, Arc::clone(&proxy), reg).unwrap();
        },
        |_| {},
    );
    eprintln!("guest stdout:\n{}", run.stdout);
    assert!(!run.timed_out, "guest timed out; stdout: {}", run.stdout);
    assert_eq!(run.exit, TaskExit::GroupExited(0), "stdout: {}", run.stdout);
    assert!(run.stdout.contains(PASS_MARKER), "stdout: {}", run.stdout);

    // Verify the bytes read(2) copied out into device-mapped memory landed in the host backing.
    let driver = proxy.passthrough().broker();
    let sys = driver.backing(driver.fd_of(HOST_NODE, 0));
    let mut sys_span = [0u8; 32];
    sys.read_exact_at(&mut sys_span, PAGE - 16).unwrap();
    assert_eq!(&sys_span, b"GPU_DEVICE_COPY_OUT_TO_DEV_MEM!!");

    // UVM guest-direct writes landed in the backing file and were untouched by the
    // refused warden read(2) (EFAULT).
    let uvm = driver.backing(driver.fd_of("/dev/nvidia-uvm", 0));
    let mut uvm_bytes = [0u8; 16];
    uvm.read_exact_at(&mut uvm_bytes, UVM_VA).unwrap();
    assert_eq!(&uvm_bytes, b"UVM_DIRECT_RW!!!");

    // Teardown leaked nothing.
    assert!(live.lock().unwrap().is_empty(), "registrations leaked");
    assert_eq!(driver.open_count(), 0, "broker descriptors leaked");
    assert_eq!(*driver.early_closes.lock().unwrap(), 0);
    assert!(proxy.passthrough().open_fds().is_empty());
}

#[test]
fn gpu_os_descriptor_pin_backing_end_to_end() {
    let elf = compile_guest();
    let live = Arc::new(Mutex::new(BTreeMap::new()));
    let proxy = proxy(Driver::new(Arc::clone(&live)));
    let registry = Arc::new(TestRegistry {
        platform: sandbox::platform_registry(),
        live: Arc::clone(&live),
        ever: Mutex::new(Vec::new()),
    });
    let run = run_guest(
        &elf,
        &[b"/bin/gpu_guest", b"osdesc"],
        GUEST_TIMEOUT,
        |vfs, thread, dev| {
            let reg = Arc::clone(&registry) as Arc<dyn DeviceRegistry>;
            install_nvidia_devices_mappable(vfs, thread, dev, Arc::clone(&proxy), reg).unwrap();
        },
        |_| {},
    );
    eprintln!("guest stdout:\n{}", run.stdout);
    assert!(!run.timed_out, "guest timed out; stdout: {}", run.stdout);
    assert_eq!(run.exit, TaskExit::GroupExited(0), "stdout: {}", run.stdout);
    assert!(run.stdout.contains(PASS_MARKER), "stdout: {}", run.stdout);

    let driver = proxy.passthrough().broker();
    let ever = driver.transient_ever.lock().unwrap().clone();
    assert_eq!(
        ever.len(),
        2,
        "expected 2 OS-descriptor transient mappings: {ever:?}"
    );
    let rw = Prot::READ.union(Prot::WRITE);
    assert_eq!(ever[0].0.len, 2 * PAGE);
    assert_eq!(ever[0].1, rw);
    assert_eq!(ever[1].0.len, PAGE);
    assert_eq!(ever[1].1, rw);

    // Both transient mappings were unmapped (first by RM_FREE, second by close(ctl)).
    assert!(
        driver.transient_live.lock().unwrap().is_empty(),
        "transient mappings leaked"
    );
    assert_eq!(
        driver.transient_unmapped.lock().unwrap().as_slice(),
        &[1, 2]
    );
    assert_eq!(proxy.os_descriptor_mappings(), 0);
    assert_eq!(driver.open_count(), 0, "broker descriptors leaked");
    assert!(proxy.passthrough().open_fds().is_empty());
}
