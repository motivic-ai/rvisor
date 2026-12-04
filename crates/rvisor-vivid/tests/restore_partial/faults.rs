use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::dirty_page_bytes;
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::console;
use rvisor_vivid::x86_64::layout::MIN_RAM_BYTES;
use rvisor_vivid::x86_64::{FatalExit, MachineConfig, MachineExit, X86_64Machine};
use rvisor_vivid::{Error, GuestAddress, RamImage};

use crate::helpers::*;

/// When the resolver returns an error for a missing page touched by a vCPU, the machine ends with
/// `MachineExit::Error { exit: FatalExit::Platform(..) }` before the deadline and stopping and
/// dropping it does not hang.
#[test]
fn restore_partial_failing_resolver_ends_machine_without_hanging() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("failing-resolver");
    let img_path = tmp.path().join("ram.img");
    let elf = build_fail_touch_guest_elf(FAIL_ADDR);
    let state = boot_and_save_guest(&elf, &img_path);

    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));
    let img_p = Arc::clone(&img_file);
    let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
    let fault_offsets_cb = Arc::clone(&fault_offsets);
    let missing = [(FAIL_ADDR, ps)];

    let Some(prepared) =
        restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            handle
                .map_piece(
                    FAIL_ADDR + ps,
                    img_p.as_fd(),
                    FAIL_ADDR + ps,
                    MIN_RAM_BYTES - (FAIL_ADDR + ps),
                )
                .map_err(io::Error::other)?;
            Ok(move |image_offset: u64, _len: u64| {
                fault_offsets_cb
                    .lock()
                    .expect("offsets lock")
                    .push(image_offset);
                Err(io::Error::other("injected missing-page fetch failure"))
            })
        })
    else {
        return;
    };

    let mut machine = StopOnDrop(prepared.start().expect("start failing-resolver guest"));
    let exit = machine
        .0
        .wait_exit(Instant::now() + DEADLINE)
        .expect("machine must end within deadline when resolver fails");
    assert!(
        matches!(
            exit,
            MachineExit::Error {
                vcpu: 0,
                exit: FatalExit::Platform(_)
            }
        ),
        "expected FatalExit::Platform error exit, got {exit:?}"
    );
    assert!(
        !machine.0.serial_output().snapshot().contains(&b'!'),
        "guest must not continue past failed missing page"
    );
    assert_eq!(
        *fault_offsets.lock().expect("offsets lock"),
        vec![FAIL_ADDR]
    );

    let stop_t0 = Instant::now();
    let stopped_exit = machine.0.stop();
    assert_eq!(stopped_exit, exit);
    drop(machine);
    assert!(
        stop_t0.elapsed() < DEADLINE,
        "stop/drop took unexpectedly long"
    );
}

const TX_TEXT: &[u8; 4] = b"tx-1";

/// What the hand-assembled virtio guest drives: the device in virtio-mmio slot `slot`, with
/// `queues` queues, each three pages at [`queue_base`] (descriptors, available ring, used
/// ring). `stores` are the descriptors and buffers it writes before it waits; queue `notify`
/// is the one it then makes available, with descriptor 0 as the head, and notifies.
struct VirtioGuest<'a> {
    slot: u32,
    queues: u32,
    notify: u32,
    stores: &'a [(u64, u32)],
}

const fn queue_base(queue: u32) -> u64 {
    READ_BASE + queue as u64 * 0x3000
}

/// Hand-assembled guest that drives one virtio device as a driver would. It maps the device's
/// registers (the boot page tables stop at 1 GiB), readies the queues, writes `stores`, emits
/// `R` and waits on `[SEG_BASE + TRIGGER_OFF]`. Then it makes one chain available, notifies the
/// device and spins. After the wait it touches the available ring and the registers only.
fn build_virtio_guest_elf(guest: &VirtioGuest<'_>) -> Vec<u8> {
    use rvisor_vivid::mmio::{
        REG_DRIVER_FEATURES, REG_DRIVER_FEATURES_SEL, REG_QUEUE_DESC_LOW, REG_QUEUE_DEVICE_LOW,
        REG_QUEUE_DRIVER_LOW, REG_QUEUE_NOTIFY, REG_QUEUE_NUM, REG_QUEUE_READY, REG_QUEUE_SEL,
        REG_STATUS, STATUS_ACKNOWLEDGE, STATUS_DRIVER, STATUS_DRIVER_OK, STATUS_FEATURES_OK,
    };
    use rvisor_vivid::x86_64::layout::{PDPT_ADDR, virtio_mmio_addr};

    const PAGE_DIRECTORY: u64 = READ_BASE + 0x6000;
    assert!(guest.queues <= 2 && guest.notify < guest.queues);

    let regs = virtio_mmio_addr(guest.slot).expect("device slot").raw();
    let mut code = Vec::new();

    // One present, writable 2 MiB page for the registers, under a page directory of its own.
    emit_store32(
        &mut code,
        PAGE_DIRECTORY + ((regs >> 21) & 0x1ff) * 8,
        (regs & !0x1f_ffff) as u32 | 0x83,
    );
    emit_store32(
        &mut code,
        PDPT_ADDR.raw() + (regs >> 30) * 8,
        PAGE_DIRECTORY as u32 | 0x3,
    );

    let driver = STATUS_ACKNOWLEDGE | STATUS_DRIVER;
    let mut writes = vec![
        (REG_STATUS, STATUS_ACKNOWLEDGE),
        (REG_STATUS, driver),
        (REG_DRIVER_FEATURES_SEL, 1),
        (REG_DRIVER_FEATURES, 1),
        (REG_STATUS, driver | STATUS_FEATURES_OK),
    ];
    for queue in 0..guest.queues {
        let desc = queue_base(queue);
        writes.extend([
            (REG_QUEUE_SEL, queue),
            (REG_QUEUE_NUM, 8),
            (REG_QUEUE_DESC_LOW, desc as u32),
            (REG_QUEUE_DRIVER_LOW, (desc + 0x1000) as u32),
            (REG_QUEUE_DEVICE_LOW, (desc + 0x2000) as u32),
            (REG_QUEUE_READY, 1),
        ]);
    }
    writes.push((REG_STATUS, driver | STATUS_FEATURES_OK | STATUS_DRIVER_OK));
    for (offset, val) in writes {
        emit_store32(&mut code, regs + offset, val);
    }
    for &(addr, val) in guest.stores {
        emit_store32(&mut code, addr, val);
    }

    emit_serial_imm(&mut code, b'R');
    emit_mov_r64_imm64(&mut code, 0xbb, SEG_BASE + TRIGGER_OFF as u64);
    code.extend_from_slice(&[0x8a, 0x03]); // mov al, [rbx]
    code.extend_from_slice(&[0x84, 0xc0]); // test al, al
    code.extend_from_slice(&[0x74, 0xfa]); // jz -6

    // The available ring's index: its entries are all 0, so the chain is descriptor 0's.
    emit_mov_r64_imm64(&mut code, 0xbb, queue_base(guest.notify) + 0x1000 + 2);
    code.extend_from_slice(&[0x66, 0xc7, 0x03, 0x01, 0x00]); // mov word [rbx], 1
    emit_store32(&mut code, regs + REG_QUEUE_NOTIFY, guest.notify);
    code.extend_from_slice(&[0xeb, 0xfe]); // jmp -2

    wrap_single_segment_elf(&code)
}

/// Boots `guest` on a machine of `config`, saves it at its wait, and restores it twice with
/// the page at `FAIL_ADDR` missing. The guest hands the device a queue buffer in that page and
/// does not touch the page itself, so the device's thread is the one that reaches it.
///
/// With a resolver that supplies the page, `served` checks the device did its work. With one
/// that fails, the machine must end with `MachineExit::DeviceError` for the device's slot,
/// carrying the platform error, and `refused` checks the device did none. Both are given the
/// agent channel's host end, taken before the machine starts, when the machine has one.
fn device_thread_reaches_a_missing_page(
    tag: &str,
    config: &dyn Fn() -> MachineConfig,
    guest: &VirtioGuest<'_>,
    served: &dyn Fn(&mut X86_64Machine, Option<UnixStream>),
    refused: &dyn Fn(&mut X86_64Machine, Option<UnixStream>),
) {
    let ps = dirty_page_bytes();
    let tmp = TempDir::new(tag);
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest_on(config(), &build_virtio_guest_elf(guest), &img_path);
    let img_file = Arc::new(File::open(&img_path).expect("open ram.img"));

    for fail in [false, true] {
        let img_p = Arc::clone(&img_file);
        let asked = Arc::new(Mutex::new(Vec::<u64>::new()));
        let asked_cb = Arc::clone(&asked);
        let missing = [(FAIL_ADDR, ps)];
        let Some(prepared) = restore_partial_or_skip(config(), &state, &missing, move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            handle
                .map_piece(
                    FAIL_ADDR + ps,
                    img_p.as_fd(),
                    FAIL_ADDR + ps,
                    MIN_RAM_BYTES - (FAIL_ADDR + ps),
                )
                .map_err(io::Error::other)?;
            Ok(move |image_offset: u64, len: u64| {
                asked_cb.lock().expect("asked lock").push(image_offset);
                if fail {
                    return Err(io::Error::other("injected missing-page fetch failure"));
                }
                handle
                    .map_piece(image_offset, img_p.as_fd(), image_offset, len)
                    .map_err(io::Error::other)
            })
        }) else {
            return;
        };

        let host = prepared.take_agent_channel();
        let mut machine = StopOnDrop(prepared.start().expect("start the restored guest"));
        if !fail {
            served(&mut machine.0, host);
            assert_eq!(*asked.lock().expect("asked lock"), vec![FAIL_ADDR]);
            assert_eq!(machine.0.stop(), MachineExit::Stopped);
            continue;
        }

        let exit = machine
            .0
            .wait_exit(Instant::now() + DEADLINE)
            .expect("the machine must end when a device thread reaches the refused page");
        // 14 is EFAULT, the error `GuestRam` gives for a page its resolver refused.
        assert_eq!(
            exit,
            MachineExit::DeviceError {
                device: guest.slot,
                error: PlatformError::Backend(14),
            }
        );
        assert_eq!(*asked.lock().expect("asked lock"), vec![FAIL_ADDR]);
        refused(&mut machine.0, host);
        assert_eq!(machine.0.stop(), exit);
    }
}

/// The console's transmit buffer is in the missing page: supplied, the console sends the
/// bytes; refused, the machine ends at the console's thread and nothing was sent.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_device_thread() {
    if !require_kvm() {
        return;
    }
    let tx = queue_base(console::TX_QUEUE as u32);
    let guest = VirtioGuest {
        slot: 0,
        queues: 2,
        notify: console::TX_QUEUE as u32,
        stores: &[
            (tx, FAIL_ADDR as u32),
            (tx + 8, TX_TEXT.len() as u32),
            (FAIL_ADDR, u32::from_le_bytes(*TX_TEXT)),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-console",
        &|| make_cfg(MIN_RAM_BYTES),
        &guest,
        &|machine, _| {
            assert!(
                machine
                    .console_output()
                    .wait_for(TX_TEXT, Instant::now() + DEADLINE),
                "the console did not send the buffer"
            );
        },
        &|machine, _| assert!(machine.console_output().snapshot().is_empty()),
    );
}

/// The agent channel has a loop of its own. Its transmit buffer is in the missing page:
/// supplied, the bytes reach the host's end of the channel; refused, the machine ends at the
/// channel's thread and no byte reached the host's end.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_agent_channels_thread() {
    use std::io::Read;

    if !require_kvm() {
        return;
    }
    let tx = queue_base(console::TX_QUEUE as u32);
    let guest = VirtioGuest {
        slot: 1,
        queues: 2,
        notify: console::TX_QUEUE as u32,
        stores: &[
            (tx, FAIL_ADDR as u32),
            (tx + 8, TX_TEXT.len() as u32),
            (FAIL_ADDR, u32::from_le_bytes(*TX_TEXT)),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-agent",
        &|| MachineConfig {
            agent_channel: Some(Default::default()),
            ..make_cfg(MIN_RAM_BYTES)
        },
        &guest,
        &|_, host| {
            let mut host = host.expect("the channel's host end");
            host.set_read_timeout(Some(DEADLINE)).expect("read timeout");
            let mut got = [0u8; 4];
            host.read_exact(&mut got)
                .expect("the agent channel did not send the buffer");
            assert_eq!(&got, TX_TEXT);
        },
        // The machine has ended, so its threads have: whatever was sent is in the socket.
        &|_, host| {
            let mut host = host.expect("the channel's host end");
            host.set_nonblocking(true).expect("nonblocking");
            match host.read(&mut [0u8; 1]) {
                Ok(0) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                other => panic!("the agent channel sent for the refused buffer: {other:?}"),
            }
        },
    );
}

/// A block request's header is in the missing page: supplied, the device reads the first
/// sector into the guest's buffer; refused, the machine ends at the block device's thread with
/// the buffer and the status byte as the guest left them.
#[test]
fn restore_partial_failing_resolver_ends_machine_at_the_block_devices_thread() {
    const DATA: u64 = READ_BASE + 0x7000;
    const STATUS: u64 = DATA + 0x1000;
    const SECTOR: usize = 512;

    if !require_kvm() {
        return;
    }
    let tmp = TempDir::new("device-thread-block-disk");
    let disk_path = tmp.path().join("disk.img");
    let sector: Vec<u8> = (0..SECTOR).map(|i| (i % 251) as u8 + 1).collect();
    fs::write(&disk_path, [sector.as_slice(), &[0u8; 7 * SECTOR]].concat()).expect("write disk");

    // The header (a read of sector 0: sixteen bytes of zero), 512 bytes for the device to
    // write, and the status byte. Only the header is in the missing page.
    let desc = queue_base(0);
    let guest = VirtioGuest {
        slot: 1,
        queues: 1,
        notify: 0,
        stores: &[
            (desc, FAIL_ADDR as u32),
            (desc + 8, 16),
            (desc + 12, 0x0001_0001), // NEXT, next = 1
            (desc + 16, DATA as u32),
            (desc + 24, SECTOR as u32),
            (desc + 28, 0x0002_0003), // NEXT | WRITE, next = 2
            (desc + 32, STATUS as u32),
            (desc + 40, 1),
            (desc + 44, 0x0000_0002), // WRITE
            (STATUS, 0xff),
        ],
    };
    device_thread_reaches_a_missing_page(
        "device-thread-block",
        &|| {
            let file = File::open(&disk_path).expect("open disk");
            let backend = FileBlockBackend::new(file).expect("FileBlockBackend::new");
            MachineConfig {
                root_disk: Some(
                    Block::new(Box::new(backend) as Box<dyn BlockBackend>, true, 16)
                        .expect("Block::new"),
                ),
                ..make_cfg(MIN_RAM_BYTES)
            }
        },
        &guest,
        &|machine, _| {
            let deadline = Instant::now() + DEADLINE;
            let mut status = [0xffu8];
            while status[0] == 0xff {
                assert!(Instant::now() < deadline, "the block device did not answer");
                thread::sleep(Duration::from_millis(2));
                machine
                    .read_guest_memory(GuestAddress(STATUS), &mut status)
                    .expect("read the status byte");
            }
            assert_eq!(status[0], 0, "the request's status");
            let mut data = vec![0u8; SECTOR];
            machine
                .read_guest_memory(GuestAddress(DATA), &mut data)
                .expect("read the data buffer");
            assert!(
                data == sector,
                "the first sector was not read into the buffer"
            );
        },
        &|machine, _| {
            let mut status = [0u8];
            machine
                .read_guest_memory(GuestAddress(STATUS), &mut status)
                .expect("read the status byte");
            assert_eq!(status[0], 0xff, "the request was answered");
            let mut data = vec![0xffu8; SECTOR];
            machine
                .read_guest_memory(GuestAddress(DATA), &mut data)
                .expect("read the data buffer");
            assert!(data == [0u8; SECTOR], "the data buffer was written");
        },
    );
}

struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// How many of this process's mappings are of `file`.
fn mappings_of(file: &Path) -> usize {
    let file = file.to_str().expect("path");
    fs::read_to_string("/proc/self/maps")
        .expect("read /proc/self/maps")
        .lines()
        .filter(|line| line.ends_with(file))
        .count()
}

/// Restores with one missing range: `prepare` maps the rest of the image, leaves a clone of the
/// handle in `kept`, and the resolver fills the faulting page from the image.
fn restore_all_but_one_range(
    state: &[u8],
    img: &Arc<File>,
    missing: (u64, u64),
    kept: &Arc<Mutex<Option<RamImage>>>,
) -> Option<rvisor_vivid::x86_64::PreparedMachine> {
    let img_p = Arc::clone(img);
    let kept_p = Arc::clone(kept);
    let (start, len) = missing;
    restore_partial_or_skip(make_cfg(MIN_RAM_BYTES), state, &[missing], move |handle| {
        handle
            .map_piece(0, img_p.as_fd(), 0, start)
            .map_err(io::Error::other)?;
        let end = start + len;
        handle
            .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
            .map_err(io::Error::other)?;
        *kept_p.lock().expect("kept lock") = Some(handle.clone());
        Ok(move |image_offset: u64, len: u64| {
            let mut buf = vec![0u8; len as usize];
            img_p.read_exact_at(&mut buf, image_offset)?;
            handle.fill(image_offset, &buf).map_err(io::Error::other)
        })
    })
}

/// A clone of the handle kept past the machine places nothing and keeps none of guest RAM
/// mapped: after a prepared machine is dropped, and after a started one has run, been stopped
/// and dropped.
#[test]
fn restore_partial_handle_kept_past_the_machine_is_closed() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("kept-handle");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    for started in [false, true] {
        let kept = Arc::new(Mutex::new(None::<RamImage>));
        let Some(prepared) = restore_all_but_one_range(&state, &img, (FAIL_ADDR, ps), &kept) else {
            return;
        };
        let handle = kept
            .lock()
            .expect("kept lock")
            .take()
            .expect("prepare kept a clone");
        // While the machine lives the clone serves the missing range and nothing else.
        assert_eq!(
            handle.fill(0, &vec![0xa5u8; ps as usize]),
            Err(Error::RamPieceOutsideMissing {
                image_offset: 0,
                len: ps,
            })
        );
        assert!(mappings_of(&img_path) > 0, "the image is not mapped");

        if started {
            let mut machine = StopOnDrop(prepared.start().expect("start"));
            assert!(
                machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
                "guest did not read the missing page"
            );
            let _ = machine.0.stop();
            drop(machine);
        } else {
            drop(prepared);
        }
        assert_closed(&handle, &img, if started { "stopped" } else { "prepared" });
        assert_eq!(
            mappings_of(&img_path),
            0,
            "a kept handle keeps guest RAM mapped"
        );
    }
}

/// A clone used from another thread while the machine is restored and runs: a call outside the
/// missing ranges that begins after `restore_partial` has returned never succeeds, and the
/// guest finds the memory it was restored with. The page the clone writes is one the guest
/// hashes; before the return it writes the page's own bytes, afterwards other bytes.
#[test]
fn restore_partial_clone_on_another_thread_places_nothing_once_restored() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("busy-clone");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_pattern_guest_elf(), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));
    let mut true_page = vec![0u8; ps as usize];
    img.read_exact_at(&mut true_page, READ_BASE)
        .expect("read the page the clone writes");
    let junk_page = vec![0xeeu8; ps as usize];
    let missing = (0x28_0000u64, 2 * UNIT_BYTES);

    let stop = AtomicBool::new(false);
    let restored = AtomicBool::new(false);
    let early_ok = AtomicUsize::new(0);
    let late_ok = AtomicUsize::new(0);
    let late_refused = AtomicUsize::new(0);
    let unexpected = Mutex::new(Vec::<String>::new());
    let (handle_tx, handle_rx) = mpsc::channel::<RamImage>();

    thread::scope(|scope| {
        let _stop = SetOnDrop(&stop);
        let (stop, restored, unexpected) = (&stop, &restored, &unexpected);
        let (early_ok, late_ok, late_refused) = (&early_ok, &late_ok, &late_refused);
        let (junk_page, true_page) = (&junk_page, &true_page);
        scope.spawn(move || {
            let Ok(handle) = handle_rx.recv() else {
                return;
            };
            while !stop.load(Ordering::SeqCst) {
                let late = restored.load(Ordering::SeqCst);
                let bytes = if late { junk_page } else { true_page };
                match (late, handle.fill(READ_BASE, bytes)) {
                    (false, Ok(())) => early_ok.fetch_add(1, Ordering::SeqCst),
                    (true, Ok(())) => late_ok.fetch_add(1, Ordering::SeqCst),
                    (true, Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed)) => {
                        late_refused.fetch_add(1, Ordering::SeqCst)
                    }
                    (false, Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed)) => 0,
                    (_, Err(other)) => {
                        unexpected
                            .lock()
                            .expect("unexpected lock")
                            .push(format!("{other:?}"));
                        0
                    }
                };
            }
        });

        let img_p = Arc::clone(&img);
        let prepared = match X86_64Machine::restore_partial(
            make_cfg(MIN_RAM_BYTES),
            &state,
            &[missing],
            move |handle| {
                let (start, len) = missing;
                handle
                    .map_piece(0, img_p.as_fd(), 0, start)
                    .map_err(io::Error::other)?;
                let end = start + len;
                handle
                    .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
                    .map_err(io::Error::other)?;
                handle_tx
                    .send(handle.clone())
                    .map_err(|_| io::Error::other("the other thread is gone"))?;
                let deadline = Instant::now() + DEADLINE;
                while early_ok.load(Ordering::SeqCst) == 0 {
                    if Instant::now() > deadline {
                        return Err(io::Error::other("the clone never placed inside prepare"));
                    }
                    thread::yield_now();
                }
                Ok(move |image_offset: u64, len: u64| {
                    let mut buf = vec![0u8; len as usize];
                    img_p.read_exact_at(&mut buf, image_offset)?;
                    handle.fill(image_offset, &buf).map_err(io::Error::other)
                })
            },
        ) {
            Ok(prepared) => prepared,
            Err(Error::Platform(PlatformError::Unsupported)) => {
                eprintln!("skipping restore_partial test: kernel-mode userfaultfd unavailable");
                return;
            }
            Err(err) => panic!("unexpected restore_partial error: {err:?}"),
        };
        restored.store(true, Ordering::SeqCst);

        let mut machine = StopOnDrop(prepared.start().expect("start"));
        assert!(
            machine.0.wait_serial(b"!", Instant::now() + DEADLINE),
            "guest did not reply"
        );
        let deadline = Instant::now() + DEADLINE;
        while late_refused.load(Ordering::SeqCst) < 1000 && Instant::now() < deadline {
            thread::yield_now();
        }
        let reply = String::from_utf8(machine.0.serial_output().snapshot()).expect("utf8 reply");
        assert_eq!(machine.0.stop(), MachineExit::Stopped);
        drop(machine);

        assert_eq!(
            reply,
            expected_pattern_reply(),
            "the guest's memory changed"
        );
        assert_eq!(
            late_ok.load(Ordering::SeqCst),
            0,
            "a call that began after restore_partial returned placed bytes"
        );
        assert!(
            late_refused.load(Ordering::SeqCst) >= 1000,
            "the clone was not exercised after the restore"
        );
    });
    assert_eq!(
        *unexpected.lock().expect("unexpected lock"),
        Vec::<String>::new()
    );
}

/// Dropping a machine whose resolver is blocked in its own I/O, while another thread keeps
/// calling a clone of the handle, returns once the resolver does.
#[test]
fn restore_partial_drop_with_a_blocked_resolver_and_a_busy_clone_returns() {
    if !require_kvm() {
        return;
    }

    let ps = dirty_page_bytes();
    let tmp = TempDir::new("blocked-resolver");
    let img_path = tmp.path().join("ram.img");
    let state = boot_and_save_guest(&build_fail_touch_guest_elf(FAIL_ADDR), &img_path);
    let img = Arc::new(File::open(&img_path).expect("open ram.img"));

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let resolver_result = Arc::new(Mutex::new(None::<Result<(), Error>>));
    let kept = Arc::new(Mutex::new(None::<RamImage>));

    let img_p = Arc::clone(&img);
    let kept_p = Arc::clone(&kept);
    let result_p = Arc::clone(&resolver_result);
    let Some(prepared) = restore_partial_or_skip(
        make_cfg(MIN_RAM_BYTES),
        &state,
        &[(FAIL_ADDR, ps)],
        move |handle| {
            handle
                .map_piece(0, img_p.as_fd(), 0, FAIL_ADDR)
                .map_err(io::Error::other)?;
            let end = FAIL_ADDR + ps;
            handle
                .map_piece(end, img_p.as_fd(), end, MIN_RAM_BYTES - end)
                .map_err(io::Error::other)?;
            *kept_p.lock().expect("kept lock") = Some(handle.clone());
            Ok(move |image_offset: u64, len: u64| {
                let mut buf = vec![0u8; len as usize];
                img_p.read_exact_at(&mut buf, image_offset)?;
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let res = handle.fill(image_offset, &buf);
                *result_p.lock().expect("result lock") = Some(res);
                res.map_err(io::Error::other)
            })
        },
    ) else {
        return;
    };
    let handle = kept
        .lock()
        .expect("kept lock")
        .take()
        .expect("prepare kept a clone");

    let machine = StopOnDrop(prepared.start().expect("start"));
    entered_rx
        .recv_timeout(DEADLINE)
        .expect("the guest never touched the missing page");

    let stop = AtomicBool::new(false);
    let calls = AtomicUsize::new(0);
    let unexpected = Mutex::new(Vec::<String>::new());
    let page = vec![0xa5u8; ps as usize];
    thread::scope(|scope| {
        let _stop = SetOnDrop(&stop);
        scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                match handle.fill(0, &page) {
                    Err(Error::RamPieceOutsideMissing { .. } | Error::RamImageClosed) => {}
                    other => unexpected
                        .lock()
                        .expect("unexpected lock")
                        .push(format!("{other:?}")),
                }
                calls.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (done_tx, done_rx) = mpsc::channel::<()>();
        scope.spawn(move || {
            drop(machine);
            let _ = done_tx.send(());
        });

        // Let the drop get as far as it can with the resolver still blocked.
        let early = done_rx.recv_timeout(Duration::from_millis(300)).is_ok();
        release_tx.send(()).expect("release the resolver");
        if !early {
            done_rx
                .recv_timeout(DEADLINE)
                .expect("the drop did not return after the resolver was released");
        }
        let before = calls.load(Ordering::SeqCst);
        let deadline = Instant::now() + DEADLINE;
        while calls.load(Ordering::SeqCst) < before + 100 && Instant::now() < deadline {
            thread::yield_now();
        }
        assert!(
            calls.load(Ordering::SeqCst) >= before + 100,
            "the clone's thread is stuck after the drop"
        );
    });

    assert_eq!(
        *unexpected.lock().expect("unexpected lock"),
        Vec::<String>::new()
    );
    let res = resolver_result.lock().expect("result lock").take();
    assert!(
        matches!(res, Some(Ok(()) | Err(Error::RamImageClosed))),
        "the released resolver's fill returned {res:?}"
    );
    assert_closed(&handle, &img, "blocked resolver");
}
