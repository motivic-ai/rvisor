//! musl-static x86-64 guest for `gpu_chardev.rs` and `gpu_snapshot.rs`. `argv[1]`:
//! `nvidia` reads the `NV_ESC_CARD_INFO` table in the driver's layout and opens/closes
//! the GPU nodes (`nvidia-hold` then sleeps 30 s with no open GPU FDs; `nvidia-hold-uvm`
//! reopens `/dev/nvidia-uvm` and holds it open while sleeping 30 s to exercise active
//! CUDA/UVM detection), `dxg` queries the one visible `/dev/dxg` adapter, `none` lists
//! `/dev`. Prints `start`, then `key=value` lines; exit codes 10+ pinpoint a failing step.

#![no_main]

use std::ffi::{CStr, c_char, c_int};
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;

const fn iowr(ty: u32, nr: u32, size: u32) -> u32 {
    (3 << 30) | (size << 16) | (ty << 8) | nr
}

const CARD_INFO_SIZE: usize = 72;
const CARD_INFO_LEN: usize = 32 * CARD_INFO_SIZE;
const NV_ESC_CARD_INFO: u32 = iowr(0x46, 0xC8, CARD_INFO_LEN as u32);
const LX_DXENUMADAPTERS3: u32 = 0xC018_473E;
const LX_DXQUERYADAPTERINFO: u32 = 0xC018_4709;
const KMTQAITYPE_ADAPTERTYPE: u32 = 15;

#[repr(C)]
#[derive(Default)]
struct EnumAdapters3 {
    filter: u64,
    adapter_count: u32,
    reserved: u32,
    adapters: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct AdapterInfo {
    handle: u32,
    luid_low: u32,
    luid_high: u32,
    num_sources: u32,
    present_move_regions_preferred: u32,
}

#[repr(C)]
struct QueryAdapterInfo {
    adapter: u32,
    info_type: u32,
    private_data: u64,
    private_data_size: u32,
    pad: u32,
}

unsafe extern "C" {
    fn ioctl(fd: c_int, req: c_int, ...) -> c_int;
}

fn ioctl_ptr<T>(file: &File, req: u32, arg: *mut T) -> c_int {
    unsafe { ioctl(file.as_raw_fd(), req as c_int, arg) }
}

fn open(path: &str) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

fn u16_at(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes(b[off..off + 2].try_into().unwrap())
}

fn nvidia() -> Result<(), c_int> {
    let ctl = open("/dev/nvidiactl").map_err(|_| 10)?;
    let mut cards = vec![0xABu8; CARD_INFO_LEN];
    if ioctl_ptr(&ctl, NV_ESC_CARD_INFO, cards.as_mut_ptr()) != 0 {
        return Err(11);
    }
    let c = &cards[..CARD_INFO_SIZE];
    println!(
        "card0 valid={} pci={:04x}:{:02x}:{:02x}.{:x} id={:04x}:{:04x} gpu_id={:#x} irq={} minor={} fb_size={:#x}",
        c[0],
        u32_at(c, 4),
        c[8],
        c[9],
        c[10],
        u16_at(c, 12),
        u16_at(c, 14),
        u32_at(c, 16),
        u16_at(c, 20),
        u32_at(c, 56),
        u64::from_le_bytes(c[48..56].try_into().unwrap()),
    );
    let words: Vec<String> = cards
        .chunks_exact(4)
        .map(|w| format!("{:x}", u32::from_le_bytes(w.try_into().unwrap())))
        .collect();
    println!("card_words={}", words.join(","));
    println!(
        "rest_nonzero={}",
        cards[CARD_INFO_SIZE..].iter().filter(|&&b| b != 0).count()
    );
    let gpu0 = open("/dev/nvidia0").map_err(|_| 12)?;
    match open("/dev/nvidia1") {
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        _ => return Err(13),
    }
    let uvm = open("/dev/nvidia-uvm").map_err(|_| 14)?;
    drop((ctl, gpu0, uvm));
    Ok(())
}

fn dxg() -> Result<(), c_int> {
    let dxg = open("/dev/dxg").map_err(|_| 20)?;
    let mut adapters = [AdapterInfo::default(); 4];
    let mut req = EnumAdapters3 {
        filter: 0b11,
        adapter_count: adapters.len() as u32,
        reserved: 0,
        adapters: adapters.as_mut_ptr() as u64,
    };
    if ioctl_ptr(&dxg, LX_DXENUMADAPTERS3, &mut req) != 0 || adapters[0].handle == 0 {
        return Err(21);
    }
    let mut adapter_type = 0u32;
    let mut q = QueryAdapterInfo {
        adapter: adapters[0].handle,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: (&mut adapter_type as *mut u32) as u64,
        private_data_size: 4,
        pad: 0,
    };
    if ioctl_ptr(&dxg, LX_DXQUERYADAPTERINFO, &mut q) != 0 || adapter_type == 0 {
        return Err(22);
    }
    println!(
        "dxg adapters={} luid={:08x}:{:08x} type={adapter_type:#x}",
        req.adapter_count, adapters[0].luid_high, adapters[0].luid_low
    );
    Ok(())
}

fn none() -> Result<(), c_int> {
    let mut names: Vec<String> = std::fs::read_dir("/dev")
        .map_err(|_| 30)?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|_| 31)?;
    names.sort();
    println!("dev={}", names.join(","));
    for path in [
        "/dev/nvidiactl",
        "/dev/nvidia0",
        "/dev/nvidia-uvm",
        "/dev/dxg",
    ] {
        match open(path) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            _ => return Err(32),
        }
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    let mode = if argc > 1 {
        unsafe { CStr::from_ptr(*argv.add(1)) }.to_bytes()
    } else {
        b""
    };
    println!("start");
    let result = match mode {
        b"nvidia" => nvidia(),
        b"nvidia-hold" => nvidia().map(|()| {
            println!("held");
            std::thread::sleep(std::time::Duration::from_secs(30));
        }),
        b"nvidia-hold-uvm" => nvidia().and_then(|()| {
            let uvm = open("/dev/nvidia-uvm").map_err(|_| 15)?;
            println!("held");
            std::thread::sleep(std::time::Duration::from_secs(30));
            drop(uvm);
            Ok(())
        }),
        b"dxg" => dxg(),
        b"none" => none(),
        _ => Err(2),
    };
    match result {
        Ok(()) => {
            println!("done");
            0
        }
        Err(code) => code,
    }
}
