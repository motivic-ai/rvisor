use std::sync::Arc;

use rvisor_kernel_core::Host;
use rvisor_kernel_platform::{BackingRegistry, GuestRam, LinuxHost};

use crate::x86_64::layout::{
    ACPI_PM1_CNT_LEN, ACPI_PM1_EVT_LEN, ACPI_PM1A_CNT_PORT, ACPI_PM1A_EVT_PORT, ACPI_SCI_IRQ,
    HIGH_RAM_START, IOAPIC_ADDR, KBD_CMD_PORT, KBD_CMD_RESET, LAPIC_ADDR, MIN_RAM_BYTES,
    MMIO_WINDOW_START, RAM_ALIGN, virtio_mmio_addr,
};

use super::acpi::*;
use super::*;

fn alloc_ram(bytes: usize) -> Arc<GuestRam> {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    host.release_region(region.id).expect("release_region");
    Arc::new(ram)
}

fn make_low_mem(bytes: usize) -> GuestMemory {
    GuestMemory::new([(GuestAddress(0), alloc_ram(bytes))]).expect("GuestMemory::new")
}

fn sample_kernel() -> LoadedKernel {
    LoadedKernel {
        entry: GuestAddress(0x100_0000),
        start: GuestAddress(0x100_0000),
        end: GuestAddress(0x110_0000),
    }
}

fn read_u16_le(mem: &GuestMemory, addr: u64) -> u16 {
    let mut b = [0u8; 2];
    mem.read(GuestAddress(addr), &mut b).expect("read u16");
    u16::from_le_bytes(b)
}

fn read_u32_le(mem: &GuestMemory, addr: u64) -> u32 {
    let mut b = [0u8; 4];
    mem.read(GuestAddress(addr), &mut b).expect("read u32");
    u32::from_le_bytes(b)
}

fn read_u64_le(mem: &GuestMemory, addr: u64) -> u64 {
    let mut b = [0u8; 8];
    mem.read(GuestAddress(addr), &mut b).expect("read u64");
    u64::from_le_bytes(b)
}

fn walk_page_tables(mem: &GuestMemory, cr3: u64, va: u64) -> Option<u64> {
    let pml4_idx = (va >> 39) & 0x1ff;
    let pdpt_idx = (va >> 30) & 0x1ff;
    let pd_idx = (va >> 21) & 0x1ff;

    let pml4e = read_u64_le(mem, cr3 + pml4_idx * 8);
    if (pml4e & PAGE_PRESENT) == 0 {
        return None;
    }
    assert_ne!(pml4e & PAGE_RW, 0);
    let pdpt_base = pml4e & 0x000f_ffff_ffff_f000;

    let pdpte = read_u64_le(mem, pdpt_base + pdpt_idx * 8);
    if (pdpte & PAGE_PRESENT) == 0 {
        return None;
    }
    assert_ne!(pdpte & PAGE_RW, 0);
    let pd_base = pdpte & 0x000f_ffff_ffff_f000;

    let pde = read_u64_le(mem, pd_base + pd_idx * 8);
    if (pde & PAGE_PRESENT) == 0 {
        return None;
    }
    assert_ne!(pde & PAGE_RW, 0);
    assert_ne!(pde & PAGE_PSE, 0);
    let page_base = pde & 0x000f_ffff_ffe0_0000;
    Some(page_base | (va & 0x1f_ffff))
}

struct DecodedGdtEntry {
    base: u32,
    limit: u32,
    seg_type: u8,
    s: u8,
    dpl: u8,
    p: u8,
    l: u8,
    d: u8,
    g: u8,
}

fn decode_gdt_entry(raw: u64) -> DecodedGdtEntry {
    let limit0 = (raw & 0xffff) as u32;
    let base0 = ((raw >> 16) & 0xffff) as u32;
    let base1 = ((raw >> 32) & 0xff) as u32;
    let access = ((raw >> 40) & 0xff) as u8;
    let flags_limit1 = ((raw >> 48) & 0xff) as u8;
    let base2 = ((raw >> 56) & 0xff) as u32;

    DecodedGdtEntry {
        base: base0 | (base1 << 16) | (base2 << 24),
        limit: limit0 | (u32::from(flags_limit1 & 0x0f) << 16),
        seg_type: access & 0x0f,
        s: (access >> 4) & 0x1,
        dpl: (access >> 5) & 0x3,
        p: (access >> 7) & 0x1,
        l: (flags_limit1 >> 5) & 0x1,
        d: (flags_limit1 >> 6) & 0x1,
        g: (flags_limit1 >> 7) & 0x1,
    }
}

fn parse_e820(mem: &GuestMemory, bp_addr: u64) -> Vec<(u64, u64, u32)> {
    let mut count_buf = [0u8; 1];
    mem.read(GuestAddress(bp_addr + 0x1e8), &mut count_buf) // e820_entries
        .expect("read e820_entries");
    let count = usize::from(count_buf[0]);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = bp_addr + 0x2d0 + (i as u64) * 20; // e820_table, entry size 20
        let addr = read_u64_le(mem, off); // boot_e820_entry.addr
        let size = read_u64_le(mem, off + 8); // boot_e820_entry.size
        let ty = read_u32_le(mem, off + 16); // boot_e820_entry.type
        out.push((addr, size, ty));
    }
    out
}

#[test]
fn initial_ram_disk_at_top_of_low_ram_is_named_in_boot_params() {
    let mem = make_low_mem(MIN_RAM_BYTES as usize);
    let bytes = [0xa5; 4097];
    let cfg = BootConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        cmdline: "",
        initrd: Some(&bytes),
        kernel: sample_kernel(),
    };
    let bp = write_boot_data(&mem, &cfg).expect("write boot data").rsi;
    let image = u64::from(read_u32_le(&mem, bp + 0x218));
    assert_eq!(image, MIN_RAM_BYTES - 8192);
    assert_eq!(read_u32_le(&mem, bp + 0x21c), bytes.len() as u32);
    assert_eq!(read_u64_le(&mem, bp + 0xc0), 0); // ext_ramdisk_image and ext_ramdisk_size
    let mut copy = [0; 4097];
    mem.read(GuestAddress(image), &mut copy).unwrap();
    assert_eq!(copy, bytes);
}

#[test]
fn initial_ram_disk_uses_space_below_kernel_or_refuses_before_writing() {
    let mem = make_low_mem(2 * 1024 * 1024);
    let bytes = [0x55; 4097];
    let mut cfg = BootConfig {
        ram_bytes: MIN_RAM_BYTES,
        vcpus: 1,
        cmdline: "",
        initrd: Some(&bytes),
        kernel: LoadedKernel {
            start: GuestAddress(LOW_MEM_RESERVED_END + 4096),
            end: GuestAddress(MIN_RAM_BYTES - 4096),
            entry: GuestAddress(LOW_MEM_RESERVED_END + 8192),
        },
    };
    assert_eq!(write_boot_data(&mem, &cfg), Err(Error::InitrdTooLarge));
    assert_eq!(read_u32_le(&mem, BOOT_PARAMS_ADDR.raw() + 0x202), 0);

    cfg.kernel.start = cfg.kernel.entry;
    let bp = write_boot_data(&mem, &cfg).expect("fit below kernel").rsi;
    assert_eq!(read_u32_le(&mem, bp + 0x218), LOW_MEM_RESERVED_END as u32);
}

#[test]
fn initial_ram_disk_stays_below_the_address_linux_advertises() {
    // 2 GiB and 2 MiB of RAM; `initrd_addr_max` in the kernel's header is 0x7fff_ffff.
    let ram_bytes = 0x8020_0000;
    let mem = make_low_mem(ram_bytes as usize);
    let bytes = [0x3c; 4097];
    let cfg = BootConfig {
        ram_bytes,
        vcpus: 1,
        cmdline: "",
        initrd: Some(&bytes),
        kernel: sample_kernel(),
    };
    let bp = write_boot_data(&mem, &cfg).expect("write boot data").rsi;
    let image = u64::from(read_u32_le(&mem, bp + 0x218));
    assert_eq!(image, 0x7fff_e000);
    let mut copy = [0; 4097];
    mem.read(GuestAddress(image), &mut copy).unwrap();
    assert_eq!(copy, bytes);
}

#[test]
fn page_tables_identity_map_first_1gib_and_unmap_above() {
    let mem = make_low_mem(2 * 1024 * 1024);
    let cfg = BootConfig {
        ram_bytes: 256 * 1024 * 1024,
        vcpus: 1,
        cmdline: "console=hvc0",
        initrd: None,
        kernel: sample_kernel(),
    };
    let entry = write_boot_data(&mem, &cfg).expect("write_boot_data");
    assert_eq!(entry.cr3, PML4_ADDR.raw());
    assert_eq!(entry.rsp, INITIAL_STACK_TOP.raw());
    assert_eq!(entry.rsi, BOOT_PARAMS_ADDR.raw());
    assert_eq!(entry.rip, cfg.kernel.entry.raw());

    for va in [
        0u64,
        0x500,
        0x7000,
        0x2_0000,
        0x9_fc00,
        0x10_0000,
        0x100_0000,
        0x1f_ffff,
        0x20_0000,
        0x3fe0_0000,
        0x3fff_ffff, // last byte of 1 GiB
    ] {
        assert_eq!(walk_page_tables(&mem, entry.cr3, va), Some(va));
    }
    assert_eq!(walk_page_tables(&mem, entry.cr3, 0x4000_0000), None);
    assert_eq!(walk_page_tables(&mem, entry.cr3, 0x1_0000_0000), None);
}

#[test]
fn gdt_entries_decode_as_64bit_flat_code_and_data() {
    let mem = make_low_mem(2 * 1024 * 1024);
    let cfg = BootConfig {
        ram_bytes: 64 * 1024 * 1024,
        vcpus: 1,
        cmdline: "",
        initrd: None,
        kernel: sample_kernel(),
    };
    let entry = write_boot_data(&mem, &cfg).expect("write_boot_data");
    assert_eq!(entry.gdt_base, GDT_ADDR.raw());
    assert_eq!(entry.gdt_limit, 31);

    // Selectors 0x00 and 0x08 are null.
    assert_eq!(read_u64_le(&mem, entry.gdt_base), 0);
    assert_eq!(read_u64_le(&mem, entry.gdt_base + 8), 0);

    // Selector 0x10 (__BOOT_CS): flat 64-bit execute/read ring-0 code segment.
    let cs = decode_gdt_entry(read_u64_le(&mem, entry.gdt_base + 0x10));
    assert_eq!(cs.base, 0);
    assert_eq!(cs.limit, 0xfffff);
    assert_eq!(cs.seg_type & 0x0a, 0x0a); // code + readable
    assert_eq!(cs.s, 1);
    assert_eq!(cs.dpl, 0);
    assert_eq!(cs.p, 1);
    assert_eq!(cs.l, 1);
    assert_eq!(cs.d, 0); // must be 0 when L=1
    assert_eq!(cs.g, 1);

    // Selector 0x18 (__BOOT_DS): flat read/write ring-0 data segment.
    let ds = decode_gdt_entry(read_u64_le(&mem, entry.gdt_base + 0x18));
    assert_eq!(ds.base, 0);
    assert_eq!(ds.limit, 0xfffff);
    assert_eq!(ds.seg_type & 0x0a, 0x02); // data + writable
    assert_eq!(ds.s, 1);
    assert_eq!(ds.dpl, 0);
    assert_eq!(ds.p, 1);
    assert_eq!(ds.l, 0);
    assert_eq!(ds.d, 1);
    assert_eq!(ds.g, 1);
}

#[test]
fn boot_params_header_cmdline_and_e820_below_and_above_device_window() {
    let mem = make_low_mem(2 * 1024 * 1024);
    let cmdline = "console=hvc0 reboot=k panic=1";

    // Case 1: RAM below device window (256 MiB).
    let ram_low = 256 * 1024 * 1024u64;
    let entry = write_boot_data(
        &mem,
        &BootConfig {
            ram_bytes: ram_low,
            vcpus: 1,
            cmdline,
            initrd: None,
            kernel: sample_kernel(),
        },
    )
    .expect("write_boot_data low");

    let bp = entry.rsi;
    assert_eq!(read_u16_le(&mem, bp + 0x1fe), 0xaa55); // hdr.boot_flag
    assert_eq!(
        read_u32_le(&mem, bp + 0x202), // hdr.header
        u32::from_le_bytes(*b"HdrS")
    );
    assert_eq!(read_u16_le(&mem, bp + 0x206), 0x020f); // hdr.version
    let mut type_of_loader = [0u8; 1];
    mem.read(GuestAddress(bp + 0x210), &mut type_of_loader) // hdr.type_of_loader
        .expect("read hdr.type_of_loader");
    assert_eq!(type_of_loader[0], 0xff);
    let mut loadflags = [0u8; 1];
    mem.read(GuestAddress(bp + 0x211), &mut loadflags) // hdr.loadflags
        .expect("read hdr.loadflags");
    assert_eq!(loadflags[0], 0x01); // LOADED_HIGH
    assert_eq!(read_u32_le(&mem, bp + 0x218), 0);
    assert_eq!(read_u32_le(&mem, bp + 0x21c), 0);
    let cmd_ptr = read_u32_le(&mem, bp + 0x228); // hdr.cmd_line_ptr
    assert_eq!(cmd_ptr as u64, CMDLINE_ADDR.raw());

    // Sentinel byte at 0x1ef must remain zero.
    let mut sentinel = [0xffu8; 1];
    mem.read(GuestAddress(bp + 0x1ef), &mut sentinel) // sentinel
        .expect("read sentinel");
    assert_eq!(sentinel[0], 0);

    // Command line bytes and terminating NUL.
    let mut got_cmd = vec![0xffu8; cmdline.len() + 1];
    mem.read(GuestAddress(u64::from(cmd_ptr)), &mut got_cmd)
        .expect("read cmdline");
    assert_eq!(&got_cmd[..cmdline.len()], cmdline.as_bytes());
    assert_eq!(got_cmd[cmdline.len()], 0);

    let e820_low = parse_e820(&mem, bp);
    assert_eq!(
        e820_low,
        vec![
            (0, MP_TABLE_ADDR.raw(), E820_RAM),
            (
                MP_TABLE_ADDR.raw(),
                LOW_MEM_RESERVED_END - MP_TABLE_ADDR.raw(),
                E820_RESERVED,
            ),
            (
                LOW_MEM_RESERVED_END,
                ram_low - LOW_MEM_RESERVED_END,
                E820_RAM,
            ),
        ]
    );
    // Non-overlapping and total coverage equals ram_low.
    let mut prev_end = 0u64;
    let mut total = 0u64;
    for &(addr, size, _) in &e820_low {
        assert!(addr >= prev_end);
        prev_end = addr + size;
        total += size;
    }
    assert_eq!(total, ram_low);

    // Case 2: RAM above device window (5 GiB).
    let ram_high = 5 * 1024 * 1024 * 1024u64;
    write_boot_data(
        &mem,
        &BootConfig {
            ram_bytes: ram_high,
            vcpus: 2,
            cmdline,
            initrd: None,
            kernel: sample_kernel(),
        },
    )
    .expect("write_boot_data high");

    let e820_high = parse_e820(&mem, bp);
    assert_eq!(
        e820_high,
        vec![
            (0, MP_TABLE_ADDR.raw(), E820_RAM),
            (
                MP_TABLE_ADDR.raw(),
                LOW_MEM_RESERVED_END - MP_TABLE_ADDR.raw(),
                E820_RESERVED,
            ),
            (
                LOW_MEM_RESERVED_END,
                MMIO_WINDOW_START - LOW_MEM_RESERVED_END,
                E820_RAM,
            ),
            (HIGH_RAM_START.raw(), ram_high - MMIO_WINDOW_START, E820_RAM,),
        ]
    );
    let mut prev_end = 0u64;
    let mut total = 0u64;
    for &(addr, size, _) in &e820_high {
        assert!(addr >= prev_end);
        prev_end = addr + size;
        total += size;
    }
    assert_eq!(total, ram_high);
}

#[test]
fn mp_table_checksums_entries_and_ids_for_1_2_and_max_vcpus() {
    let mem = make_low_mem(2 * 1024 * 1024);

    for vcpus in [1u8, 2u8, MAX_VCPUS] {
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: 64 * 1024 * 1024,
                vcpus,
                cmdline: "",
                initrd: None,
                kernel: sample_kernel(),
            },
        )
        .expect("write_boot_data");

        // Read and verify MP Floating Pointer Structure (16 bytes at MP_TABLE_ADDR).
        let mut mpf = [0u8; 16];
        mem.read(MP_TABLE_ADDR, &mut mpf).expect("read mpf");
        assert_eq!(&mpf[0..4], b"_MP_"); // mpf.signature
        let physptr = u32::from_le_bytes(mpf[4..8].try_into().unwrap()); // mpf.physptr
        assert_eq!(u64::from(physptr), MP_TABLE_ADDR.raw() + 16);
        assert_eq!(mpf[8], 1); // mpf.length
        assert_eq!(mpf[9], 4); // mpf.specification
        assert_eq!(mpf.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0); // mpf.checksum at 10
        assert_eq!(mpf[11], 0); // mpf.feature1 = 0 (table present)
        assert_eq!(mpf[12], 0); // mpf.feature2 = 0 (Virtual Wire)

        // Read and verify MP Configuration Table Header (44 bytes) + entries.
        let mut mpc_hdr = [0u8; 44];
        mem.read(GuestAddress(u64::from(physptr)), &mut mpc_hdr)
            .expect("read mpc_hdr");
        assert_eq!(&mpc_hdr[0..4], b"PCMP"); // mpc.signature
        let mpc_len = usize::from(u16::from_le_bytes(mpc_hdr[4..6].try_into().unwrap())); // mpc.length
        assert_eq!(mpc_hdr[6], 4); // mpc.spec
        let entry_count = u16::from_le_bytes(mpc_hdr[34..36].try_into().unwrap()); // mpc.oemcount
        assert_eq!(entry_count, u16::from(vcpus) + 1 + 1 + 16 + 2);
        let lapic = u32::from_le_bytes(mpc_hdr[36..40].try_into().unwrap()); // mpc.lapic
        assert_eq!(lapic, LAPIC_ADDR);

        let mut mpc = vec![0u8; mpc_len];
        mem.read(GuestAddress(u64::from(physptr)), &mut mpc)
            .expect("read full mpc");
        assert_eq!(mpc.iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0); // mpc.checksum at 7

        // Walk entries exactly like arch/x86/kernel/mpparse.c:smp_read_mpc.
        let mut cursor = 44usize;
        let mut cpu_ids = Vec::new();
        let mut bus_count = 0usize;
        let mut ioapic_ids = Vec::new();
        let mut intsrc_pairs = Vec::new();
        let mut lint_entries = Vec::new();
        let mut parsed_entries = 0u16;

        while cursor < mpc_len {
            parsed_entries += 1;
            match mpc[cursor] {
                0 => {
                    // MP_PROCESSOR (20 bytes)
                    let e = &mpc[cursor..cursor + 20];
                    let apicid = e[1]; // mpc_cpu.apicid
                    let apicver = e[2]; // mpc_cpu.apicver
                    let flags = e[3]; // mpc_cpu.cpuflag
                    assert_eq!(apicver, 0x14);
                    if apicid == 0 {
                        assert_eq!(flags, 0x03); // CPU_ENABLED | CPU_BOOTPROCESSOR
                    } else {
                        assert_eq!(flags, 0x01); // CPU_ENABLED
                    }
                    cpu_ids.push(apicid);
                    cursor += 20;
                }
                1 => {
                    // MP_BUS (8 bytes)
                    let e = &mpc[cursor..cursor + 8];
                    assert_eq!(e[1], 0); // mpc_bus.busid
                    assert_eq!(&e[2..8], b"ISA   "); // mpc_bus.bustype
                    bus_count += 1;
                    cursor += 8;
                }
                2 => {
                    // MP_IOAPIC (8 bytes)
                    let e = &mpc[cursor..cursor + 8];
                    let id = e[1]; // mpc_ioapic.apicid
                    let ver = e[2]; // mpc_ioapic.apicver
                    let flags = e[3]; // mpc_ioapic.flags
                    let addr = u32::from_le_bytes(e[4..8].try_into().unwrap()); // mpc_ioapic.apicaddr
                    assert_eq!(ver, 0x11);
                    assert_eq!(flags, 0x01); // MPC_APIC_USABLE
                    assert_eq!(addr, IOAPIC_ADDR);
                    ioapic_ids.push(id);
                    cursor += 8;
                }
                3 => {
                    // MP_INTSRC (8 bytes)
                    let e = &mpc[cursor..cursor + 8];
                    assert_eq!(e[1], 0); // mpc_intsrc.irqtype (mp_INT)
                    assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0); // mpc_intsrc.irqflag
                    assert_eq!(e[4], 0); // mpc_intsrc.srcbus (ISA bus 0)
                    intsrc_pairs.push((e[5], e[6], e[7])); // srcbusirq, dstapic, dstirq
                    cursor += 8;
                }
                4 => {
                    // MP_LINTSRC (8 bytes)
                    let e = &mpc[cursor..cursor + 8];
                    assert_eq!(u16::from_le_bytes(e[2..4].try_into().unwrap()), 0); // mpc_lintsrc.irqflag
                    assert_eq!(e[4], 0); // mpc_lintsrc.srcbusid
                    assert_eq!(e[5], 0); // mpc_lintsrc.srcbusirq
                    assert_eq!(e[6], 0xff); // mpc_lintsrc.destapic (MP_APIC_ALL)
                    lint_entries.push((e[1], e[7])); // irqtype, destapiclint
                    cursor += 8;
                }
                other => panic!("unexpected MP entry type {other}"),
            }
        }
        assert_eq!(cursor, mpc_len);
        assert_eq!(parsed_entries, entry_count);
        assert_eq!(cpu_ids, (0..vcpus).collect::<Vec<u8>>());
        assert_eq!(bus_count, 1);
        assert_eq!(ioapic_ids.len(), 1);
        let ioapic_id = ioapic_ids[0];
        assert!(
            !cpu_ids.contains(&ioapic_id),
            "I/O APIC id {ioapic_id} collided with CPU ids for {vcpus} vCPUs"
        );
        assert!(cpu_ids.iter().all(|&id| ioapic_id > id));
        assert_ne!(ioapic_id, 0xff);
        assert_eq!(
            intsrc_pairs,
            (0..16u8)
                .map(|irq| (irq, ioapic_id, irq))
                .collect::<Vec<_>>()
        );
        assert_eq!(lint_entries, vec![(3, 0), (1, 1)]);
    }
}

#[test]
fn write_boot_data_refusals() {
    let mem = make_low_mem(2 * 1024 * 1024);

    for vcpus in [0, MAX_VCPUS + 1] {
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus,
                    cmdline: "",
                    initrd: None,
                    kernel: sample_kernel(),
                }
            ),
            Err(Error::InvalidVcpuCount)
        );
    }

    // RAM size below minimum / misaligned
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES - RAM_ALIGN,
                vcpus: 1,
                cmdline: "",
                initrd: None,
                kernel: sample_kernel(),
            }
        ),
        Err(Error::RamTooSmall {
            bytes: MIN_RAM_BYTES - RAM_ALIGN,
            min: MIN_RAM_BYTES,
        })
    );

    // GuestMemory too small to hold boot structures (512 KiB < MP_TABLE_ADDR).
    let tiny_mem = make_low_mem(512 * 1024);
    assert!(matches!(
        write_boot_data(
            &tiny_mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: "ok",
                initrd: None,
                kernel: sample_kernel(),
            }
        ),
        Err(Error::OutOfRange { .. })
    ));

    // Command line too long (2048 > COMMAND_LINE_SIZE - 1).
    let long_cmd = "a".repeat(CMDLINE_MAX_SIZE);
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: &long_cmd,
                initrd: None,
                kernel: sample_kernel(),
            }
        ),
        Err(Error::CmdlineTooLong {
            len: CMDLINE_MAX_SIZE,
            max: CMDLINE_MAX_SIZE - 1,
        })
    );
    // Exact maximum length (2047) succeeds.
    let max_cmd = "b".repeat(CMDLINE_MAX_SIZE - 1);
    assert!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: &max_cmd,
                initrd: None,
                kernel: sample_kernel(),
            }
        )
        .is_ok()
    );

    // Non-ASCII command line.
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: "console=hvc0 \u{00e9}",
                initrd: None,
                kernel: sample_kernel(),
            }
        ),
        Err(Error::CmdlineNotAscii)
    );

    // Interior NUL in command line.
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: "console=hvc0\0extra",
                initrd: None,
                kernel: sample_kernel(),
            }
        ),
        Err(Error::CmdlineContainsNul)
    );

    // Kernel overlapping each boot data region.
    let overlaps = [
        ("gdt", 0x0500u64, 0x0600u64),
        ("boot_params", 0x7000, 0x7800),
        ("initial_stack", 0x8000, 0x8800),
        ("page_tables", 0x9000, 0xa000),
        ("cmdline", 0x2_0000, 0x2_0100),
        ("mp_table", 0x9_fc00, 0xa_0000),
    ];
    for (expected_area, start, end) in overlaps {
        assert_eq!(
            write_boot_data(
                &mem,
                &BootConfig {
                    ram_bytes: MIN_RAM_BYTES,
                    vcpus: 1,
                    cmdline: "",
                    initrd: None,
                    kernel: LoadedKernel {
                        entry: GuestAddress(start),
                        start: GuestAddress(start),
                        end: GuestAddress(end),
                    },
                }
            ),
            Err(Error::KernelOverlapsBootData {
                kernel_start: start,
                kernel_end: end,
                area: expected_area,
            })
        );
    }

    // Kernel outside configured RAM.
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: MIN_RAM_BYTES,
                vcpus: 1,
                cmdline: "",
                initrd: None,
                kernel: LoadedKernel {
                    entry: GuestAddress(MIN_RAM_BYTES),
                    start: GuestAddress(MIN_RAM_BYTES),
                    end: GuestAddress(MIN_RAM_BYTES + 0x1000),
                },
            }
        ),
        Err(Error::KernelOutsideRam {
            kernel_start: MIN_RAM_BYTES,
            kernel_end: MIN_RAM_BYTES + 0x1000,
        })
    );
}

#[test]
fn kernel_identity_map_limit_accepted_at_1gib_and_refused_above() {
    let mem = make_low_mem(2 * 1024 * 1024);
    let one_gib = 0x4000_0000u64;
    let two_gib = 2 * one_gib;

    // Kernel ending at exactly 1 GiB is accepted when RAM is large enough.
    let at_limit = LoadedKernel {
        entry: GuestAddress(one_gib - 0x10_0000),
        start: GuestAddress(one_gib - 0x10_0000),
        end: GuestAddress(one_gib),
    };
    assert!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: two_gib,
                vcpus: 1,
                cmdline: "",
                initrd: None,
                kernel: at_limit,
            }
        )
        .is_ok()
    );

    // Kernel ending above 1 GiB is refused before any write to guest memory.
    let sentinel = [0x5au8; 64];
    mem.write(GDT_ADDR, &sentinel).expect("write gdt sentinel");
    mem.write(BOOT_PARAMS_ADDR, &sentinel)
        .expect("write boot_params sentinel");

    let above_limit = LoadedKernel {
        entry: GuestAddress(one_gib - 0x10_0000),
        start: GuestAddress(one_gib - 0x10_0000),
        end: GuestAddress(one_gib + 1),
    };
    assert_eq!(
        write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: two_gib,
                vcpus: 1,
                cmdline: "",
                initrd: None,
                kernel: above_limit,
            }
        ),
        Err(Error::KernelAboveIdentityMap {
            end: one_gib + 1,
            limit: one_gib,
        })
    );

    let mut got_gdt = [0u8; 64];
    let mut got_bp = [0u8; 64];
    mem.read(GDT_ADDR, &mut got_gdt).expect("read gdt");
    mem.read(BOOT_PARAMS_ADDR, &mut got_bp)
        .expect("read boot_params");
    assert_eq!(got_gdt, sentinel);
    assert_eq!(got_bp, sentinel);
}

#[test]
fn virtio_mmio_cmdline_formats_zero_one_and_three_devices() {
    assert_eq!(virtio_mmio_cmdline(&[]), "");

    let d0 = virtio_mmio_addr(0).expect("slot 0").raw();
    let d1 = virtio_mmio_addr(1).expect("slot 1").raw();
    let d2 = virtio_mmio_addr(2).expect("slot 2").raw();

    assert_eq!(
        virtio_mmio_cmdline(&[(d0, 5)]),
        "virtio_mmio.device=4K@0xd0000000:5"
    );
    assert_eq!(
        virtio_mmio_cmdline(&[(d0, 5), (d1, 6), (d2, 7)]),
        "virtio_mmio.device=4K@0xd0000000:5 \
         virtio_mmio.device=4K@0xd0001000:6 \
         virtio_mmio.device=4K@0xd0002000:7"
    );
}

fn verify_sdt_header(table: &[u8], expected_sig: &[u8; 4], expected_rev: u8) {
    assert!(table.len() >= ACPI_SDT_HEADER_LEN);
    assert_eq!(&table[0..4], expected_sig);
    let declared_len = u32::from_le_bytes(table[4..8].try_into().unwrap()) as usize;
    assert_eq!(declared_len, table.len());
    assert_eq!(table[8], expected_rev);
    assert_eq!(&table[10..16], b"RVISOR");
    assert_eq!(&table[16..24], b"VIVID   ");
    assert_eq!(u32::from_le_bytes(table[24..28].try_into().unwrap()), 1);
    assert_eq!(&table[28..32], b"RVSR");
    assert_eq!(u32::from_le_bytes(table[32..36].try_into().unwrap()), 1);
    assert_eq!(
        table.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)),
        0,
        "invalid checksum for ACPI table {:?}",
        core::str::from_utf8(expected_sig)
    );
}

fn verify_gas_io(raw: &[u8], expected_port: u16, expected_bits: u8, expected_access: u8) {
    assert_eq!(raw.len(), 12);
    assert_eq!(raw[0], 1); // SystemIO
    assert_eq!(raw[1], expected_bits);
    assert_eq!(raw[2], 0); // BitOffset
    assert_eq!(raw[3], expected_access);
    assert_eq!(
        u64::from_le_bytes(raw[4..12].try_into().unwrap()),
        u64::from(expected_port)
    );
}

#[test]
fn acpi_tables_rsdp_xsdt_fadt_dsdt_and_madt_for_1_and_max_vcpus() {
    let mem = make_low_mem(2 * 1024 * 1024);

    for vcpus in [1u8, MAX_VCPUS] {
        let entry = write_boot_data(
            &mem,
            &BootConfig {
                ram_bytes: 64 * 1024 * 1024,
                vcpus,
                cmdline: "",
                initrd: None,
                kernel: sample_kernel(),
            },
        )
        .expect("write_boot_data");

        // boot_params.acpi_rsdp_addr at offset 0x070.
        assert_eq!(read_u64_le(&mem, entry.rsi + 0x070), ACPI_RSDP_ADDR.raw());

        // RSDP (36 bytes): v1 and v2 checksums, OEM, revision 2, XSDT pointer.
        let mut rsdp = [0u8; 36];
        mem.read(ACPI_RSDP_ADDR, &mut rsdp).expect("read rsdp");
        assert_eq!(&rsdp[0..8], b"RSD PTR ");
        assert_eq!(
            rsdp[..20].iter().fold(0u8, |acc, &b| acc.wrapping_add(b)),
            0
        );
        assert_eq!(&rsdp[9..15], b"RVISOR");
        assert_eq!(rsdp[15], 2);
        assert_eq!(u32::from_le_bytes(rsdp[16..20].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(rsdp[20..24].try_into().unwrap()), 36);
        assert_eq!(
            u64::from_le_bytes(rsdp[24..32].try_into().unwrap()),
            ACPI_XSDT_ADDR.raw()
        );
        assert_eq!(rsdp.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)), 0);
        assert_eq!(&rsdp[33..36], &[0, 0, 0]);

        // XSDT (52 bytes): points to FADT and MADT.
        let mut xsdt = [0u8; 52];
        mem.read(ACPI_XSDT_ADDR, &mut xsdt).expect("read xsdt");
        verify_sdt_header(&xsdt, b"XSDT", 1);
        assert_eq!(
            u64::from_le_bytes(xsdt[36..44].try_into().unwrap()),
            ACPI_FADT_ADDR.raw()
        );
        assert_eq!(
            u64::from_le_bytes(xsdt[44..52].try_into().unwrap()),
            ACPI_MADT_ADDR.raw()
        );

        // FADT (276 bytes): PM1a_EVT_BLK, PM1a_CNT_BLK, SMI_CMD=0, SCI_INT=12, RESET_REG.
        let mut fadt = [0u8; 276];
        mem.read(ACPI_FADT_ADDR, &mut fadt).expect("read fadt");
        verify_sdt_header(&fadt, b"FACP", 6);
        assert_eq!(
            u64::from(u32::from_le_bytes(fadt[40..44].try_into().unwrap())),
            ACPI_DSDT_ADDR.raw()
        );
        assert_eq!(
            u16::from_le_bytes(fadt[46..48].try_into().unwrap()),
            ACPI_SCI_IRQ
        );
        assert_eq!(u32::from_le_bytes(fadt[48..52].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(fadt[56..60].try_into().unwrap()),
            u32::from(ACPI_PM1A_EVT_PORT)
        );
        assert_eq!(
            u32::from_le_bytes(fadt[64..68].try_into().unwrap()),
            u32::from(ACPI_PM1A_CNT_PORT)
        );
        assert_eq!(fadt[88], ACPI_PM1_EVT_LEN);
        assert_eq!(fadt[89], ACPI_PM1_CNT_LEN);
        assert_eq!(
            u16::from_le_bytes(fadt[109..111].try_into().unwrap()),
            ACPI_FADT_BOOT_FLAGS
        );
        let flags = u32::from_le_bytes(fadt[112..116].try_into().unwrap());
        assert_eq!(flags, (1 << 4) | (1 << 5) | (1 << 10));
        verify_gas_io(&fadt[116..128], KBD_CMD_PORT, 8, 1);
        assert_eq!(fadt[128], KBD_CMD_RESET);
        assert_eq!(fadt[131], 3);
        assert_eq!(
            u64::from_le_bytes(fadt[140..148].try_into().unwrap()),
            ACPI_DSDT_ADDR.raw()
        );
        verify_gas_io(&fadt[148..160], ACPI_PM1A_EVT_PORT, 32, 2);
        verify_gas_io(&fadt[172..184], ACPI_PM1A_CNT_PORT, 16, 2);

        // DSDT (50 bytes): \_S5 AML payload.
        let mut dsdt = [0u8; 50];
        mem.read(ACPI_DSDT_ADDR, &mut dsdt).expect("read dsdt");
        verify_sdt_header(&dsdt, b"DSDT", 2);
        assert_eq!(
            &dsdt[36..50],
            &[
                0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0a, 0x05, 0x0a, 0x05, 0x00, 0x00
            ]
        );

        // MADT: header, LAPIC address, flags = PCAT_COMPAT, vcpus Type-0 LAPICs, 1 Type-1 I/O APIC.
        let expected_madt_len = 36 + 8 + 8 * usize::from(vcpus) + 12;
        let mut madt = vec![0u8; expected_madt_len];
        mem.read(ACPI_MADT_ADDR, &mut madt).expect("read madt");
        verify_sdt_header(&madt, b"APIC", 3);
        assert_eq!(
            u32::from_le_bytes(madt[36..40].try_into().unwrap()),
            LAPIC_ADDR
        );
        assert_eq!(
            u32::from_le_bytes(madt[40..44].try_into().unwrap()),
            ACPI_MADT_FLAG_PCAT_COMPAT
        );

        let mut cursor = 44usize;
        for cpu_id in 0..vcpus {
            assert_eq!(
                &madt[cursor..cursor + 8],
                &[0, 8, cpu_id, cpu_id, 1, 0, 0, 0]
            );
            cursor += 8;
        }
        assert_eq!(&madt[cursor..cursor + 4], &[1, 12, vcpus, 0]);
        assert_eq!(
            u32::from_le_bytes(madt[cursor + 4..cursor + 8].try_into().unwrap()),
            IOAPIC_ADDR
        );
        assert_eq!(
            u32::from_le_bytes(madt[cursor + 8..cursor + 12].try_into().unwrap()),
            0
        );
        assert_eq!(cursor + 12, madt.len());
    }
}
