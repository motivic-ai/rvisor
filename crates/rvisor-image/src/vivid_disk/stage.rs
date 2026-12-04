use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use rvisor_blob::{BlobId, BlobStore};

use crate::error::ImageError;
use crate::format::{ImageIndex, ImageXattr, InodeKind};

use super::tools::{
    bytes_to_os_str, create_private_dir, create_staged_file, create_symlink_unix, set_mode_unix,
    strip_host_xattrs,
};
use super::tree::{DiskNode, MergedTree, NodePayload};
use super::{
    E2FSPROGS_FAKE_TIME_SECS, EXT4_MAX_TIME_SEC, EXT4_MIN_TIME_SEC, ROOT_DISK_BLOCK_SIZE,
    STAGE_BUF_SIZE,
};

impl MergedTree {
    /// Stage all directories, regular files (with hard links and sparse holes preserved), and
    /// symlinks into `staging_dir` as the invoking user with readable/writable permissions.
    pub(super) fn stage<S: BlobStore + ?Sized>(
        &self,
        store: &S,
        image: &ImageIndex,
        staging_dir: &Path,
        size_bytes: u64,
    ) -> Result<HashMap<usize, Vec<Vec<u8>>>, ImageError> {
        let mut host_xattrs = HashMap::new();
        strip_host_xattrs(staging_dir, 0, &mut host_xattrs)?;
        let mut staged_first_path: Vec<Option<PathBuf>> = vec![None; self.nodes.len()];
        let mut scratch = vec![0u8; STAGE_BUF_SIZE];
        let mut written_bytes = 0u64;

        enum Frame {
            Dir(usize, PathBuf),
        }

        let mut stack = vec![Frame::Dir(0, staging_dir.to_path_buf())];

        while let Some(Frame::Dir(dir_idx, host_dir)) = stack.pop() {
            let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                unreachable!("Frame::Dir always refers to a directory");
            };

            let mut subdirs: Vec<(usize, PathBuf)> = Vec::new();

            for (name, &child_idx) in children {
                let child = &self.nodes[child_idx];
                if child.is_special() {
                    // Created in debugfs Phase 1 via `mknod`.
                    continue;
                }

                let child_host_path = host_dir.join(bytes_to_os_str(name)?);

                match &child.payload {
                    NodePayload::Directory(_) => {
                        create_private_dir(&child_host_path)?;
                        strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                        subdirs.push((child_idx, child_host_path));
                    }
                    NodePayload::ImageRegular { image_inode, size } => {
                        if let Some(first_path) = &staged_first_path[child_idx] {
                            fs::hard_link(first_path, &child_host_path)?;
                        } else {
                            let img_ino = &image.inodes[(image_inode.0 - 1) as usize];
                            let start = img_ino.data_start as usize;
                            let end = start + img_ino.data_len as usize;
                            let extents = &image.extents[start..end];
                            stage_image_regular(
                                store,
                                &image.refs,
                                extents,
                                *size,
                                &child_host_path,
                                &mut scratch,
                                &mut written_bytes,
                                size_bytes,
                            )?;
                            set_mode_unix(&child_host_path, 0o600)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::OverlayRegular(bytes) => {
                        if let Some(first_path) = &staged_first_path[child_idx] {
                            fs::hard_link(first_path, &child_host_path)?;
                        } else {
                            stage_overlay_regular(
                                bytes,
                                &child_host_path,
                                &mut written_bytes,
                                size_bytes,
                            )?;
                            set_mode_unix(&child_host_path, 0o600)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::Symlink(target) => {
                        // `mke2fs -d` does not keep a hard link between symlinks: only the
                        // first name is staged, and debugfs links the others to it.
                        if staged_first_path[child_idx].is_none() {
                            create_symlink_unix(target, &child_host_path)?;
                            strip_host_xattrs(&child_host_path, child_idx, &mut host_xattrs)?;
                            staged_first_path[child_idx] = Some(child_host_path);
                        }
                    }
                    NodePayload::CharDevice { .. }
                    | NodePayload::BlockDevice { .. }
                    | NodePayload::Fifo => unreachable!("skipped above"),
                }
            }

            for (sub_idx, sub_path) in subdirs.into_iter().rev() {
                stack.push(Frame::Dir(sub_idx, sub_path));
            }
        }

        Ok(host_xattrs)
    }

    /// Generate the `debugfs -w -f` script in three deterministic phases:
    /// 1. Special inodes (`mknod`), plus `ln` + `links_count` for every further name of a
    ///    special inode or a symlink
    /// 2. Extended attributes (`ea_rm` for what the host added, `ea_set -f <seq> -- <target> <attr>`)
    /// 3. Inode metadata (`mode`, `uid`, `gid`, `atime`, `ctime`, `mtime`, `crtime`, `*_extra`)
    ///
    /// Uses `cd "./<dir>"` / `cd ".."` so per-file commands address `"./<name>"` (immune to
    /// leading `-`, `<inode>` syntax, and `BUFSIZ` path-length limits, and O(1) directory lookup).
    pub(super) fn write_debugfs_script(
        &self,
        script_path: &Path,
        xattr_dir: &Path,
        host_xattrs: &HashMap<usize, Vec<Vec<u8>>>,
    ) -> Result<(u64, u64), ImageError> {
        let (has_special, has_xattr, relink) = self.compute_subtree_flags(host_xattrs);
        let file = File::create(script_path)?;
        let mut w = BufWriter::with_capacity(64 * 1024, file);

        // Phase 1: special nodes (`mknod` + `ln` + `links_count`).
        let mut special_inode_count = 0u64;
        if has_special[0] {
            let mut special_first_path: HashMap<usize, Vec<u8>> = HashMap::new();
            let mut deferred_links: Vec<(usize, Vec<u8>)> = Vec::new();
            let mut link_counts: HashMap<usize, u32> = HashMap::new();

            enum Walk {
                EnterDir(usize, Vec<u8>, Vec<u8>), // (node_idx, name, abs_path)
                DirBody(usize, Vec<u8>),           // (node_idx, abs_path)
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0, b"/".to_vec())];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name, abs_path) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx, abs_path));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx, abs_path) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            let child = &self.nodes[child_idx];
                            if child.is_special() || relink[child_idx] {
                                let mut child_abs = abs_path.clone();
                                if child_abs.len() > 1 {
                                    child_abs.push(b'/');
                                }
                                child_abs.extend_from_slice(name);

                                if let std::collections::hash_map::Entry::Vacant(e) =
                                    special_first_path.entry(child_idx)
                                {
                                    // A symlink's first name is already there from staging.
                                    if child.is_special() {
                                        w.write_all(b"mknod ")?;
                                        write_ss_quoted(&mut w, name)?;
                                        match child.payload {
                                            NodePayload::CharDevice { major, minor } => {
                                                writeln!(w, " c {major} {minor}")?;
                                            }
                                            NodePayload::BlockDevice { major, minor } => {
                                                writeln!(w, " b {major} {minor}")?;
                                            }
                                            NodePayload::Fifo => {
                                                w.write_all(b" p\n")?;
                                            }
                                            _ => unreachable!("is_special"),
                                        }
                                        special_inode_count += 1;
                                    }
                                    e.insert(child_abs);
                                    link_counts.insert(child_idx, 1);
                                } else {
                                    deferred_links.push((child_idx, child_abs));
                                    *link_counts.entry(child_idx).or_insert(1) += 1;
                                }
                            } else if child.kind == InodeKind::Directory && has_special[child_idx] {
                                let mut child_abs = abs_path.clone();
                                if child_abs.len() > 1 {
                                    child_abs.push(b'/');
                                }
                                child_abs.extend_from_slice(name);
                                subdirs.push((child_idx, name.clone(), child_abs));
                            }
                        }
                        for (sub_idx, sub_name, sub_abs) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name, sub_abs));
                        }
                    }
                }
            }

            if !deferred_links.is_empty() {
                w.write_all(b"cd \"/\"\n")?;
                for (node_idx, link_abs) in &deferred_links {
                    let first_abs = &special_first_path[node_idx];
                    w.write_all(b"ln ")?;
                    write_ss_quoted(&mut w, first_abs)?;
                    w.write_all(b" ")?;
                    write_ss_quoted(&mut w, link_abs)?;
                    w.write_all(b"\n")?;
                }
                let mut updated = vec![false; self.nodes.len()];
                for (node_idx, _) in &deferred_links {
                    if !updated[*node_idx] {
                        updated[*node_idx] = true;
                        let first_abs = &special_first_path[node_idx];
                        let nlink = link_counts[node_idx];
                        w.write_all(b"sif ")?;
                        write_ss_quoted(&mut w, first_abs)?;
                        writeln!(w, " links_count {nlink}")?;
                    }
                }
            }
        }

        // Phase 2: extended attributes (`ea_set -f <seq> -- <target> <attr>`).
        let mut xattr_count = 0u64;
        if has_xattr[0] {
            let mut xattr_visited = vec![false; self.nodes.len()];

            // Root xattrs first (if any).
            xattr_visited[0] = true;
            write_xattr_cmds(
                &mut w,
                xattr_dir,
                &mut xattr_count,
                None,
                &self.nodes[0],
                host_xattrs.get(&0),
            )?;

            enum Walk {
                EnterDir(usize, Vec<u8>),
                DirBody(usize),
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0)];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            let child = &self.nodes[child_idx];
                            if !xattr_visited[child_idx] {
                                xattr_visited[child_idx] = true;
                                write_xattr_cmds(
                                    &mut w,
                                    xattr_dir,
                                    &mut xattr_count,
                                    Some(name),
                                    child,
                                    host_xattrs.get(&child_idx),
                                )?;
                            }
                            if child.kind == InodeKind::Directory && has_xattr[child_idx] {
                                subdirs.push((child_idx, name.clone()));
                            }
                        }
                        for (sub_idx, sub_name) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name));
                        }
                    }
                }
            }
        }

        // Phase 3: inode metadata (`mode`, `uid`, `gid`, timestamps) on every unique inode.
        {
            let mut meta_visited = vec![false; self.nodes.len()];
            let (fake_lo, fake_extra) = encode_ext4_time(E2FSPROGS_FAKE_TIME_SECS, 0);

            enum Walk {
                EnterDir(usize, Vec<u8>),
                DirBody(usize),
                LeaveDir,
            }

            let mut stack = vec![Walk::DirBody(0)];
            while let Some(frame) = stack.pop() {
                match frame {
                    Walk::EnterDir(dir_idx, name) => {
                        w.write_all(b"cd ")?;
                        write_ss_quoted_dot_slash(&mut w, &name)?;
                        w.write_all(b"\n")?;
                        stack.push(Walk::LeaveDir);
                        stack.push(Walk::DirBody(dir_idx));
                    }
                    Walk::LeaveDir => {
                        w.write_all(b"cd \"..\"\n")?;
                    }
                    Walk::DirBody(dir_idx) => {
                        let NodePayload::Directory(children) = &self.nodes[dir_idx].payload else {
                            continue;
                        };
                        let mut subdirs = Vec::new();
                        for (name, &child_idx) in children {
                            if !meta_visited[child_idx] {
                                meta_visited[child_idx] = true;
                                write_inode_meta_cmds(
                                    &mut w,
                                    Some(name),
                                    &self.nodes[child_idx],
                                    fake_lo,
                                    fake_extra,
                                )?;
                            }
                            if self.nodes[child_idx].kind == InodeKind::Directory {
                                subdirs.push((child_idx, name.clone()));
                            }
                        }
                        for (sub_idx, sub_name) in subdirs.into_iter().rev() {
                            stack.push(Walk::EnterDir(sub_idx, sub_name));
                        }
                    }
                }
            }

            // Root inode metadata last (cwd is back at "/").
            meta_visited[0] = true;
            write_inode_meta_cmds(&mut w, None, &self.nodes[0], fake_lo, fake_extra)?;
        }

        w.flush()?;
        Ok((xattr_count, special_inode_count))
    }

    /// Bottom-up pass marking which directory subtrees contain any special node or any xattr, so
    /// Phases 1 and 2 skip empty subtrees cleanly.
    ///
    /// The third list marks symlinks with more than one name: their further names are linked by
    /// the script, so their directories count as holding a special node.
    fn compute_subtree_flags(
        &self,
        host_xattrs: &HashMap<usize, Vec<Vec<u8>>>,
    ) -> (Vec<bool>, Vec<bool>, Vec<bool>) {
        let n = self.nodes.len();
        let mut names = vec![0u32; n];
        for node in &self.nodes {
            if let NodePayload::Directory(children) = &node.payload {
                for &child_idx in children.values() {
                    names[child_idx] += 1;
                }
            }
        }
        let relink: Vec<bool> = (0..n)
            .map(|idx| self.nodes[idx].kind == InodeKind::Symlink && names[idx] > 1)
            .collect();
        let mut order = Vec::new();
        let mut seen = vec![false; n];
        let mut stack = vec![0usize];
        while let Some(idx) = stack.pop() {
            if seen[idx] {
                continue;
            }
            seen[idx] = true;
            order.push(idx);
            if let NodePayload::Directory(children) = &self.nodes[idx].payload {
                for &child_idx in children.values() {
                    if !seen[child_idx] {
                        stack.push(child_idx);
                    }
                }
            }
        }

        // A node's own flags first: one with names in several directories is reached through
        // one of them only, and the others must see its flags whatever the order.
        let mut has_special: Vec<bool> = (0..n)
            .map(|idx| self.nodes[idx].is_special() || relink[idx])
            .collect();
        let mut has_xattr: Vec<bool> = (0..n)
            .map(|idx| !self.nodes[idx].xattrs.is_empty() || host_xattrs.contains_key(&idx))
            .collect();
        for &idx in order.iter().rev() {
            if let NodePayload::Directory(children) = &self.nodes[idx].payload {
                for &child_idx in children.values() {
                    has_special[idx] |= has_special[child_idx];
                    has_xattr[idx] |= has_xattr[child_idx];
                }
            }
        }
        (has_special, has_xattr, relink)
    }
}

// ---------------------------------------------------------------------------
// Staging helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn stage_image_regular<S: BlobStore + ?Sized>(
    store: &S,
    refs: &[BlobId],
    extents: &[crate::format::ImageExtent],
    size: u64,
    dst: &Path,
    scratch: &mut [u8],
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    let mut file = create_staged_file(dst)?;
    if size == 0 {
        return Ok(());
    }
    file.set_len(size)?;
    let mut file_pos = 0u64;

    for ext in extents {
        let blob_id = refs[ext.ref_index as usize];
        let mut remaining = ext.len as usize;
        let mut cur_blob_off = u64::from(ext.blob_offset);
        let mut cur_file_off = ext.file_offset;

        while remaining > 0 {
            let n = remaining.min(scratch.len());
            let buf = &mut scratch[..n];
            store.get_range_into(&blob_id, cur_blob_off, buf)?;
            write_sparse_slice(
                &mut file,
                &mut file_pos,
                cur_file_off,
                buf,
                written_bytes,
                size_bytes,
            )?;
            cur_blob_off += n as u64;
            cur_file_off += n as u64;
            remaining -= n;
        }
    }

    Ok(())
}

fn stage_overlay_regular(
    bytes: &[u8],
    dst: &Path,
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    let mut file = create_staged_file(dst)?;
    if bytes.is_empty() {
        return Ok(());
    }
    file.set_len(bytes.len() as u64)?;
    let mut file_pos = 0u64;
    write_sparse_slice(
        &mut file,
        &mut file_pos,
        0,
        bytes,
        written_bytes,
        size_bytes,
    )
}

/// Write `data` to `file` at `file_offset`, skipping all-zero 4 KiB blocks so sparse holes stay
/// unallocated in staging, and enforcing `written_bytes <= size_bytes`.
fn write_sparse_slice(
    file: &mut File,
    file_pos: &mut u64,
    mut file_offset: u64,
    mut data: &[u8],
    written_bytes: &mut u64,
    size_bytes: u64,
) -> Result<(), ImageError> {
    while !data.is_empty() {
        // Split on 4 KiB boundaries when aligned so whole-block zero runs stay holes.
        let step = if file_offset.is_multiple_of(ROOT_DISK_BLOCK_SIZE)
            && data.len() >= ROOT_DISK_BLOCK_SIZE as usize
        {
            ROOT_DISK_BLOCK_SIZE as usize
        } else {
            let until_next = (ROOT_DISK_BLOCK_SIZE - (file_offset % ROOT_DISK_BLOCK_SIZE)) as usize;
            data.len().min(until_next)
        };
        let chunk = &data[..step];
        if !is_all_zero(chunk) {
            *written_bytes = written_bytes.saturating_add(step as u64);
            if *written_bytes > size_bytes {
                return Err(ImageError::RootDiskTooSmall {
                    requested: size_bytes,
                    required: *written_bytes,
                    detail: format!(
                        "staged data bytes ({}) would exceed size_bytes ({size_bytes})",
                        *written_bytes
                    ),
                });
            }
            if *file_pos != file_offset {
                file.seek(SeekFrom::Start(file_offset))?;
                *file_pos = file_offset;
            }
            file.write_all(chunk)?;
            *file_pos += step as u64;
        }
        file_offset += step as u64;
        data = &data[step..];
    }
    Ok(())
}

pub(crate) fn is_all_zero(bytes: &[u8]) -> bool {
    let (prefix, middle, suffix) = {
        let len = bytes.len();
        let mut i = 0;
        while i < len && i < 8 && !std::ptr::from_ref(&bytes[i]).addr().is_multiple_of(8) {
            i += 1;
        }
        let mid_end = i + ((len - i) / 8) * 8;
        (&bytes[..i], &bytes[i..mid_end], &bytes[mid_end..])
    };
    if prefix.iter().any(|&b| b != 0) || suffix.iter().any(|&b| b != 0) {
        return false;
    }
    let (chunks, _) = middle.as_chunks::<8>();
    chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0)
}

// ---------------------------------------------------------------------------
// debugfs script formatting & quoting
// ---------------------------------------------------------------------------

pub(super) fn validate_debugfs_token(
    bytes: &[u8],
    what: &'static str,
    context_path: &[u8],
) -> Result<(), ImageError> {
    if bytes.is_empty() {
        return Err(ImageError::InvalidPath(format!(
            "empty {what} at {:?}",
            String::from_utf8_lossy(context_path)
        )));
    }
    if bytes.contains(&0) {
        return Err(ImageError::InvalidPath(format!(
            "{what} at {:?} contains NUL byte",
            String::from_utf8_lossy(context_path)
        )));
    }
    if bytes.contains(&b'\n') || bytes.contains(&b'\r') {
        return Err(ImageError::InvalidPath(format!(
            "{what} at {:?} contains newline or carriage return, which debugfs cannot express",
            String::from_utf8_lossy(context_path)
        )));
    }
    Ok(())
}

/// Length of `bytes` when quoted for e2fsprogs `libss` (`ss_parse`): wrapped in `"..."` with
/// every `"` doubled to `""`.
pub(super) fn ss_quoted_len(bytes: &[u8]) -> usize {
    2 + bytes.len() + bytes.iter().filter(|&&b| b == b'"').count()
}

/// Write `bytes` quoted for e2fsprogs `libss` (`ss_parse`): wrapped in `"..."` with every `"`
/// doubled to `""`. Backslashes are literal in `ss_parse` and MUST NOT be escaped.
pub(super) fn write_ss_quoted<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    w.write_all(b"\"")?;
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            w.write_all(&bytes[start..=i])?;
            w.write_all(b"\"")?;
            start = i + 1;
        }
    }
    w.write_all(&bytes[start..])?;
    w.write_all(b"\"")
}

/// Write `"./<name>"` quoted for `libss` so names starting with `-` or `<` are always treated as
/// relative filenames in `cwd` rather than flags or `<inode>` references.
fn write_ss_quoted_dot_slash<W: Write>(w: &mut W, name: &[u8]) -> io::Result<()> {
    w.write_all(b"\"./")?;
    let mut start = 0;
    for (i, &b) in name.iter().enumerate() {
        if b == b'"' {
            w.write_all(&name[start..=i])?;
            w.write_all(b"\"")?;
            start = i + 1;
        }
    }
    w.write_all(&name[start..])?;
    w.write_all(b"\"")
}

fn write_xattr_cmd<W: Write>(
    w: &mut W,
    xattr_dir: &Path,
    xattr_seq: &mut u64,
    rel_name: Option<&[u8]>,
    xattr: &ImageXattr,
) -> Result<(), ImageError> {
    let seq = *xattr_seq;
    *xattr_seq += 1;
    let file_name = format!("{seq}");
    fs::write(xattr_dir.join(&file_name), &xattr.value)?;

    write!(w, "ea_set -f \"{file_name}\" -- ")?;
    match rel_name {
        Some(name) => write_ss_quoted_dot_slash(w, name)?,
        None => w.write_all(b"\"/\"")?,
    }
    w.write_all(b" ")?;
    write_ss_quoted(w, &xattr.name)?;
    w.write_all(b"\n")?;
    Ok(())
}

/// The xattr commands of one inode: `ea_rm` for what the host kept on its staged entry and the
/// image does not set, then one `ea_set` per attribute of the image.
pub(super) fn write_xattr_cmds<W: Write>(
    w: &mut W,
    xattr_dir: &Path,
    xattr_seq: &mut u64,
    rel_name: Option<&[u8]>,
    node: &DiskNode,
    host: Option<&Vec<Vec<u8>>>,
) -> Result<(), ImageError> {
    for name in host.into_iter().flatten() {
        if node.xattrs.iter().any(|x| x.name == *name) {
            continue;
        }
        validate_debugfs_token(name, "host xattr name", rel_name.unwrap_or(b"/"))?;
        w.write_all(b"ea_rm ")?;
        match rel_name {
            Some(rel) => write_ss_quoted_dot_slash(w, rel)?,
            None => w.write_all(b"\"/\"")?,
        }
        w.write_all(b" ")?;
        write_ss_quoted(w, name)?;
        w.write_all(b"\n")?;
    }
    for x in &node.xattrs {
        write_xattr_cmd(w, xattr_dir, xattr_seq, rel_name, x)?;
    }
    Ok(())
}

fn write_inode_meta_cmds<W: Write>(
    w: &mut W,
    rel_name: Option<&[u8]>,
    node: &DiskNode,
    fake_lo: u32,
    fake_extra: u32,
) -> io::Result<()> {
    let (mtime_lo, mtime_extra) = encode_ext4_time(node.mtime_sec, node.mtime_nsec);
    let full_mode = node.full_mode();

    let mut write_field = |field: &[u8], val: &str| -> io::Result<()> {
        w.write_all(b"sif ")?;
        match rel_name {
            Some(name) => write_ss_quoted_dot_slash(w, name)?,
            None => w.write_all(b"\"/\"")?,
        }
        w.write_all(b" ")?;
        w.write_all(field)?;
        w.write_all(b" ")?;
        w.write_all(val.as_bytes())?;
        w.write_all(b"\n")
    };

    write_field(b"mode", &format!("0{full_mode:06o}"))?;
    write_field(b"uid", &node.uid.to_string())?;
    write_field(b"gid", &node.gid.to_string())?;
    write_field(b"atime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"ctime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"mtime", &format!("0x{mtime_lo:08x}"))?;
    write_field(b"crtime", &format!("0x{fake_lo:08x}"))?;
    // `sif <time> 0x<lo>` parses the value as an unsigned 64-bit timestamp, so bit 31 set
    // (pre-1970 negative timestamps) writes epoch=1 into `<time>_extra`; always write
    // `<time>_extra` whenever `mtime_extra != 0` or bit 31 of `mtime_lo` is set.
    if mtime_extra != 0 || (mtime_lo & 0x8000_0000) != 0 {
        let extra_hex = format!("0x{mtime_extra:08x}");
        write_field(b"atime_extra", &extra_hex)?;
        write_field(b"ctime_extra", &extra_hex)?;
        write_field(b"mtime_extra", &extra_hex)?;
    }
    if fake_extra != 0 || (fake_lo & 0x8000_0000) != 0 {
        write_field(b"crtime_extra", &format!("0x{fake_extra:08x}"))?;
    }
    Ok(())
}

/// Encode `(sec, nsec)` into ext4's `(i_mtime, i_mtime_extra)` pair, clamping seconds to ext4's
/// 34-bit signed range (`1901-12-13`..`2446-05-10`).
pub(crate) fn encode_ext4_time(sec: i64, nsec: u32) -> (u32, u32) {
    let clamped = sec.clamp(EXT4_MIN_TIME_SEC, EXT4_MAX_TIME_SEC);
    let lo = clamped as u32;
    let epoch = (((clamped - i64::from(clamped as i32)) >> 32) & 0x3) as u32;
    let extra = (nsec.min(999_999_999) << 2) | epoch;
    (lo, extra)
}
