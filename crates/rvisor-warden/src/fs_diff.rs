//! Host-side `O(dirty_inodes)` overlay filesystem diff (`FsDiff`) wiring for `rvisor-warden`.

#[cfg(test)]
#[path = "fs_diff_test.rs"]
mod fs_diff_test;

pub use rvisor_warden_guestfs::fs_diff::{
    DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_PATCH_BYTES, FsDiff, FsDiffEntry, FsDiffFileKind,
    FsDiffOptions,
};

use rvisor_warden_control::{
    Wave4FsDiffCommand, Wave4FsDiffEntry, Wave4FsDiffRequest, Wave4FsDiffResult,
};

use crate::runtime::RunningSandbox;

pub(crate) fn fs_diff_options_from_request(req: &Wave4FsDiffRequest) -> FsDiffOptions {
    FsDiffOptions {
        include_patch: req.include_patch,
        max_patch_bytes: req.max_patch_bytes,
        max_file_bytes: req.max_file_bytes,
        exclude_scaffold_dirs: req.exclude_scaffold_dirs,
    }
}

pub(crate) fn file_kind_to_wire(kind: FsDiffFileKind) -> u8 {
    match kind {
        FsDiffFileKind::Regular => 1,
        FsDiffFileKind::Directory => 2,
        FsDiffFileKind::Symlink => 3,
        FsDiffFileKind::CharDev => 4,
        FsDiffFileKind::BlockDev => 5,
        FsDiffFileKind::Fifo => 6,
        FsDiffFileKind::Socket => 7,
        FsDiffFileKind::Other => 0,
    }
}

pub(crate) fn fs_diff_to_wave4_result(diff: FsDiff) -> Wave4FsDiffResult {
    let map_entry = |e: FsDiffEntry| Wave4FsDiffEntry {
        path: e.path,
        kind: file_kind_to_wire(e.kind),
        size: e.size,
        old_size: e.old_size,
        mode: e.mode,
        delta_bytes: e.delta_bytes,
    };
    Wave4FsDiffResult {
        added: diff.added.into_iter().map(map_entry).collect(),
        modified: diff.modified.into_iter().map(map_entry).collect(),
        deleted: diff.deleted.into_iter().map(map_entry).collect(),
        total_delta_bytes: diff.total_delta_bytes,
        patch: diff.patch,
        patch_truncated: diff.patch_truncated,
    }
}

/// Handle a queued Wave 4 [`Wave4FsDiffCommand`] on the live warden supervisor loop.
pub(crate) fn handle_wave4_fs_diff_command(cmd: Wave4FsDiffCommand, sandbox: &RunningSandbox) {
    let opts = fs_diff_options_from_request(&cmd.request);
    match sandbox.fs_diff(&opts) {
        Ok(diff) => cmd.reply(Ok(fs_diff_to_wave4_result(diff))),
        Err(err) => cmd.reply(Err((err.error_code(), err.to_string()))),
    }
}
