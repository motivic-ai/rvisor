#![forbid(unsafe_code)]

//! Package F5: dynamic ELF loader (`PT_INTERP`, PIE, auxv, `PT_GNU_STACK`, vDSO base)
//! on a map-only stub platform for both arm64 and x86-64, plus malformed-image rejection.

mod common;

use std::sync::Mutex;

use rvisor_kernel_abi::elf::{
    AT_BASE, AT_EGID, AT_ENTRY, AT_EUID, AT_EXECFN, AT_GID, AT_HWCAP, AT_HWCAP2, AT_NULL,
    AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM, AT_SECURE, AT_SYSINFO_EHDR,
    AT_UID, ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, EV_CURRENT,
    PF_R, PF_W, PF_X, PT_GNU_STACK, PT_INTERP, PT_LOAD, PT_PHDR,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::stack::{ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr, ElfError};
use rvisor_kernel_arch::x86_64::{X86_64, X86_64_LAYOUT};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs as PlatformRegs};
use rvisor_kernel_core::{
    DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot, SpaceId,
    VcpuConfig, VcpuId,
};
use rvisor_kernel_mm::MappingKind;
use rvisor_kernel_sys::elf::{AT_MINSIGSTKSZ, min_sigstksz};
use rvisor_kernel_sys::{
    ElfImage, ElfLoadError, ElfLoadSpec, InterpResolver, LoadedElf, NoInterp, load_elf64,
    load_static_elf64,
};
use rvisor_kernel_table::Handle;

use common::TestKernelEnv;

const PAGE: u64 = 4096;

// ============================================================================
// Map-only stub platform for either architecture
// ============================================================================

struct MapOnlyPlatform {
    arch: ArchKind,
    layout: AddressSpaceLayout,
    native_dirty_tracking: bool,
    next: Mutex<u64>,
    mapped: Mutex<Vec<(GuestRange, Prot)>>,
}

impl MapOnlyPlatform {
    fn new(arch: ArchKind) -> std::sync::Arc<Self> {
        Self::new_with_native_dirty(arch, false)
    }

    fn new_with_native_dirty(arch: ArchKind, native_dirty_tracking: bool) -> std::sync::Arc<Self> {
        let layout = match arch {
            ArchKind::Arm64 => ARM64_LAYOUT,
            ArchKind::X86_64 => X86_64_LAYOUT,
        };
        std::sync::Arc::new(Self {
            arch,
            layout,
            native_dirty_tracking,
            next: Mutex::new(1),
            mapped: Mutex::new(Vec::new()),
        })
    }

    fn mapped_ranges(&self) -> Vec<(GuestRange, Prot)> {
        self.mapped.lock().unwrap().clone()
    }

    fn check(&self, at: GuestRange) -> Result<(), PlatformError> {
        let tramp = at.start == self.layout.sigreturn_trampoline_page && at.len == PAGE;
        if at.len > 0
            && at.is_page_aligned(PAGE)
            && (tramp || self.layout.is_user_mappable(at.start, at.len))
        {
            Ok(())
        } else {
            Err(PlatformError::InvalidAddress)
        }
    }
}

impl Platform for MapOnlyPlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: self.arch,
            cpu_feature_masking: false,
            native_dirty_tracking: self.native_dirty_tracking,
            precise_fault_access: false,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: match self.arch {
                ArchKind::Arm64 => rvisor_kernel_arch::arm64::Arm64::DEFAULT_FP_LAYOUT,
                ArchKind::X86_64 => X86_64::DEFAULT_FP_LAYOUT,
            },
        }
    }
    fn layout(&self) -> AddressSpaceLayout {
        self.layout
    }
    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let mut n = self.next.lock().unwrap();
        *n += 1;
        Ok(SpaceId(*n))
    }
    fn destroy_address_space(&self, _space: SpaceId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        Ok(cfg.id)
    }
    fn destroy_vcpu(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn map(
        &self,
        _space: SpaceId,
        at: GuestRange,
        _src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.check(at)?;
        self.mapped.lock().unwrap().push((at, prot));
        Ok(())
    }
    fn protect(&self, _space: SpaceId, at: GuestRange, _prot: Prot) -> Result<(), PlatformError> {
        self.check(at)
    }
    fn unmap(&self, _space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        self.check(at)
    }
    fn run(
        &self,
        _vcpu: VcpuId,
        _space: SpaceId,
        _regs: &mut PlatformRegs,
    ) -> Result<Exit, PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn get_fp_state(&self, _vcpu: VcpuId, _out: &mut [u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn set_fp_state(&self, _vcpu: VcpuId, _data: &[u8]) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }
    fn kick(&self, _vcpu: VcpuId) -> Result<(), PlatformError> {
        Ok(())
    }
    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Ok(())
    }
    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

fn env(arch: ArchKind) -> TestKernelEnv<MapOnlyPlatform> {
    TestKernelEnv::with_platform(MapOnlyPlatform::new(arch))
}

// ============================================================================
// Synthetic ELF64 images
// ============================================================================

const INTERP_OFF: usize = 0x300;
const TEXT_ENTRY: u64 = 0x800;
const DATA_VADDR: u64 = 0x2010;
const DATA_OFF: u64 = 0x1010;
const DATA_FILESZ: u64 = 0x100;
const DATA_MEMSZ: u64 = 0x3000;
const FILE_LEN: usize = 0x2000;
const GARBAGE: u8 = 0xEE;

fn machine(arch: ArchKind) -> u16 {
    match arch {
        ArchKind::Arm64 => EM_AARCH64,
        ArchKind::X86_64 => EM_X86_64,
    }
}

fn load(p_flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64) -> Elf64Phdr {
    Elf64Phdr {
        p_type: PT_LOAD,
        p_flags,
        p_offset: offset,
        p_vaddr: vaddr,
        p_paddr: vaddr,
        p_filesz: filesz,
        p_memsz: memsz,
        p_align: PAGE,
    }
}

fn other(p_type: u32, p_flags: u32, offset: u64, vaddr: u64, filesz: u64) -> Elf64Phdr {
    Elf64Phdr {
        p_type,
        p_flags,
        p_offset: offset,
        p_vaddr: vaddr,
        p_paddr: vaddr,
        p_filesz: filesz,
        p_memsz: filesz,
        p_align: 8,
    }
}

/// Assemble an ELF image: header, `phdrs` at offset 64, a text marker at the entry,
/// a data marker at `DATA_OFF` and `GARBAGE` after the data's file bytes.
fn assemble(arch: ArchKind, e_type: u16, phdrs: &[Elf64Phdr], interp: Option<&[u8]>) -> Vec<u8> {
    let mut img = vec![0u8; FILE_LEN];
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;
    let ehdr = Elf64Ehdr {
        e_ident,
        e_type,
        e_machine: machine(arch),
        e_version: u32::from(EV_CURRENT),
        e_entry: TEXT_ENTRY,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: phdrs.len() as u16,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    img[..ELF64_EHDR_SIZE].copy_from_slice(&ehdr.to_bytes());
    for (i, ph) in phdrs.iter().enumerate() {
        let off = ELF64_EHDR_SIZE + i * ELF64_PHDR_SIZE;
        img[off..off + ELF64_PHDR_SIZE].copy_from_slice(&ph.to_bytes());
    }
    if let Some(path) = interp {
        img[INTERP_OFF..INTERP_OFF + path.len()].copy_from_slice(path);
    }
    img[TEXT_ENTRY as usize..TEXT_ENTRY as usize + 4].copy_from_slice(b"TEXT");
    let d = DATA_OFF as usize;
    img[d..d + 4].copy_from_slice(b"DATA");
    img[d + DATA_FILESZ as usize..].fill(GARBAGE);
    img
}

/// PIE executable: PT_PHDR, optional PT_INTERP, RX text, RW data+bss, PT_GNU_STACK.
fn exe_image(arch: ArchKind, interp: Option<&[u8]>, stack_flags: u32) -> Vec<u8> {
    let mut phdrs = vec![other(PT_PHDR, PF_R, 64, 64, 0)];
    if let Some(p) = interp {
        phdrs.push(other(
            PT_INTERP,
            PF_R,
            INTERP_OFF as u64,
            INTERP_OFF as u64,
            p.len() as u64,
        ));
    }
    phdrs.push(load(PF_R | PF_X, 0, 0, 0x1000, 0x1000));
    phdrs.push(load(
        PF_R | PF_W,
        DATA_OFF,
        DATA_VADDR,
        DATA_FILESZ,
        DATA_MEMSZ,
    ));
    phdrs.push(other(PT_GNU_STACK, stack_flags, 0, 0, 0));
    let n = phdrs.len() as u64 * ELF64_PHDR_SIZE as u64;
    phdrs[0].p_filesz = n;
    phdrs[0].p_memsz = n;
    assemble(arch, ET_DYN, &phdrs, interp)
}

/// `ET_DYN` interpreter shaped like `ld.so`: RX text, RW data+bss.
fn interp_image(arch: ArchKind) -> Vec<u8> {
    let phdrs = [
        load(PF_R | PF_X, 0, 0, 0x1000, 0x1000),
        load(PF_R | PF_W, DATA_OFF, DATA_VADDR, DATA_FILESZ, DATA_MEMSZ),
    ];
    assemble(arch, ET_DYN, &phdrs, None)
}

const LD_PATH: &[u8] = b"/lib/ld-test.so.1\0";

struct BytesResolver {
    image: Vec<u8>,
    opened: Vec<Vec<u8>>,
}

impl InterpResolver for BytesResolver {
    fn open_interp(&mut self, path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        self.opened.push(path.to_vec());
        Ok(ElfImage::Bytes(&self.image))
    }
}

struct ContentResolver(Handle<rvisor_kernel_core::kind::FileContent>);

impl InterpResolver for ContentResolver {
    fn open_interp(&mut self, _path: &[u8]) -> Result<ElfImage<'_>, Errno> {
        Ok(ElfImage::Content(self.0))
    }
}

fn read_auxv(e: &TestKernelEnv<MapOnlyPlatform>, loaded: &LoadedElf) -> Vec<(u64, u64)> {
    let rd = |a| e.mm.read_guest_u64(e.as_handle, a).unwrap();
    let mut cur = loaded.initial_sp;
    let argc = rd(cur);
    cur += 8 * (argc + 2);
    while rd(cur) != 0 {
        cur += 8;
    }
    cur += 8;
    let mut out = Vec::new();
    loop {
        let (k, v) = (rd(cur), rd(cur + 8));
        cur += 16;
        if k == AT_NULL {
            return out;
        }
        out.push((k, v));
    }
}

fn aux(auxv: &[(u64, u64)], key: u64) -> Option<u64> {
    auxv.iter().find(|&&(k, _)| k == key).map(|&(_, v)| v)
}

fn read_bytes(e: &TestKernelEnv<MapOnlyPlatform>, addr: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    e.mm.copy_in(e.as_handle, addr, &mut buf).unwrap();
    buf
}

fn cstr(e: &TestKernelEnv<MapOnlyPlatform>, addr: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = read_bytes(e, addr + out.len() as u64, 1)[0];
        if b == 0 {
            return out;
        }
        out.push(b);
    }
}

fn vdso_page(layout: &AddressSpaceLayout) -> u64 {
    layout.vdso_reserved.start + 3 * PAGE
}

// ============================================================================
// Auxv and stack layout, both architectures
// ============================================================================

fn check_dynamic_layout(arch: ArchKind) {
    let e = env(arch);
    let layout = e.mm.layout();
    let exe = exe_image(arch, Some(LD_PATH), PF_R | PF_W);
    let mut resolver = BytesResolver {
        image: interp_image(arch),
        opened: Vec::new(),
    };
    let argv: &[&[u8]] = &[b"/bin/hello", b"-v"];
    let envp: &[&[u8]] = &[b"HOME=/root"];
    let mut spec = ElfLoadSpec::new(argv, envp);
    spec.random = *b"0123456789abcdef";
    spec.uid = 1000;
    spec.euid = 1001;
    spec.gid = 1002;
    spec.egid = 1003;
    spec.hwcap = 0xabc;
    spec.hwcap2 = 0x2;
    spec.vdso_base = Some(vdso_page(&layout));

    let loaded = load_elf64(
        &e.mm,
        &e.thread,
        e.as_handle,
        ElfImage::Bytes(&exe),
        &mut resolver,
        &spec,
    )
    .expect("load_elf64");
    assert_eq!(resolver.opened, vec![b"/lib/ld-test.so.1".to_vec()]);

    // PIE at the layout's PIE base, interpreter top-down in the mmap area.
    assert_eq!(loaded.load_bias, layout.default_pie_base);
    assert_eq!(loaded.exe_entry, layout.default_pie_base + TEXT_ENTRY);
    let base = loaded.interp_base.expect("interp_base");
    assert_eq!(base % PAGE, 0);
    assert!(base >= layout.user_mappable.start);
    assert!(base + 0x6000 <= layout.default_mmap_top);
    assert!(
        base > loaded.brk_start,
        "interpreter must sit above the exe and brk"
    );
    assert_eq!(loaded.entry_point, base + TEXT_ENTRY);
    assert_eq!(read_bytes(&e, loaded.entry_point, 4), b"TEXT");
    assert_eq!(read_bytes(&e, loaded.exe_entry, 4), b"TEXT");
    assert_eq!(loaded.brk_start, layout.default_pie_base + 0x6000);

    // Registers start in the interpreter on the 16-byte-aligned stack.
    assert_eq!(loaded.initial_sp % 16, 0);
    match arch {
        ArchKind::Arm64 => {
            assert_eq!(loaded.initial_regs.pt.pc, loaded.entry_point);
            assert_eq!(loaded.initial_regs.pt.sp, loaded.initial_sp);
        }
        ArchKind::X86_64 => {
            let r = loaded.initial_x86_64_regs.expect("x86 regs");
            assert_eq!(r.rip, loaded.entry_point);
            assert_eq!(r.rsp, loaded.initial_sp);
        }
    }

    // argc, argv, envp.
    let rd = |a| e.mm.read_guest_u64(e.as_handle, a).unwrap();
    let sp = loaded.initial_sp;
    assert_eq!(rd(sp), 2);
    assert_eq!(cstr(&e, rd(sp + 8)), b"/bin/hello");
    assert_eq!(cstr(&e, rd(sp + 16)), b"-v");
    assert_eq!(rd(sp + 24), 0);
    assert_eq!(cstr(&e, rd(sp + 32)), b"HOME=/root");
    assert_eq!(rd(sp + 40), 0);

    // auxv.
    let auxv = read_auxv(&e, &loaded);
    let mut keys: Vec<u64> = auxv.iter().map(|&(k, _)| k).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), auxv.len(), "auxv keys must be unique");
    assert_eq!(aux(&auxv, AT_PHDR), Some(layout.default_pie_base + 64));
    assert_eq!(aux(&auxv, AT_PHDR), loaded.phdr_vaddr);
    assert_eq!(aux(&auxv, AT_PHENT), Some(56));
    assert_eq!(aux(&auxv, AT_PHNUM), Some(5));
    assert_eq!(aux(&auxv, AT_PAGESZ), Some(PAGE));
    assert_eq!(aux(&auxv, AT_BASE), Some(base));
    assert_eq!(aux(&auxv, AT_ENTRY), Some(loaded.exe_entry));
    assert_eq!(aux(&auxv, AT_UID), Some(1000));
    assert_eq!(aux(&auxv, AT_EUID), Some(1001));
    assert_eq!(aux(&auxv, AT_GID), Some(1002));
    assert_eq!(aux(&auxv, AT_EGID), Some(1003));
    assert_eq!(aux(&auxv, AT_SECURE), Some(0));
    assert_eq!(aux(&auxv, AT_HWCAP), Some(0xabc));
    assert_eq!(aux(&auxv, AT_HWCAP2), Some(0x2));
    assert_eq!(aux(&auxv, AT_SYSINFO_EHDR), Some(vdso_page(&layout)));
    let fp = e.mm.platform().caps().fp_state;
    assert_eq!(aux(&auxv, AT_MINSIGSTKSZ), Some(min_sigstksz(arch, fp)));
    assert!(min_sigstksz(arch, fp) >= 2048);
    assert_eq!(aux(&auxv, rvisor_kernel_abi::elf::AT_CLKTCK), Some(100));
    let rnd = aux(&auxv, AT_RANDOM).expect("AT_RANDOM");
    assert_eq!(read_bytes(&e, rnd, 16), b"0123456789abcdef");
    let platform = aux(&auxv, AT_PLATFORM).expect("AT_PLATFORM");
    let want: &[u8] = match arch {
        ArchKind::Arm64 => b"aarch64",
        ArchKind::X86_64 => b"x86_64",
    };
    assert_eq!(cstr(&e, platform), want);
    let execfn = aux(&auxv, AT_EXECFN).expect("AT_EXECFN");
    assert_eq!(cstr(&e, execfn), b"/bin/hello");

    // Segments of both images: permissions, page-prefix bytes, zeroed partial bss page.
    for bias in [loaded.load_bias, base] {
        let text = e.mm.lookup_vma(e.as_handle, bias).unwrap().unwrap();
        assert_eq!(text.prot, Prot::READ.union(Prot::EXEC));
        assert_eq!((text.start, text.end), (bias, bias + PAGE));
        let data =
            e.mm.lookup_vma(e.as_handle, bias + DATA_VADDR)
                .unwrap()
                .unwrap();
        assert_eq!(data.prot, Prot::READ.union(Prot::WRITE));
        assert_eq!(read_bytes(&e, bias + DATA_VADDR, 4), b"DATA");
        let tail = read_bytes(&e, bias + DATA_VADDR + DATA_FILESZ, 0x3000 - 0x110);
        assert!(tail.iter().all(|&b| b == 0), "bss must be zero");
    }

    // Exe's PT_GNU_STACK is RW: stack is not executable.
    let stack =
        e.mm.lookup_vma(e.as_handle, loaded.initial_sp)
            .unwrap()
            .unwrap();
    assert_eq!(stack.prot, Prot::READ.union(Prot::WRITE));
    e.teardown();
}

#[test]
fn f5_auxv_and_stack_layout_arm64() {
    check_dynamic_layout(ArchKind::Arm64);
}

#[test]
fn f5_auxv_and_stack_layout_x86_64() {
    check_dynamic_layout(ArchKind::X86_64);
}

#[test]
fn f5_executable_pt_gnu_stack_makes_stack_rwx_and_no_vdso_omits_sysinfo_ehdr() {
    for arch in [ArchKind::Arm64, ArchKind::X86_64] {
        let e = env(arch);
        let exe = exe_image(arch, None, PF_R | PF_W | PF_X);
        let loaded = load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Bytes(&exe),
            &mut NoInterp,
            &ElfLoadSpec::default(),
        )
        .expect("static PIE through load_elf64");
        assert_eq!(loaded.interp_base, None);
        assert_eq!(loaded.entry_point, loaded.exe_entry);
        let stack =
            e.mm.lookup_vma(e.as_handle, loaded.initial_sp)
                .unwrap()
                .unwrap();
        assert_eq!(stack.prot, Prot::READ.union(Prot::WRITE).union(Prot::EXEC));
        let auxv = read_auxv(&e, &loaded);
        assert_eq!(aux(&auxv, AT_SYSINFO_EHDR), None);
        assert_eq!(aux(&auxv, AT_BASE), Some(0));
        e.teardown();
    }
}

#[test]
fn f5_content_backed_images_map_file_pages_and_zero_partial_bss() {
    let arch = ArchKind::X86_64;
    let e = env(arch);
    let exe_fc = e
        .mm
        .create_file_content_from_bytes(&e.thread, &exe_image(arch, Some(LD_PATH), PF_R | PF_W))
        .unwrap();
    let ld_fc =
        e.mm.create_file_content_from_bytes(&e.thread, &interp_image(arch))
            .unwrap();
    let loaded = load_elf64(
        &e.mm,
        &e.thread,
        e.as_handle,
        ElfImage::Content(exe_fc),
        &mut ContentResolver(ld_fc),
        &ElfLoadSpec::default(),
    )
    .expect("load_elf64 from FileContent");
    let base = loaded.interp_base.unwrap();
    for (bias, fc) in [(loaded.load_bias, exe_fc), (base, ld_fc)] {
        let text = e.mm.lookup_vma(e.as_handle, bias).unwrap().unwrap();
        assert_eq!(text.kind, MappingKind::File);
        assert_eq!(text.file_content, fc);
        assert_eq!(text.file_offset, 0);
        assert_eq!(text.prot, Prot::READ.union(Prot::EXEC));
        let data =
            e.mm.lookup_vma(e.as_handle, bias + DATA_VADDR)
                .unwrap()
                .unwrap();
        assert_eq!(data.kind, MappingKind::File);
        assert_eq!(data.file_offset, DATA_OFF & !(PAGE - 1));
        assert_eq!(data.prot, Prot::READ.union(Prot::WRITE));
        assert_eq!(read_bytes(&e, bias + TEXT_ENTRY, 4), b"TEXT");
        assert_eq!(read_bytes(&e, bias + DATA_VADDR, 4), b"DATA");
        // The file has GARBAGE after the data's p_filesz; the guest must see zeros.
        let tail = read_bytes(&e, bias + DATA_VADDR + DATA_FILESZ, 0x3000 - 0x110);
        assert!(
            tail.iter().all(|&b| b == 0),
            "bss must be zero, not file bytes"
        );
    }
    // The file itself is untouched by the private bss zeroing.
    let mut raw = [0u8; 1];
    e.mm.read_file(exe_fc, DATA_OFF + DATA_FILESZ, &mut raw)
        .unwrap();
    assert_eq!(raw[0], GARBAGE);

    // Drop the mappings (and their file references) before the files themselves.
    let mut e = e;
    e.mm.destroy_address_space(&e.thread, e.as_handle).unwrap();
    e.as_handle = e.mm.create_address_space(&e.thread).unwrap();
    e.mm.destroy_file_content(&e.thread, exe_fc).unwrap();
    e.mm.destroy_file_content(&e.thread, ld_fc).unwrap();
    e.teardown();
}

#[test]
fn f5_static_entry_point_still_rejects_pt_interp() {
    let e = env(ArchKind::X86_64);
    let exe = exe_image(ArchKind::X86_64, Some(LD_PATH), PF_R | PF_W);
    assert_eq!(
        load_static_elf64(&e.mm, &e.thread, e.as_handle, &exe, &ElfLoadSpec::default()),
        Err(ElfLoadError::DynamicLinkerUnsupported)
    );
    e.teardown();
}

// ============================================================================
// Malformed images
// ============================================================================

fn load_err(arch: ArchKind, exe: &[u8], interp: Option<Vec<u8>>) -> ElfLoadError {
    let e = env(arch);
    let res = match interp {
        Some(image) => load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Bytes(exe),
            &mut BytesResolver {
                image,
                opened: Vec::new(),
            },
            &ElfLoadSpec::default(),
        ),
        None => load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Bytes(exe),
            &mut NoInterp,
            &ElfLoadSpec::default(),
        ),
    };
    let err = res.expect_err("malformed image must be rejected");
    e.teardown();
    err
}

fn with_loads(arch: ArchKind, e_type: u16, loads: &[Elf64Phdr]) -> Vec<u8> {
    assemble(arch, e_type, loads, None)
}

#[test]
fn f5_rejects_overlapping_and_out_of_order_segments() {
    for arch in [ArchKind::Arm64, ArchKind::X86_64] {
        let overlap = with_loads(
            arch,
            ET_DYN,
            &[
                load(PF_R | PF_X, 0, 0, 0x1000, 0x1800),
                load(PF_R | PF_W, DATA_OFF, 0x1010, DATA_FILESZ, 0x200),
            ],
        );
        assert_eq!(
            load_err(arch, &overlap, None),
            ElfLoadError::OverlappingSegments
        );
        let reversed = with_loads(
            arch,
            ET_DYN,
            &[
                load(PF_R | PF_W, DATA_OFF, DATA_VADDR, DATA_FILESZ, 0x200),
                load(PF_R | PF_X, 0, 0, 0x1000, 0x1000),
            ],
        );
        assert_eq!(
            load_err(arch, &reversed, None),
            ElfLoadError::OverlappingSegments
        );
    }
}

#[test]
fn f5_rejects_interpreter_with_its_own_pt_interp_and_bad_interpreters() {
    let arch = ArchKind::X86_64;
    let exe = exe_image(arch, Some(LD_PATH), PF_R | PF_W);
    let nested = exe_image(arch, Some(LD_PATH), PF_R | PF_W);
    let err = load_err(arch, &exe, Some(nested));
    assert_eq!(err, ElfLoadError::InterpNested);
    assert_eq!(err.errno(), Errno(80));

    let wrong_arch = interp_image(ArchKind::Arm64);
    let err = load_err(arch, &exe, Some(wrong_arch));
    assert!(matches!(
        err,
        ElfLoadError::InterpInvalid(ElfError::MachineMismatch { .. })
    ));
    assert_eq!(err.errno(), Errno(80));

    let err = load_err(arch, &exe, Some(b"#!/bin/sh\n".to_vec()));
    assert!(matches!(err, ElfLoadError::InterpInvalid(_)));

    let err = load_err(arch, &exe, None);
    assert_eq!(err, ElfLoadError::InterpOpen(Errno::ENOENT));
    assert_eq!(err.errno(), Errno::ENOENT);
}

#[test]
fn f5_rejects_bad_pt_interp_paths() {
    let arch = ArchKind::Arm64;
    for path in [&b"/lib/ld.so"[..], b"\0\0\0", b"x", &[b'a'; 5000]] {
        let mut phdrs = vec![other(
            PT_INTERP,
            PF_R,
            INTERP_OFF as u64,
            0,
            path.len() as u64,
        )];
        phdrs.push(load(PF_R | PF_X, 0, 0, 0x1000, 0x1000));
        let mut img = assemble(arch, ET_DYN, &phdrs, None);
        img.resize(INTERP_OFF + path.len().max(0x1000), 0);
        img[INTERP_OFF..INTERP_OFF + path.len()].copy_from_slice(path);
        let err = load_err(arch, &img, Some(interp_image(arch)));
        assert_eq!(
            err,
            ElfLoadError::InvalidInterpPath,
            "path {:?}",
            &path[..path.len().min(16)]
        );
        assert_eq!(err.errno(), Errno::ENOEXEC);
    }
}

#[test]
fn f5_rejects_huge_memsz_filesz_gt_memsz_and_misaligned_offsets() {
    for arch in [ArchKind::Arm64, ArchKind::X86_64] {
        for memsz in [1u64 << 46, 1 << 62, u64::MAX - 0x2000] {
            let huge = with_loads(arch, ET_DYN, &[load(PF_R | PF_W, 0, 0, 0x1000, memsz)]);
            let err = load_err(arch, &huge, None);
            assert!(
                matches!(
                    err,
                    ElfLoadError::SegmentOutOfRange
                        | ElfLoadError::AddressOverflow
                        | ElfLoadError::Elf(ElfError::InvalidProgramHeader { .. })
                ),
                "memsz {memsz:#x}: {err:?}"
            );
            let memsz = memsz.max(1 << 47);
            let exec = with_loads(arch, ET_EXEC, &[load(PF_R, 0, 0x40_0000, 0x1000, memsz)]);
            let err = load_err(arch, &exec, None);
            assert!(
                matches!(
                    err,
                    ElfLoadError::SegmentOutOfRange
                        | ElfLoadError::Elf(ElfError::InvalidProgramHeader { .. })
                ),
                "ET_EXEC memsz {memsz:#x}: {err:?}"
            );
        }

        let filesz_gt = with_loads(arch, ET_DYN, &[load(PF_R, 0, 0, 0x1000, 0x800)]);
        assert_eq!(
            load_err(arch, &filesz_gt, None),
            ElfLoadError::Elf(ElfError::InvalidProgramHeader { index: 0 })
        );

        let mut mis = load(PF_R, 0x10, 0x20, 0x100, 0x100);
        mis.p_align = 1;
        let misaligned = with_loads(arch, ET_DYN, &[mis]);
        assert_eq!(
            load_err(arch, &misaligned, None),
            ElfLoadError::MisalignedSegment
        );

        let beyond_file = with_loads(arch, ET_DYN, &[load(PF_R, 0x1000, 0x1000, 0x2000, 0x2000)]);
        assert_eq!(
            load_err(arch, &beyond_file, None),
            ElfLoadError::Elf(ElfError::InvalidProgramHeader { index: 0 })
        );
    }
}

#[test]
fn f5_rejects_truncated_images_huge_phdr_tables_and_bad_vdso_base() {
    let arch = ArchKind::X86_64;
    let exe = exe_image(arch, None, PF_R | PF_W);
    for len in [0, 10, 63, 100] {
        let err = load_err(arch, &exe[..len], None);
        assert!(matches!(err, ElfLoadError::Elf(_)), "len {len}: {err:?}");
        assert_eq!(err.errno(), Errno::ENOEXEC);
    }

    let mut big = exe.clone();
    big[56..58].copy_from_slice(&0xffffu16.to_le_bytes());
    big.resize(64 + 0xffff * 56, 0);
    assert_eq!(load_err(arch, &big, None), ElfLoadError::PhdrTableTooLarge);

    let mut table_oob = exe.clone();
    table_oob[32..40].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
    assert!(matches!(
        load_err(arch, &table_oob, None),
        ElfLoadError::Elf(ElfError::ProgramHeaderTableOutOfBounds { .. })
    ));

    for bad in [
        X86_64_LAYOUT.sigreturn_trampoline_page,
        X86_64_LAYOUT.vdso_reserved.start + 3 * PAGE + 1,
        X86_64_LAYOUT.default_pie_base,
    ] {
        let e = env(arch);
        let spec = ElfLoadSpec {
            vdso_base: Some(bad),
            ..ElfLoadSpec::default()
        };
        let res = load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Bytes(&exe),
            &mut NoInterp,
            &spec,
        );
        assert_eq!(res.unwrap_err(), ElfLoadError::InvalidVdsoBase(bad));
        e.teardown();
    }
}

#[test]
fn f5_huge_in_range_bss_is_lazy_not_allocated() {
    for arch in [ArchKind::Arm64, ArchKind::X86_64] {
        let e = env(arch);
        let exe = with_loads(
            arch,
            ET_DYN,
            &[
                load(PF_R | PF_X, 0, 0, 0x1000, 0x1000),
                load(PF_R | PF_W, DATA_OFF, DATA_VADDR, DATA_FILESZ, 1 << 40),
            ],
        );
        let before = e.pool.live_frames();
        let loaded = load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Bytes(&exe),
            &mut NoInterp,
            &ElfLoadSpec::default(),
        )
        .expect("1 TiB bss loads lazily");
        assert!(loaded.brk_start > loaded.load_bias + (1 << 40));
        let used = e.pool.live_frames() - before;
        assert!(used < 4096, "loading a 1 TiB bss allocated {used} frames");
        e.teardown();
    }
}

#[test]
fn f5_elf_content_eager_map_prefaults_only_on_native_dirty_tracking_preserving_bss_and_cow() {
    for native_dirty in [true, false] {
        let platform = MapOnlyPlatform::new_with_native_dirty(ArchKind::X86_64, native_dirty);
        let e = TestKernelEnv::with_platform(std::sync::Arc::clone(&platform));

        // 2-page data segment: page 0 is full file data, page 1 has non-zero tail in file
        // that must be zeroed by BSS (`p_memsz > p_filesz`).
        let data_filesz = PAGE + 64;
        let data_memsz = 2 * PAGE;
        let mut exe = with_loads(
            ArchKind::X86_64,
            ET_DYN,
            &[
                load(PF_R | PF_X, 0, 0, PAGE, PAGE),
                load(PF_R | PF_W, DATA_OFF, DATA_VADDR, data_filesz, data_memsz),
            ],
        );
        // Fill the file bytes past `data_filesz` in the second data page with 0xCC
        // so we can prove `zero_user` zeroed the BSS tail and `prefault_file_range` did not overwrite it.
        let bss_file_off = (DATA_OFF + data_filesz) as usize;
        if exe.len() < (DATA_OFF + 2 * PAGE) as usize {
            exe.resize((DATA_OFF + 2 * PAGE) as usize, 0xCC);
        }
        exe[bss_file_off..(DATA_OFF + 2 * PAGE) as usize].fill(0xCC);
        exe[DATA_OFF as usize..DATA_OFF as usize + 8].copy_from_slice(b"DATA_PG0");

        let fc = e.mm.create_file_content(&e.thread).unwrap();
        e.mm.write_file(fc, 0, &exe).unwrap();
        let spec = ElfLoadSpec {
            eager_map: true,
            ..ElfLoadSpec::default()
        };
        let loaded = load_elf64(
            &e.mm,
            &e.thread,
            e.as_handle,
            ElfImage::Content(fc),
            &mut NoInterp,
            &spec,
        )
        .expect("ElfImage::Content load succeeds");
        assert_eq!(rvisor_kernel_table::held_lock_count(), 0);

        let code_va = loaded.load_bias;
        let data_pg0 = loaded.load_bias + DATA_VADDR;
        let bss_tail_va = data_pg0 + data_filesz;

        let mapped = platform.mapped_ranges();
        let code_mapped = mapped.iter().any(|(r, p)| {
            r.start <= code_va && code_va < r.start + r.len && *p == Prot::READ.union(Prot::EXEC)
        });
        let data_pg0_mapped_ro = mapped
            .iter()
            .any(|(r, p)| r.start <= data_pg0 && data_pg0 < r.start + r.len && *p == Prot::READ);

        if native_dirty {
            assert!(
                code_mapped,
                "native_dirty_tracking backend must prefault RX code segment on ElfImage::Content"
            );
            assert!(
                data_pg0_mapped_ro,
                "native_dirty_tracking backend must prefault MAP_PRIVATE RW data page RO to preserve CoW"
            );
        } else {
            assert!(
                !code_mapped,
                "stub backend must NOT eagerly prefault code segment on ElfImage::Content"
            );
            assert!(
                !data_pg0_mapped_ro,
                "stub backend must NOT eagerly prefault data page 0 on ElfImage::Content"
            );
        }

        // Verify BSS zero tail is preserved as zeroes on both paths, and page 0 data is intact.
        let mut pg0_buf = [0u8; 8];
        e.mm.copy_in(e.as_handle, data_pg0, &mut pg0_buf).unwrap();
        assert_eq!(&pg0_buf, b"DATA_PG0");

        let mut bss_buf = [0xFFu8; 64];
        e.mm.copy_in(e.as_handle, bss_tail_va, &mut bss_buf)
            .unwrap();
        assert_eq!(bss_buf, [0u8; 64], "BSS tail must remain zeroed");

        // Verify CoW isolation: writing to data_pg0 does not modify FileContent.
        e.mm.copy_out(e.as_handle, data_pg0, b"MODIFIED").unwrap();
        let mut fc_check = [0u8; 8];
        e.mm.read_file(fc, DATA_OFF, &mut fc_check).unwrap();
        assert_eq!(
            &fc_check, b"DATA_PG0",
            "MAP_PRIVATE write must not mutate FileContent"
        );

        e.mm.munmap(&e.thread, e.as_handle, code_va, PAGE).unwrap();
        let data_page_start = data_pg0 & !(PAGE - 1);
        let data_page_len = ((data_pg0 + data_memsz + PAGE - 1) & !(PAGE - 1)) - data_page_start;
        e.mm.munmap(&e.thread, e.as_handle, data_page_start, data_page_len)
            .unwrap();
        e.mm.destroy_file_content(&e.thread, fc).unwrap();
        e.teardown();
        assert_eq!(rvisor_kernel_table::held_lock_count(), 0);
    }
}
