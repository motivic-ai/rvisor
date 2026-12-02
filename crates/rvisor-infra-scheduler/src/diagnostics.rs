//! Best-effort diagnostics for slow operations on the lease renewal path.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::{fmt, io};

pub(crate) const CAPACITY: usize = 256;

#[derive(Clone)]
pub(crate) struct Diagnostics {
    tx: mpsc::SyncSender<Option<String>>,
    pub(crate) dropped: Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) before_send: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Diagnostics {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Option<String>>) {
        let (tx, rx) = mpsc::sync_channel(CAPACITY);
        (
            Self {
                tx,
                dropped: Arc::default(),
                #[cfg(test)]
                before_send: None,
            },
            rx,
        )
    }

    pub(crate) fn send(&self, line: String) {
        #[cfg(test)]
        if let Some(check) = &self.before_send {
            check();
        }
        if let Err(mpsc::TrySendError::Full(_)) = self.tx.try_send(Some(line)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn stop(&self) {
        let _ = self.tx.send(None);
    }
}

pub(crate) fn write_lines(
    rx: mpsc::Receiver<Option<String>>,
    dropped: &AtomicU64,
    mut write: impl FnMut(fmt::Arguments<'_>) -> io::Result<()>,
) {
    while let Ok(Some(line)) = rx.recv() {
        let count = dropped.swap(0, Ordering::Relaxed);
        if count == 0 {
            let _ = write(format_args!("{line}\n"));
        } else if write(format_args!("[{count} diagnostic lines dropped] {line}\n")).is_err() {
            dropped.fetch_add(count, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn renewal_stall_failed_write_preserves_drops_for_next_line() {
        let (diagnostics, rx) = Diagnostics::channel();
        diagnostics.dropped.store(2, Ordering::Relaxed);
        for line in ["first", "next", "last"] {
            diagnostics.send(line.into());
        }
        diagnostics.stop();
        let mut attempts = Vec::new();
        write_lines(rx, &diagnostics.dropped, |line| {
            attempts.push(line.to_string());
            if attempts.len() == 1 {
                Err(io::Error::other("sink failed"))
            } else {
                Ok(())
            }
        });
        assert_eq!(
            attempts,
            [
                "[2 diagnostic lines dropped] first\n",
                "[2 diagnostic lines dropped] next\n",
                "last\n",
            ]
        );
    }

    #[test]
    fn renewal_stall_drops_reported_once() {
        let (diagnostics, rx) = Diagnostics::channel();
        for _ in 0..CAPACITY {
            diagnostics.send("queued".into());
        }
        diagnostics.send("lost".into());
        diagnostics.send("lost".into());
        for _ in 0..CAPACITY {
            assert_eq!(rx.try_recv().unwrap().as_deref(), Some("queued"));
        }
        diagnostics.send("next".into());
        diagnostics.send("last".into());
        drop(diagnostics.tx);
        let mut output = Vec::new();
        write_lines(rx, &diagnostics.dropped, |line| output.write_fmt(line));
        let text = String::from_utf8(output).unwrap();
        assert_eq!(text, "[2 diagnostic lines dropped] next\nlast\n");
    }
}
