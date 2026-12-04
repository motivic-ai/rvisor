use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::fs::File;
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::{BackingRegistry, EventFd, GuestRam, LinuxHost, dirty_page_bytes};

use crate::agent_channel::AgentChannel;
use crate::block::{Block, BlockBackend, VIRTIO_BLK_F_RO};
use crate::console::{Console, ConsoleHandle};
use crate::device::VirtioDevice;
use crate::error::Error;
use crate::mem::{GuestAddress, GuestMemory};
use crate::mmio::MmioTransport;
use crate::net::{Net, NetBackend, NetConfig};
use crate::output::{ConsoleOutput, lock_unpoison};

use super::MachineExit;
use super::lifecycle::{BeginPause, IrqFdInterrupt, Lifecycle, MmioDeviceSlot, RunControl};
use super::loops::{
    CONSOLE_DRAIN_MAX_PASSES, agent_channel_poll_state, drain_console, run_device_loop,
    run_net_loop,
};
use super::mapped::{LazyDevice, MappedMemory};
use super::restore::touched_pages_for_regions;

const VIRTIO_MMIO_SIZE: u64 = 0x1000;

/// A machine view whose CPUID.80000008H:EAX gives `bits` physical and 48 linear address bits.
#[cfg(target_arch = "x86_64")]
fn view_with_physical_bits(bits: u32) -> Vec<u8> {
    let max_leaf = [0x8000_0000, 0, 0, 0x8000_0008, 0, 0, 0];
    let widths = [0x8000_0008, 0, 0, 0x3000 | bits, 0, 0, 0];
    [[4096, 2].as_slice(), &max_leaf, &widths]
        .concat()
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

#[cfg(target_arch = "x86_64")]
#[test]
fn mapped_devices_fit_up_to_the_cpuid_limit() {
    use super::build::VividArch;
    use super::mapped::{LazyMapped, Mapped, place_mapped};
    use crate::pmem::PMEM_ALIGN;
    use crate::x86_64::layout::{MIN_RAM_BYTES, MMIO_WINDOW_END};
    use rvisor_kernel_platform::kvm::x86_64::X86_64;

    let view = view_with_physical_bits(39);
    let limit = X86_64::physical_address_end(&view).unwrap();
    let capacity = (1 << 39) - MMIO_WINDOW_END;
    let base = GuestAddress(MMIO_WINDOW_END);
    let device = |len| {
        Mapped::Lazy(LazyMapped {
            len,
            missing: None,
            prepare: None,
            resolve: Box::new(|_, _, _| unreachable!()),
        })
    };
    let place = |devices: &[Mapped]| place_mapped::<X86_64>(MIN_RAM_BYTES, devices, limit);
    let refused = Err(Error::Device(
        "a mapped file does not fit in the guest's address space",
    ));
    assert_eq!(place(&[device(capacity)]), Ok(vec![(base, capacity)]));
    assert_eq!(place(&[device(capacity + PMEM_ALIGN)]), refused);

    let mut devices = vec![device(capacity - PMEM_ALIGN), device(PMEM_ALIGN)];
    assert_eq!(
        place(&devices),
        Ok(vec![
            (base, capacity - PMEM_ALIGN),
            (GuestAddress((1 << 39) - PMEM_ALIGN), PMEM_ALIGN),
        ])
    );
    devices.push(device(PMEM_ALIGN));
    devices.push(device(0)); // The crossing is refused before inspecting the fourth device.
    assert_eq!(place(&devices), refused);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn high_ram_ends_at_the_cpuid_limit_after_the_mmio_hole() {
    use super::build::physical_address_end;
    use crate::x86_64::layout::{MMIO_WINDOW_END, MMIO_WINDOW_START, RAM_ALIGN, ram_regions};
    use rvisor_kernel_platform::kvm::x86_64::X86_64;

    let view = view_with_physical_bits(39);
    let limit = 1 << 39;
    let fits = limit - (MMIO_WINDOW_END - MMIO_WINDOW_START);
    let check = |bytes| physical_address_end::<X86_64>(&view, bytes, &ram_regions(bytes).unwrap());
    assert_eq!(check(fits), Ok(limit));
    assert_eq!(
        check(fits + RAM_ALIGN),
        Err(Error::RamSizeOverflow {
            bytes: fits + RAM_ALIGN
        })
    );
}

#[test]
fn touched_pages_for_regions_skips_zero_width_accesses() {
    let regions = [(GuestAddress(0), 0x8000), (GuestAddress(0x1_0000), 0x4000)];
    let accesses = [
        (0x1000, 0),    // zero-width at page boundary (must not underflow)
        (0, 0),         // zero-width at region start
        (0x1fff, 4),    // straddles pages 1 and 2 in region 0
        (0x1_2000, 0),  // zero-width in region 1
        (0x1_2010, 16), // page 2 in region 1 -> image offset 0x8000 + 0x2000
        (0x7ff0, 64),   // clamped to end of region 0
    ];
    assert_eq!(
        touched_pages_for_regions(&regions, &accesses, 0x1000),
        vec![(0x1000, 0x2000), (0x7000, 0x1000), (0xa000, 0x1000)]
    );
    assert_eq!(
        touched_pages_for_regions(&regions, &[(0, 0), (0x1000, 0)], 0x1000),
        Vec::<(u64, u64)>::new()
    );
}

#[test]
fn run_control_is_fully_parked_requires_all_threads_parked() {
    let control = RunControl::new(2);
    assert!(!control.is_paused());
    assert!(!control.is_fully_parked());

    assert!(matches!(control.begin_pause(), BeginPause::Started));
    assert!(control.is_paused());
    assert!(
        !control.is_fully_parked(),
        "must not report fully parked while worker threads are still running"
    );

    control.resume();
    assert!(!control.is_paused());
    assert!(!control.is_fully_parked());
}

fn activate_two_queue_transport(
    dev: Box<dyn VirtioDevice>,
    mem: &GuestMemory,
    q_size: u16,
    rx_avail: u64,
    tx_avail: u64,
) -> (MmioTransport, IrqFdInterrupt) {
    use crate::mmio::{
        REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_HIGH, REG_QUEUE_DESC_LOW,
        REG_QUEUE_DEVICE_HIGH, REG_QUEUE_DEVICE_LOW, REG_QUEUE_DRIVER_HIGH, REG_QUEUE_DRIVER_LOW,
        REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL, REG_STATUS, STATUS_ACKNOWLEDGE,
        STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };

    let mut transport = MmioTransport::new(dev).expect("MmioTransport::new");
    let irq = IrqFdInterrupt {
        fd: EventFd::new().expect("irq EventFd"),
    };
    let write_u32 = |t: &mut MmioTransport, off: u64, v: u32| {
        t.write(off, &v.to_le_bytes(), mem, &irq);
    };
    write_u32(&mut transport, REG_STATUS, STATUS_ACKNOWLEDGE);
    write_u32(
        &mut transport,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER,
    );
    write_u32(&mut transport, REG_DRIVER_FEATURES_SEL, 1);
    write_u32(&mut transport, REG_DRIVER_FEATURES, 1);
    write_u32(
        &mut transport,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
    );
    for (q_idx, desc, avail, used) in [
        (0u32, TEST_RX_DESC, rx_avail, TEST_RX_USED),
        (1u32, TEST_TX_DESC, tx_avail, TEST_TX_USED),
    ] {
        write_u32(&mut transport, REG_QUEUE_SEL, q_idx);
        write_u32(&mut transport, REG_QUEUE_NUM, u32::from(q_size));
        write_u32(&mut transport, REG_QUEUE_DESC_LOW, desc as u32);
        write_u32(&mut transport, REG_QUEUE_DESC_HIGH, (desc >> 32) as u32);
        write_u32(&mut transport, REG_QUEUE_DRIVER_LOW, avail as u32);
        write_u32(&mut transport, REG_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
        write_u32(&mut transport, REG_QUEUE_DEVICE_LOW, used as u32);
        write_u32(&mut transport, REG_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
        write_u32(&mut transport, REG_QUEUE_READY, 1);
    }
    write_u32(
        &mut transport,
        REG_STATUS,
        STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
    );
    assert!(transport.is_active());
    (transport, irq)
}

#[test]
fn agent_channel_poll_state_propagates_platform_error() {
    let page = dirty_page_bytes();
    let ram = Arc::new(GuestRam::reserve(16 * page).expect("reserve"));
    let watch = match ram.watch_missing(&[(2 * page, page)], |_, _| Err(PlatformError::Backend(5)))
    {
        Ok(watch) => watch,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping agent_channel_poll_state test: no kernel-mode userfaultfd");
            return;
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    };
    let mem =
        GuestMemory::new([(GuestAddress(TEST_RAM_BASE), Arc::clone(&ram))]).expect("GuestMemory");
    let (agent_dev, _peer) = AgentChannel::pair(8).expect("AgentChannel::pair");
    let agent_sock = agent_dev.socket();
    let rx_avail = TEST_RAM_BASE + 2 * page;
    let tx_avail = TEST_RAM_BASE + 5 * page;
    let (transport, irq) =
        activate_two_queue_transport(Box::new(agent_dev), &mem, 8, rx_avail, tx_avail);
    let slot = MmioDeviceSlot {
        base: 0,
        end: VIRTIO_MMIO_SIZE,
        transport: Mutex::new(transport),
        irq,
        notify: EventFd::new().expect("notify EventFd"),
        console_handle: None,
        agent_socket: Some(Arc::clone(&agent_sock)),
        net_rx_wake: None,
    };

    let res = agent_channel_poll_state(&slot, &agent_sock, &mem);
    assert!(
        res.is_err(),
        "expected PlatformError from failed avail_ring page, got {res:?}"
    );
    drop(watch);
}

#[test]
fn run_net_loop_propagates_platform_error_from_has_available() {
    struct NoopNetBackend;
    impl NetBackend for NoopNetBackend {
        fn send_l3(&mut self, _ip_packet: &[u8]) -> std::io::Result<bool> {
            Ok(true)
        }
        fn recv_l3(&mut self, _out: &mut Vec<u8>) -> std::io::Result<bool> {
            Ok(false)
        }
    }

    let page = dirty_page_bytes();
    let ram = Arc::new(GuestRam::reserve(16 * page).expect("reserve"));
    let watch = match ram.watch_missing(&[(2 * page, page)], |_, _| Err(PlatformError::Backend(5)))
    {
        Ok(watch) => watch,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping run_net_loop test: no kernel-mode userfaultfd");
            return;
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    };
    let mem =
        GuestMemory::new([(GuestAddress(TEST_RAM_BASE), Arc::clone(&ram))]).expect("GuestMemory");
    let net_dev = Net::new(
        Box::new(NoopNetBackend) as Box<dyn NetBackend>,
        NetConfig {
            queue_size: 8,
            ..NetConfig::default()
        },
    )
    .expect("Net::new");
    let rx_avail = TEST_RAM_BASE + 2 * page;
    let tx_avail = TEST_RAM_BASE + 5 * page;
    let (transport, irq) =
        activate_two_queue_transport(Box::new(net_dev), &mem, 8, rx_avail, tx_avail);
    let slot = MmioDeviceSlot {
        base: 0,
        end: VIRTIO_MMIO_SIZE,
        transport: Mutex::new(transport),
        irq,
        notify: EventFd::new().expect("notify EventFd"),
        console_handle: None,
        agent_socket: None,
        net_rx_wake: None,
    };
    let rx_wake = EventFd::new().expect("rx_wake EventFd");
    let control = RunControl::new(1);

    let err = run_net_loop(&slot, rx_wake.as_fd(), &control, &mem);
    assert!(
        err.is_some(),
        "expected Some(PlatformError) from failed RX avail_ring page, got None"
    );
    drop(watch);
}

struct JoinOnDrop<T = ()>(Option<JoinHandle<T>>);

#[test]
fn a_lazy_devices_handle_places_by_phase_and_is_closed_before_its_watch_ends() {
    let page = dirty_page_bytes();
    let a_page = vec![7u8; page as usize];
    let refused = Err(PlatformError::InvalidArgument);
    let ram = Arc::new(GuestRam::reserve(10 * page).expect("reserve"));
    // Unlinked at once: the open file is all the test needs.
    static FILES: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "rvisor-vivid-lazy-device-handle-{}-{}",
        std::process::id(),
        FILES.fetch_add(1, Ordering::Relaxed)
    ));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .expect("create a file");
    std::fs::remove_file(&path).expect("unlink the file");
    file.set_len(10 * page).expect("size the file");
    let piece =
        |memory: &MappedMemory, at: u64, len: u64| memory.map_piece(at, file.as_fd(), at, len);

    // Pages 2 and 3 are the resolver's. Before they are watched the handle places
    // anywhere else, any bytes, and nothing that reaches them.
    let memory = MappedMemory::new(&ram, vec![(2 * page, 4 * page)]);
    assert_eq!(memory.fill(2 * page - 1, &[1, 2]), refused);
    assert_eq!(piece(&memory, 3 * page, page), refused);
    assert_eq!(memory.fill(5, b"placed"), Ok(()));
    assert_eq!(memory.fill(8 * page - 1, &[1, 2]), Ok(()));
    // A piece, then a larger one over it that ends past it.
    assert_eq!(piece(&memory, 5 * page, page), Ok(()));
    assert_eq!(piece(&memory, 4 * page, 3 * page), Ok(()));

    let watch = match ram.watch_missing(&[(2 * page, 2 * page)], |_, _| Ok(())) {
        Ok(watch) => watch,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid lazy device handle test: no kernel-mode userfaultfd");
            return;
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    };
    let device = LazyDevice {
        memory: memory.clone(),
        _watch: Some(watch),
    };
    memory.start_watching();

    // Watched, it supplies the resolver's pages and refuses the rest.
    assert_eq!(memory.fill(0, &a_page), refused);
    assert_eq!(piece(&memory, 6 * page, page), refused);
    assert_eq!(piece(&memory, 3 * page, 2 * page), refused);
    assert_eq!(memory.fill(2 * page, &a_page), Ok(()));
    let mut placed = [0u8; 6];
    ram.read(5, &mut placed).expect("read what was placed");
    assert_eq!(&placed, b"placed");
    // Pages 1 and 9 have no resolver and nothing placed: bytes were copied into page 0
    // and across where pages 7 and 8 meet, and pages 4 to 6 are file pieces.
    for at in 0..10 {
        assert_eq!(
            memory.starts_as_zeroes(at * page, (at + 1) * page),
            [1, 9].contains(&at),
            "page {at}"
        );
    }

    // The memory outlives the device here. Its handle is closed all the same, so no
    // piece is mapped over memory whose watch has ended.
    drop(device);
    assert_eq!(piece(&memory, 3 * page, page), refused);
    assert_eq!(memory.fill(3 * page, &a_page), refused);
}

impl<T> Drop for JoinOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

struct ControlWorkersGuard {
    control: Arc<RunControl>,
    notifys: Vec<Arc<EventFd>>,
    handles: Vec<JoinHandle<()>>,
}

impl Drop for ControlWorkersGuard {
    fn drop(&mut self) {
        self.control.request_end(MachineExit::Stopped);
        for notify in &self.notifys {
            let _ = notify.signal();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

#[test]
fn run_control_pause_resume_and_idempotence() {
    let control = Arc::new(RunControl::new(2));
    let notify = Arc::new(EventFd::new().expect("EventFd::new"));
    let ticks = Arc::new(AtomicU64::new(0));
    let dev_passes = Arc::new(AtomicU64::new(0));

    let c0 = Arc::clone(&control);
    let t0 = Arc::clone(&ticks);
    let h0 = thread::spawn(move || {
        loop {
            match c0.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused if !c0.park_until_resumed_or_ended() => break,
                Lifecycle::Paused => continue,
                Lifecycle::Running => {}
            }
            t0.fetch_add(1, Ordering::Relaxed);
            thread::yield_now();
        }
    });

    let c1 = Arc::clone(&control);
    let n1 = Arc::clone(&notify);
    let p1 = Arc::clone(&dev_passes);
    let h1 = thread::spawn(move || {
        loop {
            match c1.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused if !c1.park_until_resumed_or_ended() => break,
                Lifecycle::Paused => continue,
                Lifecycle::Running => {}
            }
            if n1.wait().is_err() {
                break;
            }
            match c1.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused => {
                    let _ = n1.signal();
                    continue;
                }
                Lifecycle::Running => {}
            }
            p1.fetch_add(1, Ordering::AcqRel);
        }
    });

    let _guard = ControlWorkersGuard {
        control: Arc::clone(&control),
        notifys: vec![Arc::clone(&notify)],
        handles: vec![h0, h1],
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    while ticks.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline, "worker did not advance");
        thread::sleep(Duration::from_millis(1));
    }

    // Resume while running is a no-op.
    assert!(!control.is_paused());
    control.resume();
    assert!(!control.is_paused());

    // Pause parks both threads.
    assert!(matches!(control.begin_pause(), BeginPause::Started));
    notify.signal().expect("signal device");
    assert_eq!(control.wait_all_parked(), Ok(()));
    assert!(control.is_paused());
    assert!(control.is_fully_parked());

    // Second pause while already paused is a no-op.
    assert!(matches!(control.begin_pause(), BeginPause::AlreadyPaused));

    let frozen = ticks.load(Ordering::Relaxed);
    for _ in 0..3 {
        thread::sleep(Duration::from_millis(15));
        assert_eq!(ticks.load(Ordering::Relaxed), frozen);
    }

    // Resume lets progress continue.
    control.resume();
    assert!(!control.is_paused());
    let deadline = Instant::now() + Duration::from_secs(5);
    while ticks.load(Ordering::Relaxed) <= frozen {
        assert!(
            Instant::now() < deadline,
            "worker did not advance after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn run_control_notification_while_parked_is_serviced_on_resume() {
    let control = Arc::new(RunControl::new(1));
    let notify = Arc::new(EventFd::new().expect("EventFd::new"));
    let work_queued = Arc::new(AtomicBool::new(false));
    let serviced = Arc::new(AtomicU64::new(0));

    let c = Arc::clone(&control);
    let n = Arc::clone(&notify);
    let w = Arc::clone(&work_queued);
    let s = Arc::clone(&serviced);
    let h = thread::spawn(move || {
        loop {
            match c.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused if !c.park_until_resumed_or_ended() => break,
                Lifecycle::Paused => continue,
                Lifecycle::Running => {}
            }
            if n.wait().is_err() {
                break;
            }
            match c.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused => {
                    let _ = n.signal();
                    continue;
                }
                Lifecycle::Running => {}
            }
            if w.swap(false, Ordering::AcqRel) {
                s.fetch_add(1, Ordering::AcqRel);
            }
        }
    });

    let _guard = ControlWorkersGuard {
        control: Arc::clone(&control),
        notifys: vec![Arc::clone(&notify)],
        handles: vec![h],
    };

    // Pause the device thread.
    assert!(matches!(control.begin_pause(), BeginPause::Started));
    notify.signal().expect("wake device for pause");
    assert_eq!(control.wait_all_parked(), Ok(()));

    // Deliver a notification while the device thread is parked.
    work_queued.store(true, Ordering::Release);
    notify.signal().expect("notify while parked");

    for _ in 0..3 {
        thread::sleep(Duration::from_millis(15));
        assert_eq!(
            serviced.load(Ordering::Acquire),
            0,
            "work must not be serviced while parked"
        );
    }

    // Resume without sending any further notification: the counter kept in `EventFd`
    // wakes the device thread and services the queued work.
    control.resume();
    let deadline = Instant::now() + Duration::from_secs(5);
    while serviced.load(Ordering::Acquire) == 0 {
        assert!(
            Instant::now() < deadline,
            "notification arriving while parked was not serviced after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(serviced.load(Ordering::Acquire), 1);
}

#[test]
fn run_control_end_racing_with_pause_returns_machine_ended() {
    let control = Arc::new(RunControl::new(2));
    let (parked_tx, parked_rx) = std::sync::mpsc::channel();
    let (release_end_tx, release_end_rx) = std::sync::mpsc::channel();

    // Worker 0 parks normally on pause.
    let c0 = Arc::clone(&control);
    let h0 = thread::spawn(move || {
        loop {
            match c0.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused => {
                    let _ = parked_tx.send(());
                    if !c0.park_until_resumed_or_ended() {
                        break;
                    }
                    continue;
                }
                Lifecycle::Running => {}
            }
            thread::yield_now();
        }
    });

    // Worker 1 ends the machine instead of parking once triggered.
    let c1 = Arc::clone(&control);
    let h1 = thread::spawn(move || {
        if release_end_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            c1.request_end(MachineExit::Reset);
        }
    });

    let mut guard = ControlWorkersGuard {
        control: Arc::clone(&control),
        notifys: Vec::new(),
        handles: vec![h0, h1],
    };

    assert!(matches!(control.begin_pause(), BeginPause::Started));
    parked_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker 0 reached pause check");

    let c_wait = Arc::clone(&control);
    let waiter = thread::spawn(move || c_wait.wait_all_parked());
    let mut waiter_guard = JoinOnDrop(Some(waiter));

    release_end_tx.send(()).expect("trigger worker 1 end");
    let res = waiter_guard
        .0
        .take()
        .expect("waiter")
        .join()
        .expect("waiter join");
    assert_eq!(res, Err(Error::MachineEnded));
    assert!(!control.is_paused());
    assert_eq!(control.recorded_exit(), Some(MachineExit::Reset));
    assert!(matches!(control.begin_pause(), BeginPause::Ended));

    // Both workers must exit promptly.
    for h in guard.handles.drain(..) {
        h.join().expect("worker join");
    }
}

#[test]
fn run_control_end_and_wait_exit_deadline_while_paused() {
    let control = Arc::new(RunControl::new(1));
    let c0 = Arc::clone(&control);
    let h0 = thread::spawn(move || {
        loop {
            match c0.lifecycle() {
                Lifecycle::Ended => break,
                Lifecycle::Paused if !c0.park_until_resumed_or_ended() => break,
                Lifecycle::Paused => continue,
                Lifecycle::Running => {}
            }
            thread::yield_now();
        }
    });

    let mut guard = ControlWorkersGuard {
        control: Arc::clone(&control),
        notifys: Vec::new(),
        handles: vec![h0],
    };

    assert!(matches!(control.begin_pause(), BeginPause::Started));
    assert_eq!(control.wait_all_parked(), Ok(()));
    assert!(control.is_paused());

    // `wait_exit_result` respects its deadline while paused and keeps the machine paused.
    let t0 = Instant::now();
    assert_eq!(
        control.wait_exit_result(t0 + Duration::from_millis(30)),
        None
    );
    assert!(t0.elapsed() >= Duration::from_millis(20));
    assert!(control.is_paused());

    // Ending while paused wakes the parked worker so it exits cleanly.
    assert!(control.request_end(MachineExit::Stopped));
    assert!(!control.is_paused());
    assert_eq!(
        control.wait_exit_result(Instant::now() + Duration::from_secs(5)),
        Some(MachineExit::Stopped)
    );
    for h in guard.handles.drain(..) {
        h.join().expect("worker exited after stop while paused");
    }
}

#[test]
fn boxed_block_backend_works_in_block_device() {
    struct DummyBackend;
    impl BlockBackend for DummyBackend {
        fn len(&self) -> u64 {
            4096
        }
        fn read_at(&self, _offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            buf.fill(0x5a);
            Ok(())
        }
        fn write_at(&self, _offset: u64, _buf: &[u8]) -> std::io::Result<()> {
            Ok(())
        }
        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let boxed: Box<dyn BlockBackend> = Box::new(DummyBackend);
    let blk = Block::new(boxed, true, 16).expect("Block::new with Box<dyn BlockBackend>");
    assert_ne!(blk.features() & VIRTIO_BLK_F_RO, 0);
}

struct ConsoleLoopFixture {
    mem: Arc<GuestMemory>,
    dev: Arc<MmioDeviceSlot>,
    handle: ConsoleHandle,
    output: ConsoleOutput,
    control: Arc<RunControl>,
}

const TEST_RAM_BASE: u64 = 0x1000_0000;
const TEST_RX_DESC: u64 = TEST_RAM_BASE + 0x1000;
const TEST_RX_AVAIL: u64 = TEST_RAM_BASE + 0x2000;
const TEST_RX_USED: u64 = TEST_RAM_BASE + 0x3000;
const TEST_TX_DESC: u64 = TEST_RAM_BASE + 0x4000;
const TEST_TX_AVAIL: u64 = TEST_RAM_BASE + 0x5000;
const TEST_TX_USED: u64 = TEST_RAM_BASE + 0x6000;
const TEST_BUF_BASE: u64 = TEST_RAM_BASE + 0x1_0000;

fn make_console_loop_fixture(
    ram_bytes: usize,
    q_size: u16,
    ring_cap: usize,
    capture_cap: usize,
) -> ConsoleLoopFixture {
    make_console_loop_fixture_with_caps(ram_bytes, q_size, ring_cap, 64, capture_cap)
}

fn make_console_loop_fixture_with_caps(
    ram_bytes: usize,
    q_size: u16,
    ring_cap: usize,
    in_ring_cap: usize,
    capture_cap: usize,
) -> ConsoleLoopFixture {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    let mem = Arc::new(
        GuestMemory::new([(GuestAddress(TEST_RAM_BASE), Arc::new(ram))]).expect("GuestMemory"),
    );

    let (console, handle) = Console::new(ring_cap, in_ring_cap, q_size).expect("Console::new");
    let (transport, irq) = activate_two_queue_transport(
        Box::new(console),
        &mem,
        q_size,
        TEST_RX_AVAIL,
        TEST_TX_AVAIL,
    );

    let dev = Arc::new(MmioDeviceSlot {
        base: 0,
        end: VIRTIO_MMIO_SIZE,
        transport: Mutex::new(transport),
        irq,
        notify: EventFd::new().expect("notify EventFd"),
        console_handle: Some(handle.clone()),
        agent_socket: None,
        net_rx_wake: None,
    });
    ConsoleLoopFixture {
        mem,
        dev,
        handle,
        output: ConsoleOutput::new(capture_cap),
        control: Arc::new(RunControl::new(1)),
    }
}

fn write_tx_desc(mem: &GuestMemory, idx: u16, addr: u64, len: u32) {
    let mut raw = [0u8; 16];
    raw[0..8].copy_from_slice(&addr.to_le_bytes());
    raw[8..12].copy_from_slice(&len.to_le_bytes());
    mem.write(GuestAddress(TEST_TX_DESC + u64::from(idx) * 16), &raw)
        .expect("write tx desc");
}

struct DeviceLoopGuard {
    control: Arc<RunControl>,
    dev: Arc<MmioDeviceSlot>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for DeviceLoopGuard {
    fn drop(&mut self) {
        self.control.request_end(MachineExit::Stopped);
        let _ = self.dev.notify.signal();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn console_pause_parks_at_request_boundary_past_drain_budget() {
    use crate::console::TX_QUEUE;

    const Q_SIZE: u16 = 256;
    const RING_CAP: usize = 16;
    const CHAIN_LEN: usize = 2400;
    const TOTAL_CHAINS: usize = 256;
    const TOTAL_BYTES: usize = TOTAL_CHAINS * CHAIN_LEN;
    const PREFIX: &[u8; 16] = b"VIVID-CON-PAUSE!";

    let f = make_console_loop_fixture(1024 * 1024, Q_SIZE, RING_CAP, TOTAL_BYTES);
    let mut expected = vec![0u8; TOTAL_BYTES];
    expected[..PREFIX.len()].copy_from_slice(PREFIX);
    for (i, b) in expected[PREFIX.len()..].iter_mut().enumerate() {
        *b = ((i % 127) as u8) | 0x80;
    }
    f.mem
        .write(GuestAddress(TEST_BUF_BASE), &expected)
        .expect("write tx payload");
    for i in 0..TOTAL_CHAINS {
        let addr = TEST_BUF_BASE + (i * CHAIN_LEN) as u64;
        write_tx_desc(&f.mem, i as u16, addr, CHAIN_LEN as u32);
        f.mem
            .store_u16(
                GuestAddress(TEST_TX_AVAIL + 4 + (i as u64) * 2),
                i as u16,
                Ordering::Relaxed,
            )
            .expect("avail ring");
    }
    f.mem
        .store_u16(
            GuestAddress(TEST_TX_AVAIL + 2),
            TOTAL_CHAINS as u16,
            Ordering::Release,
        )
        .expect("avail idx");

    let dev_t = Arc::clone(&f.dev);
    let ctrl_t = Arc::clone(&f.control);
    let mem_t = Arc::clone(&f.mem);
    let out_t = f.output.clone();
    let worker = thread::spawn(move || {
        run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
    });
    let _guard = DeviceLoopGuard {
        control: Arc::clone(&f.control),
        dev: Arc::clone(&f.dev),
        handle: Some(worker),
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    f.dev.notify.signal().expect("initial tx notify");
    assert!(
        f.output.wait_for(PREFIX, deadline),
        "console did not emit initial bytes before deadline"
    );

    assert!(matches!(f.control.begin_pause(), BeginPause::Started));
    f.dev.notify.signal().expect("wake device for pause");
    assert_eq!(f.control.wait_all_parked(), Ok(()));

    let used_at_pause = f
        .mem
        .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
        .expect("used at pause");
    // A late pause finds every chain done: weaker, never wrong. The budget path has its
    // own count-based test below.
    assert!(used_at_pause >= 1, "pause before the first chain completed");
    let in_flight = lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight();
    assert_eq!(
        in_flight, 0,
        "console parked with in-flight TX chain (used={used_at_pause})"
    );
    assert_eq!(
        f.handle.output_len(),
        0,
        "console output ring still had unread bytes when parked"
    );
    let expected_bytes_at_pause = usize::from(used_at_pause) * CHAIN_LEN;
    assert_eq!(
        f.output.total_written(),
        expected_bytes_at_pause as u64,
        "captured byte count did not match completed chains at pause"
    );
    assert_eq!(
        f.output.snapshot().as_slice(),
        &expected[..expected_bytes_at_pause],
        "captured bytes at pause did not match completed chains in order"
    );

    for sample in 0..3 {
        thread::sleep(Duration::from_millis(15));
        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used sample"),
            used_at_pause,
            "used.idx moved while paused (sample {sample})"
        );
        assert_eq!(
            f.output.total_written(),
            expected_bytes_at_pause as u64,
            "captured output moved while paused (sample {sample})"
        );
        assert_eq!(
            f.handle.output_len(),
            0,
            "output ring changed while paused (sample {sample})"
        );
    }

    // Resume with no further guest notification: the remaining chains must complete in order.
    f.control.resume();
    let resume_deadline = Instant::now() + Duration::from_secs(5);
    while f
        .mem
        .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
        .expect("used resume")
        < TOTAL_CHAINS as u16
        || f.output.total_written() < TOTAL_BYTES as u64
    {
        assert!(
            Instant::now() < resume_deadline,
            "remaining TX chains did not finish after resume"
        );
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight(),
        0
    );
    assert_eq!(f.handle.output_len(), 0);
    assert_eq!(f.output.snapshot(), expected);
}

#[test]
fn console_pause_bound_stops_after_at_most_one_pending_chain() {
    use crate::console::TX_QUEUE;

    struct PublisherGuard {
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl Drop for PublisherGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    const Q_SIZE: u16 = 128;
    const RING_CAP: usize = 64;
    // Not a multiple of `RING_CAP`: the ring has room when the pending chain ends, so a pop
    // of the next chain would show.
    const CHAIN_LEN: usize = 500;

    let spawn_publisher = |mem: Arc<GuestMemory>, dev: Option<Arc<MmioDeviceSlot>>| {
        let payload = vec![0x5au8; CHAIN_LEN];
        for i in 0..Q_SIZE {
            let addr = TEST_BUF_BASE + u64::from(i) * (CHAIN_LEN as u64);
            mem.write(GuestAddress(addr), &payload)
                .expect("write chain");
            write_tx_desc(&mem, i, addr, CHAIN_LEN as u32);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        let h = thread::spawn(move || {
            let mut next_avail: u16 = 0;
            while !stop_t.load(Ordering::Acquire) {
                let used = mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("pub used");
                if next_avail.wrapping_sub(used) < Q_SIZE {
                    let slot = next_avail & (Q_SIZE - 1);
                    mem.store_u16(
                        GuestAddress(TEST_TX_AVAIL + 4 + u64::from(slot) * 2),
                        slot,
                        Ordering::Relaxed,
                    )
                    .expect("pub avail ring");
                    next_avail = next_avail.wrapping_add(1);
                    mem.store_u16(
                        GuestAddress(TEST_TX_AVAIL + 2),
                        next_avail,
                        Ordering::Release,
                    )
                    .expect("pub avail idx");
                    if let Some(d) = &dev {
                        let _ = d.notify.signal();
                    }
                } else {
                    thread::yield_now();
                }
            }
        });
        PublisherGuard {
            stop,
            handle: Some(h),
        }
    };

    // 1. Pause requested with one pending TX chain: drain finishes only that 1 chain even
    // while a guest thread continuously refills the transmit queue.
    {
        let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
        let _pub_guard = spawn_publisher(Arc::clone(&f.mem), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while f
            .mem
            .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
            .expect("avail fill")
            < Q_SIZE
        {
            assert!(Instant::now() < deadline, "publisher did not fill ring");
            thread::yield_now();
        }

        let mut transport = lock_unpoison(&f.dev.transport);
        let _ = transport.notify_queue(TX_QUEUE, &f.mem, &f.dev.irq);
        assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 1);
        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used before"),
            0
        );

        assert!(matches!(f.control.begin_pause(), BeginPause::Started));
        assert!(drain_console(
            &mut transport,
            &f.handle,
            &f.output,
            &f.mem,
            &f.dev.irq,
            &f.control,
        ));

        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used after pause drain"),
            1,
            "pause drain popped more than the single pending chain"
        );
        assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 0);
        assert_eq!(f.handle.output_len(), 0);
        assert_eq!(f.output.total_written(), CHAIN_LEN as u64);
        assert!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                .expect("avail after")
                > 1
        );
    }

    // 2. Pass budget spent without pause: finishes the budget plus at most the 1 pending
    // chain despite continuous guest publishing.
    {
        let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
        let _pub_guard = spawn_publisher(Arc::clone(&f.mem), None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while f
            .mem
            .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
            .expect("avail fill 2")
            < Q_SIZE
        {
            assert!(Instant::now() < deadline, "publisher did not fill ring");
            thread::yield_now();
        }

        let mut transport = lock_unpoison(&f.dev.transport);
        let _ = transport.notify_queue(TX_QUEUE, &f.mem, &f.dev.irq);
        assert!(drain_console(
            &mut transport,
            &f.handle,
            &f.output,
            &f.mem,
            &f.dev.irq,
            &f.control,
        ));

        let budget_chains = (CONSOLE_DRAIN_MAX_PASSES * RING_CAP / CHAIN_LEN) as u16;
        let expected_used = budget_chains + 1;
        let used = f
            .mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used budget");
        assert_eq!(
            used, expected_used,
            "budget drain completed {used} chains, expected {budget_chains} + 1 pending"
        );
        assert_eq!(transport.queues()[TX_QUEUE].in_flight(), 0);
        assert_eq!(f.handle.output_len(), 0);
        assert_eq!(
            f.output.total_written(),
            u64::from(expected_used) * CHAIN_LEN as u64
        );
        assert_ne!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_AVAIL + 2), Ordering::Acquire)
                .expect("avail after budget"),
            used
        );
    }

    // 3. Live device loop pauses cleanly at a request boundary under continuous guest
    // publishing and notifications, and nothing moves while parked.
    {
        let f = make_console_loop_fixture(256 * 1024, Q_SIZE, RING_CAP, 64 * 1024);
        let dev_t = Arc::clone(&f.dev);
        let ctrl_t = Arc::clone(&f.control);
        let mem_t = Arc::clone(&f.mem);
        let out_t = f.output.clone();
        let worker = thread::spawn(move || {
            run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
        });
        let _dev_guard = DeviceLoopGuard {
            control: Arc::clone(&f.control),
            dev: Arc::clone(&f.dev),
            handle: Some(worker),
        };
        let _pub_guard = spawn_publisher(Arc::clone(&f.mem), Some(Arc::clone(&f.dev)));

        let deadline = Instant::now() + Duration::from_secs(5);
        while f.output.total_written() == 0 {
            assert!(Instant::now() < deadline, "device did not start draining");
            thread::sleep(Duration::from_millis(1));
        }

        assert!(matches!(f.control.begin_pause(), BeginPause::Started));
        f.dev.notify.signal().expect("wake device for pause");
        assert_eq!(f.control.wait_all_parked(), Ok(()));

        let used_at_pause = f
            .mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used live pause");
        let total_at_pause = f.output.total_written();
        assert_eq!(
            lock_unpoison(&f.dev.transport).queues()[TX_QUEUE].in_flight(),
            0
        );
        assert_eq!(f.handle.output_len(), 0);
        assert_eq!(total_at_pause % (CHAIN_LEN as u64), 0);

        for sample in 0..3 {
            thread::sleep(Duration::from_millis(15));
            assert_eq!(
                f.mem
                    .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                    .expect("used live sample"),
                used_at_pause,
                "used.idx moved while paused (sample {sample})"
            );
            assert_eq!(
                f.output.total_written(),
                total_at_pause,
                "captured output moved while paused (sample {sample})"
            );
        }
    }
}

#[test]
fn device_loop_preserves_coalesced_guest_notification_across_pause() {
    const Q_SIZE: u16 = 8;
    const WARMUP: &[u8] = b"warmup";
    const COALESCED: &[u8] = b"coalesced-tx";

    let f = make_console_loop_fixture(128 * 1024, Q_SIZE, 64, 4096);
    f.mem
        .write(GuestAddress(TEST_BUF_BASE), WARMUP)
        .expect("write warmup");
    write_tx_desc(&f.mem, 0, TEST_BUF_BASE, WARMUP.len() as u32);
    f.mem
        .store_u16(GuestAddress(TEST_TX_AVAIL + 4), 0, Ordering::Relaxed)
        .expect("avail 0");
    f.mem
        .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 1, Ordering::Release)
        .expect("avail idx 1");

    let dev_t = Arc::clone(&f.dev);
    let ctrl_t = Arc::clone(&f.control);
    let mem_t = Arc::clone(&f.mem);
    let out_t = f.output.clone();
    let worker = thread::spawn(move || {
        run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
    });
    let _guard = DeviceLoopGuard {
        control: Arc::clone(&f.control),
        dev: Arc::clone(&f.dev),
        handle: Some(worker),
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    f.dev.notify.signal().expect("warmup notify");
    assert!(f.output.wait_for(WARMUP, deadline));
    while f
        .mem
        .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
        .expect("used warmup")
        < 1
    {
        assert!(Instant::now() < deadline, "warmup chain did not complete");
        thread::sleep(Duration::from_millis(1));
    }

    // Catch the device thread while it is blocked inside `dev.notify.wait()`.
    let mut caught_in_wait = false;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        assert!(matches!(f.control.begin_pause(), BeginPause::Started));
        thread::sleep(Duration::from_millis(10));
        if !f.control.all_parked() {
            caught_in_wait = true;
            break;
        }
        f.control.resume();
    }
    assert!(
        caught_in_wait,
        "device thread did not settle inside notify.wait()"
    );

    // Publish a guest TX chain and deliver one wake-up so the guest notification and the
    // pause wake-up coalesce into a single `wait()` return that zeroes the eventfd counter.
    let addr1 = TEST_BUF_BASE + 0x100;
    f.mem
        .write(GuestAddress(addr1), COALESCED)
        .expect("write coalesced");
    write_tx_desc(&f.mem, 1, addr1, COALESCED.len() as u32);
    f.mem
        .store_u16(GuestAddress(TEST_TX_AVAIL + 6), 1, Ordering::Relaxed)
        .expect("avail 1");
    f.mem
        .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 2, Ordering::Release)
        .expect("avail idx 2");
    f.dev.notify.signal().expect("coalesced wake");

    assert_eq!(f.control.wait_all_parked(), Ok(()));

    for sample in 0..3 {
        thread::sleep(Duration::from_millis(15));
        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
                .expect("used parked"),
            1,
            "coalesced chain serviced while parked (sample {sample})"
        );
    }

    // Resume with no further guest notification: the put-back signal must wake the device.
    f.control.resume();
    let resume_deadline = Instant::now() + Duration::from_secs(2);
    assert!(
        f.output.wait_for(COALESCED, resume_deadline),
        "coalesced guest notification was lost across pause/resume"
    );
    assert_eq!(
        f.mem
            .load_u16(GuestAddress(TEST_TX_USED + 2), Ordering::Acquire)
            .expect("used after resume"),
        2
    );
}

#[test]
fn device_loop_delivers_console_input_on_every_path() {
    use crate::queue::VIRTQ_DESC_F_WRITE;

    const Q_SIZE: u16 = 32;
    const IN_CAP: usize = 16;
    const RX_BUF_BASE: u64 = TEST_BUF_BASE;
    const TX_BUF_BASE: u64 = TEST_BUF_BASE + 0x4000;

    let f = make_console_loop_fixture_with_caps(256 * 1024, Q_SIZE, 16, IN_CAP, 64 * 1024);
    let write_rx_desc = |idx: u16, addr: u64, len: u32| {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&addr.to_le_bytes());
        raw[8..12].copy_from_slice(&len.to_le_bytes());
        raw[12..14].copy_from_slice(&VIRTQ_DESC_F_WRITE.to_le_bytes());
        f.mem
            .write(GuestAddress(TEST_RX_DESC + u64::from(idx) * 16), &raw)
            .expect("write rx desc");
    };
    let mut next_rx_avail: u16 = 0;
    let mut post_rx = |idx: u16, len: u32| -> u64 {
        let addr = RX_BUF_BASE + u64::from(idx) * 64;
        f.mem
            .write(GuestAddress(addr), &vec![0xa5u8; len as usize])
            .expect("sentinel rx buf");
        write_rx_desc(idx, addr, len);
        let slot = next_rx_avail & (Q_SIZE - 1);
        f.mem
            .store_u16(
                GuestAddress(TEST_RX_AVAIL + 4 + u64::from(slot) * 2),
                idx,
                Ordering::Relaxed,
            )
            .expect("rx avail ring");
        next_rx_avail = next_rx_avail.wrapping_add(1);
        f.mem
            .store_u16(
                GuestAddress(TEST_RX_AVAIL + 2),
                next_rx_avail,
                Ordering::Release,
            )
            .expect("rx avail idx");
        addr
    };
    let mut last_rx_used: u16 = 0;
    let mut wait_rx_bytes = |expected: &[u8], deadline: Instant| {
        let mut got = Vec::new();
        while got.len() < expected.len() {
            let used_idx = f
                .mem
                .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
                .expect("rx used idx");
            while last_rx_used != used_idx {
                let slot = u64::from(last_rx_used & (Q_SIZE - 1));
                let elem = TEST_RX_USED + 4 + slot * 8;
                let head = f
                    .mem
                    .load_u32(GuestAddress(elem), Ordering::Relaxed)
                    .expect("rx used id");
                let len = f
                    .mem
                    .load_u32(GuestAddress(elem + 4), Ordering::Relaxed)
                    .expect("rx used len") as usize;
                let mut chunk = vec![0u8; len];
                f.mem
                    .read(GuestAddress(RX_BUF_BASE + u64::from(head) * 64), &mut chunk)
                    .expect("read rx payload");
                got.extend_from_slice(&chunk);
                last_rx_used = last_rx_used.wrapping_add(1);
            }
            if got.len() < expected.len() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for RX bytes: got {:?}, expected {:?}",
                    String::from_utf8_lossy(&got),
                    String::from_utf8_lossy(expected)
                );
                thread::sleep(Duration::from_millis(1));
            }
        }
        assert_eq!(got.as_slice(), expected);
    };

    let dev_t = Arc::clone(&f.dev);
    let ctrl_t = Arc::clone(&f.control);
    let mem_t = Arc::clone(&f.mem);
    let out_t = f.output.clone();
    let worker = thread::spawn(move || {
        run_device_loop(&dev_t, &ctrl_t, &mem_t, &out_t);
    });
    let _guard = DeviceLoopGuard {
        control: Arc::clone(&f.control),
        dev: Arc::clone(&f.dev),
        handle: Some(worker),
    };
    let deadline = Instant::now() + Duration::from_secs(5);

    // Path 1: guest already has an RX buffer posted; host writes and signals notify.
    post_rx(0, 64);
    assert_eq!(f.handle.write_input(b"already-posted"), 14);
    f.dev.notify.signal().expect("signal path 1");
    wait_rx_bytes(b"already-posted", deadline);

    // Path 2: host writes (filling the bounded ring) before guest posts RX buffers.
    assert_eq!(f.handle.write_input(b"0123456789abcdefOVERFLOW"), IN_CAP);
    assert_eq!(f.handle.write_input(b"z"), 0);
    f.dev.notify.signal().expect("signal path 2 before rx");
    post_rx(1, 8);
    post_rx(2, 64);
    f.dev.notify.signal().expect("guest rx queue notify");
    wait_rx_bytes(b"0123456789abcdef", deadline);

    // Path 3: input arrives while device thread is busy in a TX pass.
    let tx_payload = vec![b'T'; 512];
    for i in 0..16u16 {
        let addr = TX_BUF_BASE + u64::from(i) * 512;
        f.mem.write(GuestAddress(addr), &tx_payload).expect("tx");
        write_tx_desc(&f.mem, i, addr, 512);
        f.mem
            .store_u16(
                GuestAddress(TEST_TX_AVAIL + 4 + u64::from(i) * 2),
                i,
                Ordering::Relaxed,
            )
            .expect("tx avail ring");
    }
    f.mem
        .store_u16(GuestAddress(TEST_TX_AVAIL + 2), 16, Ordering::Release)
        .expect("tx avail idx");
    post_rx(3, 64);
    f.dev.notify.signal().expect("start tx pass");
    while f.output.total_written() == 0 {
        assert!(Instant::now() < deadline, "tx pass did not start");
        thread::yield_now();
    }
    assert_eq!(f.handle.write_input(b"mid-pass"), 8);
    f.dev.notify.signal().expect("signal mid-pass");
    wait_rx_bytes(b"mid-pass", deadline);

    // Path 4: machine is paused when host writes; nothing arrives until resume.
    let rx_paused_addr = post_rx(4, 64);
    assert!(matches!(f.control.begin_pause(), BeginPause::Started));
    f.dev.notify.signal().expect("wake for pause");
    assert_eq!(f.control.wait_all_parked(), Ok(()));

    let used_at_pause = f
        .mem
        .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
        .expect("used at pause");
    assert_eq!(f.handle.write_input(b"while-paused"), 12);
    f.dev.notify.signal().expect("signal while paused");

    for sample in 0..3 {
        thread::sleep(Duration::from_millis(15));
        assert_eq!(
            f.mem
                .load_u16(GuestAddress(TEST_RX_USED + 2), Ordering::Acquire)
                .expect("used parked sample"),
            used_at_pause,
            "RX delivered while paused (sample {sample})"
        );
        let mut probe = [0u8; 12];
        f.mem
            .read(GuestAddress(rx_paused_addr), &mut probe)
            .expect("read paused sentinel");
        assert_eq!(
            probe, [0xa5u8; 12],
            "RX guest buffer modified while paused (sample {sample})"
        );
    }

    // Resume with no further notify signal: queued bytes arrive immediately.
    f.control.resume();
    wait_rx_bytes(b"while-paused", Instant::now() + Duration::from_secs(5));
    assert_eq!(f.handle.input_len(), 0);
}
