//! Unix98 PTYs (`/dev/ptmx` + dynamic `/dev/pts/<n>` `devpts`), Linux `Termios` / `Winsize`,
//! and POSIX `LineDiscipline` protected at [`LockLevel::PipeOrSocket`] (120).
//!
//! # Lock Order Safety
//! - `LineDiscipline` and PTY buffers are protected at `LockLevel::PipeOrSocket` (120).
//! - Wait-queue notifications run at `LockLevel::WaitQueue` (150) (`120 < 150`), deferring
//!   `epoll` wakeups onto `DeferredList` and draining strictly with `held_lock_count() == 0`.
//! - `ISIG` (`SIGINT`, `SIGQUIT`, `SIGTSTP`), `TIOCSWINSZ` (`SIGWINCH`), and hangup (`SIGHUP`)
//!   signal events are delivered to [`PtySignalSink`] callbacks strictly OUTSIDE
//!   `LockLevel::PipeOrSocket` (`held_lock_count() == 0`) so callbacks may acquire
//!   `LockLevel::ThreadGroupSignal` (80) without lock-order inversion.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    SI_KERNEL, SIG_IGN, SIGCONT, SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGTTIN, SIGTTOU, SIGWINCH,
    SigInfo,
};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_table::{
    DeferredList, GlobalLock, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread,
    held_lock_count,
};
use rvisor_kernel_task::{ClockId, Deadline, TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{OpenFlags, PollEvents, S_ALLPERMS, S_IFCHR, Stat, makedev};
use crate::epoll::EpollRegistry;
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps, ReadinessListener};
use crate::pipe::TaskWaitGuard;

/// Unix98 PTY slave major device number (`UNIX98_PTY_SLAVE_MAJOR`).
pub const UNIX98_PTY_SLAVE_MAJOR: u32 = 136;

/// Default PTY buffer capacity in bytes (`64 KiB`).
pub const PTY_BUF_CAPACITY: usize = 64 * 1024;

/// Maximum canonical input line buffer length (`4 KiB`).
pub const PTY_CANON_LINE_MAX: usize = 4096;

/// Maximum pending signal events retained in a PTY's fallback queue.
pub(crate) const MAX_PENDING_SIGNAL_EVENTS: usize = 256;

// ---------------------------------------------------------------------------
// Standard Linux `asm-generic` Termios & PTY ioctl constants
// ---------------------------------------------------------------------------

/// Number of control characters in Linux kernel `struct termios` (`NCCS`).
pub const NCCS: usize = 19;

// `c_cc` indices (`uapi/asm-generic/termbits.h`)
pub const VINTR: usize = 0;
pub const VQUIT: usize = 1;
pub const VERASE: usize = 2;
pub const VKILL: usize = 3;
pub const VEOF: usize = 4;
pub const VTIME: usize = 5;
pub const VMIN: usize = 6;
pub const VSWTC: usize = 7;
pub const VSTART: usize = 8;
pub const VSTOP: usize = 9;
pub const VSUSP: usize = 10;
pub const VEOL: usize = 11;
pub const VREPRINT: usize = 12;
pub const VDISCARD: usize = 13;
pub const VWERASE: usize = 14;
pub const VLNEXT: usize = 15;
pub const VEOL2: usize = 16;

// `c_iflag` bits
pub const INLCR: u32 = 0o000_0100;
pub const IGNCR: u32 = 0o000_0200;
pub const ICRNL: u32 = 0o000_0400;
pub const IXON: u32 = 0o000_2000;
pub const IXOFF: u32 = 0o001_0000;
pub const IUTF8: u32 = 0o004_0000;

// `c_oflag` bits
pub const OPOST: u32 = 0o000_0001;
pub const ONLCR: u32 = 0o000_0004;
pub const OCRNL: u32 = 0o000_0010;
pub const ONOCR: u32 = 0o000_0020;
pub const ONLRET: u32 = 0o000_0040;

// `c_cflag` bits
pub const B38400: u32 = 0o000_0017;
pub const CS8: u32 = 0o000_0060;
pub const CREAD: u32 = 0o000_0200;
pub const HUPCL: u32 = 0o000_2000;

// `c_lflag` bits
pub const ISIG: u32 = 0o000_0001;
pub const ICANON: u32 = 0o000_0002;
pub const ECHO: u32 = 0o000_0010;
pub const ECHOE: u32 = 0o000_0020;
pub const ECHOK: u32 = 0o000_0040;
pub const ECHONL: u32 = 0o000_0100;
pub const NOFLSH: u32 = 0o000_0200;
pub const TOSTOP: u32 = 0o000_0400;
pub const ECHOCTL: u32 = 0o000_1000;
pub const ECHOKE: u32 = 0o000_4000;
pub const IEXTEN: u32 = 0o010_0000;

// Linux `asm-generic` TTY / PTY ioctls (`uapi/asm-generic/ioctls.h`)
pub const TCGETS: u64 = 0x5401;
pub const TCSETS: u64 = 0x5402;
pub const TCSETSW: u64 = 0x5403;
pub const TCSETSF: u64 = 0x5404;
pub const TCSBRK: u64 = 0x5409;
pub const TCXONC: u64 = 0x540A;
pub const TCFLSH: u64 = 0x540B;
pub const TIOCEXCL: u64 = 0x540C;
pub const TIOCNXCL: u64 = 0x540D;
pub const TIOCSCTTY: u64 = 0x540E;
pub const TIOCGPGRP: u64 = 0x540F;
pub const TIOCSPGRP: u64 = 0x5410;
pub const TIOCOUTQ: u64 = 0x5411;
pub const TIOCSTI: u64 = 0x5412;
pub const TIOCGWINSZ: u64 = 0x5413;
pub const TIOCSWINSZ: u64 = 0x5414;
pub const TIOCMGET: u64 = 0x5415;
pub const FIONREAD: u64 = 0x541B;
pub const TIOCPKT: u64 = 0x5420;
pub const TIOCNOTTY: u64 = 0x5422;
pub const TIOCGETD: u64 = 0x5424;
pub const TCSBRKP: u64 = 0x5425;
pub const TIOCGSID: u64 = 0x5429;
pub const TCGETS2: u64 = 0x802C_542A;
pub const TCSETS2: u64 = 0x402C_542B;
pub const TCSETSW2: u64 = 0x402C_542C;
pub const TCSETSF2: u64 = 0x402C_542D;
pub const TIOCGPTN: u64 = 0x8004_5430;
pub const TIOCSPTLCK: u64 = 0x4004_5431;
pub const TIOCVHANGUP: u64 = 0x5437;
pub const TIOCGPKT: u64 = 0x8004_5438;
pub const TIOCGPTLCK: u64 = 0x8004_5439;
pub const TIOCGPTPEER: u64 = 0x5441;

// `TIOCPKT` packet-mode status byte bits (`uapi/asm-generic/ioctls.h`).
pub const TIOCPKT_DATA: u8 = 0x00;
pub const TIOCPKT_FLUSHREAD: u8 = 0x01;
pub const TIOCPKT_FLUSHWRITE: u8 = 0x02;

// Modem status bits (`uapi/asm-generic/termios.h`) for `TIOCMGET`.
pub const TIOCM_LE: i32 = 0x001;
pub const TIOCM_DTR: i32 = 0x002;
pub const TIOCM_RTS: i32 = 0x004;
pub const TIOCM_CTS: i32 = 0x020;
pub const TIOCM_CAR: i32 = 0x040;
pub const TIOCM_DSR: i32 = 0x100;
/// Standard modem lines reported active for a PTY (`0x166`).
pub const PTY_MODEM_BITS: i32 = TIOCM_DTR | TIOCM_RTS | TIOCM_CTS | TIOCM_CAR | TIOCM_DSR;

/// Standard Linux kernel `struct termios` (`36` bytes, identical on x86-64 and arm64).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct Termios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    pub c_line: u8,
    pub c_cc: [u8; NCCS],
}

const _: () = {
    assert!(core::mem::size_of::<Termios>() == 36);
};

impl Default for Termios {
    /// Standard Linux `tty_std_termios` defaults (canonical + echo + `ISIG` + `ICRNL` + `OPOST|ONLCR`).
    fn default() -> Self {
        let mut c_cc = [0u8; NCCS];
        c_cc[VINTR] = 0x03; // ^C
        c_cc[VQUIT] = 0x1C; // ^\
        c_cc[VERASE] = 0x7F; // DEL
        c_cc[VKILL] = 0x15; // ^U
        c_cc[VEOF] = 0x04; // ^D
        c_cc[VTIME] = 0;
        c_cc[VMIN] = 1;
        c_cc[VSTART] = 0x11; // ^Q
        c_cc[VSTOP] = 0x13; // ^S
        c_cc[VSUSP] = 0x1A; // ^Z
        c_cc[VREPRINT] = 0x12; // ^R
        c_cc[VDISCARD] = 0x0F; // ^O
        c_cc[VWERASE] = 0x17; // ^W
        c_cc[VLNEXT] = 0x16; // ^V
        Self {
            c_iflag: ICRNL | IXON,
            c_oflag: OPOST | ONLCR,
            c_cflag: B38400 | CS8 | CREAD,
            c_lflag: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            c_line: 0,
            c_cc,
        }
    }
}

impl Termios {
    /// Configure raw mode (equivalent to POSIX `cfmakeraw`).
    pub fn make_raw(&mut self) {
        self.c_iflag &= !(INLCR | IGNCR | ICRNL | IXON);
        self.c_oflag &= !OPOST;
        self.c_lflag &= !(ECHO | ECHONL | ICANON | ISIG | IEXTEN);
        self.c_cflag |= CS8;
        self.c_cc[VMIN] = 1;
        self.c_cc[VTIME] = 0;
    }

    /// Encode to exact 36-byte Linux `TCGETS` wire representation (zero `unsafe`).
    pub fn to_linux_bytes(self) -> [u8; 36] {
        let mut out = [0u8; 36];
        out[0..4].copy_from_slice(&self.c_iflag.to_le_bytes());
        out[4..8].copy_from_slice(&self.c_oflag.to_le_bytes());
        out[8..12].copy_from_slice(&self.c_cflag.to_le_bytes());
        out[12..16].copy_from_slice(&self.c_lflag.to_le_bytes());
        out[16] = self.c_line;
        out[17..36].copy_from_slice(&self.c_cc);
        out
    }

    /// Decode from exact 36-byte Linux `TCSETS*` wire representation (zero `unsafe`).
    pub fn from_linux_bytes(raw: &[u8; 36]) -> Self {
        let mut c_cc = [0u8; NCCS];
        c_cc.copy_from_slice(&raw[17..36]);
        Self {
            c_iflag: u32::from_le_bytes(raw[0..4].try_into().unwrap()),
            c_oflag: u32::from_le_bytes(raw[4..8].try_into().unwrap()),
            c_cflag: u32::from_le_bytes(raw[8..12].try_into().unwrap()),
            c_lflag: u32::from_le_bytes(raw[12..16].try_into().unwrap()),
            c_line: raw[16],
            c_cc,
        }
    }
}

/// Standard Linux `struct winsize` (`8` bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct Winsize {
    pub ws_row: u16,
    pub ws_col: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}

const _: () = {
    assert!(core::mem::size_of::<Winsize>() == 8);
};

impl Winsize {
    pub fn to_linux_bytes(self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..2].copy_from_slice(&self.ws_row.to_le_bytes());
        out[2..4].copy_from_slice(&self.ws_col.to_le_bytes());
        out[4..6].copy_from_slice(&self.ws_xpixel.to_le_bytes());
        out[6..8].copy_from_slice(&self.ws_ypixel.to_le_bytes());
        out
    }

    pub fn from_linux_bytes(raw: &[u8; 8]) -> Self {
        Self {
            ws_row: u16::from_le_bytes(raw[0..2].try_into().unwrap()),
            ws_col: u16::from_le_bytes(raw[2..4].try_into().unwrap()),
            ws_xpixel: u16::from_le_bytes(raw[4..6].try_into().unwrap()),
            ws_ypixel: u16::from_le_bytes(raw[6..8].try_into().unwrap()),
        }
    }
}

/// Signal generated by a PTY line discipline (`SIGINT`, `SIGQUIT`, `SIGTSTP`, `SIGWINCH`, `SIGHUP`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct PtySignalEvent {
    pub pty_index: u32,
    pub pgrp: i32,
    pub signo: i32,
}

/// Callback told of every signal a PTY sends (the registry has already queued it
/// to the target's tasks), for example to kick vCPUs running guest code.
///
/// Always invoked with `held_lock_count() == 0`.
pub trait PtySignalSink: Send + Sync {
    fn on_signal(&self, event: PtySignalEvent);
}

/// Typed PTY `ioctl` request covering all struct-bearing and scalar PTY ioctls.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PtyIoctl {
    TcGets,
    TcSets(Termios),
    TcSetsW(Termios),
    TcSetsF(Termios),
    TiocGWinsz,
    TiocSWinsz(Winsize),
    TiocGPtn,
    TiocSPtlck(bool),
    TiocGPtlck,
    TiocGPgrp,
    TiocSPgrp(i32),
    FionRead,
    /// `TCFLSH`: `0` input, `1` output, `2` both.
    TcFlush(u32),
    TiocOutq,
    TiocPkt(bool),
    TiocGPkt,
}

/// Typed result returned by [`PtyRegistry::ioctl_typed`] / [`crate::Vfs::pty_ioctl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PtyIoctlResult {
    Ok,
    Termios(Termios),
    Winsize(Winsize),
    U32(u32),
    I32(i32),
}

// ---------------------------------------------------------------------------
// POSIX Line Discipline (`LineDiscipline`)
// ---------------------------------------------------------------------------

enum SlaveRecord {
    /// Complete canonical line (or chunk flushed by `VEOF` / mode switch).
    Line(VecDeque<u8>),
    /// Raw non-canonical byte stream chunk.
    Raw(VecDeque<u8>),
    /// Zero-byte EOF boundary generated by `VEOF` (`Ctrl-D`) on an empty canonical line.
    Eof,
}

/// POSIX TTY line discipline buffering canonical/raw input and post-processing output.
pub struct LineDiscipline {
    termios: Termios,
    winsize: Winsize,
    fg_pgrp: i32,
    /// In-progress canonical edit line (before `\n` or `VEOF`).
    canon_line: Vec<u8>,
    /// Ready input records awaiting slave `read()`.
    slave_ready: VecDeque<SlaveRecord>,
    /// Total readable bytes currently queued in `slave_ready`.
    slave_ready_bytes: usize,
    /// Output bytes awaiting master `read()` (slave writes + input echo).
    master_read_buf: VecDeque<u8>,
    /// Current output column position (for `ONOCR` / `ONLRET`).
    out_col: usize,
}

impl Default for LineDiscipline {
    fn default() -> Self {
        Self::new()
    }
}

impl LineDiscipline {
    pub fn new() -> Self {
        Self {
            termios: Termios::default(),
            winsize: Winsize::default(),
            fg_pgrp: 0,
            canon_line: Vec::new(),
            slave_ready: VecDeque::new(),
            slave_ready_bytes: 0,
            master_read_buf: VecDeque::new(),
            out_col: 0,
        }
    }

    #[inline]
    pub fn termios(&self) -> Termios {
        self.termios
    }

    #[inline]
    pub fn winsize(&self) -> Winsize {
        self.winsize
    }

    #[inline]
    pub fn fg_pgrp(&self) -> i32 {
        self.fg_pgrp
    }

    pub fn set_fg_pgrp(&mut self, pgrp: i32) -> Result<(), Errno> {
        if pgrp < 0 {
            return Err(Errno::EINVAL);
        }
        self.fg_pgrp = pgrp;
        Ok(())
    }

    /// Update termios (`flush_input = true` for `TCSETSF`).
    pub fn set_termios(&mut self, new_termios: Termios, flush_input: bool) {
        let was_canon = (self.termios.c_lflag & ICANON) != 0;
        let now_canon = (new_termios.c_lflag & ICANON) != 0;
        self.termios = new_termios;
        if flush_input {
            self.flush_input();
        } else if was_canon && !now_canon && !self.canon_line.is_empty() {
            // Switching ICANON -> raw flushes any partial edit line to raw stream.
            let bytes = core::mem::take(&mut self.canon_line);
            self.push_raw_bytes(&bytes);
        } else if !was_canon && now_canon && self.slave_ready_bytes > PTY_CANON_LINE_MAX - 1 {
            // Linux `n_tty` holds at most `N_TTY_BUF_SIZE - 1` (4095) bytes in the
            // immediate non-canonical read buffer; any excess bytes queued beyond
            // 4095 are split under canonical rules when switching to `ICANON`.
            let mut all = Vec::with_capacity(self.slave_ready_bytes);
            for rec in self.slave_ready.drain(..) {
                match rec {
                    SlaveRecord::Line(dq) | SlaveRecord::Raw(dq) => all.extend(dq),
                    SlaveRecord::Eof => {}
                }
            }
            self.slave_ready_bytes = 0;

            let split = PTY_CANON_LINE_MAX - 1;
            let first = all[..split].to_vec();
            self.slave_ready_bytes += first.len();
            self.slave_ready
                .push_back(SlaveRecord::Line(VecDeque::from(first)));

            let veol = self.termios.c_cc[VEOL];
            let veol2 = self.termios.c_cc[VEOL2];
            for &b in &all[split..] {
                let is_eol = b == b'\n' || (veol != 0 && b == veol) || (veol2 != 0 && b == veol2);
                if is_eol {
                    self.canon_line.push(b);
                    self.flush_canon_line_as_record();
                } else if self.canon_line.len() < PTY_CANON_LINE_MAX - 1 {
                    self.canon_line.push(b);
                }
            }
        }
    }

    /// Update window size; returns `Some(PtySignalEvent(SIGWINCH))` if `fg_pgrp > 0`.
    pub fn set_winsize(&mut self, pty_index: u32, ws: Winsize) -> Option<PtySignalEvent> {
        let changed = self.winsize != ws;
        self.winsize = ws;
        if changed && self.fg_pgrp > 0 {
            Some(PtySignalEvent {
                pty_index,
                pgrp: self.fg_pgrp,
                signo: SIGWINCH,
            })
        } else {
            None
        }
    }

    fn flush_input(&mut self) {
        self.canon_line.clear();
        self.slave_ready.clear();
        self.slave_ready_bytes = 0;
    }

    /// `TCFLSH`: discard queued input (`0`), output (`1`) or both (`2`).
    pub fn flush(&mut self, queue: u32) -> Result<(), Errno> {
        if queue > 2 {
            return Err(Errno::EINVAL);
        }
        if queue != 1 {
            self.flush_input();
        }
        if queue != 0 {
            self.master_read_buf.clear();
        }
        Ok(())
    }

    #[inline]
    fn is_canon(&self) -> bool {
        (self.termios.c_lflag & ICANON) != 0
    }

    #[inline]
    fn total_input_bytes(&self) -> usize {
        self.slave_ready_bytes + self.canon_line.len()
    }

    /// Returns `true` if `poll`/`epoll` should report `POLLIN` on the slave end.
    pub fn slave_has_readable_data(&self) -> bool {
        if self.is_canon() {
            !self.slave_ready.is_empty()
        } else {
            let vmin = self.termios.c_cc[VMIN] as usize;
            if vmin == 0 {
                self.slave_ready_bytes > 0
            } else {
                self.slave_ready_bytes >= vmin
            }
        }
    }

    /// Returns `true` if blocking slave readers should be woken on `slave_wq`.
    ///
    /// In raw mode (`!ICANON`), a reader with `0 < dst.len() < VMIN` only needs
    /// `dst.len()` bytes to complete (`vmin.min(dst.len())`), so readers must be
    /// woken whenever `slave_ready_bytes > 0` even if `slave_ready_bytes < VMIN`.
    #[inline]
    pub fn slave_should_wake_readers(&self) -> bool {
        if self.is_canon() {
            !self.slave_ready.is_empty()
        } else {
            self.slave_ready_bytes > 0
        }
    }

    #[inline]
    pub fn slave_readable_bytes(&self) -> usize {
        self.slave_ready_bytes
    }

    #[inline]
    pub fn master_readable_bytes(&self) -> usize {
        self.master_read_buf.len()
    }

    #[inline]
    fn push_master_echo_byte(&mut self, b: u8) {
        if self.master_read_buf.len() < PTY_BUF_CAPACITY {
            self.master_read_buf.push_back(b);
        }
    }

    fn emit_echo_processed(&mut self, b: u8) {
        if (self.termios.c_oflag & OPOST) != 0 {
            if b == b'\n' {
                if (self.termios.c_oflag & ONLCR) != 0 {
                    self.push_master_echo_byte(b'\r');
                    self.push_master_echo_byte(b'\n');
                    self.out_col = 0;
                } else {
                    self.push_master_echo_byte(b'\n');
                    if (self.termios.c_oflag & ONLRET) != 0 {
                        self.out_col = 0;
                    }
                }
                return;
            }
            if b == b'\r' {
                if (self.termios.c_oflag & ONOCR) != 0 && self.out_col == 0 {
                    return;
                }
                if (self.termios.c_oflag & OCRNL) != 0 {
                    self.push_master_echo_byte(b'\n');
                    if (self.termios.c_oflag & ONLRET) != 0 {
                        self.out_col = 0;
                    }
                } else {
                    self.push_master_echo_byte(b'\r');
                    self.out_col = 0;
                }
                return;
            }
        }
        self.push_master_echo_byte(b);
        if b == 0x08 {
            self.out_col = self.out_col.saturating_sub(1);
        } else if b >= 0x20 {
            self.out_col += 1;
        }
    }

    /// Erase a single character from `canon_line`, respecting `IUTF8` multibyte
    /// sequences (without erasing an orphaned continuation byte).
    fn erase_one_char(&mut self) -> bool {
        let Some(&last) = self.canon_line.last() else {
            return false;
        };
        if (self.termios.c_iflag & IUTF8) != 0 && (last & 0xC0) == 0x80 {
            let Some(start) = self.canon_line.iter().rposition(|&c| (c & 0xC0) != 0x80) else {
                return false;
            };
            if (self.canon_line[start] & 0xC0) != 0xC0 {
                return false;
            }
            self.canon_line.truncate(start);
            return true;
        }
        self.canon_line.pop().is_some()
    }

    fn echo_erase_one(&mut self, erase_byte: u8) {
        if (self.termios.c_lflag & ECHO) != 0 {
            if (self.termios.c_lflag & ECHOE) != 0 {
                self.push_master_echo_byte(0x08);
                self.push_master_echo_byte(b' ');
                self.push_master_echo_byte(0x08);
            } else {
                self.push_master_echo_byte(erase_byte);
            }
        }
    }

    fn echo_control_char(&mut self, b: u8) {
        if (self.termios.c_lflag & ECHO) == 0 {
            return;
        }
        if (self.termios.c_lflag & ECHOCTL) != 0 && b < 0x20 {
            self.push_master_echo_byte(b'^');
            self.push_master_echo_byte(b + 0x40);
        } else {
            self.push_master_echo_byte(b);
        }
    }

    fn push_raw_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.slave_ready_bytes += bytes.len();
        if let Some(SlaveRecord::Raw(dq)) = self.slave_ready.back_mut() {
            dq.extend(bytes.iter().copied());
        } else {
            self.slave_ready
                .push_back(SlaveRecord::Raw(VecDeque::from(bytes.to_vec())));
        }
    }

    fn flush_canon_line_as_record(&mut self) {
        let bytes = core::mem::take(&mut self.canon_line);
        self.slave_ready_bytes += bytes.len();
        self.slave_ready
            .push_back(SlaveRecord::Line(VecDeque::from(bytes)));
    }

    /// Process bytes written to the PTY master through the input side of the line discipline.
    ///
    /// Returns `(consumed_bytes, generated_signals, produced_echo, produced_slave_input)`.
    pub fn receive_from_master(
        &mut self,
        pty_index: u32,
        src: &[u8],
    ) -> (usize, Vec<PtySignalEvent>, bool, bool) {
        let mut signals = Vec::new();
        let mut consumed = 0usize;
        let master_len_before = self.master_read_buf.len();
        let mut produced_slave_input = false;

        for &orig in src {
            if self.total_input_bytes() >= PTY_BUF_CAPACITY {
                break;
            }
            consumed += 1;

            // 1. Input CR/NL translations (`c_iflag`).
            let b = if orig == b'\r' {
                if (self.termios.c_iflag & IGNCR) != 0 {
                    continue;
                } else if (self.termios.c_iflag & ICRNL) != 0 {
                    b'\n'
                } else {
                    b'\r'
                }
            } else if orig == b'\n' && (self.termios.c_iflag & INLCR) != 0 {
                b'\r'
            } else {
                orig
            };

            // 2. Signal generation (`ISIG`).
            if (self.termios.c_lflag & ISIG) != 0 && b != 0 {
                let sig = if b == self.termios.c_cc[VINTR] {
                    Some(SIGINT)
                } else if b == self.termios.c_cc[VQUIT] {
                    Some(SIGQUIT)
                } else if b == self.termios.c_cc[VSUSP] {
                    Some(SIGTSTP)
                } else {
                    None
                };
                if let Some(signo) = sig {
                    if (self.termios.c_lflag & NOFLSH) == 0 {
                        self.flush_input();
                    }
                    self.echo_control_char(b);
                    signals.push(PtySignalEvent {
                        pty_index,
                        pgrp: self.fg_pgrp,
                        signo,
                    });
                    continue;
                }
            }

            // 3. Canonical (`ICANON`) vs Raw (`!ICANON`).
            if self.is_canon() {
                let verase = self.termios.c_cc[VERASE];
                let vkill = self.termios.c_cc[VKILL];
                let vwerase = self.termios.c_cc[VWERASE];
                let veof = self.termios.c_cc[VEOF];
                let veol = self.termios.c_cc[VEOL];
                let veol2 = self.termios.c_cc[VEOL2];

                if verase != 0 && b == verase {
                    if self.erase_one_char() {
                        self.echo_erase_one(b);
                    }
                    continue;
                }

                if (self.termios.c_lflag & IEXTEN) != 0 && vwerase != 0 && b == vwerase {
                    // Erase trailing whitespace, then erase one word.
                    while matches!(self.canon_line.last(), Some(b' ' | b'\t')) {
                        if self.erase_one_char() {
                            self.echo_erase_one(b);
                        } else {
                            break;
                        }
                    }
                    while let Some(&c) = self.canon_line.last() {
                        if c == b' ' || c == b'\t' {
                            break;
                        }
                        if self.erase_one_char() {
                            self.echo_erase_one(b);
                        } else {
                            break;
                        }
                    }
                    continue;
                }

                if vkill != 0 && b == vkill {
                    let erased = self.canon_line.len();
                    self.canon_line.clear();
                    if (self.termios.c_lflag & ECHO) != 0 {
                        if (self.termios.c_lflag & (ECHOKE | ECHOE)) == (ECHOKE | ECHOE) {
                            for _ in 0..erased {
                                self.push_master_echo_byte(0x08);
                                self.push_master_echo_byte(b' ');
                                self.push_master_echo_byte(0x08);
                            }
                        } else {
                            self.echo_control_char(b);
                            if (self.termios.c_lflag & ECHOK) != 0 {
                                self.emit_echo_processed(b'\n');
                            }
                        }
                    }
                    continue;
                }

                if veof != 0 && b == veof {
                    if !self.canon_line.is_empty() {
                        self.flush_canon_line_as_record();
                    } else {
                        self.slave_ready.push_back(SlaveRecord::Eof);
                    }
                    produced_slave_input = true;
                    continue;
                }

                let is_eol = b == b'\n' || (veol != 0 && b == veol) || (veol2 != 0 && b == veol2);
                if is_eol {
                    self.canon_line.push(b);
                    self.flush_canon_line_as_record();
                    produced_slave_input = true;
                    if (self.termios.c_lflag & ECHO) != 0
                        || (b == b'\n' && (self.termios.c_lflag & ECHONL) != 0)
                    {
                        self.emit_echo_processed(b);
                    }
                    continue;
                }

                // Canonical mode caps a line at `PTY_CANON_LINE_MAX` (4096) bytes
                // including the terminating delimiter, so at most 4095 non-delimiter
                // bytes are stored; additional bytes are discarded (still echoed).
                if self.canon_line.len() < PTY_CANON_LINE_MAX - 1 {
                    self.canon_line.push(b);
                }
                if (self.termios.c_lflag & ECHO) != 0 {
                    if (self.termios.c_lflag & ECHOCTL) != 0 && b < 0x20 && b != b'\t' {
                        self.push_master_echo_byte(b'^');
                        self.push_master_echo_byte(b + 0x40);
                    } else {
                        self.push_master_echo_byte(b);
                    }
                }
            } else {
                // Raw / non-canonical mode: immediate delivery.
                self.push_raw_bytes(&[b]);
                produced_slave_input = true;
                if (self.termios.c_lflag & ECHO) != 0 {
                    self.emit_echo_processed(b);
                }
            }
        }

        let produced_echo = self.master_read_buf.len() > master_len_before;
        (consumed, signals, produced_echo, produced_slave_input)
    }

    /// Process bytes written to the PTY slave through output post-processing (`OPOST|ONLCR|OCRNL|ONOCR|ONLRET`)
    /// into `master_read_buf`. Returns number of raw input bytes consumed.
    pub fn transmit_from_slave(&mut self, src: &[u8]) -> usize {
        let opost = (self.termios.c_oflag & OPOST) != 0;
        let onlcr = (self.termios.c_oflag & ONLCR) != 0;
        let ocrnl = (self.termios.c_oflag & OCRNL) != 0;
        let onocr = (self.termios.c_oflag & ONOCR) != 0;
        let onlret = (self.termios.c_oflag & ONLRET) != 0;
        let mut consumed = 0usize;

        for &b in src {
            if opost && b == b'\n' && onlcr {
                if self.master_read_buf.len() + 2 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b'\r');
                self.master_read_buf.push_back(b'\n');
                self.out_col = 0;
            } else if opost && b == b'\r' && onocr && self.out_col == 0 {
                // ONOCR: suppress CR at column 0.
            } else if opost && b == b'\r' && ocrnl {
                if self.master_read_buf.len() + 1 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b'\n');
                if onlret {
                    self.out_col = 0;
                }
            } else {
                if self.master_read_buf.len() + 1 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b);
                if b == b'\r' || (opost && b == b'\n' && onlret) {
                    self.out_col = 0;
                } else if b == 0x08 {
                    self.out_col = self.out_col.saturating_sub(1);
                } else if b >= 0x20 {
                    self.out_col += 1;
                }
            }
            consumed += 1;
        }
        consumed
    }

    /// Drain readable data for the slave end. Returns `Ok(n)` (including `Ok(0)` for a
    /// canonical `VEOF` marker or `VMIN == 0`), or `Err(Errno::EAGAIN)` if insufficient data.
    pub fn read_slave(
        &mut self,
        dst: &mut [u8],
        nonblock: bool,
        master_open: bool,
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }

        if self.is_canon() {
            match self.slave_ready.front_mut() {
                None => {
                    if !master_open {
                        Ok(0)
                    } else {
                        Err(Errno::EAGAIN)
                    }
                }
                Some(SlaveRecord::Eof) => {
                    self.slave_ready.pop_front();
                    Ok(0)
                }
                Some(SlaveRecord::Line(dq)) | Some(SlaveRecord::Raw(dq)) => {
                    let n = dq.len().min(dst.len());
                    for slot in dst.iter_mut().take(n) {
                        *slot = dq.pop_front().unwrap();
                    }
                    self.slave_ready_bytes -= n;
                    if dq.is_empty() {
                        self.slave_ready.pop_front();
                    }
                    Ok(n)
                }
            }
        } else {
            let vmin = self.termios.c_cc[VMIN] as usize;
            let vtime = self.termios.c_cc[VTIME];
            if self.slave_ready_bytes == 0 {
                // Drop any lingering Eof markers in raw mode.
                while matches!(self.slave_ready.front(), Some(SlaveRecord::Eof)) {
                    self.slave_ready.pop_front();
                }
                if !master_open {
                    return Ok(0);
                }
                if nonblock {
                    return Err(Errno::EAGAIN);
                }
                if vmin == 0 && vtime == 0 {
                    return Ok(0);
                }
                return Err(Errno::EAGAIN);
            }
            let needed = if nonblock || !master_open || vmin == 0 {
                1
            } else {
                vmin.min(dst.len())
            };
            if self.slave_ready_bytes < needed {
                return Err(Errno::EAGAIN);
            }

            let mut read = 0usize;
            while read < dst.len() {
                match self.slave_ready.front_mut() {
                    Some(SlaveRecord::Raw(dq)) | Some(SlaveRecord::Line(dq)) => {
                        let take = dq.len().min(dst.len() - read);
                        for slot in dst[read..read + take].iter_mut() {
                            *slot = dq.pop_front().unwrap();
                        }
                        self.slave_ready_bytes -= take;
                        read += take;
                        if dq.is_empty() {
                            self.slave_ready.pop_front();
                        }
                    }
                    Some(SlaveRecord::Eof) => {
                        self.slave_ready.pop_front();
                        if read > 0 {
                            break;
                        }
                    }
                    None => break,
                }
            }
            Ok(read)
        }
    }

    /// Drain readable output bytes for the master end.
    pub fn read_master(&mut self, dst: &mut [u8], slave_hung_up: bool) -> Result<usize, Errno> {
        let mut pkt = 0u8;
        self.read_master_with_packet(dst, slave_hung_up, false, &mut pkt)
    }

    /// Drain readable output bytes (or `TIOCPKT` status byte) for the master end.
    pub(crate) fn read_master_with_packet(
        &mut self,
        dst: &mut [u8],
        slave_hung_up: bool,
        packet_mode: bool,
        pkt_status: &mut u8,
    ) -> Result<usize, Errno> {
        if dst.is_empty() {
            return Ok(0);
        }
        if packet_mode {
            if *pkt_status != 0 {
                dst[0] = *pkt_status;
                *pkt_status = 0;
                return Ok(1);
            }
            if !self.master_read_buf.is_empty() {
                dst[0] = TIOCPKT_DATA;
                let n = self.master_read_buf.len().min(dst.len() - 1);
                for slot in dst[1..1 + n].iter_mut() {
                    *slot = self.master_read_buf.pop_front().unwrap();
                }
                return Ok(1 + n);
            }
        } else if !self.master_read_buf.is_empty() {
            let n = self.master_read_buf.len().min(dst.len());
            for slot in dst.iter_mut().take(n) {
                *slot = self.master_read_buf.pop_front().unwrap();
            }
            return Ok(n);
        }
        if slave_hung_up {
            Err(Errno::EIO)
        } else {
            Err(Errno::EAGAIN)
        }
    }

    fn capture_slave_ready(&self) -> Vec<CapturedSlaveRecord> {
        self.slave_ready
            .iter()
            .map(|rec| match rec {
                SlaveRecord::Line(dq) => CapturedSlaveRecord::Line(dq.iter().copied().collect()),
                SlaveRecord::Raw(dq) => CapturedSlaveRecord::Raw(dq.iter().copied().collect()),
                SlaveRecord::Eof => CapturedSlaveRecord::Eof,
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn from_snapshot(
        termios: Termios,
        winsize: Winsize,
        fg_pgrp: i32,
        out_col: usize,
        canon_line: Vec<u8>,
        slave_ready: Vec<CapturedSlaveRecord>,
        master_read_buf: Vec<u8>,
    ) -> Self {
        let mut ready = VecDeque::with_capacity(slave_ready.len());
        let mut ready_bytes = 0usize;
        for rec in slave_ready {
            match rec {
                CapturedSlaveRecord::Line(bytes) => {
                    ready_bytes = ready_bytes.saturating_add(bytes.len());
                    ready.push_back(SlaveRecord::Line(VecDeque::from(bytes)));
                }
                CapturedSlaveRecord::Raw(bytes) => {
                    ready_bytes = ready_bytes.saturating_add(bytes.len());
                    ready.push_back(SlaveRecord::Raw(VecDeque::from(bytes)));
                }
                CapturedSlaveRecord::Eof => {
                    ready.push_back(SlaveRecord::Eof);
                }
            }
        }
        Self {
            termios,
            winsize,
            fg_pgrp,
            canon_line,
            slave_ready: ready,
            slave_ready_bytes: ready_bytes,
            master_read_buf: VecDeque::from(master_read_buf),
            out_col,
        }
    }
}

// ---------------------------------------------------------------------------
// PTY Pair (`Pty`) & Registry (`PtyRegistry`) + Dynamic `devpts` (`DevPtsFs`)
// ---------------------------------------------------------------------------

struct PtyInner {
    ldisc: LineDiscipline,
    locked: bool,
    master_open: bool,
    hung_up: bool,
    pts_unpublished: bool,
    slave_open_count: u32,
    slave_ever_opened: bool,
    /// Session this PTY is the controlling terminal of (`0`: none).
    session: u32,
    /// Packet mode enabled on master via `TIOCPKT`.
    packet_mode: bool,
    /// Pending packet-mode control status bits (`TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE`).
    pkt_status: u8,
    pending_signals: VecDeque<PtySignalEvent>,
    /// Preserved `/dev/pts/<n>` inode permissions and ownership.
    pts_mode: u32,
    pts_uid: u32,
    pts_gid: u32,
}

/// Snapshot representation of one queued record in [`LineDiscipline`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CapturedSlaveRecord {
    Line(Vec<u8>),
    Raw(Vec<u8>),
    Eof,
}

/// Captured/restored kernel state of a single live PTY.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CapturedPtyState {
    pub id: u64,
    pub index: u32,
    pub locked: bool,
    pub master_open: bool,
    pub hung_up: bool,
    pub pts_unpublished: bool,
    pub slave_open_count: u32,
    pub slave_ever_opened: bool,
    pub session: u32,
    pub fg_pgrp: i32,
    pub packet_mode: bool,
    pub pkt_status: u8,
    pub pts_mode: u32,
    pub pts_uid: u32,
    pub pts_gid: u32,
    pub termios: Termios,
    pub winsize: Winsize,
    pub out_col: usize,
    pub canon_line: Vec<u8>,
    pub slave_ready: Vec<CapturedSlaveRecord>,
    pub master_read_buf: Vec<u8>,
    pub pending_signals: Vec<PtySignalEvent>,
}

/// A single Unix98 master/slave PTY pair protected at `LockLevel::PipeOrSocket` (120).
pub struct Pty {
    id: u64,
    index: u32,
    lock: GlobalLock,
    inner: Mutex<PtyInner>,
    master_wq: Handle<WaitQueue>,
    slave_wq: Handle<WaitQueue>,
    master_listener: RwLock<Option<Arc<dyn ReadinessListener>>>,
}

impl Pty {
    fn new(
        id: u64,
        index: u32,
        locked: bool,
        master_wq: Handle<WaitQueue>,
        slave_wq: Handle<WaitQueue>,
    ) -> Self {
        Self {
            id,
            index,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PtyInner {
                ldisc: LineDiscipline::new(),
                locked,
                master_open: true,
                hung_up: false,
                pts_unpublished: false,
                slave_open_count: 0,
                slave_ever_opened: false,
                session: 0,
                packet_mode: false,
                pkt_status: 0,
                pending_signals: VecDeque::new(),
                pts_mode: 0o620,
                pts_uid: 0,
                pts_gid: 0,
            }),
            master_wq,
            slave_wq,
            master_listener: RwLock::new(None),
        }
    }

    fn from_snapshot(
        state: CapturedPtyState,
        master_wq: Handle<WaitQueue>,
        slave_wq: Handle<WaitQueue>,
    ) -> Self {
        let ldisc = LineDiscipline::from_snapshot(
            state.termios,
            state.winsize,
            state.fg_pgrp,
            state.out_col,
            state.canon_line,
            state.slave_ready,
            state.master_read_buf,
        );
        Self {
            id: state.id,
            index: state.index,
            lock: GlobalLock::new(LockLevel::PipeOrSocket),
            inner: Mutex::new(PtyInner {
                ldisc,
                locked: state.locked,
                master_open: state.master_open,
                hung_up: state.hung_up,
                pts_unpublished: state.pts_unpublished,
                slave_open_count: 0,
                slave_ever_opened: state.slave_ever_opened,
                session: state.session,
                packet_mode: state.packet_mode,
                pkt_status: state.pkt_status,
                pending_signals: VecDeque::from(state.pending_signals),
                pts_mode: state.pts_mode & S_ALLPERMS,
                pts_uid: state.pts_uid,
                pts_gid: state.pts_gid,
            }),
            master_wq,
            slave_wq,
            master_listener: RwLock::new(None),
        }
    }

    /// Tell the master's listener, with no kernel lock held.
    fn master_ready(&self, events: PollEvents) {
        let listener = self.master_listener.read().unwrap().clone();
        if let Some(l) = listener {
            l.on_ready(events);
        }
    }

    fn tostop(&self) -> bool {
        let _guard = self.lock.read();
        (self.inner.lock().unwrap().ldisc.termios().c_lflag & TOSTOP) != 0
    }

    fn session_and_fg(&self) -> (u32, i32) {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        (inner.session, inner.ldisc.fg_pgrp())
    }

    #[inline]
    pub fn id(&self) -> u64 {
        self.id
    }

    #[inline]
    pub fn index(&self) -> u32 {
        self.index
    }

    #[inline]
    pub fn master_wait_queue(&self) -> Handle<WaitQueue> {
        self.master_wq
    }

    #[inline]
    pub fn slave_wait_queue(&self) -> Handle<WaitQueue> {
        self.slave_wq
    }

    /// Drain any recorded signal events queued on this PTY.
    pub fn take_signals(&self) -> Vec<PtySignalEvent> {
        let _guard = self.lock.write();
        self.inner
            .lock()
            .unwrap()
            .pending_signals
            .drain(..)
            .collect()
    }

    fn record_signals(inner: &mut PtyInner, events: &[PtySignalEvent]) {
        for &ev in events {
            if inner.pending_signals.len() >= MAX_PENDING_SIGNAL_EVENTS {
                inner.pending_signals.pop_front();
            }
            inner.pending_signals.push_back(ev);
        }
    }

    pub fn poll_master(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        let has_pkt_status = inner.packet_mode && inner.pkt_status != 0;
        if has_pkt_status {
            ev |= PollEvents::IN | PollEvents::RDNORM | PollEvents::PRI;
        } else if inner.ldisc.master_readable_bytes() > 0 {
            ev |= PollEvents::IN | PollEvents::RDNORM;
        }
        let slave_hup = inner.slave_ever_opened && inner.slave_open_count == 0;
        if slave_hup {
            ev |= PollEvents::HUP;
        }
        if inner.ldisc.total_input_bytes() < PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT | PollEvents::WRNORM;
        }
        ev
    }

    pub fn poll_slave(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if inner.ldisc.slave_has_readable_data() {
            ev |= PollEvents::IN | PollEvents::RDNORM;
        }
        if !inner.master_open || inner.hung_up {
            ev |= PollEvents::HUP;
        } else if inner.ldisc.master_readable_bytes() + 2 <= PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT | PollEvents::WRNORM;
        }
        ev
    }

    fn try_read_master(
        &self,
        dst: &mut [u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let slave_hup = inner.slave_ever_opened && inner.slave_open_count == 0;
            let packet_mode = inner.packet_mode;
            let mut pkt_status = inner.pkt_status;
            let r =
                inner
                    .ldisc
                    .read_master_with_packet(dst, slave_hup, packet_mode, &mut pkt_status);
            inner.pkt_status = pkt_status;
            if matches!(r, Ok(n) if n > 0) && inner.master_open {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::OUT.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            r
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        res
    }

    fn try_write_master(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
        sink: Option<&Arc<dyn PtySignalSink>>,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let (res, signals, echo) = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let (consumed, sigs, echo, slave_in) = inner.ldisc.receive_from_master(self.index, src);
            if !sigs.is_empty() {
                Self::record_signals(&mut inner, &sigs);
            }
            if echo {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::IN.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            if slave_in && inner.ldisc.slave_should_wake_readers() {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::IN.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            let r = if consumed > 0 {
                Ok(consumed)
            } else {
                Err(Errno::EAGAIN)
            };
            (r, sigs, echo)
        };
        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if echo {
            self.master_ready(PollEvents::IN);
        }
        deliver_signals_unlocked(tasks, thread, sink, &signals);
        res
    }

    fn try_read_slave(
        &self,
        dst: &mut [u8],
        nonblock: bool,
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let master_open = inner.master_open && !inner.hung_up;
            let r = inner.ldisc.read_slave(dst, nonblock, master_open);
            if matches!(r, Ok(n) if n > 0) {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::OUT.with_norm_aliases().bits(),
                    thread,
                    &mut deferred,
                );
            }
            r
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if matches!(res, Ok(n) if n > 0) {
            self.master_ready(PollEvents::OUT);
        }
        res
    }

    fn try_write_slave(
        &self,
        src: &[u8],
        thread: &RegisteredThread,
        tasks: &TaskTables,
        epoll: &EpollRegistry,
    ) -> Result<usize, Errno> {
        if src.is_empty() {
            return Ok(0);
        }
        let mut deferred = DeferredList::new();
        let res = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            if !inner.master_open || inner.hung_up {
                Err(Errno::EIO)
            } else {
                let consumed = inner.ldisc.transmit_from_slave(src);
                if consumed > 0 {
                    let _ = tasks.wait_table().notify(
                        self.master_wq,
                        PollEvents::IN.with_norm_aliases().bits(),
                        thread,
                        &mut deferred,
                    );
                    Ok(consumed)
                } else {
                    Err(Errno::EAGAIN)
                }
            }
        };
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        if res.is_ok() {
            self.master_ready(PollEvents::IN);
        }
        res
    }
}

/// Terminal signals come from the kernel (`SI_KERNEL`), as on Linux.
fn kernel_siginfo() -> SigInfo {
    SigInfo {
        code: SI_KERNEL,
        ..SigInfo::default()
    }
}

/// Queue each signal to its process group, then tell `sink`.
fn deliver_signals_unlocked(
    tasks: &TaskTables,
    thread: &RegisteredThread,
    sink: Option<&Arc<dyn PtySignalSink>>,
    signals: &[PtySignalEvent],
) {
    if signals.is_empty() {
        return;
    }
    assert_eq!(
        held_lock_count(),
        0,
        "PTY signals must be sent with zero kernel locks held (holding {})",
        held_lock_count()
    );
    for &ev in signals {
        if ev.pgrp > 0 {
            let _ = tasks.kill_process_group(ev.pgrp as u32, ev.signo, kernel_siginfo(), thread);
        }
        if let Some(s) = sink {
            s.on_signal(ev);
        }
    }
}

/// Dynamic `/dev/pts` filesystem exposing active PTY slaves (`/dev/pts/<n>`).
pub struct DevPtsFs {
    fs: Arc<Filesystem>,
}

impl DevPtsFs {
    /// Create a new `devpts` filesystem and register it with `pty_registry` so opening
    /// `/dev/ptmx` automatically publishes `/dev/pts/<n>` here and closing the master
    /// removes it.
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        pty_registry: &PtyRegistry,
    ) -> Result<Self, Errno> {
        let config = FilesystemConfig::compact("devpts");
        let fs = Filesystem::new(quiescence, thread, config, None).map_err(host_to_errno)?;
        pty_registry.attach_devpts(thread, &fs)?;
        Ok(Self { fs })
    }

    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }
}

struct PtyAllocator {
    next_id: u64,
    used_indices: BTreeSet<u32>,
}

/// Sandbox-wide Unix98 PTY registry managing `/dev/ptmx`, `/dev/pts/<n>`, master/slave
/// file operations, and signal sinks.
pub struct PtyRegistry {
    alloc: Mutex<PtyAllocator>,
    ptys: RwLock<HashMap<u64, Arc<Pty>>>,
    devpts_mounts: Mutex<Vec<Weak<Filesystem>>>,
    signal_sink: RwLock<Option<Arc<dyn PtySignalSink>>>,
    default_locked: Mutex<bool>,
    tasks: Arc<TaskTables>,
    epoll: Arc<EpollRegistry>,
}

impl PtyRegistry {
    pub fn new(tasks: Arc<TaskTables>, epoll: Arc<EpollRegistry>) -> Arc<Self> {
        Arc::new(Self {
            alloc: Mutex::new(PtyAllocator {
                next_id: 1,
                used_indices: BTreeSet::new(),
            }),
            ptys: RwLock::new(HashMap::new()),
            devpts_mounts: Mutex::new(Vec::new()),
            signal_sink: RwLock::new(None),
            default_locked: Mutex::new(true),
            tasks,
            epoll,
        })
    }

    /// Configure whether newly opened `/dev/ptmx` PTYs start locked (default `true`,
    /// requiring `TIOCSPTLCK(0)` before opening `/dev/pts/<n>`, matching Linux).
    pub fn set_default_locked(&self, locked: bool) {
        *self.default_locked.lock().unwrap() = locked;
    }

    /// Install (or clear) a signal callback invoked outside all kernel locks whenever
    /// a PTY emits `SIGINT`/`SIGQUIT`/`SIGTSTP`/`SIGWINCH`/`SIGHUP`.
    pub fn set_signal_sink(&self, sink: Option<Arc<dyn PtySignalSink>>) {
        *self.signal_sink.write().unwrap() = sink;
    }

    fn current_sink(&self) -> Option<Arc<dyn PtySignalSink>> {
        self.signal_sink.read().unwrap().clone()
    }

    /// Look up a live PTY by its `pty_id` (`backend_id`).
    #[inline]
    pub fn get(&self, pty_id: u64) -> Option<Arc<Pty>> {
        self.ptys.read().unwrap().get(&pty_id).cloned()
    }

    /// Number of currently live PTY pairs (for diagnostics / leak tests).
    #[inline]
    pub fn active_count(&self) -> usize {
        self.ptys.read().unwrap().len()
    }

    /// Attach a `devpts` [`Filesystem`] so active and future PTY slaves are exposed as `/<n>`.
    pub fn attach_devpts(
        &self,
        thread: &RegisteredThread,
        fs: &Arc<Filesystem>,
    ) -> Result<(), Errno> {
        let existing: Vec<(u32, u64, u32, u32, u32)> = {
            let ptys = self.ptys.read().unwrap();
            ptys.values()
                .filter_map(|p| {
                    let _g = p.lock.read();
                    let inner = p.inner.lock().unwrap();
                    if inner.master_open && !inner.pts_unpublished {
                        Some((p.index, p.id, inner.pts_mode, inner.pts_uid, inner.pts_gid))
                    } else {
                        None
                    }
                })
                .collect()
        };

        {
            let mut mounts = self.devpts_mounts.lock().unwrap();
            mounts.retain(|w| w.strong_count() > 0);
            mounts.push(Arc::downgrade(fs));
        }

        for (idx, pty_id, mode, uid, gid) in existing {
            let _ = publish_pts_node(thread, fs, idx, pty_id, mode, uid, gid);
        }
        Ok(())
    }

    /// Update cached `/dev/pts/<n>` mode and owner on `PtyInner` so `fstat` and
    /// snapshot capture stay current even after `/dev/pts/<n>` is unpublished.
    pub(crate) fn set_pts_metadata(&self, pty_id: u64, mode_perms: u32, uid: u32, gid: u32) {
        if let Some(pty) = self.get(pty_id) {
            let _g = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.pts_mode = mode_perms & S_ALLPERMS;
            inner.pts_uid = uid;
            inner.pts_gid = gid;
        }
    }

    /// Return `(pty_index, master_open)` for `pty_id` if it is currently live.
    pub fn pty_console_state(&self, pty_id: u64) -> Option<(u32, bool)> {
        let pty = self.get(pty_id)?;
        let _g = pty.lock.read();
        let inner = pty.inner.lock().unwrap();
        Some((pty.index, inner.master_open))
    }

    /// Snapshot `next_id` and every live PTY in deterministic `id` order.
    pub(crate) fn snapshot_all(&self, thread: &RegisteredThread) -> (u64, Vec<CapturedPtyState>) {
        let next_id = self.alloc.lock().unwrap().next_id;
        let mut live: Vec<Arc<Pty>> = self.ptys.read().unwrap().values().cloned().collect();
        live.sort_by_key(|p| p.id);
        let devpts_mounts = self.live_devpts_mounts();

        let mut out = Vec::with_capacity(live.len());
        for pty in live {
            let mut state = {
                let _g = pty.lock.read();
                let inner = pty.inner.lock().unwrap();
                CapturedPtyState {
                    id: pty.id,
                    index: pty.index,
                    locked: inner.locked,
                    master_open: inner.master_open,
                    hung_up: inner.hung_up,
                    pts_unpublished: inner.pts_unpublished,
                    slave_open_count: inner.slave_open_count,
                    slave_ever_opened: inner.slave_ever_opened,
                    session: inner.session,
                    fg_pgrp: inner.ldisc.fg_pgrp(),
                    packet_mode: inner.packet_mode,
                    pkt_status: inner.pkt_status,
                    pts_mode: inner.pts_mode,
                    pts_uid: inner.pts_uid,
                    pts_gid: inner.pts_gid,
                    termios: inner.ldisc.termios(),
                    winsize: inner.ldisc.winsize(),
                    out_col: inner.ldisc.out_col,
                    canon_line: inner.ldisc.canon_line.clone(),
                    slave_ready: inner.ldisc.capture_slave_ready(),
                    master_read_buf: inner.ldisc.master_read_buf.iter().copied().collect(),
                    pending_signals: inner.pending_signals.iter().copied().collect(),
                }
            };
            // Read live chmod/chown metadata from `/dev/pts/<index>` outside `pty.lock`.
            let name = state.index.to_string();
            for fs in &devpts_mounts {
                if let Ok(dentry) =
                    fs.lookup_child_pinned(thread, fs.root_dentry(), name.as_bytes())
                {
                    let inode = {
                        let pin = thread.pin();
                        fs.dentry_cold
                            .get(&pin, &fs.dentries, dentry)
                            .map(|c| c.inode.load(Ordering::Acquire))
                    };
                    if let Some(inode) = inode
                        && let Ok(st) = fs.stat_inode(inode)
                    {
                        state.pts_mode = st.mode & S_ALLPERMS;
                        state.pts_uid = st.uid;
                        state.pts_gid = st.gid;
                    }
                    fs.unpin_dentry(thread, dentry);
                    break;
                }
            }
            out.push(state);
        }
        (next_id, out)
    }

    /// Ensure future PTY allocations pick an id `>= min_next_id`.
    pub(crate) fn advance_next_id(&self, min_next_id: u64) {
        let mut alloc = self.alloc.lock().unwrap();
        if alloc.next_id < min_next_id {
            alloc.next_id = min_next_id;
        }
    }

    /// Restore a live PTY with its exact `id` and `/dev/pts/<index>` number (`slave_open_count`
    /// starts at `0` and is incremented by [`Self::attach_restored_slave`] for each slave OFD).
    pub(crate) fn restore_pty(
        &self,
        thread: &RegisteredThread,
        state: CapturedPtyState,
    ) -> Result<(), Errno> {
        let master_wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let slave_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                return Err(host_to_errno(e));
            }
        };

        let id = state.id;
        let index = state.index;
        let publish = state.master_open && !state.pts_unpublished;
        let pts_mode = state.pts_mode & S_ALLPERMS;
        let pts_uid = state.pts_uid;
        let pts_gid = state.pts_gid;

        {
            let mut alloc = self.alloc.lock().unwrap();
            let mut ptys = self.ptys.write().unwrap();
            let Some(next_id) = (id != 0).then(|| id.checked_add(1)).flatten() else {
                drop(ptys);
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::ENOSPC);
            };
            if ptys.contains_key(&id) || alloc.used_indices.contains(&index) {
                drop(ptys);
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::EEXIST);
            }
            alloc.used_indices.insert(index);
            if alloc.next_id < next_id {
                alloc.next_id = next_id;
            }
            ptys.insert(id, Arc::new(Pty::from_snapshot(state, master_wq, slave_wq)));
        }

        if publish {
            let mounts = self.live_devpts_mounts();
            for fs in mounts {
                let _ = publish_pts_node(thread, &fs, index, id, pts_mode, pts_uid, pts_gid);
            }
        }
        Ok(())
    }

    /// Increment `slave_open_count` for a restored slave OFD without checking `locked`/`master_open`.
    pub(crate) fn attach_restored_slave(&self, pty_id: u64) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _g = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        inner.slave_open_count = inner.slave_open_count.checked_add(1).ok_or(Errno::EMFILE)?;
        Ok(())
    }

    /// Undo [`Self::attach_restored_slave`] if allocating the `FileDescription` failed.
    pub(crate) fn detach_restored_slave(&self, pty_id: u64) {
        if let Some(pty) = self.get(pty_id) {
            let _g = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.slave_open_count = inner.slave_open_count.saturating_sub(1);
        }
    }

    /// Roll back a restored PTY on mid-restore failure, releasing its index, devpts node, and queues.
    pub(crate) fn rollback_pty(&self, pty_id: u64, thread: &RegisteredThread) {
        let removed = self.ptys.write().unwrap().remove(&pty_id);
        if let Some(pty) = removed {
            let mounts = self.live_devpts_mounts();
            for fs in mounts {
                unpublish_pts_node(thread, &fs, pty.index);
            }
            self.alloc.lock().unwrap().used_indices.remove(&pty.index);
            self.tasks.wait_table().destroy_queue(pty.master_wq, thread);
            self.tasks.wait_table().destroy_queue(pty.slave_wq, thread);
        }
    }

    /// Allocate a new PTY master (invoked when opening `/dev/ptmx`), publishing `/dev/pts/<n>`
    /// across all attached `devpts` mounts. Returns `(pty_id, pty_index)`.
    pub fn open_ptmx(&self, thread: &RegisteredThread) -> Result<(u64, u32), Errno> {
        let master_wq = self
            .tasks
            .wait_table()
            .create_queue(thread)
            .map_err(host_to_errno)?;
        let slave_wq = match self.tasks.wait_table().create_queue(thread) {
            Ok(q) => q,
            Err(e) => {
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                return Err(host_to_errno(e));
            }
        };

        let locked = *self.default_locked.lock().unwrap();
        let (id, index) = {
            let mut alloc = self.alloc.lock().unwrap();
            let Some(next_id) = alloc.next_id.checked_add(1) else {
                drop(alloc);
                self.tasks.wait_table().destroy_queue(master_wq, thread);
                self.tasks.wait_table().destroy_queue(slave_wq, thread);
                return Err(Errno::ENOSPC);
            };
            let mut idx = 0u32;
            while alloc.used_indices.contains(&idx) {
                let Some(next_idx) = idx.checked_add(1) else {
                    drop(alloc);
                    self.tasks.wait_table().destroy_queue(master_wq, thread);
                    self.tasks.wait_table().destroy_queue(slave_wq, thread);
                    return Err(Errno::ENOSPC);
                };
                idx = next_idx;
            }
            let id = alloc.next_id;
            alloc.next_id = next_id;
            alloc.used_indices.insert(idx);
            (id, idx)
        };

        let pty = Arc::new(Pty::new(id, index, locked, master_wq, slave_wq));
        self.ptys.write().unwrap().insert(id, pty);

        let mounts = self.live_devpts_mounts();
        for fs in mounts {
            let _ = publish_pts_node(thread, &fs, index, id, 0o620, 0, 0);
        }

        Ok((id, index))
    }

    /// Open a slave handle for `pty_id` (invoked when opening `/dev/pts/<n>` or `/dev/tty`).
    ///
    /// Rejects locked PTYs (`TIOCSPTLCK`) and closed masters with `EIO`.
    pub fn open_slave(&self, pty_id: u64, allow_locked: bool) -> Result<u32, Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _guard = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        if !inner.master_open {
            return Err(Errno::EIO);
        }
        if inner.locked && !allow_locked {
            return Err(Errno::EIO);
        }
        inner.slave_open_count += 1;
        inner.slave_ever_opened = true;
        Ok(pty.index)
    }

    /// Release the master end of `pty_id`.
    pub fn release_master(&self, pty_id: u64, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let (hup_signal, session) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.master_open = false;
            let session = std::mem::take(&mut inner.session);
            let _ = self.tasks.wait_table().notify(
                pty.slave_wq,
                (PollEvents::HUP | PollEvents::IN | PollEvents::ERR)
                    .with_norm_aliases()
                    .bits(),
                thread,
                &mut deferred,
            );
            let _ = self.tasks.wait_table().notify(
                pty.master_wq,
                PollEvents::HUP.bits(),
                thread,
                &mut deferred,
            );
            let fg = inner.ldisc.fg_pgrp();
            let hup = if fg > 0 {
                let ev = PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGHUP,
                };
                Pty::record_signals(&mut inner, &[ev]);
                Some(ev)
            } else {
                None
            };
            (hup, session)
        };

        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        let sink = self.current_sink();
        let fg_pgrp = hup_signal.map_or(0, |ev| ev.pgrp);
        if let Some(ev) = hup_signal {
            deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[ev]);
            if session != 0 {
                let cont = PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: ev.pgrp,
                    signo: SIGCONT,
                };
                deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[cont]);
            }
        }
        // Linux hangup: SIGHUP then SIGCONT to the session leader if distinct from fg_pgrp.
        if session != 0 && session as i32 != fg_pgrp {
            for signo in [SIGHUP, SIGCONT] {
                let _ = self
                    .tasks
                    .kill_process(session, signo, kernel_siginfo(), thread);
                if let Some(s) = &sink {
                    s.on_signal(PtySignalEvent {
                        pty_index: pty.index,
                        pgrp: session as i32,
                        signo,
                    });
                }
            }
        }

        // Remove `/dev/pts/<n>` from all mounted `devpts` filesystems BEFORE marking
        // `pts_unpublished = true` so `used_indices` can NEVER recycle `pty.index`
        // while this old unlink is still pending (prevents ABA unlink of a new PTY).
        let mounts = self.live_devpts_mounts();
        for fs in mounts {
            unpublish_pts_node(thread, &fs, pty.index);
        }

        let destroy_now = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.pts_unpublished = true;
            inner.slave_open_count == 0
        };

        if destroy_now {
            self.destroy_pty(pty_id, pty.index, thread);
        }
    }

    /// Release one slave open file description of `pty_id`.
    pub fn release_slave(&self, pty_id: u64, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let (destroy_now, last) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.slave_open_count = inner.slave_open_count.saturating_sub(1);
            let last = inner.slave_open_count == 0;
            if last {
                let _ = self.tasks.wait_table().notify(
                    pty.master_wq,
                    (PollEvents::HUP | PollEvents::IN)
                        .with_norm_aliases()
                        .bits(),
                    thread,
                    &mut deferred,
                );
            }
            (!inner.master_open && last && inner.pts_unpublished, last)
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if last {
            pty.master_ready(PollEvents::HUP | PollEvents::IN);
        }
        if destroy_now {
            self.destroy_pty(pty_id, pty.index, thread);
        }
    }

    fn destroy_pty(&self, pty_id: u64, index: u32, thread: &RegisteredThread) {
        let Some(pty) = self.ptys.write().unwrap().remove(&pty_id) else {
            return;
        };
        self.tasks.wait_table().destroy_queue(pty.master_wq, thread);
        self.tasks.wait_table().destroy_queue(pty.slave_wq, thread);
        self.alloc.lock().unwrap().used_indices.remove(&index);
    }

    fn live_devpts_mounts(&self) -> Vec<Arc<Filesystem>> {
        let mut mounts = self.devpts_mounts.lock().unwrap();
        let mut live = Vec::new();
        mounts.retain(|w| {
            if let Some(fs) = w.upgrade() {
                live.push(fs);
                true
            } else {
                false
            }
        });
        live
    }

    /// Execute a typed PTY ioctl on either the master or slave end of `pty_id`.
    pub fn ioctl_typed(
        &self,
        pty_id: u64,
        is_master: bool,
        req: PtyIoctl,
        thread: &RegisteredThread,
    ) -> Result<PtyIoctlResult, Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let mut deferred = DeferredList::new();
        let mut emitted_signals = Vec::new();
        let mut master_out = false;
        let mut master_pkt = false;

        let res = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            match req {
                PtyIoctl::TcGets => Ok(PtyIoctlResult::Termios(inner.ldisc.termios())),
                PtyIoctl::TcSets(t) | PtyIoctl::TcSetsW(t) => {
                    inner.ldisc.set_termios(t, false);
                    if inner.ldisc.slave_should_wake_readers() {
                        let _ = self.tasks.wait_table().notify(
                            pty.slave_wq,
                            PollEvents::IN.with_norm_aliases().bits(),
                            thread,
                            &mut deferred,
                        );
                    }
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TcSetsF(t) => {
                    inner.ldisc.set_termios(t, true);
                    master_out = true;
                    let _ = self.tasks.wait_table().notify(
                        pty.master_wq,
                        PollEvents::OUT.with_norm_aliases().bits(),
                        thread,
                        &mut deferred,
                    );
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TiocGWinsz => Ok(PtyIoctlResult::Winsize(inner.ldisc.winsize())),
                PtyIoctl::TiocSWinsz(ws) => {
                    if let Some(ev) = inner.ldisc.set_winsize(pty.index, ws) {
                        Pty::record_signals(&mut inner, &[ev]);
                        emitted_signals.push(ev);
                    }
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TiocGPtn => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(pty.index))
                    }
                }
                PtyIoctl::TiocSPtlck(lock) => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        inner.locked = lock;
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocGPtlck => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(u32::from(inner.locked)))
                    }
                }
                PtyIoctl::TiocGPgrp => Ok(PtyIoctlResult::I32(inner.ldisc.fg_pgrp())),
                PtyIoctl::TiocSPgrp(pgrp) => {
                    inner.ldisc.set_fg_pgrp(pgrp)?;
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::FionRead => {
                    let avail = if is_master {
                        inner.ldisc.master_readable_bytes()
                    } else {
                        inner.ldisc.slave_readable_bytes()
                    };
                    Ok(PtyIoctlResult::U32(avail.min(u32::MAX as usize) as u32))
                }
                PtyIoctl::TcFlush(raw_queue) => {
                    if raw_queue > 2 {
                        Err(Errno::EINVAL)
                    } else {
                        // The master's input is the slave's output and the reverse.
                        let queue = if is_master && raw_queue < 2 {
                            1 - raw_queue
                        } else {
                            raw_queue
                        };
                        inner.ldisc.flush(queue)?;
                        if queue != 1 {
                            master_out = true;
                            let _ = self.tasks.wait_table().notify(
                                pty.master_wq,
                                PollEvents::OUT.with_norm_aliases().bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        if queue != 0 {
                            let _ = self.tasks.wait_table().notify(
                                pty.slave_wq,
                                PollEvents::OUT.with_norm_aliases().bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        // Replica-side flushes report TIOCPKT flush status to the master.
                        if !is_master && inner.packet_mode {
                            let bits = match raw_queue {
                                0 => TIOCPKT_FLUSHREAD,
                                1 => TIOCPKT_FLUSHWRITE,
                                _ => TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE,
                            };
                            inner.pkt_status |= bits;
                            master_pkt = true;
                            let _ = self.tasks.wait_table().notify(
                                pty.master_wq,
                                (PollEvents::IN | PollEvents::RDNORM | PollEvents::PRI).bits(),
                                thread,
                                &mut deferred,
                            );
                        }
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocOutq => {
                    let queued = if is_master {
                        inner.ldisc.total_input_bytes()
                    } else {
                        inner.ldisc.master_readable_bytes()
                    };
                    Ok(PtyIoctlResult::U32(queued.min(u32::MAX as usize) as u32))
                }
                PtyIoctl::TiocPkt(enable) => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        inner.packet_mode = enable;
                        inner.pkt_status = 0;
                        Ok(PtyIoctlResult::Ok)
                    }
                }
                PtyIoctl::TiocGPkt => {
                    if !is_master {
                        Err(Errno::ENOTTY)
                    } else {
                        Ok(PtyIoctlResult::U32(u32::from(inner.packet_mode)))
                    }
                }
            }
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if master_out {
            pty.master_ready(PollEvents::OUT);
        }
        if master_pkt {
            pty.master_ready(PollEvents::IN | PollEvents::PRI);
        }
        let sink = self.current_sink();
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &emitted_signals);
        res
    }

    /// `(session, foreground process group)` of `pty_id`; session `0` means it is
    /// nobody's controlling terminal.
    pub fn session(&self, pty_id: u64) -> Option<(u32, i32)> {
        Some(self.get(pty_id)?.session_and_fg())
    }

    /// The PTY that is the controlling terminal of session `sid`.
    pub fn session_tty(&self, sid: u32) -> Option<u64> {
        let ptys = self.ptys.read().unwrap();
        ptys.values()
            .find(|p| p.session_and_fg().0 == sid)
            .map(|p| p.id)
    }

    /// Make `pty_id` the controlling terminal of session `sid` with foreground
    /// process group `pgrp` (`TIOCSCTTY`; the caller checks who may).
    pub fn set_session(&self, pty_id: u64, sid: u32, pgrp: i32) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EIO)?;
        let _guard = pty.lock.write();
        let mut inner = pty.inner.lock().unwrap();
        inner.session = sid;
        inner.ldisc.set_fg_pgrp(pgrp)
    }

    /// `pty_id` stops being a controlling terminal (its session leader exited or
    /// gave it up): sends `SIGHUP` followed by `SIGCONT` to the foreground process
    /// group if any.
    pub fn disassociate(&self, pty_id: u64, _on_exit: bool, thread: &RegisteredThread) {
        let Some(pty) = self.get(pty_id) else {
            return;
        };
        let fg = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.session = 0;
            let fg = inner.ldisc.fg_pgrp();
            let _ = inner.ldisc.set_fg_pgrp(0);
            fg
        };
        if fg <= 0 {
            return;
        }
        let events = [
            PtySignalEvent {
                pty_index: pty.index,
                pgrp: fg,
                signo: SIGHUP,
            },
            PtySignalEvent {
                pty_index: pty.index,
                pgrp: fg,
                signo: SIGCONT,
            },
        ];
        let sink = self.current_sink();
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &events);
    }

    /// `TIOCSTI`: push a single byte into the PTY input queue through the line
    /// discipline (with echo, reader wakeups, and `ISIG` signal generation).
    pub fn inject_input_byte(
        &self,
        pty_id: u64,
        byte: u8,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let sink = self.current_sink();
        match pty.try_write_master(&[byte], thread, &self.tasks, &self.epoll, sink.as_ref()) {
            Ok(_) | Err(Errno::EAGAIN) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// `TIOCVHANGUP`: hang up `pty_id`, disassociate its controlling session, wake
    /// waiters with `POLLHUP`, and deliver `SIGHUP` + `SIGCONT` to the foreground
    /// process group (and session leader if distinct). Returns the old session ID
    /// (`0` if none) so the caller can run `session_clear_tty`.
    pub fn vhangup(&self, pty_id: u64, thread: &RegisteredThread) -> u32 {
        let Some(pty) = self.get(pty_id) else {
            return 0;
        };
        let mut deferred = DeferredList::new();
        let (session, fg) = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.hung_up = true;
            let session = std::mem::take(&mut inner.session);
            let fg = inner.ldisc.fg_pgrp();
            let _ = inner.ldisc.set_fg_pgrp(0);
            let _ = self.tasks.wait_table().notify(
                pty.slave_wq,
                (PollEvents::HUP | PollEvents::IN | PollEvents::ERR)
                    .with_norm_aliases()
                    .bits(),
                thread,
                &mut deferred,
            );
            let _ = self.tasks.wait_table().notify(
                pty.master_wq,
                PollEvents::HUP.bits(),
                thread,
                &mut deferred,
            );
            (session, fg)
        };
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        pty.master_ready(PollEvents::HUP | PollEvents::IN);
        let sink = self.current_sink();
        if fg > 0 {
            let events = [
                PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGHUP,
                },
                PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGCONT,
                },
            ];
            deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &events);
        }
        if session != 0 && session as i32 != fg {
            for signo in [SIGHUP, SIGCONT] {
                let _ = self
                    .tasks
                    .kill_process(session, signo, kernel_siginfo(), thread);
                if let Some(s) = &sink {
                    s.on_signal(PtySignalEvent {
                        pty_index: pty.index,
                        pgrp: session as i32,
                        signo,
                    });
                }
            }
        }
        session
    }

    /// Linux `tty_check_change`: a task in a background process group of the
    /// session `pty_id` controls gets `signo` (`SIGTTIN`/`SIGTTOU`) sent to its
    /// group and `EINTR`, or `EIO` when the signal could not stop it (ignored or
    /// blocked `SIGTTIN`, orphaned group). Ignored or blocked `SIGTTOU` passes.
    pub fn check_job_control(
        &self,
        pty_id: u64,
        signo: i32,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        let Some(pty) = self.get(pty_id) else {
            return Ok(());
        };
        let (session, fg) = pty.session_and_fg();
        if session == 0 || fg <= 0 {
            return Ok(());
        }
        let Some(tg) = self
            .tasks
            .task_meta(thread, owner.handle())
            .map(|m| m.thread_group)
        else {
            return Ok(());
        };
        let Some((pgid, sid)) = self.tasks.thread_group_pgid_sid(tg) else {
            return Ok(());
        };
        if sid != session || pgid as i32 == fg {
            return Ok(());
        }
        let ignored = self.tasks.blocked_mask(owner).contains(signo)
            || self
                .tasks
                .sigaction(tg, signo, None, thread)
                .is_ok_and(|a| a.handler == SIG_IGN);
        if ignored {
            return if signo == SIGTTIN {
                Err(Errno::EIO)
            } else {
                Ok(())
            };
        }
        if self.tasks.is_orphaned_process_group(pgid) {
            return Err(Errno::EIO);
        }
        let sink = self.current_sink();
        let ev = PtySignalEvent {
            pty_index: pty.index,
            pgrp: pgid as i32,
            signo,
        };
        deliver_signals_unlocked(&self.tasks, thread, sink.as_ref(), &[ev]);
        Err(Errno::EINTR)
    }

    /// Install (or clear) the listener told, with no kernel lock held, when the
    /// master end of `pty_id` gains output (`IN`), input room (`OUT`) or loses its
    /// last slave (`HUP`). For a host thread that pumps the master without being
    /// a guest task.
    pub fn set_master_listener(
        &self,
        pty_id: u64,
        listener: Option<Arc<dyn ReadinessListener>>,
    ) -> Result<(), Errno> {
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        *pty.master_listener.write().unwrap() = listener;
        Ok(())
    }

    /// Execute scalar PTY ioctls via the raw `(cmd, arg)` `FileOps::ioctl` interface.
    pub fn ioctl_scalar(
        &self,
        pty_id: u64,
        is_master: bool,
        cmd: u64,
        arg: u64,
        thread: &RegisteredThread,
    ) -> Result<u64, Errno> {
        let req = match cmd {
            TIOCGPTN => PtyIoctl::TiocGPtn,
            TIOCSPTLCK => PtyIoctl::TiocSPtlck(arg != 0),
            TIOCGPTLCK => PtyIoctl::TiocGPtlck,
            TIOCGPGRP => PtyIoctl::TiocGPgrp,
            TIOCSPGRP => PtyIoctl::TiocSPgrp(arg as i32),
            FIONREAD => PtyIoctl::FionRead,
            _ => return Err(Errno::ENOTTY),
        };
        match self.ioctl_typed(pty_id, is_master, req, thread)? {
            PtyIoctlResult::Ok => Ok(0),
            PtyIoctlResult::U32(v) => Ok(v as u64),
            PtyIoctlResult::I32(v) => Ok(v as u32 as u64),
            _ => Ok(0),
        }
    }

    // -----------------------------------------------------------------------
    // Blocking read / write on master and slave ends
    // -----------------------------------------------------------------------

    pub fn read_blocking(
        &self,
        pty_id: u64,
        is_master: bool,
        flags: OpenFlags,
        buf: &mut [u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if !flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        let nonblock = flags.contains(OpenFlags::NONBLOCK);

        if is_master {
            match pty.try_read_master(buf, thread, &self.tasks, &self.epoll) {
                Err(Errno::EAGAIN) if !nonblock => {}
                other => return other,
            }
            let task = owner.handle();
            let entry = self
                .tasks
                .wait_table()
                .attach(pty.master_wq, WakeKind::Task { task }, 0, 0, thread)
                .map_err(host_to_errno)?;
            let guard = TaskWaitGuard::new(&self.tasks, pty.master_wq, entry);
            let res = loop {
                let ticket = self.tasks.prepare_wait(task);
                match pty.try_read_master(buf, thread, &self.tasks, &self.epoll) {
                    Err(Errno::EAGAIN) => {}
                    other => break other,
                }
                match self.tasks.wait_with_ticket(
                    owner,
                    thread,
                    ticket,
                    WaitKind::Interruptible,
                    None,
                ) {
                    WaitResult::Woken | WaitResult::TimedOut => continue,
                    WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                    WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
                }
            };
            guard.detach(thread);
            res
        } else {
            self.check_job_control(pty_id, SIGTTIN, owner, thread)?;
            match pty.try_read_slave(buf, nonblock, thread, &self.tasks, &self.epoll) {
                Err(Errno::EAGAIN) if !nonblock => {}
                other => return other,
            }

            // Compute optional `VTIME` deadline in raw mode (`!ICANON && VMIN == 0 && VTIME > 0`).
            let deadline: Option<Deadline> = {
                let _g = pty.lock.read();
                let t = pty.inner.lock().unwrap().ldisc.termios();
                if (t.c_lflag & ICANON) == 0 && t.c_cc[VMIN] == 0 && t.c_cc[VTIME] > 0 {
                    Some(
                        self.tasks
                            .clock_rebase()
                            .deadline_after(ClockId::Monotonic, t.c_cc[VTIME] as u64 * 100_000_000),
                    )
                } else {
                    None
                }
            };

            let task = owner.handle();
            let entry = self
                .tasks
                .wait_table()
                .attach(pty.slave_wq, WakeKind::Task { task }, 0, 0, thread)
                .map_err(host_to_errno)?;
            let guard = TaskWaitGuard::new(&self.tasks, pty.slave_wq, entry);
            let res = loop {
                let ticket = self.tasks.prepare_wait(task);
                match pty.try_read_slave(buf, false, thread, &self.tasks, &self.epoll) {
                    Err(Errno::EAGAIN) => {}
                    other => break other,
                }
                match self.tasks.wait_with_ticket(
                    owner,
                    thread,
                    ticket,
                    WaitKind::Interruptible,
                    deadline,
                ) {
                    WaitResult::Woken => continue,
                    WaitResult::TimedOut => break Ok(0),
                    WaitResult::InterruptedBySignal => break Err(Errno::EINTR),
                    WaitResult::InterruptedByStop => break Err(Errno::ERESTARTNOINTR),
                }
            };
            guard.detach(thread);
            res
        }
    }

    pub fn write_blocking(
        &self,
        pty_id: u64,
        is_master: bool,
        flags: OpenFlags,
        data: &[u8],
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> Result<usize, Errno> {
        if !flags.is_writable() {
            return Err(Errno::EBADF);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let pty = self.get(pty_id).ok_or(Errno::EBADF)?;
        if !is_master && pty.tostop() {
            self.check_job_control(pty_id, SIGTTOU, owner, thread)?;
        }
        let nonblock = flags.contains(OpenFlags::NONBLOCK);
        let sink = self.current_sink();

        let try_once = |slice: &[u8], t: &RegisteredThread| -> Result<usize, Errno> {
            if is_master {
                pty.try_write_master(slice, t, &self.tasks, &self.epoll, sink.as_ref())
            } else {
                pty.try_write_slave(slice, t, &self.tasks, &self.epoll)
            }
        };

        if nonblock {
            return try_once(data, thread);
        }

        let mut written = 0usize;
        match try_once(data, thread) {
            Ok(n) => {
                written += n;
                if written == data.len() {
                    return Ok(written);
                }
            }
            Err(Errno::EAGAIN) => {}
            Err(e) => return Err(e),
        }

        let wq = if is_master {
            pty.master_wq
        } else {
            pty.slave_wq
        };
        let task = owner.handle();
        let entry = self
            .tasks
            .wait_table()
            .attach(wq, WakeKind::Task { task }, 0, 0, thread)
            .map_err(host_to_errno)?;
        let guard = TaskWaitGuard::new(&self.tasks, wq, entry);

        let res = loop {
            let ticket = self.tasks.prepare_wait(task);
            match try_once(&data[written..], thread) {
                Ok(n) => {
                    written += n;
                    if written == data.len() {
                        break Ok(written);
                    }
                    continue;
                }
                Err(Errno::EAGAIN) => {}
                Err(e) => {
                    break if written > 0 { Ok(written) } else { Err(e) };
                }
            }
            match self
                .tasks
                .wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None)
            {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => {
                    break if written > 0 {
                        Ok(written)
                    } else {
                        Err(Errno::EINTR)
                    };
                }
                WaitResult::InterruptedByStop => {
                    break if written > 0 {
                        Ok(written)
                    } else {
                        Err(Errno::ERESTARTNOINTR)
                    };
                }
            }
        };

        guard.detach(thread);
        res
    }
}

fn publish_pts_node(
    thread: &RegisteredThread,
    fs: &Filesystem,
    index: u32,
    pty_id: u64,
    mode_perms: u32,
    uid: u32,
    gid: u32,
) -> Result<(), Errno> {
    let name = index.to_string();
    let mut spec = CreateInodeSpec::char_dev(
        mode_perms,
        makedev(UNIX98_PTY_SLAVE_MAJOR, index),
        FileKind::PTY_SLAVE,
        pty_id,
    );
    spec.uid = uid;
    spec.gid = gid;
    let _ = fs.create_entry(thread, fs.root_dentry(), name.as_bytes(), &spec, false)?;
    Ok(())
}

fn unpublish_pts_node(thread: &RegisteredThread, fs: &Filesystem, index: u32) {
    let name = index.to_string();
    let _ = fs.unlink(thread, fs.root_dentry(), name.as_bytes());
}

/// [`FileOps`] adapter for [`FileKind::PTY_MASTER`].
pub struct PtyMasterFileOps {
    registry: Arc<PtyRegistry>,
}

impl PtyMasterFileOps {
    pub fn new(registry: Arc<PtyRegistry>) -> Arc<Self> {
        Arc::new(Self { registry })
    }
}

impl FileOps for PtyMasterFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_read_master(buf, ctx.thread, &self.registry.tasks, &self.registry.epoll)
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        let sink = self.registry.current_sink();
        pty.try_write_master(
            data,
            ctx.thread,
            &self.registry.tasks,
            &self.registry.epoll,
            sink.as_ref(),
        )
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => pty.poll_master(),
            None => PollEvents::NVAL,
        }
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.registry
            .ioctl_scalar(ctx.backend_id, true, cmd, arg, ctx.thread)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.registry.release_master(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: S_IFCHR | 0o666,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: makedev(5, 2),
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => vec![pty.master_wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}

/// [`FileOps`] adapter for [`FileKind::PTY_SLAVE`].
pub struct PtySlaveFileOps {
    registry: Arc<PtyRegistry>,
}

impl PtySlaveFileOps {
    pub fn new(registry: Arc<PtyRegistry>) -> Arc<Self> {
        Arc::new(Self { registry })
    }
}

impl FileOps for PtySlaveFileOps {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_read_slave(
            buf,
            ctx.flags.contains(OpenFlags::NONBLOCK),
            ctx.thread,
            &self.registry.tasks,
            &self.registry.epoll,
        )
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let pty = self.registry.get(ctx.backend_id).ok_or(Errno::EBADF)?;
        pty.try_write_slave(data, ctx.thread, &self.registry.tasks, &self.registry.epoll)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => pty.poll_slave(),
            None => PollEvents::NVAL,
        }
    }

    fn ioctl(&self, ctx: &FileOpContext<'_>, cmd: u64, arg: u64) -> Result<u64, Errno> {
        self.registry
            .ioctl_scalar(ctx.backend_id, false, cmd, arg, ctx.thread)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        self.registry.release_slave(ctx.backend_id, ctx.thread);
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let pty = self.registry.get(ctx.backend_id);
        let index = pty.as_ref().map_or(ctx.backend_aux as u32, |p| p.index);
        if let Some(fs) = ctx.fs
            && ctx.inode.is_valid()
            && let Ok(st) = fs.stat_inode(ctx.inode)
        {
            return Ok(st);
        }
        let (mode_perms, uid, gid) = match pty {
            Some(ref p) => {
                let _g = p.lock.read();
                let inner = p.inner.lock().unwrap();
                (inner.pts_mode & S_ALLPERMS, inner.pts_uid, inner.pts_gid)
            }
            None => (0o620, 0, 0),
        };
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: S_IFCHR | mode_perms,
            nlink: 1,
            uid,
            gid,
            rdev: makedev(UNIX98_PTY_SLAVE_MAJOR, index),
            size: 0,
            blksize: 4096,
            blocks: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
        })
    }

    fn wait_queues(&self, ctx: &FileOpContext<'_>) -> Vec<Handle<WaitQueue>> {
        match self.registry.get(ctx.backend_id) {
            Some(pty) => vec![pty.slave_wq],
            None => Vec::new(),
        }
    }

    fn supports_epoll(&self, _ctx: &FileOpContext<'_>) -> bool {
        true
    }
}
