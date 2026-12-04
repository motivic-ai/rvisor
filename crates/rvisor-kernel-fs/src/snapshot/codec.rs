use super::{
    DirChildSnapshot, EpollInterestEntry, EpollSnapshot, EventFdSnapshot, FdEntrySnapshot,
    FdTableSnapshot, FsContextSnapshot, InodePayload, InodeSnapshot, MAX_DIRENTS_PER_DIR,
    MAX_EPOLL_INTERESTS, MAX_EPOLLS, MAX_EVENTFDS, MAX_FD_TABLES, MAX_FDS_PER_TABLE,
    MAX_FILE_PAYLOAD_LEN, MAX_FS_CONTEXTS, MAX_INODES_PER_MOUNT, MAX_MOUNTS, MAX_NAME_LEN,
    MAX_OPAQUE_FILE_DATA_LEN, MAX_OPEN_FILES, MAX_PATH_LEN, MAX_PIPE_DATA_LEN, MAX_PIPES, MAX_PTYS,
    MountFsKind, MountSnapshot, OpenFileSnapshot, OpenFileTarget, PipeSnapshot,
    PtySignalEventSnapshot, PtySlaveOrigin, PtySlaveRecordSnapshot, PtySnapshot,
    VFS_SNAPSHOT_MAGIC, VFS_SNAPSHOT_VERSION, VfsSnapshot, VfsSnapshotError,
};
use crate::pty::{MAX_PENDING_SIGNAL_EVENTS, PTY_BUF_CAPACITY, PTY_CANON_LINE_MAX};

// ---------------------------------------------------------------------------
// Binary Wire Format Codec (`RVFS0001`, version 4)
// ---------------------------------------------------------------------------

struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }

    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    fn opt_u64(&mut self, v: Option<u64>) {
        match v {
            None => self.u8(0),
            Some(x) => {
                self.u8(1);
                self.u64(x);
            }
        }
    }

    fn bytes(&mut self, b: &[u8]) {
        self.u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, n: usize) -> Result<&'a [u8], VfsSnapshotError> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| VfsSnapshotError::Corrupt("offset overflow".to_owned()))?;
        if end > self.buf.len() {
            return Err(VfsSnapshotError::Corrupt(
                "unexpected end of buffer".to_owned(),
            ));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, VfsSnapshotError> {
        Ok(self.read_exact(1)?[0])
    }

    fn bool(&mut self) -> Result<bool, VfsSnapshotError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            b => Err(VfsSnapshotError::Corrupt(format!("invalid bool byte {b}"))),
        }
    }

    fn u16(&mut self) -> Result<u16, VfsSnapshotError> {
        Ok(u16::from_le_bytes(self.read_exact(2)?.try_into().unwrap()))
    }

    fn u32(&mut self) -> Result<u32, VfsSnapshotError> {
        Ok(u32::from_le_bytes(self.read_exact(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, VfsSnapshotError> {
        Ok(u64::from_le_bytes(self.read_exact(8)?.try_into().unwrap()))
    }

    fn opt_u64(&mut self) -> Result<Option<u64>, VfsSnapshotError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u64()?)),
            b => Err(VfsSnapshotError::Corrupt(format!("invalid option tag {b}"))),
        }
    }

    fn count(&mut self, max: usize, label: &str) -> Result<usize, VfsSnapshotError> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(VfsSnapshotError::Corrupt(format!(
                "{label} count {n} exceeds limit {max}"
            )));
        }
        Ok(n)
    }

    fn bytes(&mut self, max_len: usize, label: &str) -> Result<Vec<u8>, VfsSnapshotError> {
        let n = self.count(max_len, label)?;
        Ok(self.read_exact(n)?.to_vec())
    }

    fn string(&mut self, max_len: usize, label: &str) -> Result<String, VfsSnapshotError> {
        let raw = self.bytes(max_len, label)?;
        String::from_utf8(raw)
            .map_err(|_| VfsSnapshotError::Corrupt(format!("{label} is not valid UTF-8")))
    }
}

impl VfsSnapshot {
    /// Encode this snapshot into the deterministic `RVFS0001` binary wire format.
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.buf.extend_from_slice(&VFS_SNAPSHOT_MAGIC);
        e.u32(VFS_SNAPSHOT_VERSION);

        // 1. Mounts
        e.u32(self.mounts.len() as u32);
        for m in &self.mounts {
            e.str(&m.mountpoint);
            e.u8(match m.fs_kind {
                MountFsKind::TmpFs => 1,
                MountFsKind::MemFs => 2,
            });
            e.u32(m.mount_flags);
            e.opt_u64(m.max_bytes);
            e.opt_u64(m.max_inodes);
            e.u64(m.root_ino);
            e.u32(m.inodes.len() as u32);
            for ino in &m.inodes {
                e.u64(ino.ino);
                e.u32(ino.mode);
                e.u32(ino.uid);
                e.u32(ino.gid);
                e.u64(ino.rdev);
                e.u64(ino.atime_ns);
                e.u64(ino.mtime_ns);
                e.u64(ino.ctime_ns);
                match &ino.payload {
                    InodePayload::Directory { children } => {
                        e.u8(1);
                        e.u32(children.len() as u32);
                        for c in children {
                            e.bytes(&c.name);
                            e.u64(c.ino);
                        }
                    }
                    InodePayload::Regular { data, paged } => {
                        e.u8(2);
                        e.bool(*paged);
                        e.bytes(data);
                    }
                    InodePayload::Symlink { target } => {
                        e.u8(3);
                        e.bytes(target);
                    }
                    InodePayload::Fifo => e.u8(4),
                    InodePayload::Special => e.u8(5),
                }
            }
        }

        // 2. FsContexts
        e.u32(self.fs_contexts.len() as u32);
        for c in &self.fs_contexts {
            e.u32(c.context_id);
            e.str(&c.cwd_path);
            e.str(&c.root_path);
            e.u32(c.umask);
            e.u64(c.ctty_pty_id);
        }

        // 3. Pipes
        e.u32(self.pipes.len() as u32);
        for p in &self.pipes {
            e.u32(p.capacity);
            e.bytes(&p.data);
            match p.fifo_target {
                None => e.u8(0),
                Some((m_idx, ino)) => {
                    e.u8(1);
                    e.u32(m_idx);
                    e.u64(ino);
                }
            }
            e.u64(p.r_counter);
            e.u64(p.w_counter);
        }

        // 4. EventFds
        e.u32(self.eventfds.len() as u32);
        for ef in &self.eventfds {
            e.u64(ef.counter);
            e.bool(ef.semaphore);
        }

        // 5. Epolls
        e.u32(self.epolls.len() as u32);
        for ep in &self.epolls {
            e.u32(ep.interests.len() as u32);
            for it in &ep.interests {
                e.u32(it.target_fd);
                e.u32(it.target_ofd_id);
                e.u32(it.events);
                e.u64(it.user_data);
                e.bool(it.disabled);
            }
        }

        // 5b. PTYs
        e.u64(self.pty_next_id);
        e.u32(self.ptys.len() as u32);
        for p in &self.ptys {
            e.u64(p.id);
            e.u32(p.index);
            e.bool(p.locked);
            e.bool(p.master_open);
            e.bool(p.hung_up);
            e.bool(p.pts_unpublished);
            e.bool(p.slave_ever_opened);
            e.bool(p.packet_mode);
            e.u8(p.pkt_status);
            e.u32(p.session);
            e.u32(p.fg_pgrp as u32);
            e.u32(p.pts_mode);
            e.u32(p.pts_uid);
            e.u32(p.pts_gid);
            e.buf.extend_from_slice(&p.termios);
            e.buf.extend_from_slice(&p.winsize);
            e.u64(p.out_col);
            e.bytes(&p.canon_line);
            e.u32(p.slave_ready.len() as u32);
            for rec in &p.slave_ready {
                match rec {
                    PtySlaveRecordSnapshot::Line(v) => {
                        e.u8(1);
                        e.bytes(v);
                    }
                    PtySlaveRecordSnapshot::Raw(v) => {
                        e.u8(2);
                        e.bytes(v);
                    }
                    PtySlaveRecordSnapshot::Eof => {
                        e.u8(3);
                    }
                }
            }
            e.bytes(&p.master_read_buf);
            e.u32(p.pending_signals.len() as u32);
            for ev in &p.pending_signals {
                e.u32(ev.pty_index);
                e.u32(ev.pgrp as u32);
                e.u32(ev.signo as u32);
            }
        }

        // 6. OpenFileDescriptions
        e.u32(self.open_files.len() as u32);
        for ofd in &self.open_files {
            e.u32(ofd.status_flags);
            e.u64(ofd.offset);
            match &ofd.target {
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    e.u8(1);
                    e.u32(*mount_idx);
                    e.u64(*ino);
                    e.u16(*file_kind);
                }
                OpenFileTarget::ImagePath { path, file_kind } => {
                    e.u8(6);
                    e.bytes(path);
                    e.u16(*file_kind);
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    e.u8(2);
                    e.str(path);
                    e.u64(*char_dev_tag);
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    e.u8(3);
                    e.u32(*pipe_idx);
                    e.u64(*backend_aux);
                    match fifo_mount_inode {
                        None => e.u8(0),
                        Some((m_idx, ino)) => {
                            e.u8(1);
                            e.u32(*m_idx);
                            e.u64(*ino);
                        }
                    }
                }
                OpenFileTarget::EventFd { eventfd_idx } => {
                    e.u8(4);
                    e.u32(*eventfd_idx);
                }
                OpenFileTarget::Epoll { epoll_idx } => {
                    e.u8(5);
                    e.u32(*epoll_idx);
                }
                OpenFileTarget::PtyMaster { pty_idx } => {
                    e.u8(7);
                    e.u32(*pty_idx);
                }
                OpenFileTarget::PtySlave { pty_idx, origin } => {
                    e.u8(8);
                    e.u32(*pty_idx);
                    e.u8(*origin as u8);
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    e.u8(9);
                    e.u16(*file_kind);
                    e.bytes(data);
                }
            }
        }

        // 7. FdTables
        e.u32(self.fd_tables.len() as u32);
        for t in &self.fd_tables {
            e.u32(t.table_id);
            e.u32(t.nofile_limit);
            e.u32(t.entries.len() as u32);
            for ent in &t.entries {
                e.u32(ent.fd);
                e.u32(ent.ofd_id);
                e.u32(ent.fd_flags);
            }
        }

        // 8. Mount device numbers (`FsId`)
        e.u32(self.mount_devs.len() as u32);
        for (mountpoint, dev) in &self.mount_devs {
            e.str(mountpoint);
            e.u64(*dev);
        }

        e.buf
    }

    /// Decode and strictly validate a `RVFS0001` binary snapshot buffer.
    pub fn decode(bytes: &[u8]) -> Result<Self, VfsSnapshotError> {
        let mut d = Decoder::new(bytes);
        let magic = d.read_exact(8)?;
        if magic != VFS_SNAPSHOT_MAGIC {
            return Err(VfsSnapshotError::Corrupt(
                "invalid RVFS0001 magic header".to_owned(),
            ));
        }
        let version = d.u32()?;
        if version != VFS_SNAPSHOT_VERSION {
            return Err(VfsSnapshotError::Corrupt(format!(
                "unsupported RVFS snapshot version {version}"
            )));
        }

        // 1. Mounts
        let mount_count = d.count(MAX_MOUNTS, "mounts")?;
        let mut mounts = Vec::with_capacity(mount_count.min(64));
        for _ in 0..mount_count {
            let mountpoint = d.string(MAX_PATH_LEN, "mountpoint")?;
            let fs_kind = match d.u8()? {
                1 => MountFsKind::TmpFs,
                2 => MountFsKind::MemFs,
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid mount fs_kind tag {t}"
                    )));
                }
            };
            let mount_flags = d.u32()?;
            let max_bytes = d.opt_u64()?;
            let max_inodes = d.opt_u64()?;
            let root_ino = d.u64()?;
            let inode_count = d.count(MAX_INODES_PER_MOUNT, "inodes")?;
            let mut inodes = Vec::with_capacity(inode_count.min(1024));
            for _ in 0..inode_count {
                let ino = d.u64()?;
                let mode = d.u32()?;
                let uid = d.u32()?;
                let gid = d.u32()?;
                let rdev = d.u64()?;
                let atime_ns = d.u64()?;
                let mtime_ns = d.u64()?;
                let ctime_ns = d.u64()?;
                let payload = match d.u8()? {
                    1 => {
                        let child_count = d.count(MAX_DIRENTS_PER_DIR, "dirents")?;
                        let mut children = Vec::with_capacity(child_count.min(256));
                        for _ in 0..child_count {
                            let name = d.bytes(MAX_NAME_LEN, "dirent name")?;
                            let child_ino = d.u64()?;
                            children.push(DirChildSnapshot {
                                name,
                                ino: child_ino,
                            });
                        }
                        InodePayload::Directory { children }
                    }
                    2 => {
                        let paged = d.bool()?;
                        let data = d.bytes(MAX_FILE_PAYLOAD_LEN, "file payload")?;
                        InodePayload::Regular { data, paged }
                    }
                    3 => {
                        let target = d.bytes(MAX_PATH_LEN, "symlink target")?;
                        InodePayload::Symlink { target }
                    }
                    4 => InodePayload::Fifo,
                    5 => InodePayload::Special,
                    t => {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "invalid inode payload tag {t}"
                        )));
                    }
                };
                inodes.push(InodeSnapshot {
                    ino,
                    mode,
                    uid,
                    gid,
                    rdev,
                    atime_ns,
                    mtime_ns,
                    ctime_ns,
                    payload,
                });
            }
            mounts.push(MountSnapshot {
                mountpoint,
                fs_kind,
                mount_flags,
                max_bytes,
                max_inodes,
                root_ino,
                inodes,
            });
        }

        // 2. FsContexts
        let ctx_count = d.count(MAX_FS_CONTEXTS, "fs_contexts")?;
        let mut fs_contexts = Vec::with_capacity(ctx_count.min(64));
        for _ in 0..ctx_count {
            let context_id = d.u32()?;
            let cwd_path = d.string(MAX_PATH_LEN, "cwd_path")?;
            let root_path = d.string(MAX_PATH_LEN, "root_path")?;
            let umask = d.u32()?;
            let ctty_pty_id = d.u64()?;
            fs_contexts.push(FsContextSnapshot {
                context_id,
                cwd_path,
                root_path,
                umask,
                ctty_pty_id,
            });
        }

        // 3. Pipes
        let pipe_count = d.count(MAX_PIPES, "pipes")?;
        let mut pipes = Vec::with_capacity(pipe_count.min(64));
        for _ in 0..pipe_count {
            let capacity = d.u32()?;
            let data = d.bytes(MAX_PIPE_DATA_LEN, "pipe data")?;
            let fifo_target = match d.u8()? {
                0 => None,
                1 => Some((d.u32()?, d.u64()?)),
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid fifo_target tag {t}"
                    )));
                }
            };
            let r_counter = d.u64()?;
            let w_counter = d.u64()?;
            pipes.push(PipeSnapshot {
                capacity,
                data,
                fifo_target,
                r_counter,
                w_counter,
            });
        }

        // 4. EventFds
        let efd_count = d.count(MAX_EVENTFDS, "eventfds")?;
        let mut eventfds = Vec::with_capacity(efd_count.min(64));
        for _ in 0..efd_count {
            let counter = d.u64()?;
            let semaphore = d.bool()?;
            eventfds.push(EventFdSnapshot { counter, semaphore });
        }

        // 5. Epolls
        let ep_count = d.count(MAX_EPOLLS, "epolls")?;
        let mut epolls = Vec::with_capacity(ep_count.min(64));
        for _ in 0..ep_count {
            let interest_count = d.count(MAX_EPOLL_INTERESTS, "epoll interests")?;
            let mut interests = Vec::with_capacity(interest_count.min(256));
            for _ in 0..interest_count {
                let target_fd = d.u32()?;
                let target_ofd_id = d.u32()?;
                let events = d.u32()?;
                let user_data = d.u64()?;
                let disabled = d.bool()?;
                interests.push(EpollInterestEntry {
                    target_fd,
                    target_ofd_id,
                    events,
                    user_data,
                    disabled,
                });
            }
            epolls.push(EpollSnapshot { interests });
        }

        // 5b. PTYs
        let pty_next_id = d.u64()?;
        let pty_count = d.count(MAX_PTYS, "ptys")?;
        let mut ptys = Vec::with_capacity(pty_count.min(64));
        for _ in 0..pty_count {
            let id = d.u64()?;
            let index = d.u32()?;
            let locked = d.bool()?;
            let master_open = d.bool()?;
            let hung_up = d.bool()?;
            let pts_unpublished = d.bool()?;
            let slave_ever_opened = d.bool()?;
            let packet_mode = d.bool()?;
            let pkt_status = d.u8()?;
            let session = d.u32()?;
            let fg_pgrp = d.u32()? as i32;
            let pts_mode = d.u32()?;
            let pts_uid = d.u32()?;
            let pts_gid = d.u32()?;
            let termios: [u8; 36] = d.read_exact(36)?.try_into().unwrap();
            let winsize: [u8; 8] = d.read_exact(8)?.try_into().unwrap();
            let out_col = d.u64()?;
            let canon_line = d.bytes(PTY_CANON_LINE_MAX, "pty canon_line")?;
            let rec_count = d.count(PTY_BUF_CAPACITY, "pty slave_ready")?;
            let mut slave_ready = Vec::with_capacity(rec_count.min(256));
            let mut ready_bytes = 0usize;
            for _ in 0..rec_count {
                let remaining = PTY_BUF_CAPACITY - ready_bytes;
                let rec = match d.u8()? {
                    1 => {
                        let v = d.bytes(remaining, "pty slave_ready line")?;
                        ready_bytes += v.len();
                        PtySlaveRecordSnapshot::Line(v)
                    }
                    2 => {
                        let v = d.bytes(remaining, "pty slave_ready raw")?;
                        ready_bytes += v.len();
                        PtySlaveRecordSnapshot::Raw(v)
                    }
                    3 => PtySlaveRecordSnapshot::Eof,
                    t => {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "invalid pty slave_ready tag {t}"
                        )));
                    }
                };
                slave_ready.push(rec);
            }
            let master_read_buf = d.bytes(PTY_BUF_CAPACITY, "pty master_read_buf")?;
            let sig_count = d.count(MAX_PENDING_SIGNAL_EVENTS, "pty pending_signals")?;
            let mut pending_signals = Vec::with_capacity(sig_count);
            for _ in 0..sig_count {
                let pty_index = d.u32()?;
                let pgrp = d.u32()? as i32;
                let signo = d.u32()? as i32;
                pending_signals.push(PtySignalEventSnapshot {
                    pty_index,
                    pgrp,
                    signo,
                });
            }
            ptys.push(PtySnapshot {
                id,
                index,
                locked,
                master_open,
                hung_up,
                pts_unpublished,
                slave_ever_opened,
                session,
                fg_pgrp,
                packet_mode,
                pkt_status,
                pts_mode,
                pts_uid,
                pts_gid,
                termios,
                winsize,
                out_col,
                canon_line,
                slave_ready,
                master_read_buf,
                pending_signals,
            });
        }

        // 6. OpenFileDescriptions
        let ofd_count = d.count(MAX_OPEN_FILES, "open_files")?;
        let mut open_files = Vec::with_capacity(ofd_count.min(256));
        for _ in 0..ofd_count {
            let status_flags = d.u32()?;
            let offset = d.u64()?;
            let target = match d.u8()? {
                1 => OpenFileTarget::MountInode {
                    mount_idx: d.u32()?,
                    ino: d.u64()?,
                    file_kind: d.u16()?,
                },
                6 => OpenFileTarget::ImagePath {
                    path: d.bytes(MAX_PATH_LEN, "image descriptor path")?,
                    file_kind: d.u16()?,
                },
                2 => OpenFileTarget::CharDev {
                    path: d.string(MAX_PATH_LEN, "char_dev path")?,
                    char_dev_tag: d.u64()?,
                },
                3 => {
                    let pipe_idx = d.u32()?;
                    let backend_aux = d.u64()?;
                    let fifo_mount_inode = match d.u8()? {
                        0 => None,
                        1 => Some((d.u32()?, d.u64()?)),
                        t => {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "invalid pipe fifo_mount_inode tag {t}"
                            )));
                        }
                    };
                    OpenFileTarget::Pipe {
                        pipe_idx,
                        backend_aux,
                        fifo_mount_inode,
                    }
                }
                4 => OpenFileTarget::EventFd {
                    eventfd_idx: d.u32()?,
                },
                5 => OpenFileTarget::Epoll {
                    epoll_idx: d.u32()?,
                },
                7 => OpenFileTarget::PtyMaster { pty_idx: d.u32()? },
                8 => {
                    let pty_idx = d.u32()?;
                    let origin = match d.u8()? {
                        0 => PtySlaveOrigin::PtsNode,
                        1 => PtySlaveOrigin::DevTty,
                        2 => PtySlaveOrigin::Peer,
                        t => {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "invalid pty slave origin tag {t}"
                            )));
                        }
                    };
                    OpenFileTarget::PtySlave { pty_idx, origin }
                }
                9 => OpenFileTarget::Opaque {
                    file_kind: d.u16()?,
                    data: d.bytes(MAX_OPAQUE_FILE_DATA_LEN, "opaque file payload")?,
                },
                t => {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "invalid open_file target tag {t}"
                    )));
                }
            };
            open_files.push(OpenFileSnapshot {
                status_flags,
                offset,
                target,
            });
        }

        // 7. FdTables
        let tbl_count = d.count(MAX_FD_TABLES, "fd_tables")?;
        let mut fd_tables = Vec::with_capacity(tbl_count.min(64));
        for _ in 0..tbl_count {
            let table_id = d.u32()?;
            let nofile_limit = d.u32()?;
            let entry_count = d.count(MAX_FDS_PER_TABLE, "fd_table entries")?;
            let mut entries = Vec::with_capacity(entry_count.min(256));
            for _ in 0..entry_count {
                let fd = d.u32()?;
                let ofd_id = d.u32()?;
                let fd_flags = d.u32()?;
                entries.push(FdEntrySnapshot {
                    fd,
                    ofd_id,
                    fd_flags,
                });
            }
            fd_tables.push(FdTableSnapshot {
                table_id,
                nofile_limit,
                entries,
            });
        }

        // 8. Mount device numbers (`FsId`)
        let dev_count = d.count(MAX_MOUNTS, "mount_devs")?;
        let mut mount_devs = Vec::with_capacity(dev_count.min(64));
        for _ in 0..dev_count {
            let mountpoint = d.string(MAX_PATH_LEN, "mount_dev mountpoint")?;
            let dev = d.u64()?;
            mount_devs.push((mountpoint, dev));
        }

        if d.remaining() != 0 {
            return Err(VfsSnapshotError::Corrupt(format!(
                "{} trailing bytes after RVFS0001 payload",
                d.remaining()
            )));
        }

        let snap = Self {
            mounts,
            fs_contexts,
            pipes,
            eventfds,
            epolls,
            pty_next_id,
            ptys,
            open_files,
            fd_tables,
            mount_devs,
        };
        snap.validate()?;
        Ok(snap)
    }
}
