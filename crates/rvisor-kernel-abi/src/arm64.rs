//! Linux arm64 (`aarch64`) architecture-divergent ABI definitions.
//!
//! Verified against Linux kernel UAPI headers:
//! - `arch/arm64/include/uapi/asm/fcntl.h` (`O_DIRECTORY`, `O_NOFOLLOW`, `O_DIRECT`, `O_LARGEFILE`)
//! - `include/uapi/linux/eventpoll.h` (`struct epoll_event`, unpacked 16 bytes)
//! - `include/uapi/asm-generic/stat.h` (`struct stat`, 128 bytes)

use crate::Abi;
use crate::fcntl::__O_TMPFILE;
use crate::time::Timespec;

// `open(2)` flags that differ from x86-64 (`arch/arm64/include/uapi/asm/fcntl.h`).
pub const O_DIRECTORY: u32 = 0x0000_4000; // 00040000
pub const O_NOFOLLOW: u32 = 0x0000_8000; // 00100000
pub const O_DIRECT: u32 = 0x0001_0000; // 00200000
pub const O_LARGEFILE: u32 = 0x0002_0000; // 00400000
pub const O_TMPFILE: u32 = __O_TMPFILE | O_DIRECTORY;

/// Linux arm64 `struct epoll_event` (16 bytes, naturally aligned, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
#[repr(C)]
pub struct EpollEvent {
    pub events: u32,
    pub _pad: u32,
    pub data: u64,
}

impl EpollEvent {
    pub const SIZE: usize = 16;

    pub const fn new(events: u32, data: u64) -> Self {
        Self {
            events,
            _pad: 0,
            data,
        }
    }

    pub const fn events(self) -> u32 {
        self.events
    }

    pub const fn data(self) -> u64 {
        self.data
    }

    pub const fn to_le_bytes(self) -> [u8; Self::SIZE] {
        let e = self.events.to_le_bytes();
        let d = self.data.to_le_bytes();
        [
            e[0], e[1], e[2], e[3], 0, 0, 0, 0, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
        ]
    }

    pub const fn from_le_bytes(bytes: [u8; Self::SIZE]) -> Self {
        let events = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let data = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        Self {
            events,
            _pad: 0,
            data,
        }
    }
}

/// Linux arm64 (`uapi/asm-generic/stat.h`) `struct stat` (128 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub _pad1: u64,
    pub st_size: i64,
    pub st_blksize: i32,
    pub _pad2: i32,
    pub st_blocks: i64,
    pub st_atim: Timespec,
    pub st_mtim: Timespec,
    pub st_ctim: Timespec,
    pub _unused: [u32; 2],
}

impl Stat {
    pub const SIZE: usize = 128;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.st_dev.to_le_bytes());
        out[8..16].copy_from_slice(&self.st_ino.to_le_bytes());
        out[16..20].copy_from_slice(&self.st_mode.to_le_bytes());
        out[20..24].copy_from_slice(&self.st_nlink.to_le_bytes());
        out[24..28].copy_from_slice(&self.st_uid.to_le_bytes());
        out[28..32].copy_from_slice(&self.st_gid.to_le_bytes());
        out[32..40].copy_from_slice(&self.st_rdev.to_le_bytes());
        out[40..48].copy_from_slice(&self._pad1.to_le_bytes());
        out[48..56].copy_from_slice(&self.st_size.to_le_bytes());
        out[56..60].copy_from_slice(&self.st_blksize.to_le_bytes());
        out[60..64].copy_from_slice(&self._pad2.to_le_bytes());
        out[64..72].copy_from_slice(&self.st_blocks.to_le_bytes());
        out[72..80].copy_from_slice(&self.st_atim.tv_sec.to_le_bytes());
        out[80..88].copy_from_slice(&self.st_atim.tv_nsec.to_le_bytes());
        out[88..96].copy_from_slice(&self.st_mtim.tv_sec.to_le_bytes());
        out[96..104].copy_from_slice(&self.st_mtim.tv_nsec.to_le_bytes());
        out[104..112].copy_from_slice(&self.st_ctim.tv_sec.to_le_bytes());
        out[112..120].copy_from_slice(&self.st_ctim.tv_nsec.to_le_bytes());
        out[120..124].copy_from_slice(&self._unused[0].to_le_bytes());
        out[124..128].copy_from_slice(&self._unused[1].to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let u32_at =
            |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let i32_at =
            |o: usize| i32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let u64_at = |o: usize| {
            u64::from_le_bytes([
                bytes[o],
                bytes[o + 1],
                bytes[o + 2],
                bytes[o + 3],
                bytes[o + 4],
                bytes[o + 5],
                bytes[o + 6],
                bytes[o + 7],
            ])
        };
        let i64_at = |o: usize| {
            i64::from_le_bytes([
                bytes[o],
                bytes[o + 1],
                bytes[o + 2],
                bytes[o + 3],
                bytes[o + 4],
                bytes[o + 5],
                bytes[o + 6],
                bytes[o + 7],
            ])
        };
        Self {
            st_dev: u64_at(0),
            st_ino: u64_at(8),
            st_mode: u32_at(16),
            st_nlink: u32_at(20),
            st_uid: u32_at(24),
            st_gid: u32_at(28),
            st_rdev: u64_at(32),
            _pad1: u64_at(40),
            st_size: i64_at(48),
            st_blksize: i32_at(56),
            _pad2: i32_at(60),
            st_blocks: i64_at(64),
            st_atim: Timespec {
                tv_sec: i64_at(72),
                tv_nsec: i64_at(80),
            },
            st_mtim: Timespec {
                tv_sec: i64_at(88),
                tv_nsec: i64_at(96),
            },
            st_ctim: Timespec {
                tv_sec: i64_at(104),
                tv_nsec: i64_at(112),
            },
            _unused: [u32_at(120), u32_at(124)],
        }
    }
}

/// Zero-sized marker type implementing [`Abi`] for Linux arm64 (`aarch64`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Arm64Abi;

impl Abi for Arm64Abi {
    const O_DIRECTORY: u32 = O_DIRECTORY;
    const O_NOFOLLOW: u32 = O_NOFOLLOW;
    const O_DIRECT: u32 = O_DIRECT;
    const O_LARGEFILE: u32 = O_LARGEFILE;
    const O_TMPFILE: u32 = O_TMPFILE;
    const EPOLL_EVENT_SIZE: usize = EpollEvent::SIZE;
    const STAT_SIZE: usize = Stat::SIZE;

    type EpollEvent = EpollEvent;
    type Stat = Stat;
}
