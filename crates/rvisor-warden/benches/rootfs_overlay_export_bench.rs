#![forbid(unsafe_code)]

//! Overlay export benchmark: cost against image size for a one-file change.
//!
//! One 4 KiB write into one file of images of 5k, 50k and 500k inodes: the overlay scan and
//! delta (`image_delta`), the in-place commit (`commit_image_delta`) and, for the same change
//! as a path operation, the replaying commit (`apply_overlay_to_image`).
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench rootfs_overlay_export_bench`

use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, MemoryStore};
use rvisor_image::{
    ImageConfig, ImageDirent, ImageExtent, ImageIndex, ImageInode, ImageInodeId, ImageOverlay,
    ImageReader, IngestOptions, InodeKind, apply_overlay_to_image, commit_image_delta,
};
use rvisor_kernel_core::kind::FsContext;
use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{FdTable, OpenFlags, StandaloneFileContentHost, Vfs};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden::fs_mount::{RootSource, SandboxFs, SandboxFsConfig};
use rvisor_warden::rootfs::{RvimExtentImageSource, image_delta};
use rvisor_warden::runtime::ensure_host_initialized;

struct Sandbox {
    fs: Option<SandboxFs>,
    fds: Arc<FdTable>,
    ctx: Handle<FsContext>,
    thread: RegisteredThread,
}

impl Sandbox {
    fn mount(store: &Arc<dyn BlobStore>, image: &BlobId) -> Self {
        ensure_host_initialized();
        let source = RvimExtentImageSource::load(Arc::clone(store), image).unwrap();
        let quiescence = QuiescenceDomain::new();
        let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).unwrap());
        let thread = quiescence.register();
        let pool = Arc::new(ExtentPool::with_min_slab_pages(512));
        let host = StandaloneFileContentHost::new(pool);
        let config = SandboxFsConfig::with_root(RootSource::Image(Arc::new(source)));
        let fs = SandboxFs::build(&thread, &tasks, host, config).unwrap();
        let (fds, ctx) = fs.init_task_files(&thread);
        Self {
            fs: Some(fs),
            fds,
            ctx: ctx.unwrap(),
            thread,
        }
    }

    fn vfs(&self) -> &Arc<Vfs> {
        self.fs.as_ref().unwrap().vfs()
    }

    fn pwrite(&self, path: &str, off: u64, bytes: &[u8]) {
        let fd = self
            .vfs()
            .open(
                &self.thread,
                self.ctx,
                &self.fds,
                path.as_bytes(),
                OpenFlags::WRONLY,
                0,
            )
            .unwrap();
        let n = self
            .vfs()
            .pwrite(&self.thread, &self.fds, fd, off, bytes)
            .unwrap();
        assert_eq!(n, bytes.len());
        self.vfs().close(&self.thread, &self.fds, fd).unwrap();
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(fs) = self.fs.take() {
            fs.vfs().unpin_fs_context(&self.thread, self.ctx);
            fs.teardown(&self.thread);
        }
    }
}

/// A synthetic image of `dirs` directories with `files` 4 KiB files each, all sharing one blob.
fn synthetic_image(store: &dyn BlobStore, dirs: u32, files: u32) -> ImageReader {
    let (blob, _) = store.put_data(&[7u8; 4096]).unwrap();
    let mut pool = Vec::new();
    let mut name = |s: String| {
        let off = pool.len() as u32;
        pool.extend_from_slice(s.as_bytes());
        (off, s.len() as u32)
    };
    let inode = |id: u32, kind, size, nlink, data_start, data_len| ImageInode {
        id: ImageInodeId(id),
        kind,
        mode: if kind == InodeKind::Directory {
            0o755
        } else {
            0o644
        },
        uid: 0,
        gid: 0,
        size,
        mtime_sec: 0,
        mtime_nsec: 0,
        nlink,
        rdev_major: 0,
        rdev_minor: 0,
        data_start,
        data_len,
    };
    let mut inodes = vec![inode(1, InodeKind::Directory, 0, 2 + dirs, 0, dirs)];
    let mut dirents = Vec::new();
    let mut files_dirents = Vec::new();
    let mut extents = Vec::new();
    for d in 0..dirs {
        let id = inodes.len() as u32 + 1;
        let (name_offset, name_len) = name(format!("d{d:05}"));
        dirents.push(ImageDirent {
            name_offset,
            name_len,
            child: ImageInodeId(id),
            kind: InodeKind::Directory,
        });
        inodes.push(inode(id, InodeKind::Directory, 0, 2, 0, files));
    }
    for d in 0..dirs {
        inodes[d as usize + 1].data_start = dirs + files_dirents.len() as u32;
        for f in 0..files {
            let id = inodes.len() as u32 + 1;
            let (name_offset, name_len) = name(format!("f{f:05}"));
            files_dirents.push(ImageDirent {
                name_offset,
                name_len,
                child: ImageInodeId(id),
                kind: InodeKind::Regular,
            });
            let start = extents.len() as u32;
            extents.push(ImageExtent {
                file_offset: 0,
                ref_index: 0,
                blob_offset: 0,
                len: 4096,
            });
            inodes.push(inode(id, InodeKind::Regular, 4096, 1, start, 1));
        }
    }
    dirents.extend(files_dirents);
    let index = ImageIndex {
        config: ImageConfig::default(),
        refs: vec![blob],
        inodes,
        dirents,
        extents,
        string_pool: pool,
        xattrs: Default::default(),
    };
    let (id, _) = store.put_index(&index.to_envelope().unwrap()).unwrap();
    ImageReader::load(store, &id).unwrap()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn spread(v: &mut [f64]) -> String {
    v.sort_by(f64::total_cmp);
    format!("{:.2} ({:.2}-{:.2})", v[v.len() / 2], v[0], v[v.len() - 1])
}

fn main() {
    const TRIALS: usize = 5;
    println!(
        "| inodes | index bytes | scan + delta (ms) | in-place commit (ms) | replay commit (ms) | data blobs |"
    );
    println!("|---|---|---|---|---|---|");
    for (dirs, files) in [(50u32, 100u32), (500, 100), (500, 1000)] {
        let mem = Arc::new(MemoryStore::new());
        let store: Arc<dyn BlobStore> = Arc::clone(&mem) as _;
        let base = synthetic_image(store.as_ref(), dirs, files);
        let index_bytes = base.index().encode_payload().unwrap().len();
        let (mut scan, mut commit, mut replay) = (Vec::new(), Vec::new(), Vec::new());
        let mut blobs = 0;
        for trial in 0..TRIALS {
            let sb = Sandbox::mount(&store, &base.image_id());
            let path = format!("/d{:05}/f{:05}", trial as u32 % dirs, 42 % files);
            sb.pwrite(&path, 0, &[trial as u8 + 1; 4096]);
            let efs = sb.fs.as_ref().unwrap().extent_root().unwrap();

            let t = Instant::now();
            let delta = image_delta(
                efs,
                &sb.thread,
                &base,
                &rvisor_warden::fs_mount::MOUNTPOINTS,
            )
            .unwrap();
            scan.push(ms(t.elapsed()));
            let t = Instant::now();
            let out = commit_image_delta(store.as_ref(), &base, &delta, &IngestOptions::default())
                .unwrap();
            commit.push(ms(t.elapsed()));
            blobs = out.data_blobs_written;

            let mut ov = ImageOverlay::new();
            ov.write_file(&path, vec![trial as u8 + 1; 4096]).unwrap();
            let t = Instant::now();
            let replayed =
                apply_overlay_to_image(store.as_ref(), Some(&base), &ov, &IngestOptions::default())
                    .unwrap();
            replay.push(ms(t.elapsed()));
            assert_eq!(replayed.reader.inode_count(), out.reader.inode_count());
        }
        println!(
            "| {} | {} | {} | {} | {} | {} |",
            base.inode_count(),
            index_bytes,
            spread(&mut scan),
            spread(&mut commit),
            spread(&mut replay),
            blobs
        );
    }
}
