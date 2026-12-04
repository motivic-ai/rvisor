//! Unix98 PTYs (`/dev/ptmx` + dynamic `/dev/pts/<n>` `devpts`), Linux `Termios` / `Winsize`,
//! and POSIX `LineDiscipline` protected at [`rvisor_kernel_core::LockLevel::PipeOrSocket`] (120).
//!
//! # Lock Order Safety
//! - `LineDiscipline` and PTY buffers are protected at `LockLevel::PipeOrSocket` (120).
//! - Wait-queue notifications run at `LockLevel::WaitQueue` (150) (`120 < 150`), deferring
//!   `epoll` wakeups onto `DeferredList` and draining strictly with `held_lock_count() == 0`.
//! - `ISIG` (`SIGINT`, `SIGQUIT`, `SIGTSTP`), `TIOCSWINSZ` (`SIGWINCH`), and hangup (`SIGHUP`)
//!   signal events are delivered to [`PtySignalSink`] callbacks strictly OUTSIDE
//!   `LockLevel::PipeOrSocket` (`held_lock_count() == 0`) so callbacks may acquire
//!   `LockLevel::ThreadGroupSignal` (80) without lock-order inversion.

mod ioctl;
mod ldisc;
mod ops;
mod pair;
mod registry;
mod termios;

pub(crate) use ldisc::CapturedSlaveRecord;
pub use ldisc::LineDiscipline;
pub use ops::{PtyMasterFileOps, PtySlaveFileOps};
pub(crate) use pair::CapturedPtyState;
pub use pair::Pty;
pub use registry::{DevPtsFs, PtyRegistry};
pub(crate) use termios::MAX_PENDING_SIGNAL_EVENTS;
pub use termios::{
    B38400, CREAD, CS8, ECHO, ECHOCTL, ECHOE, ECHOK, ECHOKE, ECHONL, FIONREAD, HUPCL, ICANON,
    ICRNL, IEXTEN, IGNCR, INLCR, ISIG, IUTF8, IXOFF, IXON, NCCS, NOFLSH, OCRNL, ONLCR, ONLRET,
    ONOCR, OPOST, PTY_BUF_CAPACITY, PTY_CANON_LINE_MAX, PTY_MODEM_BITS, PtyIoctl, PtyIoctlResult,
    PtySignalEvent, PtySignalSink, TCFLSH, TCGETS, TCGETS2, TCSBRK, TCSBRKP, TCSETS, TCSETS2,
    TCSETSF, TCSETSF2, TCSETSW, TCSETSW2, TCXONC, TIOCEXCL, TIOCGETD, TIOCGPGRP, TIOCGPKT,
    TIOCGPTLCK, TIOCGPTN, TIOCGPTPEER, TIOCGSID, TIOCGWINSZ, TIOCM_CAR, TIOCM_CTS, TIOCM_DSR,
    TIOCM_DTR, TIOCM_LE, TIOCM_RTS, TIOCMGET, TIOCNOTTY, TIOCNXCL, TIOCOUTQ, TIOCPKT, TIOCPKT_DATA,
    TIOCPKT_FLUSHREAD, TIOCPKT_FLUSHWRITE, TIOCSCTTY, TIOCSPGRP, TIOCSPTLCK, TIOCSTI, TIOCSWINSZ,
    TIOCVHANGUP, TOSTOP, Termios, UNIX98_PTY_SLAVE_MAJOR, VDISCARD, VEOF, VEOL, VEOL2, VERASE,
    VINTR, VKILL, VLNEXT, VMIN, VQUIT, VREPRINT, VSTART, VSTOP, VSUSP, VSWTC, VTIME, VWERASE,
    Winsize,
};
