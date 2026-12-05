//! Wave 4 non-breaking `FsDiff` control-loop request seam.
//!
//! Delivered on a dedicated channel on [`super::WardenControlServer`] /
//! [`super::ControlHandle`] so [`super::ControlCommand`] stays backwards-compatible
//! for non-warden consumers (such as `rvisor-vivid`).

use std::sync::mpsc;

/// Request parameters for a Wave 4 host-side `FsDiff` control-loop operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Wave4FsDiffRequest {
    pub include_patch: bool,
    pub max_patch_bytes: usize,
    pub max_file_bytes: usize,
    pub exclude_scaffold_dirs: bool,
}

impl Default for Wave4FsDiffRequest {
    fn default() -> Self {
        Self {
            include_patch: false,
            max_patch_bytes: 1024 * 1024,
            max_file_bytes: 256 * 1024,
            exclude_scaffold_dirs: true,
        }
    }
}

/// Wire-agnostic diff entry returned over the Wave 4 control-loop seam.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Wave4FsDiffEntry {
    pub path: String,
    pub kind: u8,
    pub size: u64,
    pub old_size: Option<u64>,
    pub mode: u32,
    pub delta_bytes: u64,
}

/// Result returned by the warden supervisor loop for a [`Wave4FsDiffRequest`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Wave4FsDiffResult {
    pub added: Vec<Wave4FsDiffEntry>,
    pub modified: Vec<Wave4FsDiffEntry>,
    pub deleted: Vec<Wave4FsDiffEntry>,
    pub total_delta_bytes: u64,
    pub patch: Option<String>,
    pub patch_truncated: bool,
}

/// Queued Wave 4 `FsDiff` command waiting for the warden supervisor loop.
pub struct Wave4FsDiffCommand {
    pub request: Wave4FsDiffRequest,
    pub(super) reply_tx: mpsc::SyncSender<Result<Wave4FsDiffResult, (i32, String)>>,
}

impl Wave4FsDiffCommand {
    /// Deliver the `FsDiff` result (or `(error_code, message)`) to the caller.
    pub fn reply(self, result: Result<Wave4FsDiffResult, (i32, String)>) {
        let _ = self.reply_tx.send(result);
    }
}
