//! Linux x86-64 (`amd64`) architecture-divergent ABI definitions.
//!
//! Verified against Linux kernel UAPI headers:
//! - `include/uapi/asm-generic/fcntl.h` (`O_DIRECT`, `O_LARGEFILE`, `O_DIRECTORY`, `O_NOFOLLOW`)
//! - `include/uapi/linux/eventpoll.h` (`struct epoll_event`, `__attribute__((packed))` 12 bytes)
//! - `arch/x86/include/uapi/asm/stat.h` (`struct stat`, 144 bytes)

use core::fmt;
use core::hash::{Hash, Hasher};

use crate::Abi;
use crate::fcntl::__O_TMPFILE;
use crate::time::Timespec;

// `open(2)` flags that differ from arm64 (`include/uapi/asm-generic/fcntl.h`).
pub const O_DIRECT: u32 = 0x0000_4000; // 00040000
pub const O_LARGEFILE: u32 = 0x0000_8000; // 00100000
pub const O_DIRECTORY: u32 = 0x0001_0000; // 00200000
pub const O_NOFOLLOW: u32 = 0x0002_0000; // 00400000
pub const O_TMPFILE: u32 = __O_TMPFILE | O_DIRECTORY;

/// Linux x86-64 `struct epoll_event` (12 bytes, `#[repr(C, packed)]`, alignment 1).
///
/// Linux marks `struct epoll_event` `__attribute__((packed))` solely on x86-64
/// for 32-bit compat; there is no padding between `events` (offset 0) and `data`
/// (offset 4). Use [`Self::events`], [`Self::data`], and byte-slice helpers to
/// access fields cleanly without creating unaligned references.
#[derive(Copy, Clone, Default)]
#[repr(C, packed)]
pub struct EpollEvent {
    pub events: u32,
    pub data: u64,
}

impl EpollEvent {
    pub const SIZE: usize = 12;

    pub const fn new(events: u32, data: u64) -> Self {
        Self { events, data }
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
            e[0], e[1], e[2], e[3], d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7],
        ]
    }

    pub const fn from_le_bytes(bytes: [u8; Self::SIZE]) -> Self {
        let events = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let data = u64::from_le_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
        ]);
        Self { events, data }
    }
}

impl fmt::Debug for EpollEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let events = self.events;
        let data = self.data;
        f.debug_struct("EpollEvent")
            .field("events", &events)
            .field("data", &data)
            .finish()
    }
}

impl PartialEq for EpollEvent {
    fn eq(&self, other: &Self) -> bool {
        let (a_events, a_data) = (self.events, self.data);
        let (b_events, b_data) = (other.events, other.data);
        a_events == b_events && a_data == b_data
    }
}

impl Eq for EpollEvent {}

impl Hash for EpollEvent {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let events = self.events;
        let data = self.data;
        events.hash(state);
        data.hash(state);
    }
}

/// Linux x86-64 (`arch/x86/include/uapi/asm/stat.h`) `struct stat` (144 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Stat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_nlink: u64,
    pub st_mode: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub _pad0: u32,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_blksize: i64,
    pub st_blocks: i64,
    pub st_atim: Timespec,
    pub st_mtim: Timespec,
    pub st_ctim: Timespec,
    pub _unused: [i64; 3],
}

impl Stat {
    pub const SIZE: usize = 144;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.st_dev.to_le_bytes());
        out[8..16].copy_from_slice(&self.st_ino.to_le_bytes());
        out[16..24].copy_from_slice(&self.st_nlink.to_le_bytes());
        out[24..28].copy_from_slice(&self.st_mode.to_le_bytes());
        out[28..32].copy_from_slice(&self.st_uid.to_le_bytes());
        out[32..36].copy_from_slice(&self.st_gid.to_le_bytes());
        out[36..40].copy_from_slice(&self._pad0.to_le_bytes());
        out[40..48].copy_from_slice(&self.st_rdev.to_le_bytes());
        out[48..56].copy_from_slice(&self.st_size.to_le_bytes());
        out[56..64].copy_from_slice(&self.st_blksize.to_le_bytes());
        out[64..72].copy_from_slice(&self.st_blocks.to_le_bytes());
        out[72..80].copy_from_slice(&self.st_atim.tv_sec.to_le_bytes());
        out[80..88].copy_from_slice(&self.st_atim.tv_nsec.to_le_bytes());
        out[88..96].copy_from_slice(&self.st_mtim.tv_sec.to_le_bytes());
        out[96..104].copy_from_slice(&self.st_mtim.tv_nsec.to_le_bytes());
        out[104..112].copy_from_slice(&self.st_ctim.tv_sec.to_le_bytes());
        out[112..120].copy_from_slice(&self.st_ctim.tv_nsec.to_le_bytes());
        out[120..128].copy_from_slice(&self._unused[0].to_le_bytes());
        out[128..136].copy_from_slice(&self._unused[1].to_le_bytes());
        out[136..144].copy_from_slice(&self._unused[2].to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let u32_at =
            |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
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
            st_nlink: u64_at(16),
            st_mode: u32_at(24),
            st_uid: u32_at(28),
            st_gid: u32_at(32),
            _pad0: u32_at(36),
            st_rdev: u64_at(40),
            st_size: i64_at(48),
            st_blksize: i64_at(56),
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
            _unused: [i64_at(120), i64_at(128), i64_at(136)],
        }
    }
}

/// Zero-sized marker type implementing [`Abi`] for Linux x86-64 (`amd64`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct X86_64Abi;

impl Abi for X86_64Abi {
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
