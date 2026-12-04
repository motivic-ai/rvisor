use rvisor_warden_snapshot::SnapshotError;

/// Manifest `table_entries` name for the `RVPT0002` multi-process/multi-thread
/// `TaskTreeSnapshot` blob.
/// Keep the lookup key stable so older payloads reach the RVPT magic check.
pub(crate) const RVPT_TABLE_NAME: &str = "task_tables_rvpt0001";
/// Manifest `fs_roots` mount path for the `RVFS0001` `VfsSnapshot` blob.
pub(crate) const RVFS_MOUNT_PATH: &str = "/";
/// Manifest `fs_roots` fs_kind for the `RVFS0001` `VfsSnapshot` blob.
pub(crate) const RVFS_FS_KIND: &str = "vfs_rvfs0001";
pub(crate) use rvisor_warden_snapshot::RVIM_FS_KIND;
/// Manifest `fs_roots` mount path for saved warden console state (`RVCD0002`).
pub(crate) const CONSOLE_FDS_MOUNT_PATH: &str = "/dev/console";
/// Manifest `fs_roots` fs_kind for saved warden console state (`RVCD0002`).
pub(crate) const CONSOLE_FDS_KIND: &str = "console_fds_v2";
/// Manifest `fs_roots` mount path for saved `/proc/<tgid>` process metadata (`RVPM0002`).
pub(crate) const PROC_META_MOUNT_PATH: &str = "/proc";
/// Manifest `fs_roots` fs_kind for saved `/proc/<tgid>` process metadata (`RVPM0002`).
pub(crate) const PROC_META_KIND: &str = "proc_meta_v2";

const CONSOLE_FD_MAGIC: [u8; 8] = *b"RVCD0002";
pub(super) const PROC_META_MAGIC: [u8; 8] = *b"RVPM0002";
const MAX_SAVED_CONSOLE_FDS: usize = 65_536;
const MAX_SAVED_PROC_ENTRIES: usize = 65_536;
const MAX_SAVED_CMDLINE_ARGS: usize = 65_536;
const MAX_SAVED_VMA_ORIGINS: usize = 131_072;
pub(super) const MAX_SAVED_STRING_LEN: usize = 1024 * 1024;

/// Whether the snapshotted sandbox had a warden-managed console terminal (`--tty`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConsoleTtyState {
    #[default]
    None,
    /// Console terminal attached to the live PTY with this `pty_id` in `VfsSnapshot::ptys`.
    Live(u64),
    /// `--tty` sandbox whose console PTY master was already closed before snapshot.
    Closed,
}

/// Single saved warden console FD (`CONSOLE_KIND`) belonging to a captured `FdTable`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedConsoleFd {
    pub table_id: u32,
    pub fd: u32,
    pub desc_id: u32,
    pub stream: u64,
    pub status_flags: u32,
    pub cloexec: bool,
}

/// Serialized warden console state carried alongside `RVFS0001` (`console_fds_v2`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConsoleFdSnapshot {
    pub console_tty: ConsoleTtyState,
    pub entries: Vec<SavedConsoleFd>,
}

impl ConsoleFdSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(21 + self.entries.len() * 25);
        out.extend_from_slice(&CONSOLE_FD_MAGIC);
        match self.console_tty {
            ConsoleTtyState::None => out.push(0),
            ConsoleTtyState::Live(pty_id) => {
                out.push(1);
                out.extend_from_slice(&pty_id.to_le_bytes());
            }
            ConsoleTtyState::Closed => out.push(2),
        }
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.table_id.to_le_bytes());
            out.extend_from_slice(&e.fd.to_le_bytes());
            out.extend_from_slice(&e.desc_id.to_le_bytes());
            out.extend_from_slice(&e.stream.to_le_bytes());
            out.extend_from_slice(&e.status_flags.to_le_bytes());
            out.push(u8::from(e.cloexec));
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], SnapshotError> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| SnapshotError::InvalidManifest("console_fds_v2 overflow".into()))?;
            if end > bytes.len() {
                return Err(SnapshotError::InvalidManifest(
                    "truncated console_fds_v2 blob".into(),
                ));
            }
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        if take(&mut pos, 8)? != CONSOLE_FD_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid console_fds_v2 magic".into(),
            ));
        }
        let console_tty = match take(&mut pos, 1)?[0] {
            0 => ConsoleTtyState::None,
            1 => {
                let pty_id = u64::from_le_bytes(take(&mut pos, 8)?.try_into().unwrap());
                if pty_id == 0 || pty_id == u64::MAX {
                    return Err(SnapshotError::InvalidManifest(
                        "console_fds_v2 live console pty_id must be in 1..u64::MAX".into(),
                    ));
                }
                ConsoleTtyState::Live(pty_id)
            }
            2 => ConsoleTtyState::Closed,
            _ => {
                return Err(SnapshotError::InvalidManifest(
                    "invalid console_tty tag in console_fds_v2".into(),
                ));
            }
        };
        let count = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap()) as usize;
        if count > MAX_SAVED_CONSOLE_FDS
            || bytes.len().saturating_sub(pos) < count.saturating_mul(25)
        {
            return Err(SnapshotError::InvalidManifest(
                "console_fds_v2 count exceeds bounds".into(),
            ));
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let table_id = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let fd = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let desc_id = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let stream = u64::from_le_bytes(take(&mut pos, 8)?.try_into().unwrap());
            let status_flags = u32::from_le_bytes(take(&mut pos, 4)?.try_into().unwrap());
            let cloexec = match take(&mut pos, 1)?[0] {
                0 => false,
                1 => true,
                _ => {
                    return Err(SnapshotError::InvalidManifest(
                        "invalid cloexec flag in console_fds_v2".into(),
                    ));
                }
            };
            entries.push(SavedConsoleFd {
                table_id,
                fd,
                desc_id,
                stream,
                status_flags,
                cloexec,
            });
        }
        if pos != bytes.len() {
            return Err(SnapshotError::InvalidManifest(
                "trailing bytes in console_fds_v2 blob".into(),
            ));
        }
        Ok(Self {
            console_tty,
            entries,
        })
    }
}

/// Single named VMA origin carried across snapshot/restore for `/proc/<tgid>/maps`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SavedVmaOrigin {
    pub start: u64,
    pub end: u64,
    pub file_offset: u64,
    pub dev: u64,
    pub ino: u64,
    pub path: String,
    pub deleted: bool,
}

/// Per-process `/proc/<tgid>/{comm,cmdline,exe,auxv,maps}` metadata carried across snapshot/restore.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SavedProcMeta {
    pub tgid: u32,
    pub comm: String,
    pub cmdline: Vec<String>,
    pub exe: Option<String>,
    pub auxv: Vec<u8>,
    pub vmas: Vec<SavedVmaOrigin>,
}

/// Serialized `/proc/<tgid>` process metadata (`proc_meta_v2`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcMetaSnapshot {
    pub entries: Vec<SavedProcMeta>,
}

impl ProcMetaSnapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&PROC_META_MAGIC);
        out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for e in &self.entries {
            out.extend_from_slice(&e.tgid.to_le_bytes());
            put_str(&mut out, &e.comm);
            out.extend_from_slice(&(e.cmdline.len() as u32).to_le_bytes());
            for arg in &e.cmdline {
                put_str(&mut out, arg);
            }
            match &e.exe {
                Some(exe) => {
                    out.push(1);
                    put_str(&mut out, exe);
                }
                None => out.push(0),
            }
            out.extend_from_slice(&(e.auxv.len() as u32).to_le_bytes());
            out.extend_from_slice(&e.auxv);
            out.extend_from_slice(&(e.vmas.len() as u32).to_le_bytes());
            for v in &e.vmas {
                out.extend_from_slice(&v.start.to_le_bytes());
                out.extend_from_slice(&v.end.to_le_bytes());
                out.extend_from_slice(&v.file_offset.to_le_bytes());
                out.extend_from_slice(&v.dev.to_le_bytes());
                out.extend_from_slice(&v.ino.to_le_bytes());
                out.push(u8::from(v.deleted));
                put_str(&mut out, &v.path);
            }
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        let mut pos = 0usize;
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], SnapshotError> {
            let end = pos
                .checked_add(n)
                .ok_or_else(|| SnapshotError::InvalidManifest("proc_meta_v2 overflow".into()))?;
            if end > bytes.len() {
                return Err(SnapshotError::InvalidManifest(
                    "truncated proc_meta_v2 blob".into(),
                ));
            }
            let slice = &bytes[*pos..end];
            *pos = end;
            Ok(slice)
        };
        let take_u32 = |pos: &mut usize| -> Result<u32, SnapshotError> {
            Ok(u32::from_le_bytes(take(pos, 4)?.try_into().unwrap()))
        };
        let take_u64 = |pos: &mut usize| -> Result<u64, SnapshotError> {
            Ok(u64::from_le_bytes(take(pos, 8)?.try_into().unwrap()))
        };
        let take_str = |pos: &mut usize| -> Result<String, SnapshotError> {
            let len = take_u32(pos)? as usize;
            if len > MAX_SAVED_STRING_LEN {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 string exceeds bound".into(),
                ));
            }
            let raw = take(pos, len)?;
            String::from_utf8(raw.to_vec()).map_err(|_| {
                SnapshotError::InvalidManifest("non-UTF-8 string in proc_meta_v2".into())
            })
        };

        if take(&mut pos, 8)? != PROC_META_MAGIC {
            return Err(SnapshotError::InvalidManifest(
                "invalid proc_meta_v2 magic".into(),
            ));
        }
        let count = take_u32(&mut pos)? as usize;
        if count > MAX_SAVED_PROC_ENTRIES {
            return Err(SnapshotError::InvalidManifest(
                "proc_meta_v2 entry count exceeds bound".into(),
            ));
        }
        let mut entries = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            let tgid = take_u32(&mut pos)?;
            let comm = take_str(&mut pos)?;
            let argc = take_u32(&mut pos)? as usize;
            if argc > MAX_SAVED_CMDLINE_ARGS {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 cmdline argc exceeds bound".into(),
                ));
            }
            let mut cmdline = Vec::with_capacity(argc.min(256));
            for _ in 0..argc {
                cmdline.push(take_str(&mut pos)?);
            }
            let exe = match take(&mut pos, 1)?[0] {
                0 => None,
                1 => Some(take_str(&mut pos)?),
                _ => {
                    return Err(SnapshotError::InvalidManifest(
                        "invalid exe tag in proc_meta_v2".into(),
                    ));
                }
            };
            let auxv_len = take_u32(&mut pos)? as usize;
            if auxv_len > MAX_SAVED_STRING_LEN {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 auxv exceeds bound".into(),
                ));
            }
            let auxv = take(&mut pos, auxv_len)?.to_vec();
            let vma_count = take_u32(&mut pos)? as usize;
            if vma_count > MAX_SAVED_VMA_ORIGINS {
                return Err(SnapshotError::InvalidManifest(
                    "proc_meta_v2 vma count exceeds bound".into(),
                ));
            }
            let mut vmas = Vec::with_capacity(vma_count.min(256));
            for _ in 0..vma_count {
                let start = take_u64(&mut pos)?;
                let end = take_u64(&mut pos)?;
                let file_offset = take_u64(&mut pos)?;
                let dev = take_u64(&mut pos)?;
                let ino = take_u64(&mut pos)?;
                let deleted = match take(&mut pos, 1)?[0] {
                    0 => false,
                    1 => true,
                    _ => {
                        return Err(SnapshotError::InvalidManifest(
                            "invalid deleted flag in proc_meta_v2".into(),
                        ));
                    }
                };
                let path = take_str(&mut pos)?;
                vmas.push(SavedVmaOrigin {
                    start,
                    end,
                    file_offset,
                    dev,
                    ino,
                    path,
                    deleted,
                });
            }
            entries.push(SavedProcMeta {
                tgid,
                comm,
                cmdline,
                exe,
                auxv,
                vmas,
            });
        }
        if pos != bytes.len() {
            return Err(SnapshotError::InvalidManifest(
                "trailing bytes in proc_meta_v2 blob".into(),
            ));
        }
        Ok(Self { entries })
    }
}

pub(super) fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

/// Captured VFS, console FD, and `/proc` metadata blobs ready to attach to `FrozenSnapshot`.
pub(crate) struct CapturedVfsBlobs {
    pub rvfs_bytes: Vec<u8>,
    pub console_fds_bytes: Vec<u8>,
    pub proc_meta_bytes: Vec<u8>,
}
