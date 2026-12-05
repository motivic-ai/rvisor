//! Bounded wire types for direct sandbox filesystem CRUD, streaming I/O, and watch (`#2893`).

use crate::WireError;
use crate::worker::{Cursor, put_str, put_u32, put_u64};

/// Maximum UTF-8 byte length of a guest filesystem path or symlink target.
pub const MAX_FS_PATH_BYTES: usize = 4096;

/// Maximum UTF-8 byte length of a single directory entry name.
pub const MAX_FS_NAME_BYTES: usize = 255;

/// Maximum byte payload carried by a single `FsDataChunk` or `FsWriteChunk`.
pub const MAX_FS_CHUNK_BYTES: usize = 256 * 1024;

/// Maximum directory entries returned in a single [`RuntimeFsResponse::Entries`] message.
///
/// Bounded so even worst-case 255-byte names (`5 + 4096 * 286 = 1,171,461` bytes) stay
/// comfortably within the 2 MiB control-socket and Vivid guest-agent frame payload limit.
pub const MAX_FS_DIR_ENTRIES: usize = 4_096;

/// Minimum encoded byte size of a valid [`RuntimeFsDirEntry`] (used to bound pre-allocation).
const MIN_DIR_ENTRY_WIRE_LEN: usize = 2 + 1 + 1 + 8 + 8 + 4 + 8;

/// Validate a non-empty guest filesystem path (`1..=MAX_FS_PATH_BYTES`, no interior NUL).
pub fn validate_fs_path(path: &str, field: &'static str) -> Result<(), WireError> {
    if path.is_empty() || path.len() > MAX_FS_PATH_BYTES || path.as_bytes().contains(&0) {
        return Err(WireError::InvalidField(field));
    }
    Ok(())
}

fn validate_fs_entry_name(name: &str) -> Result<(), WireError> {
    if name.is_empty()
        || name.len() > MAX_FS_NAME_BYTES
        || name.bytes().any(|b| b == 0 || b == b'/')
    {
        return Err(WireError::InvalidField("fs_dir_entry.name"));
    }
    Ok(())
}

fn validate_symlink_target(target: &str) -> Result<(), WireError> {
    if target.len() > MAX_FS_PATH_BYTES || target.as_bytes().contains(&0) {
        return Err(WireError::InvalidField("fs_stat.symlink_target"));
    }
    Ok(())
}

fn put_fs_path(out: &mut Vec<u8>, path: &str, field: &'static str) -> Result<(), WireError> {
    validate_fs_path(path, field)?;
    put_str(out, path)
}

fn get_fs_path(cur: &mut Cursor<'_>, field: &'static str) -> Result<String, WireError> {
    let len = cur.get_u16()? as usize;
    if len == 0 || len > MAX_FS_PATH_BYTES {
        return Err(WireError::InvalidField(field));
    }
    let path = std::str::from_utf8(cur.get_slice(len)?)
        .map(ToOwned::to_owned)
        .map_err(|_| WireError::InvalidField(field))?;
    validate_fs_path(&path, field)?;
    Ok(path)
}

/// Guest filesystem object kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RuntimeFsFileKind {
    Regular = 0,
    Directory = 1,
    Symlink = 2,
    Fifo = 3,
    CharDev = 4,
    BlockDev = 5,
    Socket = 6,
    Other = 7,
}

impl RuntimeFsFileKind {
    fn decode(cur: &mut Cursor<'_>, field: &'static str) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Regular),
            1 => Ok(Self::Directory),
            2 => Ok(Self::Symlink),
            3 => Ok(Self::Fifo),
            4 => Ok(Self::CharDev),
            5 => Ok(Self::BlockDev),
            6 => Ok(Self::Socket),
            7 => Ok(Self::Other),
            v => Err(WireError::InvalidDiscriminant {
                field,
                value: u64::from(v),
            }),
        }
    }
}

/// Metadata returned by [`RuntimeFsRequest::Stat`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeFsStat {
    pub kind: RuntimeFsFileKind,
    pub size: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u64,
    pub ino: u64,
    pub atime_ns: i64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub symlink_target: Option<String>,
}

impl RuntimeFsStat {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        if let Some(target) = &self.symlink_target {
            validate_symlink_target(target)?;
        }
        out.push(self.kind as u8);
        put_u64(out, self.size);
        put_u32(out, self.mode);
        put_u32(out, self.uid);
        put_u32(out, self.gid);
        put_u64(out, self.nlink);
        put_u64(out, self.ino);
        out.extend_from_slice(&self.atime_ns.to_le_bytes());
        out.extend_from_slice(&self.mtime_ns.to_le_bytes());
        out.extend_from_slice(&self.ctime_ns.to_le_bytes());
        match &self.symlink_target {
            None => out.push(0),
            Some(target) => {
                out.push(1);
                put_str(out, target)?;
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let kind = RuntimeFsFileKind::decode(cur, "fs_stat.kind")?;
        let size = cur.get_u64()?;
        let mode = cur.get_u32()?;
        let uid = cur.get_u32()?;
        let gid = cur.get_u32()?;
        let nlink = cur.get_u64()?;
        let ino = cur.get_u64()?;
        let atime_ns = i64::from_le_bytes(cur.get_array::<8>()?);
        let mtime_ns = i64::from_le_bytes(cur.get_array::<8>()?);
        let ctime_ns = i64::from_le_bytes(cur.get_array::<8>()?);
        let symlink_target = if cur.get_bool("fs_stat.has_symlink_target")? {
            let len = cur.get_u16()? as usize;
            if len > MAX_FS_PATH_BYTES {
                return Err(WireError::InvalidField("fs_stat.symlink_target"));
            }
            let target = std::str::from_utf8(cur.get_slice(len)?)
                .map(ToOwned::to_owned)
                .map_err(|_| WireError::InvalidField("fs_stat.symlink_target"))?;
            validate_symlink_target(&target)?;
            Some(target)
        } else {
            None
        };
        Ok(Self {
            kind,
            size,
            mode,
            uid,
            gid,
            nlink,
            ino,
            atime_ns,
            mtime_ns,
            ctime_ns,
            symlink_target,
        })
    }
}

/// Directory entry returned by [`RuntimeFsRequest::Ls`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeFsDirEntry {
    pub name: String,
    pub kind: RuntimeFsFileKind,
    pub ino: u64,
    pub size: u64,
    pub mode: u32,
    pub mtime_ns: i64,
}

impl RuntimeFsDirEntry {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        validate_fs_entry_name(&self.name)?;
        put_str(out, &self.name)?;
        out.push(self.kind as u8);
        put_u64(out, self.ino);
        put_u64(out, self.size);
        put_u32(out, self.mode);
        out.extend_from_slice(&self.mtime_ns.to_le_bytes());
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let len = cur.get_u16()? as usize;
        if len == 0 || len > MAX_FS_NAME_BYTES {
            return Err(WireError::InvalidField("fs_dir_entry.name"));
        }
        let name = std::str::from_utf8(cur.get_slice(len)?)
            .map(ToOwned::to_owned)
            .map_err(|_| WireError::InvalidField("fs_dir_entry.name"))?;
        validate_fs_entry_name(&name)?;
        let kind = RuntimeFsFileKind::decode(cur, "fs_dir_entry.kind")?;
        let ino = cur.get_u64()?;
        let size = cur.get_u64()?;
        let mode = cur.get_u32()?;
        let mtime_ns = i64::from_le_bytes(cur.get_array::<8>()?);
        Ok(Self {
            name,
            kind,
            ino,
            size,
            mode,
            mtime_ns,
        })
    }
}

/// Filesystem watch event kind.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum RuntimeFsWatchEventKind {
    Created = 0,
    Modified = 1,
    Deleted = 2,
    Renamed = 3,
    AttrChanged = 4,
    Overflow = 5,
}

impl RuntimeFsWatchEventKind {
    fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Created),
            1 => Ok(Self::Modified),
            2 => Ok(Self::Deleted),
            3 => Ok(Self::Renamed),
            4 => Ok(Self::AttrChanged),
            5 => Ok(Self::Overflow),
            v => Err(WireError::InvalidDiscriminant {
                field: "fs_watch_event.kind",
                value: u64::from(v),
            }),
        }
    }
}

/// Server-to-client notification for an active filesystem watch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeFsWatchEvent {
    pub watch_id: u64,
    pub seq: u64,
    pub kind: RuntimeFsWatchEventKind,
    pub path: String,
    pub old_path: Option<String>,
    pub is_dir: bool,
}

impl RuntimeFsWatchEvent {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        validate_fs_path(&self.path, "fs_watch_event.path")?;
        if let Some(old_path) = &self.old_path {
            validate_fs_path(old_path, "fs_watch_event.old_path")?;
        }
        put_u64(out, self.watch_id);
        put_u64(out, self.seq);
        out.push(self.kind as u8);
        put_str(out, &self.path)?;
        match &self.old_path {
            None => out.push(0),
            Some(old_path) => {
                out.push(1);
                put_str(out, old_path)?;
            }
        }
        out.push(u8::from(self.is_dir));
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        let watch_id = cur.get_u64()?;
        let seq = cur.get_u64()?;
        let kind = RuntimeFsWatchEventKind::decode(cur)?;
        let path = get_fs_path(cur, "fs_watch_event.path")?;
        let old_path = if cur.get_bool("fs_watch_event.has_old_path")? {
            Some(get_fs_path(cur, "fs_watch_event.old_path")?)
        } else {
            None
        };
        let is_dir = cur.get_bool("fs_watch_event.is_dir")?;
        Ok(Self {
            watch_id,
            seq,
            kind,
            path,
            old_path,
            is_dir,
        })
    }
}

/// Direct sandbox filesystem request sent by a control client.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeFsRequest {
    Stat {
        path: String,
        follow_symlinks: bool,
        as_root: bool,
    },
    Ls {
        path: String,
        as_root: bool,
    },
    Mkdir {
        path: String,
        mode: u32,
        parents: bool,
        as_root: bool,
    },
    Rm {
        path: String,
        recursive: bool,
        force: bool,
        as_root: bool,
    },
    Mv {
        src: String,
        dst: String,
        replace: bool,
        as_root: bool,
    },
    Read {
        path: String,
        offset: u64,
        /// `0` means read through EOF.
        max_bytes: u64,
        as_root: bool,
    },
    WriteOpen {
        path: String,
        atomic: bool,
        mode: u32,
        create_parents: bool,
        as_root: bool,
    },
    WatchOpen {
        path: String,
        recursive: bool,
        as_root: bool,
    },
}

impl RuntimeFsRequest {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match self {
            Self::Stat {
                path,
                follow_symlinks,
                as_root,
            } => {
                out.push(0);
                put_fs_path(out, path, "fs_request.path")?;
                out.push(u8::from(*follow_symlinks));
                out.push(u8::from(*as_root));
            }
            Self::Ls { path, as_root } => {
                out.push(1);
                put_fs_path(out, path, "fs_request.path")?;
                out.push(u8::from(*as_root));
            }
            Self::Mkdir {
                path,
                mode,
                parents,
                as_root,
            } => {
                out.push(2);
                put_fs_path(out, path, "fs_request.path")?;
                put_u32(out, *mode);
                out.push(u8::from(*parents));
                out.push(u8::from(*as_root));
            }
            Self::Rm {
                path,
                recursive,
                force,
                as_root,
            } => {
                out.push(3);
                put_fs_path(out, path, "fs_request.path")?;
                out.push(u8::from(*recursive));
                out.push(u8::from(*force));
                out.push(u8::from(*as_root));
            }
            Self::Mv {
                src,
                dst,
                replace,
                as_root,
            } => {
                out.push(4);
                put_fs_path(out, src, "fs_request.src")?;
                put_fs_path(out, dst, "fs_request.dst")?;
                out.push(u8::from(*replace));
                out.push(u8::from(*as_root));
            }
            Self::Read {
                path,
                offset,
                max_bytes,
                as_root,
            } => {
                out.push(5);
                put_fs_path(out, path, "fs_request.path")?;
                put_u64(out, *offset);
                put_u64(out, *max_bytes);
                out.push(u8::from(*as_root));
            }
            Self::WriteOpen {
                path,
                atomic,
                mode,
                create_parents,
                as_root,
            } => {
                out.push(6);
                put_fs_path(out, path, "fs_request.path")?;
                out.push(u8::from(*atomic));
                put_u32(out, *mode);
                out.push(u8::from(*create_parents));
                out.push(u8::from(*as_root));
            }
            Self::WatchOpen {
                path,
                recursive,
                as_root,
            } => {
                out.push(7);
                put_fs_path(out, path, "fs_request.path")?;
                out.push(u8::from(*recursive));
                out.push(u8::from(*as_root));
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Stat {
                path: get_fs_path(cur, "fs_request.path")?,
                follow_symlinks: cur.get_bool("fs_request.follow_symlinks")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            1 => Ok(Self::Ls {
                path: get_fs_path(cur, "fs_request.path")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            2 => Ok(Self::Mkdir {
                path: get_fs_path(cur, "fs_request.path")?,
                mode: cur.get_u32()?,
                parents: cur.get_bool("fs_request.parents")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            3 => Ok(Self::Rm {
                path: get_fs_path(cur, "fs_request.path")?,
                recursive: cur.get_bool("fs_request.recursive")?,
                force: cur.get_bool("fs_request.force")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            4 => Ok(Self::Mv {
                src: get_fs_path(cur, "fs_request.src")?,
                dst: get_fs_path(cur, "fs_request.dst")?,
                replace: cur.get_bool("fs_request.replace")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            5 => Ok(Self::Read {
                path: get_fs_path(cur, "fs_request.path")?,
                offset: cur.get_u64()?,
                max_bytes: cur.get_u64()?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            6 => Ok(Self::WriteOpen {
                path: get_fs_path(cur, "fs_request.path")?,
                atomic: cur.get_bool("fs_request.atomic")?,
                mode: cur.get_u32()?,
                create_parents: cur.get_bool("fs_request.create_parents")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            7 => Ok(Self::WatchOpen {
                path: get_fs_path(cur, "fs_request.path")?,
                recursive: cur.get_bool("fs_request.recursive")?,
                as_root: cur.get_bool("fs_request.as_root")?,
            }),
            v => Err(WireError::InvalidDiscriminant {
                field: "fs_request",
                value: u64::from(v),
            }),
        }
    }
}

/// Direct sandbox filesystem response sent by the warden.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeFsResponse {
    Ok,
    Stat(RuntimeFsStat),
    Entries(Vec<RuntimeFsDirEntry>),
    StreamOpened { stream_id: u64 },
    WatchOpened { watch_id: u64 },
}

impl RuntimeFsResponse {
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), WireError> {
        match self {
            Self::Ok => out.push(0),
            Self::Stat(stat) => {
                out.push(1);
                stat.encode(out)?;
            }
            Self::Entries(entries) => {
                if entries.len() > MAX_FS_DIR_ENTRIES {
                    return Err(WireError::InvalidField("fs_response.entries"));
                }
                out.push(2);
                put_u32(out, entries.len() as u32);
                for entry in entries {
                    entry.encode(out)?;
                }
            }
            Self::StreamOpened { stream_id } => {
                out.push(3);
                put_u64(out, *stream_id);
            }
            Self::WatchOpened { watch_id } => {
                out.push(4);
                put_u64(out, *watch_id);
            }
        }
        Ok(())
    }

    pub(crate) fn decode(cur: &mut Cursor<'_>) -> Result<Self, WireError> {
        match cur.get_u8()? {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Stat(RuntimeFsStat::decode(cur)?)),
            2 => {
                let count = cur.get_u32()? as usize;
                if count > MAX_FS_DIR_ENTRIES {
                    return Err(WireError::InvalidField("fs_response.entries"));
                }
                let cap = count.min(cur.remaining() / MIN_DIR_ENTRY_WIRE_LEN);
                let mut entries = Vec::with_capacity(cap);
                for _ in 0..count {
                    entries.push(RuntimeFsDirEntry::decode(cur)?);
                }
                Ok(Self::Entries(entries))
            }
            3 => Ok(Self::StreamOpened {
                stream_id: cur.get_u64()?,
            }),
            4 => Ok(Self::WatchOpened {
                watch_id: cur.get_u64()?,
            }),
            v => Err(WireError::InvalidDiscriminant {
                field: "fs_response",
                value: u64::from(v),
            }),
        }
    }
}

#[cfg(test)]
#[path = "runtime_fs_test.rs"]
mod tests;
