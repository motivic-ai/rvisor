//! What the agent does to its guest around a pause: flush before it, and take the host's news
//! after it.

use std::fs;
use std::io;
use std::path::Path;

use rustix::time::{ClockId, Timespec, clock_settime};
use rvisor_protocol::LifecycleEvent;

/// The two things the agent does to the guest it runs in. [`LinuxGuest`] does them for real.
pub trait Guest: Sync {
    /// Write out what the guest has buffered for its disks. Returns when it is on them.
    fn flush(&self);

    /// Set the guest's wall clock to the host's, in nanoseconds since the Unix epoch.
    fn set_wall_clock(&self, unix_ns: u64) -> io::Result<()>;
}

/// The guest the agent runs in: `sync(2)` and `clock_settime(2)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxGuest;

impl Guest for LinuxGuest {
    fn flush(&self) {
        rustix::fs::sync();
    }

    fn set_wall_clock(&self, unix_ns: u64) -> io::Result<()> {
        let at = Timespec {
            tv_sec: (unix_ns / 1_000_000_000) as i64,
            tv_nsec: (unix_ns % 1_000_000_000) as _,
        };
        Ok(clock_settime(ClockId::Realtime, at)?)
    }
}

/// The restores the host has announced, kept for the guest's programs in the format of the
/// warden's `events` file. A machine that runs on after a snapshot was not restored and is
/// not counted.
#[derive(Clone, Copy, Default)]
pub(super) struct Counters {
    resumed: u64,
    cloned: u64,
}

impl Counters {
    /// Count `event`. On an error nothing is counted, so the host may announce it again.
    pub(super) fn record(&mut self, event: LifecycleEvent, path: Option<&Path>) -> io::Result<()> {
        let mut next = *self;
        match event {
            LifecycleEvent::Resumed => next.resumed += 1,
            LifecycleEvent::Cloned => next.cloned += 1,
            LifecycleEvent::Continued => return Ok(()),
        }
        if let Some(path) = path {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            // A reader sees the old counters or the new ones, never half a file.
            let tmp = path.with_extension("tmp");
            fs::write(
                &tmp,
                format!("cloned {}\nresumed {}\n", next.cloned, next.resumed),
            )?;
            fs::rename(&tmp, path)?;
        }
        *self = next;
        Ok(())
    }
}
