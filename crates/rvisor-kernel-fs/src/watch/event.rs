//! Event types and canonical path normalization/matching for VFS watches.

/// Kind of filesystem mutation observed by a VFS watcher.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FsWatchEventKind {
    /// A file, directory, symlink, or special node was created.
    Created,
    /// File contents were modified (write or truncate).
    Modified,
    /// A file, directory, symlink, or special node was removed.
    Deleted,
    /// An entry was renamed or moved (`old_path` holds the previous path).
    Renamed,
    /// Inode metadata (mode, owner, or timestamps) changed.
    AttrChanged,
    /// One or more events were dropped because the subscriber queue was full.
    Overflow,
}

/// A single VFS mutation event delivered to matching [`super::FsWatchSubscription`]s.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FsWatchEvent {
    /// Strictly monotonic per-registry sequence number.
    pub seq: u64,
    /// Mutation kind.
    pub kind: FsWatchEventKind,
    /// Canonical sandbox-absolute path (e.g. `"/app/config.json"`).
    pub path: String,
    /// Previous canonical sandbox-absolute path for [`FsWatchEventKind::Renamed`].
    pub old_path: Option<String>,
    /// Whether the affected entry is a directory.
    pub is_dir: bool,
}

/// Normalize a watch or event path into canonical sandbox-absolute form:
/// leading `'/'`, collapsed duplicate `'/'`, and no trailing `'/'` except `"/"`.
pub fn normalize_watch_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().max(1));
    out.push('/');
    let mut prev_slash = true;
    for ch in raw.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    out
}

/// Join a normalized parent directory path and a single child component name.
pub fn join_watch_path(parent: &str, child_name: &[u8]) -> String {
    let child = String::from_utf8_lossy(child_name);
    if parent == "/" {
        let mut out = String::with_capacity(1 + child.len());
        out.push('/');
        out.push_str(&child);
        out
    } else {
        let mut out = String::with_capacity(parent.len() + 1 + child.len());
        out.push_str(parent);
        out.push('/');
        out.push_str(&child);
        out
    }
}

/// Return `true` if canonical `event_path` matches a watch rooted at canonical `watch_path`.
///
/// - Exact match (`event_path == watch_path`): matches both recursive and non-recursive.
/// - Direct child (`watch_path/child`, or `/child` for `/`): matches both recursive and non-recursive.
/// - Deeper descendant (`watch_path/a/b`): matches only when `recursive == true`.
pub fn path_matches_watch(watch_path: &str, event_path: &str, recursive: bool) -> bool {
    if event_path == watch_path {
        return true;
    }
    if watch_path == "/" {
        let Some(rest) = event_path.strip_prefix('/') else {
            return false;
        };
        if rest.is_empty() {
            return true;
        }
        return recursive || !rest.contains('/');
    }
    let Some(rest) = event_path.strip_prefix(watch_path) else {
        return false;
    };
    let Some(child) = rest.strip_prefix('/') else {
        return false;
    };
    if child.is_empty() {
        return true;
    }
    recursive || !child.contains('/')
}
