//! Bounded zero-dependency unified text diff generator for Vivid filesystem diffs.

const CONTEXT_LINES: usize = 3;
const MAX_LCS_CELLS: usize = 2_000_000;

/// Incremental bounded unified-diff builder.
pub(crate) struct PatchBuilder {
    buf: String,
    max_patch_bytes: usize,
    max_file_bytes: usize,
    truncated: bool,
}

impl PatchBuilder {
    pub(crate) fn new(max_patch_bytes: usize, max_file_bytes: usize) -> Self {
        Self {
            buf: String::new(),
            max_patch_bytes,
            max_file_bytes,
            truncated: false,
        }
    }

    pub(crate) fn is_full(&self) -> bool {
        self.truncated && self.buf.len() >= self.max_patch_bytes
    }

    pub(crate) fn push_oversized_note(&mut self, path: &str) {
        if self.is_full() {
            return;
        }
        self.truncated = true;
        let note = format!(
            "# skipped {path}: size exceeds max_file_bytes ({})\n",
            self.max_file_bytes
        );
        self.append_bounded(&note);
    }

    pub(crate) fn push_file_diff(
        &mut self,
        path: &str,
        old_bytes: Option<&[u8]>,
        new_bytes: Option<&[u8]>,
    ) {
        if self.is_full() {
            return;
        }
        let rel = path.trim_start_matches('/');
        let old_len = old_bytes.map_or(0, <[u8]>::len);
        let new_len = new_bytes.map_or(0, <[u8]>::len);

        if old_len > self.max_file_bytes || new_len > self.max_file_bytes {
            self.push_oversized_note(path);
            return;
        }

        if old_bytes.is_some_and(is_binary) || new_bytes.is_some_and(is_binary) {
            let note = format!("Binary files a/{rel} and b/{rel} differ\n");
            self.append_bounded(&note);
            return;
        }

        let old_text = old_bytes
            .map(|b| std::str::from_utf8(b).expect("checked utf8"))
            .unwrap_or("");
        let new_text = new_bytes
            .map(|b| std::str::from_utf8(b).expect("checked utf8"))
            .unwrap_or("");

        if old_bytes.is_some() && new_bytes.is_some() && old_text == new_text {
            return;
        }

        let old_lines = split_lines(old_text);
        let new_lines = split_lines(new_text);
        let edits = diff_lines(&old_lines, &new_lines);
        if edits.iter().all(|e| matches!(e, Edit::Equal(_))) {
            return;
        }

        let mut section = String::new();
        match (old_bytes.is_some(), new_bytes.is_some()) {
            (false, true) => {
                section.push_str("--- /dev/null\n");
                section.push_str(&format!("+++ b/{rel}\n"));
            }
            (true, false) => {
                section.push_str(&format!("--- a/{rel}\n"));
                section.push_str("+++ /dev/null\n");
            }
            _ => {
                section.push_str(&format!("--- a/{rel}\n"));
                section.push_str(&format!("+++ b/{rel}\n"));
            }
        }
        format_hunks(&edits, &mut section);
        self.append_bounded(&section);
    }

    fn append_bounded(&mut self, text: &str) {
        if self.max_patch_bytes == 0 {
            if !text.is_empty() {
                self.truncated = true;
            }
            return;
        }
        let rem = self.max_patch_bytes.saturating_sub(self.buf.len());
        if text.len() <= rem {
            self.buf.push_str(text);
        } else {
            let cut = floor_char_boundary(text, rem);
            self.buf.push_str(&text[..cut]);
            self.truncated = true;
        }
    }

    pub(crate) fn finish(self) -> (String, bool) {
        (self.buf, self.truncated)
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n').collect()
}

#[derive(Clone, Copy)]
enum Edit<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

fn diff_lines<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Edit<'a>> {
    // Trim common prefix and suffix before DP.
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < (old.len() - prefix)
        && suffix < (new.len() - prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let old_mid = &old[prefix..old.len() - suffix];
    let new_mid = &new[prefix..new.len() - suffix];

    let mut edits = Vec::with_capacity(old.len() + new.len());
    for &line in &old[..prefix] {
        edits.push(Edit::Equal(line));
    }

    let m = old_mid.len();
    let n = new_mid.len();
    if m == 0 {
        for &line in new_mid {
            edits.push(Edit::Insert(line));
        }
    } else if n == 0 {
        for &line in old_mid {
            edits.push(Edit::Delete(line));
        }
    } else if m.saturating_mul(n) > MAX_LCS_CELLS {
        // Bounded fallback for very large files: emit full replace hunk.
        for &line in old_mid {
            edits.push(Edit::Delete(line));
        }
        for &line in new_mid {
            edits.push(Edit::Insert(line));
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
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if old_mid[i] == new_mid[j] {
                edits.push(Edit::Equal(old_mid[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                edits.push(Edit::Delete(old_mid[i]));
                i += 1;
            } else {
                edits.push(Edit::Insert(new_mid[j]));
                j += 1;
            }
        }
        while i < m {
            edits.push(Edit::Delete(old_mid[i]));
            i += 1;
        }
        while j < n {
            edits.push(Edit::Insert(new_mid[j]));
            j += 1;
        }
    }

    for &line in &old[old.len() - suffix..] {
        edits.push(Edit::Equal(line));
    }
    edits
}

fn format_hunks(edits: &[Edit<'_>], out: &mut String) {
    // Locate indices of non-equal edits and group into hunks separated by > 2 * CONTEXT_LINES.
    let change_positions: Vec<usize> = edits
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| (!matches!(e, Edit::Equal(_))).then_some(idx))
        .collect();
    if change_positions.is_empty() {
        return;
    }

    let mut hunk_ranges: Vec<(usize, usize)> = Vec::new();
    let mut start = change_positions[0].saturating_sub(CONTEXT_LINES);
    let mut end = (change_positions[0] + CONTEXT_LINES + 1).min(edits.len());

    for &pos in &change_positions[1..] {
        let next_start = pos.saturating_sub(CONTEXT_LINES);
        let next_end = (pos + CONTEXT_LINES + 1).min(edits.len());
        if next_start <= end {
            end = end.max(next_end);
        } else {
            hunk_ranges.push((start, end));
            start = next_start;
            end = next_end;
        }
    }
    hunk_ranges.push((start, end));

    // Precompute 1-based line numbers before each edit index.
    let mut old_line_at = Vec::with_capacity(edits.len() + 1);
    let mut new_line_at = Vec::with_capacity(edits.len() + 1);
    let (mut ol, mut nl) = (1usize, 1usize);
    for e in edits {
        old_line_at.push(ol);
        new_line_at.push(nl);
        match e {
            Edit::Equal(_) => {
                ol += 1;
                nl += 1;
            }
            Edit::Delete(_) => ol += 1,
            Edit::Insert(_) => nl += 1,
        }
    }
    old_line_at.push(ol);
    new_line_at.push(nl);

    for (h_start, h_end) in hunk_ranges {
        let old_count = old_line_at[h_end] - old_line_at[h_start];
        let new_count = new_line_at[h_end] - new_line_at[h_start];
        let old_start = if old_count == 0 {
            old_line_at[h_start].saturating_sub(1)
        } else {
            old_line_at[h_start]
        };
        let new_start = if new_count == 0 {
            new_line_at[h_start].saturating_sub(1)
        } else {
            new_line_at[h_start]
        };

        out.push_str(&format!(
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"
        ));
        for e in &edits[h_start..h_end] {
            let (prefix, line) = match *e {
                Edit::Equal(l) => (' ', l),
                Edit::Delete(l) => ('-', l),
                Edit::Insert(l) => ('+', l),
            };
            out.push(prefix);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
}
