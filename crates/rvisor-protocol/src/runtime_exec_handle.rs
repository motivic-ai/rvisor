//! Bounded wire types for managed streaming/background exec handles (`#2894`).

use crate::WireError;
use crate::exec::{MAX_EXEC_OUTPUT_BYTES, RuntimeExec};
use crate::worker::{Cursor, put_str, put_u32, put_u64};

/// Maximum byte payload carried by a single [`RuntimeExecStreamEvent::Chunk`].
pub const MAX_EXEC_STREAM_CHUNK_BYTES: usize = 256 * 1024;

/// Maximum per-stream output ring buffer size accepted in [`RuntimeExecStart::max_output_buffer_bytes`].
pub const MAX_EXEC_BUFFER_BYTES: u32 = 16 * 1024 * 1024;

/// Maximum UTF-8 byte length of an error message in [`RuntimeExecState::Failed`].
pub const MAX_EXEC_ERROR_LEN: usize = 4096;

/// Maximum byte length of optional initial stdin payload in [`RuntimeExecStart::stdin`].
pub const MAX_EXEC_STDIN_BYTES: usize = 1024 * 1024;

/// Output stream identifier for [`RuntimeExecStreamEvent`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RuntimeExecStreamKind {
    Stdout = 0,
    Stderr = 1,
}

impl RuntimeExecStreamKind {
    pub(crate) fn decode(cur: &mut Cursor<'_>, field: &'static str) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Stdout),
            1 => Ok(Self::Stderr),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(v),
            }),
        }
    }
}

/// Request to start a managed guest exec session on the warden control socket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeExecStart {
    pub exec: RuntimeExec,
    pub detached: bool,
    pub stream: bool,
    /// Per-stream output ring buffer limit in bytes; `0` selects the warden default.
    /// When non-zero, must not exceed [`MAX_EXEC_BUFFER_BYTES`].
    pub max_output_buffer_bytes: u32,
    /// Optional initial stdin bytes written to the child process's stdin before closing EOF.
    /// Must not exceed [`MAX_EXEC_STDIN_BYTES`].
    pub stdin: Option<Vec<u8>>,
}

impl RuntimeExecStart {
    /// Validate all bounded fields of this start request.
    pub fn validate(&self) -> Result<(), WireError> {
        self.exec.validate()?;
        if self.max_output_buffer_bytes > MAX_EXEC_BUFFER_BYTES {
            return Err(WireError::InvalidField(
                "exec_start.max_output_buffer_bytes",
            ));
        }
        if let Some(ref stdin) = self.stdin
            && stdin.len() > MAX_EXEC_STDIN_BYTES
        {
            return Err(WireError::InvalidField("exec_start.stdin"));
        }
        Ok(())
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        self.exec.encode(out)?;
        out.push(u8::from(self.detached));
        out.push(u8::from(self.stream));
        put_u32(out, self.max_output_buffer_bytes);
        match &self.stdin {
            None => out.push(0),
            Some(bytes) => {
                out.push(1);
                let len = u32::try_from(bytes.len())
                    .map_err(|_| WireError::InvalidField("exec_start.stdin"))?;
                put_u32(out, len);
                out.extend_from_slice(bytes);
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let exec = RuntimeExec::decode(cur)?;
        let detached = cur.get_bool("exec_start.detached")?;
        let stream = cur.get_bool("exec_start.stream")?;
        let max_output_buffer_bytes = cur.get_u32()?;
        let stdin = match cur.get_u8()? {
            0 => None,
            1 => {
                let len = cur.get_u32()? as usize;
                if len > MAX_EXEC_STDIN_BYTES {
                    return Err(WireError::InvalidField("exec_start.stdin"));
                }
                Some(cur.get_slice(len)?.to_vec())
            }
            v => {
                return Err(WireError::InvalidDiscriminant {
                    field: "exec_start.stdin",
                    value: u64::from(v),
                });
            }
        };
        let req = Self {
            exec,
            detached,
            stream,
            max_output_buffer_bytes,
            stdin,
        };
        req.validate()?;
        Ok(req)
    }
}

/// Lifecycle state of a managed guest exec session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeExecState {
    Running {
        pid: u32,
    },
    Exited {
        exit_code: i32,
        /// Optional POSIX signal number in `1..=64`.
        signal: Option<i32>,
    },
    Failed {
        code: i32,
        message: String,
    },
}

impl RuntimeExecState {
    /// Validate bounded fields of this exec state.
    pub fn validate(&self) -> Result<(), WireError> {
        match self {
            Self::Running { .. } => Ok(()),
            Self::Exited { signal, .. } => {
                if let Some(sig) = signal
                    && !(1..=64).contains(sig)
                {
                    return Err(WireError::InvalidField("exec_state.signal"));
                }
                Ok(())
            }
            Self::Failed { message, .. } => {
                if message.len() > MAX_EXEC_ERROR_LEN {
                    return Err(WireError::InvalidField("exec_state.message"));
                }
                Ok(())
            }
        }
    }

    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        match self {
            Self::Running { pid } => {
                out.push(0);
                put_u32(out, *pid);
            }
            Self::Exited { exit_code, signal } => {
                out.push(1);
                out.extend_from_slice(&exit_code.to_le_bytes());
                out.push(signal.map_or(0, |s| s as u8));
            }
            Self::Failed { code, message } => {
                out.push(2);
                out.extend_from_slice(&code.to_le_bytes());
                put_str(out, message)?;
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Running {
                pid: cur.get_u32()?,
            }),
            1 => {
                let exit_code = i32::from_le_bytes(cur.get_array::<4>()?);
                let signal = match cur.get_u8()? {
                    0 => None,
                    s @ 1..=64 => Some(i32::from(s)),
                    _ => return Err(WireError::InvalidField("exec_state.signal")),
                };
                Ok(Self::Exited { exit_code, signal })
            }
            2 => {
                let code = i32::from_le_bytes(cur.get_array::<4>()?);
                let len = cur.get_u16()? as usize;
                if len > MAX_EXEC_ERROR_LEN {
                    return Err(WireError::InvalidField("exec_state.message"));
                }
                let message = std::str::from_utf8(cur.get_slice(len)?)
                    .map(ToOwned::to_owned)
                    .map_err(|_| WireError::InvalidField("exec_state.message"))?;
                Ok(Self::Failed { code, message })
            }
            v => Err(WireError::InvalidDiscriminant {
                field: "exec_state",
                value: u64::from(v),
            }),
        }
    }
}

/// Snapshot of a managed exec session's state and buffered output counters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeExecStatus {
    pub exec_id: u64,
    pub state: RuntimeExecState,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_dropped_bytes: u64,
    pub stderr_dropped_bytes: u64,
}

impl RuntimeExecStatus {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        put_u64(out, self.exec_id);
        self.state.encode(out)?;
        put_u64(out, self.stdout_bytes);
        put_u64(out, self.stderr_bytes);
        put_u64(out, self.stdout_dropped_bytes);
        put_u64(out, self.stderr_dropped_bytes);
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        Ok(Self {
            exec_id: cur.get_u64()?,
            state: RuntimeExecState::decode(cur)?,
            stdout_bytes: cur.get_u64()?,
            stderr_bytes: cur.get_u64()?,
            stdout_dropped_bytes: cur.get_u64()?,
            stderr_dropped_bytes: cur.get_u64()?,
        })
    }
}

/// Bounded slice of buffered stdout/stderr returned in reply to `ExecOutput`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeExecOutputSlice {
    pub exec_id: u64,
    pub stdout: Vec<u8>,
    pub stdout_offset: u64,
    pub stdout_next_offset: u64,
    pub stderr: Vec<u8>,
    pub stderr_offset: u64,
    pub stderr_next_offset: u64,
    pub done: bool,
}

impl RuntimeExecOutputSlice {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        if self.stdout.len() > MAX_EXEC_OUTPUT_BYTES {
            return Err(WireError::InvalidField("exec_output_slice.stdout"));
        }
        if self.stderr.len() > MAX_EXEC_OUTPUT_BYTES {
            return Err(WireError::InvalidField("exec_output_slice.stderr"));
        }
        put_u64(out, self.exec_id);
        put_u32(out, self.stdout.len() as u32);
        out.extend_from_slice(&self.stdout);
        put_u64(out, self.stdout_offset);
        put_u64(out, self.stdout_next_offset);
        put_u32(out, self.stderr.len() as u32);
        out.extend_from_slice(&self.stderr);
        put_u64(out, self.stderr_offset);
        put_u64(out, self.stderr_next_offset);
        out.push(u8::from(self.done));
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let exec_id = cur.get_u64()?;
        let stdout_len = cur.get_u32()? as usize;
        if stdout_len > MAX_EXEC_OUTPUT_BYTES {
            return Err(WireError::InvalidField("exec_output_slice.stdout"));
        }
        let stdout = cur.get_slice(stdout_len)?.to_vec();
        let stdout_offset = cur.get_u64()?;
        let stdout_next_offset = cur.get_u64()?;
        let stderr_len = cur.get_u32()? as usize;
        if stderr_len > MAX_EXEC_OUTPUT_BYTES {
            return Err(WireError::InvalidField("exec_output_slice.stderr"));
        }
        let stderr = cur.get_slice(stderr_len)?.to_vec();
        let stderr_offset = cur.get_u64()?;
        let stderr_next_offset = cur.get_u64()?;
        let done = cur.get_bool("exec_output_slice.done")?;
        Ok(Self {
            exec_id,
            stdout,
            stdout_offset,
            stdout_next_offset,
            stderr,
            stderr_offset,
            stderr_next_offset,
            done,
        })
    }
}

/// Server-to-client streaming event for a subscribed managed exec session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeExecStreamEvent {
    Chunk {
        exec_id: u64,
        stream: RuntimeExecStreamKind,
        offset: u64,
        data: Vec<u8>,
    },
    Truncated {
        exec_id: u64,
        stream: RuntimeExecStreamKind,
        dropped_until: u64,
    },
    Done {
        exec_id: u64,
        state: RuntimeExecState,
    },
}

impl RuntimeExecStreamEvent {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match self {
            Self::Chunk {
                exec_id,
                stream,
                offset,
                data,
            } => {
                if data.len() > MAX_EXEC_STREAM_CHUNK_BYTES {
                    return Err(WireError::InvalidField("exec_stream_event.data"));
                }
                out.push(0);
                put_u64(out, *exec_id);
                out.push(*stream as u8);
                put_u64(out, *offset);
                put_u32(out, data.len() as u32);
                out.extend_from_slice(data);
            }
            Self::Truncated {
                exec_id,
                stream,
                dropped_until,
            } => {
                out.push(1);
                put_u64(out, *exec_id);
                out.push(*stream as u8);
                put_u64(out, *dropped_until);
            }
            Self::Done { exec_id, state } => {
                out.push(2);
                put_u64(out, *exec_id);
                state.encode(out)?;
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => {
                let exec_id = cur.get_u64()?;
                let stream = RuntimeExecStreamKind::decode(cur, "exec_stream_event.stream")?;
                let offset = cur.get_u64()?;
                let len = cur.get_u32()? as usize;
                if len > MAX_EXEC_STREAM_CHUNK_BYTES {
                    return Err(WireError::InvalidField("exec_stream_event.data"));
                }
                let data = cur.get_slice(len)?.to_vec();
                Ok(Self::Chunk {
                    exec_id,
                    stream,
                    offset,
                    data,
                })
            }
            1 => Ok(Self::Truncated {
                exec_id: cur.get_u64()?,
                stream: RuntimeExecStreamKind::decode(cur, "exec_stream_event.stream")?,
                dropped_until: cur.get_u64()?,
            }),
            2 => Ok(Self::Done {
                exec_id: cur.get_u64()?,
                state: RuntimeExecState::decode(cur)?,
            }),
            v => Err(WireError::InvalidDiscriminant {
                field: "exec_stream_event",
                value: u64::from(v),
            }),
        }
    }
}

#[cfg(test)]
#[path = "runtime_exec_handle_test.rs"]
mod tests;
