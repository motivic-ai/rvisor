//! Plain read-write sandbox lifetime attribute (`/run/rvisor/lifetime`, `0o600`).

use std::io::Write;
use std::sync::{Arc, Mutex};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{AttrContext, AttrOps, AttrReadMode};

use crate::context::require_root;

/// Sandbox lifetime / TTL value exposed at `/run/rvisor/lifetime`.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum Lifetime {
    /// Finite lifetime in seconds (formatted as `<secs>\n`, e.g. `"3600\n"`).
    Seconds(u64),
    /// Unbounded lifetime (formatted as `"max\n"`).
    #[default]
    Max,
}

impl Lifetime {
    /// Parse a `/run/rvisor/lifetime` write payload, rejecting malformed syntax with `EINVAL`.
    pub fn parse(data: &[u8]) -> Result<Self, Errno> {
        let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
        if text.contains('\0') {
            return Err(Errno::EINVAL);
        }
        // Strip at most one trailing `\n` (or `\r\n`), rejecting any embedded newlines or controls.
        let stripped = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        if stripped.is_empty() || stripped.chars().any(|c| c.is_control()) {
            return Err(Errno::EINVAL);
        }
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_ascii_whitespace()) {
            return Err(Errno::EINVAL);
        }
        if trimmed == "max" {
            return Ok(Self::Max);
        }
        let secs = trimmed.parse::<u64>().map_err(|_| Errno::EINVAL)?;
        Ok(Self::Seconds(secs))
    }

    /// Format this lifetime with a trailing newline.
    pub fn write_wire(self, out: &mut Vec<u8>) {
        match self {
            Self::Seconds(secs) => {
                let _ = writeln!(out, "{secs}");
            }
            Self::Max => {
                let _ = writeln!(out, "max");
            }
        }
    }
}

/// Shared state backing `/run/rvisor/lifetime`.
pub(crate) struct LifetimeState {
    value: Mutex<Lifetime>,
}

impl LifetimeState {
    pub(crate) fn new(initial: Lifetime) -> Arc<Self> {
        Arc::new(Self {
            value: Mutex::new(initial),
        })
    }

    pub(crate) fn get(&self) -> Lifetime {
        *self.value.lock().unwrap()
    }

    pub(crate) fn set(&self, value: Lifetime) {
        *self.value.lock().unwrap() = value;
    }
}

/// `AttrOps` implementation for `/run/rvisor/lifetime` (`0o600`, root-only).
pub(crate) struct LifetimeAttr {
    state: Arc<LifetimeState>,
}

impl LifetimeAttr {
    pub(crate) fn new(state: Arc<LifetimeState>) -> Arc<Self> {
        Arc::new(Self { state })
    }
}

impl AttrOps for LifetimeAttr {
    fn mode(&self) -> u32 {
        0o600
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn on_open(&self, ctx: &AttrContext) -> Result<(), Errno> {
        require_root(ctx)
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        require_root(ctx)?;
        self.state.get().write_wire(out);
        Ok(())
    }

    fn store(&self, ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        require_root(ctx)?;
        let parsed = Lifetime::parse(data)?;
        self.state.set(parsed);
        Ok(data.len())
    }
}
