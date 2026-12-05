//! Bounded guest exec messages shared by the API, worker, and warden.
use crate::peer_auth::PeerAuth;
use crate::worker::{Cursor, put_str, put_u16, put_u32, put_u64};
use crate::{JobId, LeaderTerm, LeaseTerm, PlacementEpoch, RequestId, WireError};

pub const MAX_EXEC_OUTPUT_BYTES: usize = 1024 * 1024;
pub const MAX_EXEC_ENTRIES: usize = 4096;
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 60_000;
pub const MAX_EXEC_TIMEOUT_MS: u64 = 3_600_000;
pub const EXEC_REQUEST_WINDOW_MS: u64 = 60_000;
const MAX_INPUT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeExec {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub workdir: Option<String>,
    pub timeout_ms: u64,
}

impl RuntimeExec {
    pub fn validate(&self) -> Result<(), WireError> {
        if self.argv.is_empty()
            || self.argv[0].is_empty()
            || self.argv.len() > MAX_EXEC_ENTRIES
            || self.env.len() > MAX_EXEC_ENTRIES
            || self
                .env
                .iter()
                .any(|(k, _)| k.is_empty() || k.contains('='))
            || !(1..=MAX_EXEC_TIMEOUT_MS).contains(&self.timeout_ms)
            || self.workdir.as_deref() == Some("")
        {
            return Err(WireError::InvalidField("exec arguments"));
        }
        let mut bytes = 0;
        for s in self
            .argv
            .iter()
            .chain(self.env.iter().flat_map(|(k, v)| [k, v]))
            .chain(self.workdir.iter())
        {
            if s.len() > u16::MAX as usize || s.contains('\0') {
                return Err(WireError::InvalidField("exec string"));
            }
            bytes += 2 + s.len();
            if bytes > MAX_INPUT_BYTES {
                return Err(WireError::InvalidField("exec argument bytes"));
            }
        }
        Ok(())
    }
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        self.validate()?;
        put_u16(out, self.argv.len() as u16);
        for arg in &self.argv {
            put_str(out, arg)?;
        }
        put_u16(out, self.env.len() as u16);
        for (k, v) in &self.env {
            put_str(out, k)?;
            put_str(out, v)?;
        }
        put_str(out, self.workdir.as_deref().unwrap_or(""))?;
        put_u64(out, self.timeout_ms);
        Ok(())
    }
    pub(crate) fn decode(c: &mut Cursor<'_>) -> Result<Self, WireError> {
        if c.remaining() > MAX_INPUT_BYTES + crate::runtime_exec_handle::MAX_EXEC_STDIN_BYTES + 128
        {
            return Err(WireError::InvalidField("exec argument bytes"));
        }
        let argc = usize::from(c.get_u16()?);
        if argc == 0 || argc > MAX_EXEC_ENTRIES {
            return Err(WireError::InvalidField("exec argc"));
        }
        let argv = (0..argc)
            .map(|_| c.get_str("exec argv"))
            .collect::<Result<Vec<_>, _>>()?;
        let envc = usize::from(c.get_u16()?);
        if envc > MAX_EXEC_ENTRIES {
            return Err(WireError::InvalidField("exec environment"));
        }
        let env = (0..envc)
            .map(|_| Ok((c.get_str("exec env key")?, c.get_str("exec env value")?)))
            .collect::<Result<Vec<_>, WireError>>()?;
        let dir = c.get_str("exec workdir")?;
        let timeout_ms = c.get_u64()?;
        let req = Self {
            argv,
            env,
            workdir: (!dir.is_empty()).then_some(dir),
            timeout_ms,
        };
        req.validate()?;
        Ok(req)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeExecResult {
    Exited {
        exit_code: i32,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Failed {
        code: i32,
        message: String,
    },
}
impl RuntimeExecResult {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match self {
            Self::Exited {
                exit_code,
                stdout,
                stderr,
            } => {
                out.push(0);
                put_u32(out, *exit_code as u32);
                for s in [stdout, stderr] {
                    if s.len() > MAX_EXEC_OUTPUT_BYTES {
                        return Err(WireError::InvalidField("exec output length"));
                    }
                    put_u32(out, s.len() as u32);
                    out.extend_from_slice(s);
                }
            }
            Self::Failed { code, message } => {
                out.push(1);
                put_u32(out, *code as u32);
                put_str(out, message)?;
            }
        }
        Ok(())
    }
    pub(crate) fn decode(c: &mut Cursor<'_>) -> Result<Self, WireError> {
        let tag = c.get_u8()?;
        let code = c.get_u32()? as i32;
        match tag {
            0 => {
                let mut output = || {
                    let n = c.get_u32()? as usize;
                    if n > MAX_EXEC_OUTPUT_BYTES {
                        return Err(WireError::InvalidField("exec output length"));
                    }
                    Ok(c.get_slice(n)?.to_vec())
                };
                Ok(Self::Exited {
                    exit_code: code,
                    stdout: output()?,
                    stderr: output()?,
                })
            }
            1 => Ok(Self::Failed {
                code,
                message: c.get_str("exec error")?,
            }),
            _ => Err(WireError::InvalidField("exec result")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerExecRequest {
    pub leader_term: LeaderTerm,
    pub lease_term: LeaseTerm,
    pub job_id: JobId,
    pub epoch: PlacementEpoch,
    pub request_id: RequestId,
    pub issued_unix_ms: u64,
    pub exec: RuntimeExec,
    pub auth: PeerAuth,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerExecResponse {
    pub job_id: JobId,
    pub result: RuntimeExecResult,
}
