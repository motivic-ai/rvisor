use rvisor_infra_data::{DataError, DataLog, LocalWalDataLog};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

#[allow(dead_code)]
#[derive(PartialEq)]
pub(super) enum LogPause {
    Append(u8),
    /// After a record of this command has committed and before its writer applies it.
    Appended(u8),
    /// After a group commit has synced and before the writer that waited for it applies.
    Synced,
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
    /// Last command appended by a thread, paused on the thread's next `is_replicated()` check
    /// (after the service has released the job's ordering lock and before it finishes apply).
    appended_by: std::sync::Mutex<Option<(u8, thread::ThreadId)>>,
}

#[allow(dead_code)]
impl PauseOnWalCmdLog {
    pub(super) fn new() -> Self {
        Self::on(LocalWalDataLog::in_memory())
    }

    pub(super) fn on(inner: LocalWalDataLog) -> Self {
        Self {
            inner,
            snapshot: Default::default(),
            fail_replay: AtomicBool::new(false),
            state: std::sync::Mutex::new(PauseOnWalCmdState {
                pause_at: None,
                paused: false,
                released: false,
            }),
            cv: std::sync::Condvar::new(),
            appended_by: Default::default(),
        }
    }

    pub(super) fn arm(&self, cmd: u8) {
        self.arm_at(LogPause::Append(cmd));
    }

    pub(super) fn arm_at(&self, at: LogPause) {
        let mut g = self.state.lock().unwrap();
        g.pause_at = Some(at);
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
    pub(super) fn pause(&self, at: LogPause) -> Result<(), DataError> {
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
        let index = self.inner.append(payload)?;
        if let Some(&cmd) = payload.first() {
            *self.appended_by.lock().unwrap() = Some((cmd, thread::current().id()));
        }
        Ok(index)
    }

    fn is_replicated(&self) -> bool {
        let appended = self
            .appended_by
            .lock()
            .unwrap()
            .take_if(|(_, by)| *by == thread::current().id());
        if let Some((cmd, _)) = appended {
            assert!(
                self.pause(LogPause::Appended(cmd)).is_ok(),
                "test did not release log"
            );
        }
        false
    }

    fn append_enqueue(&self, payload: &[u8]) -> Result<(u64, u64), DataError> {
        if let Some(&cmd) = payload.first() {
            self.pause(LogPause::Append(cmd))?;
        }
        self.inner.append_enqueue(payload)
    }

    fn wait_synced(&self, sync_token: u64) -> Result<(), DataError> {
        self.inner.wait_synced(sync_token)?;
        self.pause(LogPause::Synced)?;
        Ok(())
    }

    fn synced_token(&self) -> Option<u64> {
        self.inner.synced_token()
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
