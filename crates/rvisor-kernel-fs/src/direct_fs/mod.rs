//! Zero-fork, in-process direct sandbox filesystem API.
//!
//! Operates directly against a sandbox's live [`crate::Vfs`] without spawning
//! any guest process, providing streaming O(1)-memory reads and writes (including
//! atomic sibling-temp + rename commits), metadata queries, directory listing,
//! recursive removal without symlink following, renames, and live watch streams.

mod ops;
mod stream;
mod types;

pub use ops::DirectFsHandle;
pub use stream::{DirectReadStream, DirectWriteStream};
pub use types::{
    DirectDirEntry, DirectFileKind, DirectFsOptions, DirectMkdirOptions, DirectMvOptions,
    DirectRmOptions, DirectStat, DirectWatchOptions, DirectWriteOptions,
};

#[cfg(test)]
mod tests;
