use super::capture::is_supported_char_dev;
use super::{
    InodePayload, InodeSnapshot, MAX_DIRENTS_PER_DIR, MAX_EPOLL_INTERESTS, MAX_EPOLLS,
    MAX_EVENTFDS, MAX_FD_TABLES, MAX_FDS_PER_TABLE, MAX_FILE_PAYLOAD_LEN, MAX_FS_CONTEXTS,
    MAX_INODES_PER_MOUNT, MAX_MOUNTS, MAX_NAME_LEN, MAX_OPAQUE_FILE_DATA_LEN, MAX_OPEN_FILES,
    MAX_PATH_LEN, MAX_PIPE_DATA_LEN, MAX_PIPES, MAX_PTYS, OpenFileTarget, PtySlaveRecordSnapshot,
    VfsSnapshot, VfsSnapshotError,
};
use crate::abi::{
    OpenFlags, S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK, file_type,
};
use crate::eventfd::EVENTFD_MAX_COUNTER;
use crate::fd_table::MAX_FD_LIMIT;
use crate::ops::{FileKind, MAX_FILE_KINDS};
use crate::pipe::{MAX_PIPE_CAPACITY, MIN_PIPE_CAPACITY, PIPE_END_BOTH};
use crate::pty::{
    MAX_PENDING_SIGNAL_EVENTS, PTY_BUF_CAPACITY, PTY_CANON_LINE_MAX, TIOCPKT_FLUSHREAD,
    TIOCPKT_FLUSHWRITE,
};
use std::collections::{HashMap, HashSet, VecDeque};

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

impl VfsSnapshot {
    pub(super) fn validate(&self) -> Result<(), VfsSnapshotError> {
        if self.mounts.len() > MAX_MOUNTS {
            return Err(VfsSnapshotError::Corrupt("too many mounts".to_owned()));
        }
        let mut seen_mountpoints = HashSet::new();
        let mut mount_ino_maps: Vec<HashMap<u64, &InodeSnapshot>> =
            Vec::with_capacity(self.mounts.len());

        for (m_idx, m) in self.mounts.iter().enumerate() {
            if m.mountpoint.is_empty()
                || !m.mountpoint.starts_with('/')
                || m.mountpoint.len() > MAX_PATH_LEN
                || m.mountpoint.as_bytes().contains(&0)
            {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mountpoint {:?}",
                    m.mountpoint
                )));
            }
            if !seen_mountpoints.insert(m.mountpoint.as_str()) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mountpoint {:?}",
                    m.mountpoint
                )));
            }
            if m.inodes.len() > MAX_INODES_PER_MOUNT {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "mount {m_idx} exceeds inode limit"
                )));
            }
            let mut ino_map: HashMap<u64, &InodeSnapshot> =
                HashMap::with_capacity(m.inodes.len().min(1024));
            let mut root_is_dir = false;
            for inode in &m.inodes {
                if ino_map.insert(inode.ino, inode).is_some() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "duplicate inode {} in mount {m_idx}",
                        inode.ino
                    )));
                }
                let ftype = file_type(inode.mode);
                let mode_matches = match &inode.payload {
                    InodePayload::Directory { .. } => ftype == S_IFDIR,
                    InodePayload::Regular { .. } => ftype == S_IFREG,
                    InodePayload::Symlink { .. } => ftype == S_IFLNK,
                    InodePayload::Fifo => ftype == S_IFIFO,
                    InodePayload::Special => matches!(ftype, S_IFCHR | S_IFBLK | S_IFSOCK),
                };
                if !mode_matches {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "inode {} in mount {m_idx} has mode type {ftype:#o} mismatched with payload",
                        inode.ino
                    )));
                }
                if inode.ino == m.root_ino
                    && matches!(inode.payload, InodePayload::Directory { .. })
                {
                    root_is_dir = true;
                }
                if let InodePayload::Regular { data, .. } = &inode.payload
                    && data.len() > MAX_FILE_PAYLOAD_LEN
                {
                    return Err(VfsSnapshotError::Corrupt(
                        "regular file payload exceeds maximum".to_owned(),
                    ));
                }
                if let InodePayload::Symlink { target } = &inode.payload
                    && (target.is_empty() || target.len() > MAX_PATH_LEN || target.contains(&0))
                {
                    return Err(VfsSnapshotError::Corrupt(
                        "invalid symlink target".to_owned(),
                    ));
                }
            }
            if !root_is_dir {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "mount {m_idx} root_ino {} missing or not a directory",
                    m.root_ino
                )));
            }

            // Validate directory entries, reject root-as-child and hard-linked directories.
            let mut dir_parents: HashMap<u64, u64> = HashMap::new();
            for inode in &m.inodes {
                if let InodePayload::Directory { children } = &inode.payload {
                    if children.len() > MAX_DIRENTS_PER_DIR {
                        return Err(VfsSnapshotError::Corrupt(
                            "directory exceeds max entries".to_owned(),
                        ));
                    }
                    let mut seen_names = HashSet::new();
                    for c in children {
                        if c.name.is_empty()
                            || c.name.len() > MAX_NAME_LEN
                            || c.name.contains(&b'/')
                            || c.name.contains(&0)
                            || c.name == b"."
                            || c.name == b".."
                        {
                            return Err(VfsSnapshotError::Corrupt(
                                "invalid directory entry name".to_owned(),
                            ));
                        }
                        if !seen_names.insert(c.name.as_slice()) {
                            return Err(VfsSnapshotError::Corrupt(
                                "duplicate directory entry name".to_owned(),
                            ));
                        }
                        let Some(target) = ino_map.get(&c.ino) else {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "dangling dirent target inode {} in mount {m_idx}",
                                c.ino
                            )));
                        };
                        if matches!(target.payload, InodePayload::Directory { .. }) {
                            if c.ino == m.root_ino {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "directory entry targets root_ino {} in mount {m_idx}",
                                    m.root_ino
                                )));
                            }
                            if dir_parents.insert(c.ino, inode.ino).is_some() {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "hard-linked directory inode {} in mount {m_idx}",
                                    c.ino
                                )));
                            }
                        }
                    }
                }
            }

            // Iterative 3-color DFS over all directory inodes to reject any directory cycle
            // (including self-loops and disconnected cycles unreachable from root_ino).
            let mut color: HashMap<u64, u8> = HashMap::new();
            let mut dfs_stack: Vec<(u64, usize)> = Vec::new();
            for inode in &m.inodes {
                if !matches!(inode.payload, InodePayload::Directory { .. })
                    || color.contains_key(&inode.ino)
                {
                    continue;
                }
                color.insert(inode.ino, 1);
                dfs_stack.push((inode.ino, 0));
                while let Some(&(cur_ino, _)) = dfs_stack.last() {
                    let InodePayload::Directory { children } = &ino_map[&cur_ino].payload else {
                        unreachable!();
                    };
                    let mut next_push: Option<u64> = None;
                    let idx_ref = &mut dfs_stack.last_mut().unwrap().1;
                    while *idx_ref < children.len() {
                        let child_ino = children[*idx_ref].ino;
                        *idx_ref += 1;
                        if !matches!(ino_map[&child_ino].payload, InodePayload::Directory { .. }) {
                            continue;
                        }
                        match color.get(&child_ino).copied() {
                            Some(1) => {
                                return Err(VfsSnapshotError::Corrupt(format!(
                                    "directory cycle involving inode {child_ino} in mount {m_idx}"
                                )));
                            }
                            Some(2) => {}
                            _ => {
                                next_push = Some(child_ino);
                                break;
                            }
                        }
                    }
                    if let Some(child_ino) = next_push {
                        color.insert(child_ino, 1);
                        dfs_stack.push((child_ino, 0));
                    } else {
                        color.insert(cur_ino, 2);
                        dfs_stack.pop();
                    }
                }
            }

            // Verify every directory unreachable from root_ino (an unlinked-but-open directory)
            // has no children and no parent directory entry.
            let mut reachable_dirs: HashSet<u64> = HashSet::new();
            let mut bfs: VecDeque<u64> = VecDeque::new();
            reachable_dirs.insert(m.root_ino);
            bfs.push_back(m.root_ino);
            while let Some(dir_ino) = bfs.pop_front() {
                if let InodePayload::Directory { children } = &ino_map[&dir_ino].payload {
                    for c in children {
                        if matches!(ino_map[&c.ino].payload, InodePayload::Directory { .. })
                            && reachable_dirs.insert(c.ino)
                        {
                            bfs.push_back(c.ino);
                        }
                    }
                }
            }
            for inode in &m.inodes {
                if let InodePayload::Directory { children } = &inode.payload
                    && !reachable_dirs.contains(&inode.ino)
                {
                    if !children.is_empty() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "unlinked directory inode {} in mount {m_idx} is not empty",
                            inode.ino
                        )));
                    }
                    if dir_parents.contains_key(&inode.ino) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "unreachable directory inode {} in mount {m_idx} has a parent entry",
                            inode.ino
                        )));
                    }
                }
            }

            mount_ino_maps.push(ino_map);
        }

        if self.fs_contexts.len() > MAX_FS_CONTEXTS {
            return Err(VfsSnapshotError::Corrupt("too many FsContexts".to_owned()));
        }
        let mut seen_ctxs = HashSet::new();
        for c in &self.fs_contexts {
            if !seen_ctxs.insert(c.context_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FsContext id {}",
                    c.context_id
                )));
            }
            if c.cwd_path.is_empty()
                || c.cwd_path.len() > MAX_PATH_LEN
                || c.root_path.is_empty()
                || c.root_path.len() > MAX_PATH_LEN
            {
                return Err(VfsSnapshotError::Corrupt(
                    "invalid FsContext path".to_owned(),
                ));
            }
            if c.ctty_pty_id == u64::MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FsContext {} ctty_pty_id must be < u64::MAX",
                    c.context_id
                )));
            }
        }

        if self.pipes.len() > MAX_PIPES {
            return Err(VfsSnapshotError::Corrupt("too many pipes".to_owned()));
        }
        let mut seen_fifo_targets: HashSet<(u32, u64)> = HashSet::new();
        for (i, p) in self.pipes.iter().enumerate() {
            let cap = p.capacity as usize;
            if !(MIN_PIPE_CAPACITY..=MAX_PIPE_CAPACITY).contains(&cap) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} capacity {cap} out of bounds"
                )));
            }
            if p.data.len() > cap || p.data.len() > MAX_PIPE_DATA_LEN {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pipe {i} data len {} exceeds capacity {cap}",
                    p.data.len()
                )));
            }
            if let Some((m_idx, ino)) = p.fifo_target {
                let map = mount_ino_maps.get(m_idx as usize).ok_or_else(|| {
                    VfsSnapshotError::Corrupt(format!("pipe {i} invalid fifo mount_idx {m_idx}"))
                })?;
                let target_inode = map.get(&ino).ok_or_else(|| {
                    VfsSnapshotError::Corrupt(format!("pipe {i} invalid fifo ino {ino}"))
                })?;
                if !matches!(target_inode.payload, InodePayload::Fifo) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "pipe {i} fifo_target ({m_idx}, {ino}) is not a FIFO inode"
                    )));
                }
                if !seen_fifo_targets.insert((m_idx, ino)) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "duplicate pipe fifo_target ({m_idx}, {ino})"
                    )));
                }
            }
        }

        if self.eventfds.len() > MAX_EVENTFDS {
            return Err(VfsSnapshotError::Corrupt("too many eventfds".to_owned()));
        }
        for (i, e) in self.eventfds.iter().enumerate() {
            if e.counter > EVENTFD_MAX_COUNTER {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "eventfd {i} counter overflows EVENTFD_MAX_COUNTER"
                )));
            }
        }

        if self.ptys.len() > MAX_PTYS {
            return Err(VfsSnapshotError::Corrupt("too many ptys".to_owned()));
        }
        if self.pty_next_id == 0 {
            return Err(VfsSnapshotError::Corrupt("pty_next_id is 0".to_owned()));
        }
        let mut seen_pty_ids = HashSet::with_capacity(self.ptys.len());
        let mut seen_pty_indices = HashSet::with_capacity(self.ptys.len());
        for (i, p) in self.ptys.iter().enumerate() {
            if p.id == 0 || p.id == u64::MAX || !seen_pty_ids.insert(p.id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} invalid or duplicate id {}",
                    p.id
                )));
            }
            if !seen_pty_indices.insert(p.index) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} duplicate index {}",
                    p.index
                )));
            }
            if p.fg_pgrp < 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} negative fg_pgrp {}",
                    p.fg_pgrp
                )));
            }
            if (p.pkt_status & !(TIOCPKT_FLUSHREAD | TIOCPKT_FLUSHWRITE)) != 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} invalid pkt_status {:#x}",
                    p.pkt_status
                )));
            }
            if p.canon_line.len() > PTY_CANON_LINE_MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} canon_line exceeds maximum"
                )));
            }
            if p.master_read_buf.len() > PTY_BUF_CAPACITY {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} master_read_buf exceeds capacity"
                )));
            }
            if p.slave_ready.len() > PTY_BUF_CAPACITY {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} slave_ready record count exceeds bound"
                )));
            }
            let mut ready_bytes = 0usize;
            for rec in &p.slave_ready {
                let len = match rec {
                    PtySlaveRecordSnapshot::Line(v) | PtySlaveRecordSnapshot::Raw(v) => {
                        if v.is_empty() {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "pty {i} empty slave_ready data record"
                            )));
                        }
                        v.len()
                    }
                    PtySlaveRecordSnapshot::Eof => 0,
                };
                ready_bytes = ready_bytes.saturating_add(len);
                if ready_bytes > PTY_BUF_CAPACITY {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "pty {i} slave_ready bytes exceed capacity"
                    )));
                }
            }
            if p.pending_signals.len() > MAX_PENDING_SIGNAL_EVENTS {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} pending_signals exceeds bound"
                )));
            }
        }

        if self.open_files.len() > MAX_OPEN_FILES {
            return Err(VfsSnapshotError::Corrupt("too many open files".to_owned()));
        }
        let mut pty_master_counts = vec![0u32; self.ptys.len()];
        let mut pty_slave_counts = vec![0u32; self.ptys.len()];
        // An eventfd or an epoll instance is destroyed by the release of its one description.
        let mut eventfd_claimed = vec![false; self.eventfds.len()];
        let mut epoll_claimed = vec![false; self.epolls.len()];
        for (i, ofd) in self.open_files.iter().enumerate() {
            match &ofd.target {
                OpenFileTarget::MountInode {
                    mount_idx,
                    ino,
                    file_kind,
                } => {
                    let map = mount_ino_maps.get(*mount_idx as usize).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!("ofd {i} invalid mount_idx {mount_idx}"))
                    })?;
                    let target_inode = map.get(ino).ok_or_else(|| {
                        VfsSnapshotError::Corrupt(format!("ofd {i} invalid inode {ino}"))
                    })?;
                    let kind = FileKind::from_raw(*file_kind);
                    let kind_matches = matches!(
                        (&target_inode.payload, kind),
                        (InodePayload::Regular { .. }, FileKind::REGULAR)
                            | (InodePayload::Directory { .. }, FileKind::DIRECTORY)
                            | (InodePayload::Symlink { .. }, FileKind::SYMLINK)
                    );
                    if !kind_matches {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} file_kind {} does not match target inode {ino} payload",
                            kind.raw()
                        )));
                    }
                }
                OpenFileTarget::ImagePath { path, file_kind } => {
                    if path.len() > MAX_PATH_LEN
                        || path.first() != Some(&b'/')
                        || path.contains(&0)
                        || (path.len() > 1
                            && path[1..]
                                .split(|&b| b == b'/')
                                .any(|c| c.is_empty() || c == b"." || c == b".."))
                        || !matches!(
                            FileKind::from_raw(*file_kind),
                            FileKind::EXTENT_FILE | FileKind::DIRECTORY | FileKind::SYMLINK
                        )
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid image path or kind"
                        )));
                    }
                }
                OpenFileTarget::CharDev { path, char_dev_tag } => {
                    if path.len() > MAX_PATH_LEN
                        || path.as_bytes().contains(&0)
                        || (!path.is_empty() && !path.starts_with('/'))
                        || !is_supported_char_dev(*char_dev_tag)
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid char dev"
                        )));
                    }
                }
                OpenFileTarget::Pipe {
                    pipe_idx,
                    backend_aux,
                    fifo_mount_inode,
                } => {
                    if (*pipe_idx as usize) >= self.pipes.len() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pipe_idx {pipe_idx}"
                        )));
                    }
                    if (*backend_aux & 3) > PIPE_END_BOTH {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pipe end tag {}",
                            *backend_aux & 3
                        )));
                    }
                    if let Some((m_idx, ino)) = fifo_mount_inode {
                        let map = mount_ino_maps.get(*m_idx as usize).ok_or_else(|| {
                            VfsSnapshotError::Corrupt(format!(
                                "ofd {i} invalid fifo mount_idx {m_idx}"
                            ))
                        })?;
                        let target_inode = map.get(ino).ok_or_else(|| {
                            VfsSnapshotError::Corrupt(format!("ofd {i} invalid fifo inode {ino}"))
                        })?;
                        if !matches!(target_inode.payload, InodePayload::Fifo) {
                            return Err(VfsSnapshotError::Corrupt(format!(
                                "ofd {i} fifo_mount_inode ({m_idx}, {ino}) is not a FIFO inode"
                            )));
                        }
                    }
                }
                OpenFileTarget::EventFd { eventfd_idx } => {
                    let Some(claimed) = eventfd_claimed.get_mut(*eventfd_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid eventfd_idx {eventfd_idx}"
                        )));
                    };
                    if core::mem::replace(claimed, true) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate eventfd OFD for eventfd_idx {eventfd_idx}"
                        )));
                    }
                }
                OpenFileTarget::Epoll { epoll_idx } => {
                    let Some(claimed) = epoll_claimed.get_mut(*epoll_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid epoll_idx {epoll_idx}"
                        )));
                    };
                    if core::mem::replace(claimed, true) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate epoll OFD for epoll_idx {epoll_idx}"
                        )));
                    }
                }
                OpenFileTarget::PtyMaster { pty_idx } => {
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} PTY master must not have O_PATH"
                        )));
                    }
                    let Some(p) = self.ptys.get(*pty_idx as usize) else {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pty_idx {pty_idx}"
                        )));
                    };
                    if !p.master_open {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} references closed PTY master {pty_idx}"
                        )));
                    }
                    let count = &mut pty_master_counts[*pty_idx as usize];
                    *count = count.saturating_add(1);
                    if *count > 1 {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "duplicate PTY master OFD for pty_idx {pty_idx}"
                        )));
                    }
                }
                OpenFileTarget::PtySlave { pty_idx, .. } => {
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} PTY slave must not have O_PATH"
                        )));
                    }
                    if (*pty_idx as usize) >= self.ptys.len() {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid pty_idx {pty_idx}"
                        )));
                    }
                    pty_slave_counts[*pty_idx as usize] =
                        pty_slave_counts[*pty_idx as usize].saturating_add(1);
                }
                OpenFileTarget::Opaque { file_kind, data } => {
                    let kind = FileKind::from_raw(*file_kind);
                    if (*file_kind as usize) >= MAX_FILE_KINDS
                        || matches!(
                            kind,
                            FileKind::UNKNOWN
                                | FileKind::REGULAR
                                | FileKind::DIRECTORY
                                | FileKind::SYMLINK
                                | FileKind::CHAR_DEV
                                | FileKind::PIPE
                                | FileKind::EVENTFD
                                | FileKind::EPOLL
                                | FileKind::PTY_MASTER
                                | FileKind::PTY_SLAVE
                                | FileKind::EXTENT_FILE
                        )
                    {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid opaque file_kind {file_kind}"
                        )));
                    }
                    if OpenFlags::from_bits(ofd.status_flags).contains(OpenFlags::PATH) {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} opaque file must not have O_PATH"
                        )));
                    }
                    if data.is_empty() || data.len() > MAX_OPAQUE_FILE_DATA_LEN {
                        return Err(VfsSnapshotError::Corrupt(format!(
                            "ofd {i} invalid opaque file payload length {}",
                            data.len()
                        )));
                    }
                }
            }
        }
        for (i, p) in self.ptys.iter().enumerate() {
            if !p.master_open && pty_slave_counts[i] == 0 {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {i} has closed master and zero open slave descriptors"
                )));
            }
        }

        if self.epolls.len() > MAX_EPOLLS {
            return Err(VfsSnapshotError::Corrupt(
                "too many epoll instances".to_owned(),
            ));
        }
        for (i, ep) in self.epolls.iter().enumerate() {
            if ep.interests.len() > MAX_EPOLL_INTERESTS {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "epoll {i} exceeds interest limit"
                )));
            }
            let mut seen_keys = HashSet::new();
            for it in &ep.interests {
                if (it.target_ofd_id as usize) >= self.open_files.len() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "epoll {i} interest target_ofd_id {} out of range",
                        it.target_ofd_id
                    )));
                }
                if !seen_keys.insert((it.target_fd, it.target_ofd_id)) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "epoll {i} duplicate interest ({}, {})",
                        it.target_fd, it.target_ofd_id
                    )));
                }
            }
        }

        if self.fd_tables.len() > MAX_FD_TABLES {
            return Err(VfsSnapshotError::Corrupt("too many FdTables".to_owned()));
        }
        let mut seen_tbls = HashSet::new();
        for t in &self.fd_tables {
            if !seen_tbls.insert(t.table_id) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate FdTable id {}",
                    t.table_id
                )));
            }
            if t.nofile_limit == 0 || t.nofile_limit > MAX_FD_LIMIT {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FdTable {} invalid nofile_limit {}",
                    t.table_id, t.nofile_limit
                )));
            }
            if t.entries.len() > MAX_FDS_PER_TABLE {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "FdTable {} exceeds max FDs",
                    t.table_id
                )));
            }
            let mut seen_fds = HashSet::new();
            for e in &t.entries {
                if e.fd >= t.nofile_limit {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} fd {} >= nofile_limit {}",
                        t.table_id, e.fd, t.nofile_limit
                    )));
                }
                if !seen_fds.insert(e.fd) {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} duplicate fd {}",
                        t.table_id, e.fd
                    )));
                }
                if (e.ofd_id as usize) >= self.open_files.len() {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "FdTable {} fd {} invalid ofd_id {}",
                        t.table_id, e.fd, e.ofd_id
                    )));
                }
            }
        }

        if self.mount_devs.len() > MAX_MOUNTS {
            return Err(VfsSnapshotError::Corrupt(
                "too many mount_devs entries".to_owned(),
            ));
        }
        let mut seen_mount_dev_paths = HashSet::with_capacity(self.mount_devs.len());
        let mut seen_mount_dev_ids = HashSet::with_capacity(self.mount_devs.len());
        for (path, dev) in &self.mount_devs {
            if path.is_empty() || !path.starts_with('/') || path.len() > MAX_PATH_LEN {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mount_devs mountpoint {path:?}"
                )));
            }
            if *dev == 0 || *dev == u64::MAX {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "invalid mount_devs FsId {dev} for {path:?}"
                )));
            }
            if !seen_mount_dev_paths.insert(path.as_str()) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mount_devs mountpoint {path:?}"
                )));
            }
            if !seen_mount_dev_ids.insert(*dev) {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate mount_devs FsId {dev}"
                )));
            }
        }

        Ok(())
    }

    /// Cross-check externally owned PTY master ids (the restore-side mirror of
    /// `external_master_ptys` on capture) against this snapshot's PTYs and guest
    /// `PtyMaster` open file descriptions.
    pub fn validate_external_master_ptys(
        &self,
        external_master_ptys: &[u64],
    ) -> Result<(), VfsSnapshotError> {
        let mut has_guest_master = vec![false; self.ptys.len()];
        for (i, ofd) in self.open_files.iter().enumerate() {
            if let OpenFileTarget::PtyMaster { pty_idx } = ofd.target {
                let Some(slot) = has_guest_master.get_mut(pty_idx as usize) else {
                    return Err(VfsSnapshotError::Corrupt(format!(
                        "ofd {i} invalid pty_idx {pty_idx}"
                    )));
                };
                *slot = true;
            }
        }
        let mut has_external_master = vec![false; self.ptys.len()];
        for &ext_id in external_master_ptys {
            let Some(pty_idx) = self.ptys.iter().position(|p| p.id == ext_id) else {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} missing from VFS snapshot"
                )));
            };
            if !self.ptys[pty_idx].master_open {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} references closed PTY master"
                )));
            }
            if has_guest_master[pty_idx] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "external PTY master {ext_id} conflicts with guest PTY master description"
                )));
            }
            if has_external_master[pty_idx] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "duplicate external PTY master {ext_id}"
                )));
            }
            has_external_master[pty_idx] = true;
        }
        for (i, p) in self.ptys.iter().enumerate() {
            if p.master_open && !has_guest_master[i] && !has_external_master[i] {
                return Err(VfsSnapshotError::Corrupt(format!(
                    "pty {} has open master without guest or external owner",
                    p.id
                )));
            }
        }
        Ok(())
    }
}
