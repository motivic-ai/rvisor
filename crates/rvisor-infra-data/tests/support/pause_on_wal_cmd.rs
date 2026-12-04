use rvisor_infra_data::{DataError, DataLog, LocalWalDataLog};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(PartialEq)]
pub(super) enum LogPause {
    Append(u8),
    Replay,
}

pub(super) struct PauseOnWalCmdState {
    pub(super) pause_at: Option<LogPause>,
    paused: bool,
    released: bool,
}

pub(super) struct PauseOnWalCmdLog {
    inner: LocalWalDataLog,
    pub(super) snapshot: std::sync::Mutex<Option<(u64, Vec<u8>)>>,
    pub(super) fail_replay: AtomicBool,
    pub(super) state: std::sync::Mutex<PauseOnWalCmdState>,
    cv: std::sync::Condvar,
}

impl PauseOnWalCmdLog {
    pub(super) fn new() -> Self {
        Self {
            inner: LocalWalDataLog::in_memory(),
            snapshot: Default::default(),
            fail_replay: AtomicBool::new(false),
            state: std::sync::Mutex::new(PauseOnWalCmdState {
                pause_at: None,
                paused: false,
                released: false,
            }),
            cv: std::sync::Condvar::new(),
        }
    }

    pub(super) fn arm(&self, cmd: u8) {
        let mut g = self.state.lock().unwrap();
        g.pause_at = Some(LogPause::Append(cmd));
        g.paused = false;
        g.released = false;
    }

    pub(super) fn wait_until_paused(&self, timeout: Duration) {
        let g = self.state.lock().unwrap();
        let (g, _) = self
            .cv
            .wait_timeout_while(g, timeout, |g| !g.paused)
            .unwrap();
        let paused = g.paused;
        drop(g);
        assert!(paused, "timed out waiting for WAL append pause");
    }

    pub(super) fn release(&self) {
        let mut g = self.state.lock().unwrap();
        g.released = true;
        self.cv.notify_all();
    }
    fn pause(&self, at: LogPause) -> Result<(), DataError> {
        let mut g = self.state.lock().unwrap();
        if g.pause_at == Some(at) {
            g.pause_at = None;
            g.paused = true;
            self.cv.notify_all();
            let (g, _) = self
                .cv
                .wait_timeout_while(g, Duration::from_secs(10), |g| !g.released)
                .unwrap();
            if !g.released {
                return Err(DataError::Io("test did not release log".into()));
            }
        }
        Ok(())
    }
}

impl DataLog for PauseOnWalCmdLog {
    fn append(&self, payload: &[u8]) -> Result<u64, DataError> {
        if let Some(&cmd) = payload.first() {
            self.pause(LogPause::Append(cmd))?;
        }
        self.inner.append(payload)
    }

    fn append_batch(&self, payloads: &[Vec<u8>]) -> Result<Vec<u64>, DataError> {
        self.inner.append_batch(payloads)
    }

    fn replay_from(
        &self,
        from_index: u64,
    ) -> Result<Vec<rvisor_infra_data::DataLogEntry>, DataError> {
        if self.fail_replay.swap(false, Ordering::Relaxed) {
            return Err(DataError::Io("injected replay failure".into()));
        }
        self.pause(LogPause::Replay)?;
        self.inner.replay_from(from_index)
    }

    fn state_snapshot(&self) -> Result<Option<(u64, Vec<u8>)>, DataError> {
        Ok(self.snapshot.lock().unwrap().clone())
    }

    fn leader_term(&self) -> rvisor_protocol::LeaderTerm {
        self.inner.leader_term()
    }

    fn advance_leader_term(
        &self,
        term: rvisor_protocol::LeaderTerm,
    ) -> Result<rvisor_protocol::LeaderTerm, DataError> {
        self.inner.advance_leader_term(term)
    }

    fn last_index(&self) -> u64 {
        self.inner.last_index()
    }

    fn compact_up_to(&self, up_to_index: u64) -> Result<(), DataError> {
        self.inner.compact_up_to(up_to_index)
    }

    fn flush(&self) -> Result<(), DataError> {
        self.inner.flush()
    }
}
