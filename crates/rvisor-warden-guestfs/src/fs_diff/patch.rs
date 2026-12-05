//! Bounded, zero-dependency unified text patch generator for [`super::FsDiff`].

use std::fmt::Write as _;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{ExtentFs, ExtentImageSource};

use super::FsDiffOptions;

/// Number of unchanged context lines included around each diff hunk.
const CONTEXT_LINES: usize = 3;

/// Maximum DP table cells (`old_lines * new_lines`) before falling back to a
/// single whole-file replace hunk so memory stays strictly bounded.
const MAX_LCS_CELLS: usize = 2_000_000;

/// Kind of file-level patch to render.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum PatchFileChange {
    Added {
        new_ino: u64,
        new_size: u64,
    },
    Modified {
        old_base_ino: u64,
        old_size: u64,
        new_ino: u64,
        new_size: u64,
    },
    Deleted {
        old_base_ino: u64,
        old_size: u64,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Bounded accumulator for unified patch output.
pub(super) struct PatchBuilder {
    buf: String,
    max_patch_bytes: usize,
    max_file_bytes: usize,
    truncated: bool,
    patch_limit_reached: bool,
}

impl PatchBuilder {
    pub(super) fn new(opts: &FsDiffOptions) -> Self {
        Self {
            buf: String::new(),
            max_patch_bytes: opts.max_patch_bytes,
            max_file_bytes: opts.max_file_bytes,
            truncated: false,
            patch_limit_reached: false,
        }
    }

    pub(super) fn is_full(&self) -> bool {
        self.patch_limit_reached
    }

    pub(super) fn finish(self) -> (String, bool) {
        (self.buf, self.truncated)
    }

    fn push_str_bounded(&mut self, s: &str) {
        if self.patch_limit_reached || self.buf.len() >= self.max_patch_bytes {
            if !s.is_empty() {
                self.truncated = true;
                self.patch_limit_reached = true;
            }
            return;
        }
        let remaining = self.max_patch_bytes - self.buf.len();
        if s.len() <= remaining {
            self.buf.push_str(s);
        } else {
            let mut end = remaining;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            self.buf.push_str(&s[..end]);
            self.truncated = true;
            self.patch_limit_reached = true;
        }
    }

    pub(super) fn add_file_patch(
        &mut self,
        path: &str,
        change: PatchFileChange,
        efs: &ExtentFs,
        base: &dyn ExtentImageSource,
    ) -> Result<(), Errno> {
        if self.is_full() {
            self.truncated = true;
            return Ok(());
        }

        let (old_size, new_size) = match change {
            PatchFileChange::Added { new_size, .. } => (0, new_size),
            PatchFileChange::Modified {
                old_size, new_size, ..
            } => (old_size, new_size),
            PatchFileChange::Deleted { old_size, .. } => (old_size, 0),
        };

        let max_bytes_u64 = self.max_file_bytes as u64;
        if old_size > max_bytes_u64 || new_size > max_bytes_u64 {
            self.truncated = true;
            let rel = path.trim_start_matches('/');
            let note = format!(
                "--- a/{rel}\n+++ b/{rel}\n# file skipped: exceeds max_file_bytes ({} bytes)\n",
                self.max_file_bytes
            );
            self.push_str_bounded(&note);
            return Ok(());
        }

        let old_bytes = match change {
            PatchFileChange::Added { .. } => Vec::new(),
            PatchFileChange::Modified {
                old_base_ino,
                old_size,
                ..
            }
            | PatchFileChange::Deleted {
                old_base_ino,
                old_size,
            } => read_base_file_bytes(base, old_base_ino, old_size)?,
        };

        let new_bytes = match change {
            PatchFileChange::Deleted { .. } => Vec::new(),
            PatchFileChange::Added { new_ino, new_size }
            | PatchFileChange::Modified {
                new_ino, new_size, ..
            } => read_overlay_file_bytes(efs, new_ino, new_size)?,
        };

        if matches!(change, PatchFileChange::Modified { .. }) && old_bytes == new_bytes {
            return Ok(());
        }

        let rel = path.trim_start_matches('/');
        if is_binary(&old_bytes) || is_binary(&new_bytes) {
            let line = format!("Binary files a/{rel} and b/{rel} differ\n");
            self.push_str_bounded(&line);
            return Ok(());
        }

        let old_text = std::str::from_utf8(&old_bytes).unwrap_or("");
        let new_text = std::str::from_utf8(&new_bytes).unwrap_or("");

        let (old_header, new_header) = match change {
            PatchFileChange::Added { .. } => ("/dev/null".to_string(), format!("b/{rel}")),
            PatchFileChange::Modified { .. } => (format!("a/{rel}"), format!("b/{rel}")),
            PatchFileChange::Deleted { .. } => (format!("a/{rel}"), "/dev/null".to_string()),
        };

        let diff = render_unified_diff(&old_header, &new_header, old_text, new_text);
        self.push_str_bounded(&diff);
        Ok(())
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn read_overlay_file_bytes(efs: &ExtentFs, ino: u64, size: u64) -> Result<Vec<u8>, Errno> {
    let len = usize::try_from(size).map_err(|_| Errno::EFBIG)?;
    let mut out = vec![0u8; len];
    let mut off = 0usize;
    while off < len {
        let n = efs.read_file_bytes(ino, off as u64, &mut out[off..])?;
        if n == 0 {
            out.truncate(off);
            break;
        }
        off += n;
    }
    Ok(out)
}

fn read_base_file_bytes(
    base: &dyn ExtentImageSource,
    ino: u64,
    size: u64,
) -> Result<Vec<u8>, Errno> {
    let len = usize::try_from(size).map_err(|_| Errno::EFBIG)?;
    let mut out = vec![0u8; len];
    if len == 0 {
        return Ok(out);
    }
    let mut extents = base.file_extents(ino)?;
    extents.retain(|e| e.len > 0);
    extents.sort_by_key(|e| e.file_offset);
    let end = size;
    for ext in extents {
        if ext.file_offset >= end {
            break;
        }
        let ext_end = ext.file_offset.saturating_add(ext.len).min(end);
        let dst_start = ext.file_offset as usize;
        let dst_end = ext_end as usize;
        if dst_start >= dst_end {
            continue;
        }
        let n = base
            .read_blob_range(ext.blob_id, ext.blob_offset, &mut out[dst_start..dst_end])?
            .min(dst_end - dst_start);
        if n < dst_end - dst_start {
            out[dst_start + n..dst_end].fill(0);
        }
    }
    Ok(out)
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

fn compute_line_ops<'a>(old_lines: &[&'a str], new_lines: &[&'a str]) -> Vec<DiffOp<'a>> {
    // Trim common prefix and suffix to keep DP small on typical edits.
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old_lines.len() - prefix)
        && suffix < (new_lines.len() - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old_lines[prefix..old_lines.len() - suffix];
    let new_mid = &new_lines[prefix..new_lines.len() - suffix];

    let mut ops = Vec::with_capacity(old_lines.len() + new_lines.len());
    for &line in &old_lines[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 {
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    } else if n == 0 {
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
    } else if m.saturating_mul(n) > MAX_LCS_CELLS {
        // Fallback for very large files: single replace block for the middle slice.
        for &line in old_mid {
            ops.push(DiffOp::Delete(line));
        }
        for &line in new_mid {
            ops.push(DiffOp::Insert(line));
        }
    } else {
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if old_mid[i] == new_mid[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                ops.push(DiffOp::Equal(old_mid[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push(DiffOp::Delete(old_mid[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Insert(new_mid[j]));
                j += 1;
            }
        }
        while i < m {
            ops.push(DiffOp::Delete(old_mid[i]));
            i += 1;
        }
        while j < n {
            ops.push(DiffOp::Insert(new_mid[j]));
            j += 1;
        }
    }

    for &line in &old_lines[old_lines.len() - suffix..] {
        ops.push(DiffOp::Equal(line));
    }
    ops
}

fn render_unified_diff(
    old_header: &str,
    new_header: &str,
    old_text: &str,
    new_text: &str,
) -> String {
    let old_lines = split_lines(old_text);
    let new_lines = split_lines(new_text);
    let ops = compute_line_ops(&old_lines, &new_lines);

    // Find indices of non-equal operations and group into hunks with `CONTEXT_LINES`.
    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();
    if change_indices.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let _ = writeln!(out, "--- {old_header}\n+++ {new_header}");

    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in change_indices {
        let start = idx.saturating_sub(CONTEXT_LINES);
        let end = (idx + CONTEXT_LINES + 1).min(ops.len());
        match hunks.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => hunks.push((start, end)),
        }
    }

    // Precompute 1-based line numbers at each op index.
    let mut old_pos = Vec::with_capacity(ops.len() + 1);
    let mut new_pos = Vec::with_capacity(ops.len() + 1);
    let (mut o_line, mut n_line) = (1usize, 1usize);
    for op in &ops {
        old_pos.push(o_line);
        new_pos.push(n_line);
        match op {
            DiffOp::Equal(_) => {
                o_line += 1;
                n_line += 1;
            }
            DiffOp::Delete(_) => o_line += 1,
            DiffOp::Insert(_) => n_line += 1,
        }
    }
    old_pos.push(o_line);
    new_pos.push(n_line);

    for (h_start, h_end) in hunks {
        let old_len = old_pos[h_end] - old_pos[h_start];
        let new_len = new_pos[h_end] - new_pos[h_start];
        let old_start = if old_len == 0 {
            old_pos[h_start].saturating_sub(1)
        } else {
            old_pos[h_start]
        };
        let new_start = if new_len == 0 {
            new_pos[h_start].saturating_sub(1)
        } else {
            new_pos[h_start]
        };
        let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
        for op in &ops[h_start..h_end] {
            let (prefix, line) = match *op {
                DiffOp::Equal(l) => (' ', l),
                DiffOp::Delete(l) => ('-', l),
                DiffOp::Insert(l) => ('+', l),
            };
            out.push(prefix);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }

    out
}
