//! Direct sandbox filesystem streaming CRUD and watch client (`#2893`).

pub mod client;
pub mod types;

pub use client::{FsWatchStream, SandboxFs};
pub use types::{
    FsDirEntry, FsFileKind, FsLsOptions, FsLsResponse, FsMkdirRequest, FsMvRequest, FsOpResponse,
    FsReadOptions, FsRmOptions, FsStat, FsStatOptions, FsWatchEvent, FsWatchEventKind,
    FsWatchOptions, FsWriteOptions, MAX_FS_PATH_BYTES, validate_fs_path,
};
