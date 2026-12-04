use super::{
    DirectFileKind, DirectFsHandle, DirectFsOptions, DirectMkdirOptions, DirectMvOptions,
    DirectRmOptions, DirectWatchOptions, DirectWriteOptions,
};
use crate::abi::{MountFlags, SeekFrom, UtimeSpec};
use crate::memfs::MemFs;
use crate::perm::DacCred;
use crate::vfs::Vfs;
use crate::watch::{FsWatchEvent, FsWatchEventKind};
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, enter_scoped_host};
use rvisor_kernel_table::QuiescenceDomain;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, OnceLock};

#[repr(C, align(4096))]
struct Page([AtomicU8; 4096]);

#[derive(Default)]
struct UnitHost {
    next: AtomicU64,
    clock: AtomicU64,
    regions: Mutex<HashMap<RegionId, Vec<Page>>>,
}

impl Host for UnitHost {
    fn page_size(&self) -> usize {
        4096
    }
    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let pages: Vec<Page> = (0..len.div_ceil(4096))
            .map(|_| Page([const { AtomicU8::new(0) }; 4096]))
            .collect();
        let (base, len) = (pages.as_ptr().expose_provenance(), pages.len() * 4096);
        let id = RegionId(self.next.fetch_add(1, Ordering::Relaxed) + 1);
        self.regions.lock().unwrap().insert(id, pages);
        Ok(HostRegion { id, base, len })
    }
    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }
    fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }
    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions.lock().unwrap().remove(&region);
        Ok(())
    }
    fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
        Ok(())
    }
    fn dirty_pages(
        &self,
        _: RegionId,
        _: usize,
        _: usize,
        b: &mut [u64],
    ) -> Result<usize, HostError> {
        b.fill(0);
        Ok(0)
    }
    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        buf.fill(0x5A);
        Ok(())
    }
    fn monotonic_nanos(&self) -> u64 {
        self.clock.fetch_add(1_000, Ordering::Relaxed) + 1_000
    }
    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }
    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64 + self.monotonic_nanos()
    }
    fn write_console(&self, _: &[u8]) {}
}

fn with_test_vfs<F: FnOnce(Arc<QuiescenceDomain>, Arc<Vfs>, MemFs)>(f: F) {
    static HOST: OnceLock<UnitHost> = OnceLock::new();
    let _host = enter_scoped_host(HOST.get_or_init(UnitHost::default));
    let domain = QuiescenceDomain::new();
    let vfs = Vfs::new(Arc::clone(&domain)).unwrap();
    let root_mem = {
        let thread = domain.register();
        let mem = MemFs::new(Arc::clone(&domain), &thread, Arc::clone(vfs.mem_store())).unwrap();
        vfs.mount_root(&thread, mem.filesystem(), MountFlags::EMPTY)
            .unwrap();
        mem
    };
    f(domain, vfs, root_mem);
}

fn non_root_cred(uid: u32, gid: u32) -> DacCred {
    DacCred {
        fsuid: uid,
        fsgid: gid,
        cap_dac_override: false,
        cap_dac_read_search: false,
        cap_fowner: false,
        cap_fsetid: false,
    }
}

#[test]
fn crud_happy_paths_and_atomic_write_lifecycle() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), DacCred::ROOT);

        // mkdir -p
        fs.mkdir(
            "/app/config/v1",
            DirectMkdirOptions {
                mode: 0o755,
                parents: true,
                as_root: false,
            },
        )
        .unwrap();

        let dir_st = fs
            .stat("/app/config/v1", DirectFsOptions::default())
            .unwrap();
        assert_eq!(dir_st.kind, DirectFileKind::Directory);
        assert_eq!(dir_st.mode & 0o777, 0o755);

        // Direct write + read
        fs.write_all(
            "/app/config/v1/settings.json",
            br#"{"v":1}"#,
            DirectWriteOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fs.read_all(
                "/app/config/v1/settings.json",
                1024,
                DirectFsOptions::default()
            )
            .unwrap(),
            br#"{"v":1}"#
        );

        // Atomic write commit replaces target cleanly with no temp debris
        fs.write_all(
            "/app/config/v1/settings.json",
            br#"{"v":2,"atomic":true}"#,
            DirectWriteOptions {
                atomic: true,
                mode: 0o600,
                create_parents: false,
                as_root: false,
            },
        )
        .unwrap();
        assert_eq!(
            fs.read_all(
                "/app/config/v1/settings.json",
                1024,
                DirectFsOptions::default()
            )
            .unwrap(),
            br#"{"v":2,"atomic":true}"#
        );
        let st = fs
            .stat("/app/config/v1/settings.json", DirectFsOptions::default())
            .unwrap();
        assert_eq!(st.mode & 0o777, 0o600);

        // Aborted atomic write (Drop without finish) preserves old target and leaves zero debris
        {
            let mut aborted = fs
                .open_write(
                    "/app/config/v1/settings.json",
                    DirectWriteOptions {
                        atomic: true,
                        ..Default::default()
                    },
                )
                .unwrap();
            aborted.write_all_bytes(b"corrupt-partial").unwrap();
        }
        assert_eq!(
            fs.read_all(
                "/app/config/v1/settings.json",
                1024,
                DirectFsOptions::default()
            )
            .unwrap(),
            br#"{"v":2,"atomic":true}"#
        );
        let entries = fs.ls("/app/config/v1", DirectFsOptions::default()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "settings.json");

        // mv with replace=false vs replace=true
        fs.write_all("/app/a.txt", b"alpha", DirectWriteOptions::default())
            .unwrap();
        fs.write_all("/app/b.txt", b"beta", DirectWriteOptions::default())
            .unwrap();
        assert_eq!(
            fs.mv(
                "/app/a.txt",
                "/app/b.txt",
                DirectMvOptions {
                    replace: false,
                    as_root: false,
                }
            ),
            Err(Errno::EEXIST)
        );
        fs.mv("/app/a.txt", "/app/b.txt", DirectMvOptions::default())
            .unwrap();
        assert_eq!(
            fs.read_all("/app/b.txt", 1024, DirectFsOptions::default())
                .unwrap(),
            b"alpha"
        );
        assert_eq!(
            fs.stat("/app/a.txt", DirectFsOptions::default()),
            Err(Errno::ENOENT)
        );

        // rm -f on missing path succeeds
        fs.rm(
            "/app/does-not-exist",
            DirectRmOptions {
                force: true,
                ..Default::default()
            },
        )
        .unwrap();
    });
}

#[test]
fn recursive_rm_does_not_follow_symlinks() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), DacCred::ROOT);

        fs.mkdir(
            "/keep",
            DirectMkdirOptions {
                parents: true,
                ..Default::default()
            },
        )
        .unwrap();
        fs.write_all("/keep/precious.txt", b"safe", DirectWriteOptions::default())
            .unwrap();
        fs.mkdir(
            "/victim/sub",
            DirectMkdirOptions {
                parents: true,
                ..Default::default()
            },
        )
        .unwrap();
        fs.write_all("/victim/sub/a.txt", b"x", DirectWriteOptions::default())
            .unwrap();

        // Create a symlink inside /victim pointing to /keep.
        {
            let thread = domain.register();
            let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
            vfs.symlink(&thread, ctx, b"/keep", b"/victim/link_to_keep")
                .unwrap();
            vfs.unpin_fs_context(&thread, ctx);
        }

        let lst = fs
            .lstat("/victim/link_to_keep", DirectFsOptions::default())
            .unwrap();
        assert_eq!(lst.kind, DirectFileKind::Symlink);
        assert_eq!(lst.symlink_target.as_deref(), Some("/keep"));

        // `ls` follows symlinked directories (e.g. `/bin -> usr/bin`).
        let via_link = fs
            .ls("/victim/link_to_keep", DirectFsOptions::default())
            .unwrap();
        assert_eq!(via_link.len(), 1);
        assert_eq!(via_link[0].name, "precious.txt");

        // rm -rf /victim must delete /victim and the symlink, NOT /keep/precious.txt!
        fs.rm(
            "/victim",
            DirectRmOptions {
                recursive: true,
                force: false,
                as_root: false,
            },
        )
        .unwrap();

        assert_eq!(
            fs.stat("/victim", DirectFsOptions::default()),
            Err(Errno::ENOENT)
        );
        assert_eq!(
            fs.read_all("/keep/precious.txt", 64, DirectFsOptions::default())
                .unwrap(),
            b"safe"
        );

        // Final `.` or `..` components MUST be rejected before recursing into `/` or parent dirs.
        for dangerous in ["/.", "/..", ".", "..", "/keep/.", "/keep/..", "/keep/./"] {
            assert_eq!(
                fs.rm(
                    dangerous,
                    DirectRmOptions {
                        recursive: true,
                        force: true,
                        as_root: false,
                    },
                ),
                Err(Errno::EINVAL),
                "expected EINVAL for rm({dangerous:?})"
            );
        }
        assert_eq!(
            fs.read_all("/keep/precious.txt", 64, DirectFsOptions::default())
                .unwrap(),
            b"safe"
        );
    });
}

#[test]
fn non_root_permissions_and_as_root_override() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let user_cred = non_root_cred(1000, 2000);
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), user_cred);
        let root_opts = DirectFsOptions { as_root: true };

        // Create root-only 0o700 directory and file as root.
        fs.mkdir(
            "/root_only",
            DirectMkdirOptions {
                mode: 0o700,
                parents: false,
                as_root: true,
            },
        )
        .unwrap();
        fs.write_all(
            "/root_only/secret.txt",
            b"top-secret",
            DirectWriteOptions {
                mode: 0o600,
                as_root: true,
                ..Default::default()
            },
        )
        .unwrap();

        // Create world-writable /workspace so non-root can create files inside it.
        fs.mkdir(
            "/workspace",
            DirectMkdirOptions {
                mode: 0o777,
                parents: false,
                as_root: true,
            },
        )
        .unwrap();

        // Non-root cannot stat, ls, read, write, or watch inside /root_only.
        assert_eq!(
            fs.stat("/root_only/secret.txt", DirectFsOptions::default()),
            Err(Errno::EACCES)
        );
        assert_eq!(
            fs.ls("/root_only", DirectFsOptions::default()),
            Err(Errno::EACCES)
        );
        assert_eq!(
            fs.read_all("/root_only/secret.txt", 64, DirectFsOptions::default()),
            Err(Errno::EACCES)
        );
        assert_eq!(
            fs.watch("/root_only", DirectWatchOptions::default()).err(),
            Some(Errno::EACCES)
        );

        // as_root: true succeeds.
        assert_eq!(
            fs.read_all("/root_only/secret.txt", 64, root_opts).unwrap(),
            b"top-secret"
        );
        assert_eq!(fs.ls("/root_only", root_opts).unwrap().len(), 1);

        // Newly created files inherit default_cred (1000:2000) when as_root=false
        // and 0:0 when as_root=true.
        fs.write_all(
            "/workspace/user.txt",
            b"by-user",
            DirectWriteOptions::default(),
        )
        .unwrap();
        let user_st = fs
            .stat("/workspace/user.txt", DirectFsOptions::default())
            .unwrap();
        assert_eq!((user_st.uid, user_st.gid), (1000, 2000));

        fs.write_all(
            "/workspace/root.txt",
            b"by-root",
            DirectWriteOptions {
                as_root: true,
                ..Default::default()
            },
        )
        .unwrap();
        let root_st = fs.stat("/workspace/root.txt", root_opts).unwrap();
        assert_eq!((root_st.uid, root_st.gid), (0, 0));

        // Non-root CAN access its own 0o700 directory!
        fs.mkdir(
            "/workspace/private",
            DirectMkdirOptions {
                mode: 0o700,
                parents: false,
                as_root: false,
            },
        )
        .unwrap();
        fs.write_all(
            "/workspace/private/mine.txt",
            b"owned-by-1000",
            DirectWriteOptions::default(),
        )
        .unwrap();
        assert_eq!(
            fs.read_all(
                "/workspace/private/mine.txt",
                64,
                DirectFsOptions::default()
            )
            .unwrap(),
            b"owned-by-1000"
        );
    });
}

#[test]
fn path_confinement_and_validation() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), DacCred::ROOT);

        assert_eq!(fs.stat("", DirectFsOptions::default()), Err(Errno::EINVAL));
        assert_eq!(
            fs.stat("/bad\0path", DirectFsOptions::default()),
            Err(Errno::EINVAL)
        );

        fs.mkdir(
            "/etc",
            DirectMkdirOptions {
                parents: true,
                ..Default::default()
            },
        )
        .unwrap();
        fs.write_all(
            "/etc/passwd",
            b"sandbox-passwd",
            DirectWriteOptions::default(),
        )
        .unwrap();

        // `..` at sandbox root stays confined inside sandbox root.
        assert_eq!(
            fs.read_all("../../../../etc/passwd", 64, DirectFsOptions::default())
                .unwrap(),
            b"sandbox-passwd"
        );
    });
}

#[test]
fn multi_chunk_streaming_read_and_write() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), DacCred::ROOT);
        let payload: Vec<u8> = (0..(300 * 1024)).map(|i| (i % 251) as u8).collect();

        // Stream write in 4 KiB chunks via std::io::Write.
        let mut writer = fs
            .open_write(
                "/big.bin",
                DirectWriteOptions {
                    atomic: true,
                    ..Default::default()
                },
            )
            .unwrap();
        for chunk in payload.chunks(4096) {
            writer.write_all(chunk).unwrap();
        }
        writer.finish().unwrap();

        // Stream read in 4 KiB chunks via std::io::Read.
        let mut reader = fs
            .open_read("/big.bin", DirectFsOptions::default())
            .unwrap();
        let mut collected = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&buf[..n]);
        }
        assert_eq!(collected, payload);

        // Positional read_at + seek.
        let mut slice = [0u8; 32];
        assert_eq!(reader.read_at(100_000, &mut slice).unwrap(), 32);
        assert_eq!(&slice, &payload[100_000..100_032]);
        assert_eq!(reader.seek(SeekFrom::Start(0)).unwrap(), 0);
        assert_eq!(reader.read_chunk(&mut slice).unwrap(), 32);
        assert_eq!(&slice, &payload[..32]);

        // read_all enforces max_bytes bound.
        assert_eq!(
            fs.read_all("/big.bin", 1024, DirectFsOptions::default()),
            Err(Errno::EFBIG)
        );
    });
}

#[test]
fn vfs_watch_receives_all_mutation_kinds_and_respects_recursion() {
    with_test_vfs(|domain, vfs, _root_mem| {
        let fs = DirectFsHandle::new(Arc::clone(&vfs), Arc::clone(&domain), DacCred::ROOT);
        fs.mkdir(
            "/app/sub",
            DirectMkdirOptions {
                parents: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(!vfs.watches().has_watchers());
        let shallow = fs
            .watch(
                "/app",
                DirectWatchOptions {
                    recursive: false,
                    ..Default::default()
                },
            )
            .unwrap();
        let deep = fs
            .watch(
                "/app",
                DirectWatchOptions {
                    recursive: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(vfs.watches().has_watchers());

        // Create + write direct child: seen by both shallow and deep.
        fs.write_all("/app/top.txt", b"hello", DirectWriteOptions::default())
            .unwrap();

        // Create + write nested child: seen ONLY by deep.
        fs.write_all(
            "/app/sub/nested.txt",
            b"world",
            DirectWriteOptions::default(),
        )
        .unwrap();

        // AttrChanged (chmod + utimens) on /app/top.txt.
        {
            let thread = domain.register();
            let ctx = vfs.create_root_fs_context(&thread, 0).unwrap();
            vfs.chmod(&thread, ctx, b"/app/top.txt", 0o600).unwrap();
            vfs.utimens(
                &thread,
                ctx,
                b"/app/top.txt",
                UtimeSpec::Now,
                UtimeSpec::Now,
                true,
            )
            .unwrap();
            vfs.unpin_fs_context(&thread, ctx);
        }

        // Rename /app/top.txt -> /app/top2.txt.
        fs.mv("/app/top.txt", "/app/top2.txt", DirectMvOptions::default())
            .unwrap();

        // Delete /app/top2.txt.
        fs.rm("/app/top2.txt", DirectRmOptions::default()).unwrap();

        let drain = |sub: &crate::watch::FsWatchSubscription| -> Vec<FsWatchEvent> {
            let mut out = Vec::new();
            while let Some(ev) = sub.try_recv() {
                out.push(ev);
            }
            out
        };

        let shallow_events = drain(&shallow);
        let deep_events = drain(&deep);

        assert!(
            shallow_events
                .iter()
                .all(|e| !e.path.starts_with("/app/sub/")),
            "shallow watch must not receive nested events: {shallow_events:?}"
        );
        assert!(
            deep_events
                .iter()
                .any(|e| e.kind == FsWatchEventKind::Created && e.path == "/app/sub/nested.txt"),
            "deep watch must receive nested Created: {deep_events:?}"
        );
        assert!(
            shallow_events
                .iter()
                .any(|e| e.kind == FsWatchEventKind::Created && e.path == "/app/top.txt")
        );
        assert!(
            shallow_events
                .iter()
                .any(|e| e.kind == FsWatchEventKind::Modified && e.path == "/app/top.txt")
        );
        assert!(
            shallow_events
                .iter()
                .any(|e| e.kind == FsWatchEventKind::AttrChanged && e.path == "/app/top.txt")
        );
        assert!(shallow_events.iter().any(|e| {
            e.kind == FsWatchEventKind::Renamed
                && e.old_path.as_deref() == Some("/app/top.txt")
                && e.path == "/app/top2.txt"
        }));
        assert!(
            shallow_events
                .iter()
                .any(|e| e.kind == FsWatchEventKind::Deleted && e.path == "/app/top2.txt")
        );

        drop(shallow);
        drop(deep);
        assert!(!vfs.watches().has_watchers());
    });
}
