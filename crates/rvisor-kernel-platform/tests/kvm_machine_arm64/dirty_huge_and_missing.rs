use core::ffi::c_int;
use rvisor_kernel_core::{PlatformError, RegionId};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64BootState};
use rvisor_kernel_platform::{
    BackingEntry, BackingRegistry, DirtyPage, GuestRam, Kvm, Machine, MachineArch, MissingWatch,
    RegionKind, SystemEvent, VmExit,
};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::asm_guests::*;
use crate::helpers::*;

struct SmapsVma {
    start: u64,
    end: u64,
    kernel_page_size_kb: Option<u64>,
    shared_hugetlb_kb: Option<u64>,
    private_hugetlb_kb: Option<u64>,
    vm_flags: String,
}

fn find_smaps_vmas_by_memfd_name(memfd_name: &str) -> Result<Vec<SmapsVma>, std::io::Error> {
    let smaps = std::fs::read_to_string("/proc/self/smaps")?;
    let expected_path = format!("/memfd:{memfd_name}");
    let mut matches = Vec::new();
    let mut current: Option<SmapsVma> = None;

    for line in smaps.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        if let Some((start_hex, end_hex)) = first.split_once('-')
            && let (Ok(start), Ok(end)) = (
                u64::from_str_radix(start_hex, 16),
                u64::from_str_radix(end_hex, 16),
            )
        {
            if let Some(prev) = current.take() {
                matches.push(prev);
            }
            if parts.nth(4) == Some(expected_path.as_str()) {
                current = Some(SmapsVma {
                    start,
                    end,
                    kernel_page_size_kb: None,
                    shared_hugetlb_kb: None,
                    private_hugetlb_kb: None,
                    vm_flags: String::new(),
                });
            }
            continue;
        }
        let Some(vma) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("KernelPageSize:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.kernel_page_size_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("Shared_Hugetlb:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.shared_hugetlb_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("Private_Hugetlb:") {
            if let Some(num) = rest.split_whitespace().next() {
                vma.private_hugetlb_kb = num.parse().ok();
            }
        } else if let Some(rest) = line.strip_prefix("VmFlags:") {
            vma.vm_flags = rest.trim().to_string();
        }
    }
    if let Some(prev) = current.take() {
        matches.push(prev);
    }
    Ok(matches)
}

const HUGE_TWO_MIB: usize = 2 * 1024 * 1024;
const HUGE_BLOCKS: usize = 3;
const HUGE_TOTAL_LEN: usize = HUGE_BLOCKS * HUGE_TWO_MIB;

static HUGE_MEMFD_SEQ: AtomicU64 = AtomicU64::new(0);

struct HugeDirtyMachine {
    machine: Machine<Arm64>,
    ram: GuestRam,
    _memfd: File,
    page_u64: u64,
    pages_per_block: u64,
}

fn try_setup_huge_dirty_machine(
    kvm: &Kvm,
    test_name: &str,
    note: &dyn Fn(String),
) -> Option<HugeDirtyMachine> {
    let page = dirty_page_size();
    if page != 4096 {
        eprintln!(
            "skipping arm64 huge-page dirty test: 2 MiB PMD blocks require 4 KiB host pages (got {page})"
        );
        return None;
    }
    let page_u64 = page as u64;
    let pages_per_block = (HUGE_TWO_MIB / page) as u64;

    note("allocate 2 MiB hugetlb memfd".into());
    let seq = HUGE_MEMFD_SEQ.fetch_add(1, Ordering::Relaxed);
    let memfd_name = format!("rvisor-huge-dirty-{}-{seq}", std::process::id());
    let memfd_c_name = format!("{memfd_name}\0");
    // SAFETY: `memfd_c_name` is NUL-terminated for the duration of `memfd_create(2)`.
    let raw_fd = unsafe {
        syscall(
            SYS_MEMFD_CREATE,
            memfd_c_name.as_ptr(),
            MFD_CLOEXEC | MFD_HUGETLB | MFD_HUGE_2MB,
        )
    };
    if raw_fd < 0 {
        let err = std::io::Error::last_os_error();
        eprintln!(
            "skipping arm64 huge-page dirty test: memfd_create(MFD_HUGETLB | MFD_HUGE_2MB) failed: {err}"
        );
        return None;
    }
    // SAFETY: `memfd_create` succeeded and returned a fresh owned file descriptor.
    let memfd = File::from(unsafe { OwnedFd::from_raw_fd(raw_fd as c_int) });
    if let Err(err) = memfd.set_len(HUGE_TOTAL_LEN as u64) {
        eprintln!(
            "skipping arm64 huge-page dirty test: ftruncate({HUGE_TOTAL_LEN}) on 2 MiB hugetlb memfd failed: {err}"
        );
        return None;
    }

    let registry = BackingRegistry::new();
    let region_id = RegionId(BackingRegistry::next_id());
    registry.register(
        region_id,
        BackingEntry {
            fd: memfd.as_raw_fd(),
            fd_offset: 0,
            base: 0,
            len: HUGE_TOTAL_LEN,
            kind: RegionKind::SharedMemfd,
        },
    );
    let ram = match GuestRam::map(&registry, region_id) {
        Ok(ram) => ram,
        Err(PlatformError::OutOfMemory) => {
            eprintln!(
                "skipping arm64 huge-page dirty test: no 2 MiB huge pages available (GuestRam::map returned OutOfMemory)"
            );
            return None;
        }
        Err(err) => panic!("unexpected GuestRam::map error on 2 MiB hugetlb memfd: {err:?}"),
    };
    registry.unregister(region_id);

    // Fault one byte per 2 MiB block so hugetlb pages are allocated before checking smaps.
    let mut probe = [0u8; 1];
    for blk in 0..HUGE_BLOCKS {
        ram.read((blk * HUGE_TWO_MIB) as u64, &mut probe)
            .expect("ram.read huge block");
    }

    note("verify 2 MiB hugetlb mapping in /proc/self/smaps".into());
    let vmas = find_smaps_vmas_by_memfd_name(&memfd_name).expect("read /proc/self/smaps");
    assert_eq!(
        vmas.len(),
        1,
        "expected exactly one VMA for /memfd:{memfd_name}, found {}",
        vmas.len()
    );
    let vma = &vmas[0];
    let resident_hugetlb_kb =
        vma.shared_hugetlb_kb.unwrap_or(0) + vma.private_hugetlb_kb.unwrap_or(0);
    eprintln!(
        "{test_name}: smaps VMA {:#x}..{:#x}, KernelPageSize={:?} kB, Shared_Hugetlb={:?} kB, Private_Hugetlb={:?} kB, VmFlags={}",
        vma.start,
        vma.end,
        vma.kernel_page_size_kb,
        vma.shared_hugetlb_kb,
        vma.private_hugetlb_kb,
        vma.vm_flags
    );
    assert!(
        vma.start.is_multiple_of(HUGE_TWO_MIB as u64)
            && RAM_GPA.is_multiple_of(HUGE_TWO_MIB as u64),
        "HVA ({:#x}) and GPA ({:#x}) must be 2 MiB aligned for Stage-2 block mapping",
        vma.start,
        RAM_GPA
    );
    assert_eq!(vma.end - vma.start, HUGE_TOTAL_LEN as u64);
    assert_eq!(
        vma.kernel_page_size_kb,
        Some(2048),
        "mapping is not backed by 2 MiB huge pages"
    );
    assert_eq!(
        resident_hugetlb_kb,
        (HUGE_TOTAL_LEN / 1024) as u64,
        "expected all {HUGE_BLOCKS} 2 MiB hugetlb pages resident"
    );
    assert!(
        vma.vm_flags.split_whitespace().any(|f| f == "ht"),
        "VMA missing VM_HUGETLB flag (ht): {}",
        vma.vm_flags
    );

    note("build machine and map huge-page GuestRam".into());
    let machine = try_build_machine(kvm, 1)?;
    machine
        .vm
        .set_ram(0, RAM_GPA, &ram, false)
        .expect("vm.set_ram huge ram");

    Some(HugeDirtyMachine {
        machine,
        ram,
        _memfd: memfd,
        page_u64,
        pages_per_block,
    })
}

#[test]
fn machine_arm64_dirty_huge_pages_report_base_pages() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        let Some(setup) = try_setup_huge_dirty_machine(
            &kvm,
            "machine_arm64_dirty_huge_pages_report_base_pages",
            note,
        ) else {
            return;
        };
        let HugeDirtyMachine {
            machine,
            ram,
            _memfd,
            page_u64,
            pages_per_block,
        } = setup;

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_list_end,
        );
        ram.write(0, code).expect("ram.write code");

        let blk1_p0 = pages_per_block + 1;
        let blk1_p1 = pages_per_block + 20;
        let blk2_p0 = 2 * pages_per_block + 7;
        write_u64s(
            &ram,
            param_off,
            &[
                3,
                MMIO_A,
                RAM_GPA + blk1_p0 * page_u64,
                0x11,
                RAM_GPA + blk1_p1 * page_u64,
                0x22,
                RAM_GPA + blk2_p0 * page_u64,
                0x33,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty 1");
        eprintln!("machine_arm64_dirty_huge_pages_report_base_pages: reported = {dirty:?}");
        let expected: BTreeSet<DirtyPage> = [blk1_p0, blk1_p1, blk2_p0]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut dirty2 = Vec::new();
        machine.take_dirty(&mut dirty2).expect("take_dirty 2");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        let mut byte = [0u8; 1];
        for (p, want) in [
            (blk1_p0, 0x11),
            (blk1_p1, 0x22),
            (blk2_p0, 0x33),
            (pages_per_block, 0x00),
        ] {
            ram.read(p * page_u64, &mut byte).expect("ram.read");
            assert_eq!(byte, [want]);
        }

        drop(machine);
        drop(ram);
        drop(_memfd);
    });
}

#[test]
fn machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(30), move |note| {
        let Some(setup) = try_setup_huge_dirty_machine(
            &kvm,
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages",
            note,
        ) else {
            return;
        };
        let HugeDirtyMachine {
            machine,
            ram,
            _memfd,
            page_u64,
            pages_per_block,
        } = setup;

        let param_off: u64 = 0x800;
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_dirty_write_rounds_start,
            &raw const __rvisor_kvm_machine_arm64_dirty_write_rounds_end,
        );
        ram.write(0, code).expect("ram.write code");

        let blk1_pre = pages_per_block + 3;
        let blk2_pre = 2 * pages_per_block + 5;
        let blk1_p0 = pages_per_block + 1;
        let blk1_p1 = pages_per_block + 20;
        let blk2_p0 = 2 * pages_per_block + 7;
        let blk2_p1 = 2 * pages_per_block + 19;
        write_u64s(
            &ram,
            param_off,
            &[
                MMIO_A,
                // Phase 1 (tracking off): map blocks 1 and 2 writable at stage 2.
                2,
                RAM_GPA + blk1_pre * page_u64,
                0xa1,
                RAM_GPA + blk2_pre * page_u64,
                0xa2,
                // Phase 2 (tracking on): permission faults on existing block mappings.
                3,
                RAM_GPA + blk1_p0 * page_u64,
                0x11,
                RAM_GPA + blk1_p1 * page_u64,
                0x22,
                RAM_GPA + blk2_p0 * page_u64,
                0x33,
                // Phase 3 (tracking on, after empty take): one more base page.
                1,
                RAM_GPA + blk2_p1 * page_u64,
                0x44,
                0,
            ],
        );
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + param_off,
            },
        )
        .expect("set_boot_state");

        note("phase 1: map huge blocks writable before dirty tracking".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 1"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [1, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        note("start dirty tracking and run phase 2".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 2"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [2, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty phase 2");
        eprintln!(
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages: phase 2 reported = {dirty:?}"
        );
        let expected_phase2: BTreeSet<DirtyPage> = [blk1_p0, blk1_p1, blk2_p0]
            .into_iter()
            .map(|p| DirtyPage { slot: 0, page: p })
            .collect();
        assert_dirty_set(&dirty, &expected_phase2);

        let mut dirty2 = Vec::new();
        machine
            .take_dirty(&mut dirty2)
            .expect("take_dirty phase 2 drain");
        assert!(
            dirty2.is_empty(),
            "expected empty second take, got {dirty2:?}"
        );

        note("phase 3: write one more page and verify".into());
        assert_eq!(
            machine.vcpus[0].run().expect("run phase 3"),
            VmExit::Mmio {
                addr: MMIO_A,
                len: 1,
                write: true,
                data: [3, 0, 0, 0, 0, 0, 0, 0],
            }
        );

        let mut dirty3 = Vec::new();
        machine.take_dirty(&mut dirty3).expect("take_dirty phase 3");
        eprintln!(
            "machine_arm64_dirty_huge_pages_mapped_before_tracking_report_base_pages: phase 3 reported = {dirty3:?}"
        );
        let expected_phase3: BTreeSet<DirtyPage> = [DirtyPage {
            slot: 0,
            page: blk2_p1,
        }]
        .into_iter()
        .collect();
        assert_dirty_set(&dirty3, &expected_phase3);

        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut byte = [0u8; 1];
        for (p, want) in [
            (blk1_pre, 0xa1),
            (blk2_pre, 0xa2),
            (blk1_p0, 0x11),
            (blk1_p1, 0x22),
            (blk2_p0, 0x33),
            (blk2_p1, 0x44),
            (pages_per_block, 0x00),
            (2 * pages_per_block, 0x00),
        ] {
            ram.read(p * page_u64, &mut byte).expect("ram.read");
            assert_eq!(byte, [want]);
        }

        drop(machine);
        drop(ram);
        drop(_memfd);
    });
}

static MISSING_TMP_SEQ: AtomicU32 = AtomicU32::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = MISSING_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn try_watch_missing<F>(ram: &GuestRam, ranges: &[(u64, u64)], on_fault: F) -> Option<MissingWatch>
where
    F: FnMut(u64, u64) -> Result<(), PlatformError> + Send + 'static,
{
    match ram.watch_missing(ranges, on_fault) {
        Ok(w) => Some(w),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping userfaultfd test: kernel-mode userfaultfd unavailable");
            None
        }
        Err(e) => panic!("unexpected watch_missing error: {e:?}"),
    }
}

fn try_build_over_reserved_ram(
    kvm: &Kvm,
    vcpu_count: usize,
    ram: &GuestRam,
) -> Option<Machine<Arm64>> {
    let machine = try_build_machine(kvm, vcpu_count)?;
    machine
        .vm
        .set_ram(0, RAM_GPA, ram, false)
        .expect("vm.set_ram");
    Some(machine)
}

fn mmio_byte_write(addr: u64, byte: u8) -> VmExit {
    let mut data = [0u8; 8];
    data[0] = byte;
    VmExit::Mmio {
        addr,
        len: 1,
        write: true,
        data,
    }
}

fn load_missing_read_one(ram: &GuestRam) {
    let code = asm_bytes(
        &raw const __rvisor_kvm_machine_arm64_missing_read_one_start,
        &raw const __rvisor_kvm_machine_arm64_missing_read_one_end,
    );
    ram.write(0, code).expect("ram.write code");
}

#[test]
fn machine_arm64_missing_guest_read_and_write_fill_and_map_piece_dirty_tracking() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        note("setup backing file and reserved GuestRam".into());
        let ps = dirty_page_size();
        let psu = ps as u64;
        let tmp = TempDir::new("kvm-arm64-missing-rw-dirty");
        let img_path = tmp.path().join("missing.img");
        let mut original = vec![0u8; 2 * ps];
        original[..ps].fill(0x61);
        original[ps..].fill(0x62);
        fs::write(&img_path, &original).expect("write image");
        let file = Arc::new(File::open(&img_path).expect("open image"));

        let ram = Arc::new(GuestRam::reserve(16 * psu).expect("reserve"));
        let code = asm_bytes(
            &raw const __rvisor_kvm_machine_arm64_missing_rw_start,
            &raw const __rvisor_kvm_machine_arm64_missing_rw_end,
        );
        ram.write(0, code).expect("ram.write code");
        write_u64s(
            &ram,
            psu,
            &[
                RAM_GPA + 4 * psu,
                RAM_GPA + 5 * psu,
                RAM_GPA + 6 * psu,
                RAM_GPA + 7 * psu,
                MMIO_A,
                MMIO_B,
            ],
        );

        let fault_offsets = Arc::new(Mutex::new(Vec::<u64>::new()));
        let fault_offsets_cb = Arc::clone(&fault_offsets);
        let ram_cb = Arc::clone(&ram);
        let file_cb = Arc::clone(&file);
        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 4 * psu)], move |off, len| {
            assert_eq!(len, psu);
            fault_offsets_cb.lock().unwrap().push(off);
            match off / psu {
                4 => ram_cb.fill(off, &vec![0x41u8; ps]),
                5 => ram_cb.fill(off, &vec![0x42u8; ps]),
                6 => ram_cb.map_piece(off, file_cb.as_fd(), 0, psu),
                7 => ram_cb.map_piece(off, file_cb.as_fd(), psu, psu),
                _ => panic!("unexpected fault offset outside declared range: {off:#x}"),
            }
        }) else {
            return;
        };

        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + psu,
            },
        )
        .expect("set_boot_state");

        note("start dirty tracking and run".into());
        machine
            .start_dirty_tracking()
            .expect("start_dirty_tracking");
        assert_eq!(
            machine.vcpus[0].run().expect("run read fill"),
            mmio_byte_write(MMIO_A, 0x41)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run read map_piece"),
            mmio_byte_write(MMIO_A + 1, 0x61)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run done"),
            mmio_byte_write(MMIO_B, 1)
        );
        assert_eq!(
            machine.vcpus[0].run().expect("run shutdown"),
            VmExit::SystemEvent(SystemEvent::Shutdown)
        );

        let mut dirty = Vec::new();
        machine.take_dirty(&mut dirty).expect("take_dirty");
        let expected: BTreeSet<DirtyPage> = [5u64, 7]
            .into_iter()
            .map(|page| DirtyPage { slot: 0, page })
            .collect();
        assert_dirty_set(&dirty, &expected);

        let mut check = [0u8; 2];
        ram.read(4 * psu, &mut check).expect("read page 4");
        assert_eq!(check, [0x41, 0x41]);
        ram.read(5 * psu, &mut check).expect("read page 5");
        assert_eq!(check, [0xaa, 0x42]);
        ram.read(6 * psu, &mut check).expect("read page 6");
        assert_eq!(check, [0x61, 0x61]);
        ram.read(7 * psu, &mut check).expect("read page 7");
        assert_eq!(check, [0xbb, 0x62]);

        let mut seen = fault_offsets.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, [4 * psu, 5 * psu, 6 * psu, 7 * psu]);

        watch.stop().expect("watch stop");
        drop(machine);
        drop(ram);
        drop(file);
        assert_eq!(
            fs::read(&img_path).expect("read backing file"),
            original,
            "backing file must remain unmodified"
        );
    });
}

#[test]
fn machine_arm64_missing_two_vcpus_fault_one_range_single_supply() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(120), move |note| {
        let ps = dirty_page_size();
        let psu = ps as u64;
        for use_map_piece in [false, true] {
            note(format!(
                "start 2-vcpu missing test map_piece={use_map_piece}"
            ));
            let tmp = TempDir::new("kvm-arm64-missing-2vcpu");
            let img_path = tmp.path().join("unit.img");
            let mut unit = vec![0u8; 2 * ps];
            unit[..ps].fill(0x73);
            unit[ps..].fill(0x74);
            fs::write(&img_path, &unit).expect("write unit");
            let file = Arc::new(File::open(&img_path).expect("open unit"));

            let ram = Arc::new(GuestRam::reserve(16 * psu).expect("reserve"));
            let Some(machine) = try_build_over_reserved_ram(&kvm, 2, &ram) else {
                return;
            };
            let vcpu1_mpidr = Arm64::mpidr(&machine.vcpus[1]).expect("mpidr(vcpu1)");

            let boot_code = asm_bytes(
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_start,
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_boot_end,
            );
            let secondary_code = asm_bytes(
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_start,
                &raw const __rvisor_kvm_machine_arm64_missing_two_vcpu_secondary_end,
            );
            let secondary_off = psu;
            let boot_param_off = 2 * psu;
            let secondary_param_off = 2 * psu + 0x100;
            let ready_gpa = RAM_GPA + 3 * psu;
            let go_gpa = RAM_GPA + 3 * psu + 8;
            ram.write(0, boot_code).expect("ram.write boot");
            ram.write(secondary_off, secondary_code)
                .expect("ram.write secondary");
            ram.write(3 * psu, &[0u8; 16]).expect("zero sync area");
            write_u64s(
                &ram,
                boot_param_off,
                &[
                    vcpu1_mpidr,
                    RAM_GPA + secondary_off,
                    RAM_GPA + secondary_param_off,
                    ready_gpa,
                    go_gpa,
                    RAM_GPA + 4 * psu,
                    MMIO_A,
                ],
            );
            write_u64s(
                &ram,
                secondary_param_off,
                &[ready_gpa, go_gpa, RAM_GPA + 5 * psu, MMIO_B],
            );
            Arm64::set_boot_state(
                &machine,
                &Arm64BootState {
                    pc: RAM_GPA,
                    x0: RAM_GPA + boot_param_off,
                },
            )
            .expect("set_boot_state");

            let supply_calls = Arc::new(AtomicU32::new(0));
            let supply_calls_cb = Arc::clone(&supply_calls);
            let ram_cb = Arc::clone(&ram);
            let file_cb = Arc::clone(&file);
            let unit_cb = unit.clone();
            let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_off, _len| {
                std::thread::sleep(Duration::from_millis(10));
                supply_calls_cb.fetch_add(1, Ordering::SeqCst);
                if use_map_piece {
                    ram_cb.map_piece(4 * psu, file_cb.as_fd(), 0, 2 * psu)
                } else {
                    ram_cb.fill(4 * psu, &unit_cb)
                }
            }) else {
                return;
            };

            let failed = AtomicBool::new(false);
            let run_until_report = |idx: usize, report_addr: u64| -> u8 {
                loop {
                    match machine.vcpus[idx]
                        .run()
                        .unwrap_or_else(|e| panic!("run vcpu {idx}: {e:?}"))
                    {
                        VmExit::Mmio {
                            addr,
                            len: 1,
                            write: true,
                            data,
                        } if addr == report_addr => return data[0],
                        VmExit::Interrupted if failed.load(Ordering::SeqCst) => {
                            panic!("vcpu {idx} stopped because the other one failed")
                        }
                        VmExit::Interrupted => continue,
                        other => {
                            failed.store(true, Ordering::SeqCst);
                            machine.vcpus[1 - idx].kicker().kick();
                            panic!("unexpected vcpu {idx} exit: {other:?}")
                        }
                    }
                }
            };
            let (out0, out1) = std::thread::scope(|s| {
                let _g0 = KickOnDrop::new(machine.vcpus[0].kicker());
                let _g1 = KickOnDrop::new(machine.vcpus[1].kicker());
                let t0 = s.spawn(|| run_until_report(0, MMIO_A));
                let t1 = s.spawn(|| run_until_report(1, MMIO_B));
                (t0.join().expect("join 0"), t1.join().expect("join 1"))
            });

            assert_eq!(out0, 0x73);
            assert_eq!(out1, 0x74);
            assert_eq!(supply_calls.load(Ordering::SeqCst), 1);
            watch.stop().expect("watch stop");
        }
    });
}

#[test]
fn machine_arm64_missing_failing_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let psu = dirty_page_size() as u64;
        for (label, cb_err, expected_err) in [
            (
                "explicit error",
                Err(PlatformError::Backend(5)),
                PlatformError::Backend(5),
            ),
            ("ok without supply", Ok(()), PlatformError::InvalidArgument),
        ] {
            note(format!("failing resolver case: {label}"));
            let ram = GuestRam::reserve(8 * psu).expect("reserve");
            load_missing_read_one(&ram);

            let Some(watch) = try_watch_missing(&ram, &[(4 * psu, psu)], move |_, _| cb_err) else {
                return;
            };
            let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
                return;
            };
            Arm64::set_boot_state(
                &machine,
                &Arm64BootState {
                    pc: RAM_GPA,
                    x0: RAM_GPA + 4 * psu,
                },
            )
            .expect("set_boot_state");

            // KVM_RUN must unblock with EFAULT (14) without reaching the MMIO report.
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
            assert_eq!(watch.error(), Some(expected_err));
            assert_eq!(watch.stop(), Err(expected_err));
            // Even after the watch is gone, the failed page stays inaccessible (never zero bytes).
            assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        }
    });
}

#[test]
fn machine_arm64_missing_panicking_resolver_unblocks_vcpu_and_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let ps = dirty_page_size();
        let psu = ps as u64;
        let ram = GuestRam::reserve(8 * psu).expect("reserve");
        load_missing_read_one(&ram);

        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_, _| {
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };
        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + 4 * psu,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page".into());
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
        assert_eq!(watch.error(), Some(PlatformError::Backend(5)));
        // The watch ended with its thread: the page nobody touched cannot be supplied any more.
        assert_eq!(
            ram.fill(5 * psu, &vec![0u8; ps]),
            Err(PlatformError::InvalidArgument)
        );
        assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
        assert_eq!(machine.vcpus[0].run(), Err(PlatformError::Backend(14)));
    });
}

#[test]
fn machine_arm64_missing_resolver_panicking_during_stop_reports_error() {
    let Some(kvm) = try_kvm() else {
        return;
    };
    run_bounded(Duration::from_secs(60), move |note| {
        let psu = dirty_page_size() as u64;
        let ram = GuestRam::reserve(8 * psu).expect("reserve");
        load_missing_read_one(&ram);

        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (stopping_tx, stopping_rx) = mpsc::channel::<()>();
        let Some(watch) = try_watch_missing(&ram, &[(4 * psu, 2 * psu)], move |_, _| {
            let _ = entered_tx.send(());
            let _ = stopping_rx.recv_timeout(Duration::from_secs(20));
            // `stop` sets its flag before it joins this thread; give it time to get there.
            std::thread::sleep(Duration::from_millis(300));
            panic!("the resolver panics (this test expects it)")
        }) else {
            return;
        };
        let Some(machine) = try_build_over_reserved_ram(&kvm, 1, &ram) else {
            return;
        };
        Arm64::set_boot_state(
            &machine,
            &Arm64BootState {
                pc: RAM_GPA,
                x0: RAM_GPA + 4 * psu,
            },
        )
        .expect("set_boot_state");

        note("run into the missing page, then stop while the resolver is running".into());
        std::thread::scope(|s| {
            let runner = s.spawn(|| machine.vcpus[0].run());
            entered_rx
                .recv_timeout(Duration::from_secs(20))
                .expect("the resolver was called");
            stopping_tx.send(()).expect("the resolver is waiting");
            assert_eq!(watch.stop(), Err(PlatformError::Backend(5)));
            assert_eq!(
                runner.join().expect("vcpu thread panicked"),
                Err(PlatformError::Backend(14))
            );
        });
    });
}
