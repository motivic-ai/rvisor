//! Test-only / `test-hooks`-gated scripted callee and fault-injection helpers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use crate::checkpoint_caller::{CheckpointOp, CudaCheckpointCallee};
use crate::cuda_checkpoint::{CuCheckpointState, CudaCheckpointError, validate_pid};

#[cfg(test)]
type UuidPair = ([u8; 16], [u8; 16]);
#[cfg(test)]
type RecordedRemap = (i32, Vec<UuidPair>);

#[cfg(feature = "test-hooks")]
pub(super) fn parse_op(s: &str) -> Result<CheckpointOp, String> {
    match s {
        "get-state" => Ok(CheckpointOp::GetState),
        "get-restore-tid" => Ok(CheckpointOp::GetRestoreThreadId),
        "lock" => Ok(CheckpointOp::Lock),
        "checkpoint" => Ok(CheckpointOp::Checkpoint),
        "restore" => Ok(CheckpointOp::Restore),
        "unlock" => Ok(CheckpointOp::Unlock),
        other => Err(format!("unknown --exit-on-op value `{other}`")),
    }
}

pub struct ScriptedCallee {
    pub states: BTreeMap<i32, CuCheckpointState>,
    pub timeout_pid: Option<i32>,
    pub exit_on_op: Option<CheckpointOp>,
    pub record_file: Option<PathBuf>,
    #[cfg(test)]
    pub(super) record_remaps: bool,
    #[cfg(test)]
    pub(super) recorded_remaps: Vec<RecordedRemap>,
    #[cfg(test)]
    pub(super) hooks: super::tests::TestHooks,
}

impl ScriptedCallee {
    pub fn new(
        timeout_pid: Option<i32>,
        exit_on_op: Option<CheckpointOp>,
        record_file: Option<PathBuf>,
    ) -> Self {
        Self {
            states: BTreeMap::new(),
            timeout_pid,
            exit_on_op,
            record_file,
            #[cfg(test)]
            record_remaps: false,
            #[cfg(test)]
            recorded_remaps: Vec::new(),
            #[cfg(test)]
            hooks: super::tests::TestHooks::default(),
        }
    }

    fn on_op(&mut self, op: CheckpointOp, pid: i32) {
        #[cfg(test)]
        self.hooks.on_op(op, pid);
        if self.exit_on_op == Some(op) {
            std::process::exit(2);
        }
        let _ = pid;
    }

    pub fn current_state(&self, pid: i32) -> CuCheckpointState {
        self.states
            .get(&pid)
            .copied()
            .unwrap_or(CuCheckpointState::Running)
    }
}

impl CudaCheckpointCallee for ScriptedCallee {
    fn get_state(&mut self, pid: i32) -> Result<CuCheckpointState, CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::GetState, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.get_state_errors.get(&pid) {
            return Err(err.clone());
        }
        Ok(self.current_state(pid))
    }

    fn get_restore_tid(&mut self, pid: i32) -> Result<Option<u32>, CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::GetRestoreThreadId, pid);
        Ok(Some((pid as u32).saturating_add(10_000).max(1)))
    }

    fn lock(&mut self, pid: i32, _timeout_ms: u32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::Lock, pid);
        if self.timeout_pid == Some(pid) {
            return Err(CudaCheckpointError::Timeout);
        }
        #[cfg(test)]
        if let Some(err) = self.hooks.lock_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Running {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn checkpoint(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::Checkpoint, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.checkpoint_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.insert(pid, CuCheckpointState::Checkpointed);
        Ok(())
    }

    fn restore(
        &mut self,
        pid: i32,
        uuid_pairs: &[([u8; 16], [u8; 16])],
    ) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::Restore, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.restore_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Checkpointed {
            return Err(CudaCheckpointError::InvalidState);
        }
        #[cfg(test)]
        if self.record_remaps {
            self.recorded_remaps.push((pid, uuid_pairs.to_vec()));
        }
        if let Some(path) = &self.record_file
            && let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path)
        {
            let pairs: Vec<String> = uuid_pairs
                .iter()
                .map(|(old, new)| format!("{}={}", hex_bytes(old), hex_bytes(new)))
                .collect();
            let _ = writeln!(f, "restore {pid} {}", pairs.join(","));
        }
        self.states.insert(pid, CuCheckpointState::Locked);
        Ok(())
    }

    fn unlock(&mut self, pid: i32) -> Result<(), CudaCheckpointError> {
        validate_pid(pid)?;
        self.on_op(CheckpointOp::Unlock, pid);
        #[cfg(test)]
        if let Some(err) = self.hooks.unlock_errors.get(&pid) {
            return Err(err.clone());
        }
        if self.current_state(pid) != CuCheckpointState::Locked {
            return Err(CudaCheckpointError::InvalidState);
        }
        self.states.remove(&pid);
        Ok(())
    }
}

fn hex_bytes(bytes: &[u8; 16]) -> String {
    let mut s = String::with_capacity(32);
    for b in bytes {
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}
