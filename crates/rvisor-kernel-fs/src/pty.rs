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
use std::sync::{Arc, Mutex, RwLock, Weak};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTSTP, SIGWINCH};
use rvisor_kernel_core::LockLevel;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_table::{
    DeferredList, GlobalLock, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread,
    held_lock_count,
};
use rvisor_kernel_task::{ClockId, Deadline, TaskTables, WaitKind, WaitResult, WakeKind};

use crate::abi::{OpenFlags, PollEvents, S_IFCHR, Stat, makedev};
use crate::epoll::EpollRegistry;
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps};
use crate::pipe::TaskWaitGuard;

/// Unix98 PTY slave major device number (`UNIX98_PTY_SLAVE_MAJOR`).
pub const UNIX98_PTY_SLAVE_MAJOR: u32 = 136;

/// Default PTY buffer capacity in bytes (`64 KiB`).
pub const PTY_BUF_CAPACITY: usize = 64 * 1024;

/// Maximum canonical input line buffer length (`4 KiB`).
pub const PTY_CANON_LINE_MAX: usize = 4096;

/// Maximum pending signal events retained in a PTY's fallback queue.
const MAX_PENDING_SIGNAL_EVENTS: usize = 256;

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
pub const TIOCSCTTY: u64 = 0x540E;
pub const TIOCGPGRP: u64 = 0x540F;
pub const TIOCSPGRP: u64 = 0x5410;
pub const TIOCGWINSZ: u64 = 0x5413;
pub const TIOCSWINSZ: u64 = 0x5414;
pub const FIONREAD: u64 = 0x541B;
pub const TIOCNOTTY: u64 = 0x5422;
pub const TIOCGPTN: u64 = 0x8004_5430;
pub const TIOCSPTLCK: u64 = 0x4004_5431;
pub const TIOCGPTLCK: u64 = 0x8004_5439;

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
            c_cflag: B38400 | CS8 | CREAD | HUPCL,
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
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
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

impl Default for Winsize {
    fn default() -> Self {
        Self {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        }
    }
}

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

/// Callback receiving foreground process-group signals generated by a PTY.
///
/// Always invoked with `held_lock_count() == 0` so implementations may safely lock
/// `LockLevel::ThreadGroupSignal` (80) to deliver signals to tasks.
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
            if b == b'\n' && (self.termios.c_oflag & ONLCR) != 0 {
                self.push_master_echo_byte(b'\r');
                self.push_master_echo_byte(b'\n');
                return;
            }
            if b == b'\r' && (self.termios.c_oflag & OCRNL) != 0 {
                self.push_master_echo_byte(b'\n');
                return;
            }
        }
        self.push_master_echo_byte(b);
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
                let veof = self.termios.c_cc[VEOF];
                let veol = self.termios.c_cc[VEOL];
                let veol2 = self.termios.c_cc[VEOL2];

                if verase != 0 && b == verase {
                    if self.canon_line.pop().is_some() && (self.termios.c_lflag & ECHO) != 0 {
                        if (self.termios.c_lflag & ECHOE) != 0 {
                            self.push_master_echo_byte(0x08);
                            self.push_master_echo_byte(b' ');
                            self.push_master_echo_byte(0x08);
                        } else {
                            self.push_master_echo_byte(b);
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

                if self.canon_line.len() < PTY_CANON_LINE_MAX {
                    self.canon_line.push(b);
                    if (self.termios.c_lflag & ECHO) != 0 {
                        if (self.termios.c_lflag & ECHOCTL) != 0 && b < 0x20 && b != b'\t' {
                            self.push_master_echo_byte(b'^');
                            self.push_master_echo_byte(b + 0x40);
                        } else {
                            self.push_master_echo_byte(b);
                        }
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

    /// Process bytes written to the PTY slave through output post-processing (`OPOST|ONLCR`)
    /// into `master_read_buf`. Returns number of raw input bytes consumed.
    pub fn transmit_from_slave(&mut self, src: &[u8]) -> usize {
        let opost = (self.termios.c_oflag & OPOST) != 0;
        let onlcr = (self.termios.c_oflag & ONLCR) != 0;
        let ocrnl = (self.termios.c_oflag & OCRNL) != 0;
        let mut consumed = 0usize;

        for &b in src {
            if opost && b == b'\n' && onlcr {
                if self.master_read_buf.len() + 2 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b'\r');
                self.master_read_buf.push_back(b'\n');
            } else if opost && b == b'\r' && ocrnl {
                if self.master_read_buf.len() + 1 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b'\n');
            } else {
                if self.master_read_buf.len() + 1 > PTY_BUF_CAPACITY {
                    break;
                }
                self.master_read_buf.push_back(b);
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
        if dst.is_empty() {
            return Ok(0);
        }
        if !self.master_read_buf.is_empty() {
            let n = self.master_read_buf.len().min(dst.len());
            for slot in dst.iter_mut().take(n) {
                *slot = self.master_read_buf.pop_front().unwrap();
            }
            Ok(n)
        } else if slave_hung_up {
            Ok(0)
        } else {
            Err(Errno::EAGAIN)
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
    pts_unpublished: bool,
    slave_open_count: u32,
    slave_ever_opened: bool,
    pending_signals: VecDeque<PtySignalEvent>,
}

/// A single Unix98 master/slave PTY pair protected at `LockLevel::PipeOrSocket` (120).
pub struct Pty {
    id: u64,
    index: u32,
    lock: GlobalLock,
    inner: Mutex<PtyInner>,
    master_wq: Handle<WaitQueue>,
    slave_wq: Handle<WaitQueue>,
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
                pts_unpublished: false,
                slave_open_count: 0,
                slave_ever_opened: false,
                pending_signals: VecDeque::new(),
            }),
            master_wq,
            slave_wq,
        }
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
        if inner.ldisc.master_readable_bytes() > 0 {
            ev |= PollEvents::IN;
        }
        let slave_hup = inner.slave_ever_opened && inner.slave_open_count == 0;
        if slave_hup {
            ev |= PollEvents::HUP;
        } else if inner.ldisc.total_input_bytes() < PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT;
        }
        ev
    }

    pub fn poll_slave(&self) -> PollEvents {
        let _guard = self.lock.read();
        let inner = self.inner.lock().unwrap();
        let mut ev = PollEvents::EMPTY;
        if inner.ldisc.slave_has_readable_data() {
            ev |= PollEvents::IN;
        }
        if !inner.master_open {
            ev |= PollEvents::HUP;
        } else if inner.ldisc.master_readable_bytes() + 2 <= PTY_BUF_CAPACITY {
            ev |= PollEvents::OUT;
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
            let r = inner.ldisc.read_master(dst, slave_hup);
            if matches!(r, Ok(n) if n > 0) && inner.master_open {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::OUT.bits(),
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
        let (res, signals) = {
            let _guard = self.lock.write();
            let mut inner = self.inner.lock().unwrap();
            let (consumed, sigs, echo, slave_in) = inner.ldisc.receive_from_master(self.index, src);
            if !sigs.is_empty() {
                Self::record_signals(&mut inner, &sigs);
            }
            if echo {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::IN.bits(),
                    thread,
                    &mut deferred,
                );
            }
            if slave_in && inner.ldisc.slave_should_wake_readers() {
                let _ = tasks.wait_table().notify(
                    self.slave_wq,
                    PollEvents::IN.bits(),
                    thread,
                    &mut deferred,
                );
            }
            let r = if consumed > 0 {
                Ok(consumed)
            } else {
                Err(Errno::EAGAIN)
            };
            (r, sigs)
        };
        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            epoll.drain_deferred(thread, &mut deferred);
        }
        deliver_signals_unlocked(sink, &signals);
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
            let master_open = inner.master_open;
            let r = inner.ldisc.read_slave(dst, nonblock, master_open);
            if matches!(r, Ok(n) if n > 0) {
                let _ = tasks.wait_table().notify(
                    self.master_wq,
                    PollEvents::OUT.bits(),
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
            if !inner.master_open {
                Err(Errno::EIO)
            } else {
                let consumed = inner.ldisc.transmit_from_slave(src);
                if consumed > 0 {
                    let _ = tasks.wait_table().notify(
                        self.master_wq,
                        PollEvents::IN.bits(),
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
        res
    }
}

fn deliver_signals_unlocked(sink: Option<&Arc<dyn PtySignalSink>>, signals: &[PtySignalEvent]) {
    if signals.is_empty() {
        return;
    }
    assert_eq!(
        held_lock_count(),
        0,
        "PtySignalSink must be invoked with zero kernel locks held (holding {})",
        held_lock_count()
    );
    if let Some(s) = sink {
        for &ev in signals {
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
        let existing: Vec<(u32, u64)> = {
            let ptys = self.ptys.read().unwrap();
            ptys.values()
                .filter_map(|p| {
                    let _g = p.lock.read();
                    if p.inner.lock().unwrap().master_open {
                        Some((p.index, p.id))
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

        for (idx, pty_id) in existing {
            let _ = publish_pts_node(thread, fs, idx, pty_id);
        }
        Ok(())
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
            let mut idx = 0u32;
            while alloc.used_indices.contains(&idx) {
                idx = idx.checked_add(1).ok_or(Errno::ENOSPC)?;
            }
            alloc.used_indices.insert(idx);
            let id = alloc.next_id;
            alloc.next_id += 1;
            (id, idx)
        };

        let pty = Arc::new(Pty::new(id, index, locked, master_wq, slave_wq));
        self.ptys.write().unwrap().insert(id, pty);

        let mounts = self.live_devpts_mounts();
        for fs in mounts {
            let _ = publish_pts_node(thread, &fs, index, id);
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
        let hup_signal = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.master_open = false;
            let _ = self.tasks.wait_table().notify(
                pty.slave_wq,
                (PollEvents::HUP | PollEvents::IN | PollEvents::ERR).bits(),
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
            if fg > 0 && (inner.ldisc.termios().c_cflag & HUPCL) != 0 {
                let ev = PtySignalEvent {
                    pty_index: pty.index,
                    pgrp: fg,
                    signo: SIGHUP,
                };
                Pty::record_signals(&mut inner, &[ev]);
                Some(ev)
            } else {
                None
            }
        };

        // Strictly outside `PipeOrSocket (120)`!
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        if let Some(ev) = hup_signal {
            let sink = self.current_sink();
            deliver_signals_unlocked(sink.as_ref(), &[ev]);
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
        let destroy_now = {
            let _guard = pty.lock.write();
            let mut inner = pty.inner.lock().unwrap();
            inner.slave_open_count = inner.slave_open_count.saturating_sub(1);
            if inner.slave_open_count == 0 {
                let _ = self.tasks.wait_table().notify(
                    pty.master_wq,
                    (PollEvents::HUP | PollEvents::IN).bits(),
                    thread,
                    &mut deferred,
                );
            }
            !inner.master_open && inner.slave_open_count == 0 && inner.pts_unpublished
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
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
                            PollEvents::IN.bits(),
                            thread,
                            &mut deferred,
                        );
                    }
                    Ok(PtyIoctlResult::Ok)
                }
                PtyIoctl::TcSetsF(t) => {
                    inner.ldisc.set_termios(t, true);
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
            }
        };

        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
        let sink = self.current_sink();
        deliver_signals_unlocked(sink.as_ref(), &emitted_signals);
        res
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
) -> Result<(), Errno> {
    let name = index.to_string();
    let spec = CreateInodeSpec::char_dev(
        0o620,
        makedev(UNIX98_PTY_SLAVE_MAJOR, index),
        FileKind::PTY_SLAVE,
        pty_id,
    );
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
        let index = self
            .registry
            .get(ctx.backend_id)
            .map_or(ctx.backend_aux as u32, |p| p.index);
        if let Some(fs) = ctx.fs
            && ctx.inode.is_valid()
            && let Ok(st) = fs.stat_inode(ctx.inode)
        {
            return Ok(st);
        }
        Ok(Stat {
            dev: 0,
            ino: ctx.backend_id,
            mode: S_IFCHR | 0o620,
            nlink: 1,
            uid: 0,
            gid: 0,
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
