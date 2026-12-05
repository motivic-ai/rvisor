//! Linux `inotify` filesystem watch manager for `rvisor-vivid-agent`.
//!
//! Uses `rustix::fs::inotify` paired with `rustix::event::{eventfd, poll}` so
//! `FsWatchClose` and session shutdown wake and stop the watcher thread immediately
//! without busy-polling.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags};
use rustix::io::{Errno, read as fd_read, write as fd_write};
use rvisor_protocol::{RuntimeFsWatchEvent, RuntimeFsWatchEventKind};

use super::ops::{ERRNO_ENOENT, FsError, guest_path_from_host, resolve_path};

/// Upper bound on active inotify watch descriptors across all watches in one session.
const MAX_WATCH_DESCRIPTORS: usize = 1024;

/// Size of the stack buffer used to drain `inotify` events in one `read(2)`.
const INOTIFY_READ_BUF_BYTES: usize = 8192;

const WATCH_FLAGS: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::MODIFY)
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::DELETE)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::ATTRIB);

struct LogicalWatch {
    root_host_path: PathBuf,
    is_dir: bool,
    recursive: bool,
    next_seq: u64,
    wds: BTreeSet<i32>,
    ver: u16,
    asked_in: u64,
}

#[derive(Default)]
struct WatchState {
    next_watch_id: u64,
    watches: BTreeMap<u64, LogicalWatch>,
    wd_paths: BTreeMap<i32, PathBuf>,
    wd_to_watches: BTreeMap<i32, Vec<u64>>,
}

impl WatchState {
    fn alloc_watch_id(&mut self) -> u64 {
        self.next_watch_id = self.next_watch_id.saturating_add(1);
        self.next_watch_id
    }

    fn attach_wd(&mut self, watch_id: u64, wd: i32, host_path: PathBuf) -> bool {
        let Some(lw) = self.watches.get_mut(&watch_id) else {
            return false;
        };
        lw.wds.insert(wd);
        self.wd_paths.insert(wd, host_path);
        let list = self.wd_to_watches.entry(wd).or_default();
        if !list.contains(&watch_id) {
            list.push(watch_id);
        }
        true
    }

    fn evict_wd(&mut self, wd: i32) {
        self.wd_paths.remove(&wd);
        if let Some(watch_ids) = self.wd_to_watches.remove(&wd) {
            for watch_id in watch_ids {
                if let Some(lw) = self.watches.get_mut(&watch_id) {
                    lw.wds.remove(&wd);
                }
            }
        }
    }

    fn detach_all(&mut self) -> Vec<i32> {
        self.watches.clear();
        self.wd_to_watches.clear();
        let wds: Vec<i32> = self.wd_paths.keys().copied().collect();
        self.wd_paths.clear();
        wds
    }

    fn detach_watch(&mut self, watch_id: u64) -> Option<Vec<i32>> {
        let lw = self.watches.remove(&watch_id)?;
        let mut orphaned_wds = Vec::new();
        for wd in lw.wds {
            let empty = if let Some(list) = self.wd_to_watches.get_mut(&wd) {
                list.retain(|&id| id != watch_id);
                list.is_empty()
            } else {
                false
            };
            if empty {
                self.wd_to_watches.remove(&wd);
                self.wd_paths.remove(&wd);
                orphaned_wds.push(wd);
            }
        }
        Some(orphaned_wds)
    }
}

struct WatchCore {
    inotify_fd: OwnedFd,
    wake_fd: OwnedFd,
    state: Mutex<WatchState>,
    shutdown: AtomicBool,
    fs_root: Option<PathBuf>,
}

impl WatchCore {
    fn new(fs_root: Option<PathBuf>) -> Result<Self, FsError> {
        let inotify_fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|e| FsError::from(std::io::Error::from(e)))?;
        let wake_fd = eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(|e| FsError::from(std::io::Error::from(e)))?;
        Ok(Self {
            inotify_fd,
            wake_fd,
            state: Mutex::new(WatchState::default()),
            shutdown: AtomicBool::new(false),
            fs_root,
        })
    }

    fn wake(&self) {
        let val = 1u64.to_ne_bytes();
        let _ = fd_write(&self.wake_fd, &val);
    }

    fn add_watch_tree(
        &self,
        watch_id: u64,
        root_host_path: &Path,
        recursive: bool,
    ) -> Result<(), FsError> {
        let mut queue = VecDeque::new();
        queue.push_back(root_host_path.to_path_buf());
        let mut is_root = true;

        while let Some(dir) = queue.pop_front() {
            {
                let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !g.watches.contains_key(&watch_id) {
                    break;
                }
                if g.wd_paths.len() >= MAX_WATCH_DESCRIPTORS {
                    if is_root {
                        return Err(FsError::errno(
                            -Errno::NOSPC.raw_os_error(),
                            format!("watch descriptor limit ({MAX_WATCH_DESCRIPTORS}) reached"),
                        ));
                    }
                    break;
                }
            }
            let wd = match inotify::add_watch(&self.inotify_fd, &dir, WATCH_FLAGS) {
                Ok(wd) => wd,
                Err(e) if is_root => return Err(FsError::from(std::io::Error::from(e))),
                Err(_) => continue,
            };
            is_root = false;

            let (attached, orphaned) = {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let ok = g.attach_wd(watch_id, wd, dir.clone());
                let orphan = !ok && !g.wd_to_watches.contains_key(&wd);
                (ok, orphan)
            };
            if !attached {
                if orphaned {
                    let _ = inotify::remove_watch(&self.inotify_fd, wd);
                }
                break;
            }

            if recursive && let Ok(rd) = fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    if let Ok(ft) = entry.file_type()
                        && ft.is_dir()
                    {
                        queue.push_back(entry.path());
                    }
                }
            }
        }
        Ok(())
    }
}

struct RawEvent {
    wd: i32,
    flags: ReadFlags,
    cookie: u32,
    name: Option<String>,
}

/// Manages active Linux `inotify` watches and a lazily-spawned scoped watcher thread.
pub(crate) struct WatchManager<'scope> {
    fs_root: Option<PathBuf>,
    core: Option<Arc<WatchCore>>,
    handle: Option<thread::ScopedJoinHandle<'scope, ()>>,
}

impl<'scope> WatchManager<'scope> {
    pub(crate) fn new(fs_root: Option<PathBuf>) -> Self {
        Self {
            fs_root,
            core: None,
            handle: None,
        }
    }

    /// Open a watch on `path` (recursively when `recursive = true` and `path` is a directory).
    ///
    /// Lazily spawns the background `inotify` thread inside `scope` on the first watch.
    pub(crate) fn open_watch<'env, F>(
        &mut self,
        path: &str,
        recursive: bool,
        ver: u16,
        asked_in: u64,
        scope: &'scope thread::Scope<'scope, 'env>,
        emit: F,
    ) -> Result<u64, FsError>
    where
        F: Fn(u16, u64, RuntimeFsWatchEvent) -> bool + Send + 'scope,
    {
        let resolved = resolve_path(self.fs_root.as_deref(), path)?;
        let meta = fs::metadata(&resolved)?;
        let is_dir = meta.is_dir();

        if self.core.is_none() {
            let core = Arc::new(WatchCore::new(self.fs_root.clone())?);
            let core_bg = Arc::clone(&core);
            let handle = thread::Builder::new()
                .name("vivid-fs-watch".into())
                .spawn_scoped(scope, move || run_watch_loop(core_bg, emit))
                .map_err(FsError::from)?;
            self.core = Some(core);
            self.handle = Some(handle);
        }

        let core = self.core.as_ref().expect("watch core initialized");
        let watch_id = {
            let mut g = core.state.lock().unwrap_or_else(|e| e.into_inner());
            let id = g.alloc_watch_id();
            g.watches.insert(
                id,
                LogicalWatch {
                    root_host_path: resolved.clone(),
                    is_dir,
                    recursive: recursive && is_dir,
                    next_seq: 1,
                    wds: BTreeSet::new(),
                    ver,
                    asked_in,
                },
            );
            id
        };

        if let Err(err) = core.add_watch_tree(watch_id, &resolved, recursive && is_dir) {
            let mut g = core.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(orphans) = g.detach_watch(watch_id) {
                for wd in orphans {
                    let _ = inotify::remove_watch(&core.inotify_fd, wd);
                }
            }
            return Err(err);
        }

        Ok(watch_id)
    }

    /// Close an active watch by `watch_id`. Returns `-ENOENT` if unknown.
    pub(crate) fn close_watch(&mut self, watch_id: u64) -> Result<(), FsError> {
        let Some(core) = self.core.as_ref() else {
            return Err(FsError::errno(
                ERRNO_ENOENT,
                format!("unknown watch_id {watch_id}"),
            ));
        };
        let orphans = {
            let mut g = core.state.lock().unwrap_or_else(|e| e.into_inner());
            g.detach_watch(watch_id)
        };
        let Some(orphans) = orphans else {
            return Err(FsError::errno(
                ERRNO_ENOENT,
                format!("unknown watch_id {watch_id}"),
            ));
        };
        for wd in orphans {
            let _ = inotify::remove_watch(&core.inotify_fd, wd);
        }
        core.wake();
        Ok(())
    }

    /// Detach all active logical watches and remove their kernel watch descriptors.
    pub(crate) fn detach_all(&mut self) {
        let Some(core) = self.core.as_ref() else {
            return;
        };
        let wds = {
            let mut g = core.state.lock().unwrap_or_else(|e| e.into_inner());
            g.detach_all()
        };
        for wd in wds {
            let _ = inotify::remove_watch(&core.inotify_fd, wd);
        }
        core.wake();
    }

    /// Wake and join the watcher thread cleanly.
    pub(crate) fn shutdown(&mut self) {
        if let Some(core) = self.core.as_ref() {
            core.shutdown.store(true, Ordering::Release);
            core.wake();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WatchManager<'_> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_watch_loop<F>(core: Arc<WatchCore>, emit: F)
where
    F: Fn(u16, u64, RuntimeFsWatchEvent) -> bool,
{
    let mut raw_buf = [MaybeUninit::<u8>::uninit(); INOTIFY_READ_BUF_BYTES];

    loop {
        if core.shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut poll_fds = [
            PollFd::new(&core.inotify_fd, PollFlags::IN),
            PollFd::new(&core.wake_fd, PollFlags::IN),
        ];
        match poll(&mut poll_fds, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(_) => break,
        }

        if poll_fds[1].revents().contains(PollFlags::IN) {
            let mut drain = [0u8; 8];
            let _ = fd_read(&core.wake_fd, &mut drain[..]);
        }
        if core.shutdown.load(Ordering::Acquire) {
            break;
        }
        if !poll_fds[0].revents().contains(PollFlags::IN) {
            continue;
        }

        let batch = drain_inotify_events(&core.inotify_fd, &mut raw_buf);
        if batch.is_empty() {
            continue;
        }

        let outbound = translate_batch(&core, &batch);
        for (ver, asked_in, ev) in outbound {
            if core.shutdown.load(Ordering::Acquire) {
                return;
            }
            if !emit(ver, asked_in, ev) {
                return;
            }
        }
    }
}

fn drain_inotify_events(
    inotify_fd: &OwnedFd,
    buf: &mut [MaybeUninit<u8>; INOTIFY_READ_BUF_BYTES],
) -> Vec<RawEvent> {
    let mut out = Vec::new();
    let mut reader = inotify::Reader::new(inotify_fd, buf);
    loop {
        match reader.next() {
            Ok(ev) => {
                let name = ev
                    .file_name()
                    .map(|c| c.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty());
                out.push(RawEvent {
                    wd: ev.wd(),
                    flags: ev.events(),
                    cookie: ev.cookie(),
                    name,
                });
            }
            Err(Errno::AGAIN | Errno::INTR) => break,
            Err(_) => break,
        }
    }
    out
}

fn translate_batch(core: &WatchCore, batch: &[RawEvent]) -> Vec<(u16, u64, RuntimeFsWatchEvent)> {
    let mut outbound = Vec::new();
    let mut new_dirs_to_watch: Vec<(u64, PathBuf)> = Vec::new();

    {
        let mut g = core.state.lock().unwrap_or_else(|e| e.into_inner());

        // Identify cookies that have both MOVED_FROM and MOVED_TO scoped per logical watch_id
        // so cross-watch moves emit Deleted on the source watch and Created on the target watch.
        let mut moved_from_paths: BTreeMap<(u64, u32), PathBuf> = BTreeMap::new();
        let mut moved_to_cookies: BTreeSet<(u64, u32)> = BTreeSet::new();
        for ev in batch {
            if ev.cookie == 0 {
                continue;
            }
            let Some(watch_ids) = g.wd_to_watches.get(&ev.wd) else {
                continue;
            };
            if ev.flags.contains(ReadFlags::MOVED_FROM)
                && let Some(full) = event_host_path(&g, ev)
            {
                for &watch_id in watch_ids {
                    moved_from_paths.insert((watch_id, ev.cookie), full.clone());
                }
            }
            if ev.flags.contains(ReadFlags::MOVED_TO) {
                for &watch_id in watch_ids {
                    moved_to_cookies.insert((watch_id, ev.cookie));
                }
            }
        }

        for ev in batch {
            if ev.flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                for (&watch_id, lw) in &mut g.watches {
                    let seq = lw.next_seq;
                    lw.next_seq = lw.next_seq.saturating_add(1);
                    let path = guest_path_from_host(core.fs_root.as_deref(), &lw.root_host_path);
                    outbound.push((
                        lw.ver,
                        lw.asked_in,
                        RuntimeFsWatchEvent {
                            watch_id,
                            seq,
                            kind: RuntimeFsWatchEventKind::Overflow,
                            path,
                            old_path: None,
                            is_dir: lw.is_dir,
                        },
                    ));
                }
                continue;
            }

            if ev.flags.contains(ReadFlags::IGNORED) {
                g.evict_wd(ev.wd);
                continue;
            }

            let Some(host_path) = event_host_path(&g, ev) else {
                continue;
            };
            let is_dir = ev.flags.contains(ReadFlags::ISDIR);
            let watch_ids = g.wd_to_watches.get(&ev.wd).cloned().unwrap_or_default();
            if watch_ids.is_empty() {
                continue;
            }
            let guest_path = guest_path_from_host(core.fs_root.as_deref(), &host_path);

            let mut renamed_dir_old_path: Option<PathBuf> = None;
            for watch_id in watch_ids {
                let (kind, old_host_path) = if ev.flags.contains(ReadFlags::MOVED_FROM) {
                    if ev.cookie != 0 && moved_to_cookies.contains(&(watch_id, ev.cookie)) {
                        continue;
                    }
                    (RuntimeFsWatchEventKind::Deleted, None)
                } else if ev.flags.contains(ReadFlags::MOVED_TO) {
                    if ev.cookie != 0
                        && let Some(old_path) =
                            moved_from_paths.get(&(watch_id, ev.cookie)).cloned()
                    {
                        if is_dir && renamed_dir_old_path.is_none() {
                            renamed_dir_old_path = Some(old_path.clone());
                        }
                        (RuntimeFsWatchEventKind::Renamed, Some(old_path))
                    } else {
                        (RuntimeFsWatchEventKind::Created, None)
                    }
                } else if ev.flags.contains(ReadFlags::CREATE) {
                    (RuntimeFsWatchEventKind::Created, None)
                } else if ev.flags.contains(ReadFlags::MODIFY)
                    || ev.flags.contains(ReadFlags::CLOSE_WRITE)
                {
                    (RuntimeFsWatchEventKind::Modified, None)
                } else if ev.flags.contains(ReadFlags::DELETE)
                    || ev.flags.contains(ReadFlags::DELETE_SELF)
                {
                    (RuntimeFsWatchEventKind::Deleted, None)
                } else if ev.flags.contains(ReadFlags::ATTRIB) {
                    (RuntimeFsWatchEventKind::AttrChanged, None)
                } else {
                    continue;
                };

                let old_guest_path = old_host_path
                    .as_deref()
                    .map(|p| guest_path_from_host(core.fs_root.as_deref(), p));

                if let Some(lw) = g.watches.get_mut(&watch_id) {
                    if is_dir && lw.recursive && kind == RuntimeFsWatchEventKind::Created {
                        new_dirs_to_watch.push((watch_id, host_path.clone()));
                    }
                    let seq = lw.next_seq;
                    lw.next_seq = lw.next_seq.saturating_add(1);
                    outbound.push((
                        lw.ver,
                        lw.asked_in,
                        RuntimeFsWatchEvent {
                            watch_id,
                            seq,
                            kind,
                            path: guest_path.clone(),
                            old_path: old_guest_path,
                            is_dir,
                        },
                    ));
                }
            }
            if let Some(old_path) = renamed_dir_old_path {
                update_renamed_wd_paths(&mut g.wd_paths, &old_path, &host_path);
            }
        }
    }

    for (watch_id, dir_path) in new_dirs_to_watch {
        let _ = core.add_watch_tree(watch_id, &dir_path, true);
    }

    outbound
}

fn event_host_path(state: &WatchState, ev: &RawEvent) -> Option<PathBuf> {
    let base = state.wd_paths.get(&ev.wd)?;
    Some(match &ev.name {
        Some(name) => base.join(name),
        None => base.clone(),
    })
}

fn update_renamed_wd_paths(
    wd_paths: &mut BTreeMap<i32, PathBuf>,
    old_root: &Path,
    new_root: &Path,
) {
    for path in wd_paths.values_mut() {
        if let Ok(rel) = path.strip_prefix(old_root) {
            *path = if rel.as_os_str().is_empty() {
                new_root.to_path_buf()
            } else {
                new_root.join(rel)
            };
        }
    }
}

#[cfg(test)]
#[path = "watch_test.rs"]
mod tests;
