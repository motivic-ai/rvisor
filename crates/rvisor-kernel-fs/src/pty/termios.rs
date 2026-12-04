//! Standard Linux `asm-generic` Termios, Winsize, PTY ioctl constants, and signal/ioctl types.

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

/// Typed result returned by [`crate::pty::PtyRegistry::ioctl_typed`] / [`crate::Vfs::pty_ioctl`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PtyIoctlResult {
    Ok,
    Termios(Termios),
    Winsize(Winsize),
    U32(u32),
    I32(i32),
}
