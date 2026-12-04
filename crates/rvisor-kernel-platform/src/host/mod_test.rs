use super::*;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileExt;

use rvisor_kernel_core::Host;

const F_GETFD: usize = 1;
const FD_CLOEXEC: usize = 1;

fn fcntl_getfd(fd: i32) -> usize {
    // SAFETY: `F_GETFD` takes no pointer argument and reads only descriptor flags.
    let ret = unsafe { crate::sys::syscall2(crate::sys::SYS_FCNTL, fd as isize as usize, F_GETFD) };
    assert!(ret >= 0, "fcntl(F_GETFD) failed with errno {}", -ret);
    ret as usize
}

#[test]
fn dup_backing_fd_shared_memfd() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let ps = host.page_size();

    let region = host.alloc_backing(ps).expect("alloc_backing");
    let (dup_fd, offset) = registry
        .dup_backing_fd(region.id)
        .expect("dup_backing_fd for SharedMemfd");
    assert_eq!(offset, 0);
    assert_ne!(
        fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
        0,
        "duplicated backing fd must have FD_CLOEXEC set"
    );

    let payload = b"rvisor-dup-backing-fd-shared-memfd";
    // SAFETY: `region.base` points to `ps` writable bytes while `region` is live.
    unsafe {
        std::ptr::copy_nonoverlapping(payload.as_ptr(), region.base as *mut u8, payload.len());
    }

    let file = File::from(dup_fd);
    let mut buf = vec![0u8; payload.len()];
    file.read_exact_at(&mut buf, 0)
        .expect("read from dup_fd before release");
    assert_eq!(&buf, payload);

    // Releasing the region must close the host's copy, not our duplicated fd.
    host.release_region(region.id).expect("release_region");
    assert!(registry.dup_backing_fd(region.id).is_none());

    let mut after_release = vec![0u8; payload.len()];
    file.read_exact_at(&mut after_release, 0)
        .expect("dup_fd must remain valid after host.release_region");
    assert_eq!(&after_release, payload);
}

#[test]
fn dup_backing_fd_private_file_nonzero_offset() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let ps = host.page_size();

    let tmp = tempfile::Builder::new()
        .prefix("rvisor-dup-backing-private-file-")
        .tempdir()
        .expect("create unique temp dir");
    let path = tmp.path().join("backing.bin");
    let mut content = vec![0x11u8; ps * 2];
    let marker = b"rvisor-private-file-page1-payload";
    content[ps..ps + marker.len()].copy_from_slice(marker);
    fs::write(&path, &content).expect("write temp file");

    let src = host
        .register_readonly_path(&path)
        .expect("register_readonly_path");
    let file_offset = ps as u64;
    let region = host
        .map_readonly_private(src, file_offset, ps)
        .expect("map_readonly_private");

    let (dup_fd, returned_offset) = registry
        .dup_backing_fd(region.id)
        .expect("dup_backing_fd for PrivateFile");
    assert_eq!(returned_offset, file_offset);
    assert_ne!(
        fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
        0,
        "duplicated PrivateFile fd must have FD_CLOEXEC set"
    );

    let file = File::from(dup_fd);
    let mut buf = vec![0u8; marker.len()];
    file.read_exact_at(&mut buf, returned_offset)
        .expect("read PrivateFile dup_fd at returned offset");
    assert_eq!(&buf, marker);

    host.release_region(region.id).expect("release_region");
    host.unregister_source(src).expect("unregister_source");
}

#[test]
fn dup_backing_fd_rejects_private_anon() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let ps = host.page_size();

    let region = host.alloc_region(ps).expect("alloc_region");
    assert!(registry.dup_backing_fd(region.id).is_none());
    host.release_region(region.id).expect("release_region");
}

#[test]
fn dup_backing_fd_rejects_unknown_and_negative_fd() {
    let registry = BackingRegistry::new();
    assert!(registry.dup_backing_fd(RegionId(u64::MAX)).is_none());

    for (raw_id, kind, fd) in [
        (BackingRegistry::next_id(), RegionKind::SharedMemfd, -1),
        (BackingRegistry::next_id(), RegionKind::PrivateFile, -1),
        (BackingRegistry::next_id(), RegionKind::SharedMemfd, -42),
    ] {
        let id = RegionId(raw_id);
        registry.register(
            id,
            BackingEntry {
                fd,
                fd_offset: 0,
                base: 0,
                len: 4096,
                kind,
            },
        );
        assert!(
            registry.dup_backing_fd(id).is_none(),
            "negative fd {fd} ({kind:?}) must be rejected"
        );
        registry.unregister(id);
    }
}

fn not_shareable<T>(dup: Result<T, PlatformError>) -> bool {
    matches!(dup, Err(PlatformError::InvalidArgument))
}

#[test]
fn dup_shared_memfd_checks_kind_and_returns_len_and_offset() {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let ps = host.page_size();

    let shared = host.alloc_backing(ps * 2).expect("alloc_backing");
    let (dup_fd, len, offset) = registry
        .dup_shared_memfd(shared.id)
        .expect("dup_shared_memfd for SharedMemfd");
    assert_eq!(len, ps * 2);
    assert_eq!(offset, 0);
    assert_ne!(
        fcntl_getfd(dup_fd.as_raw_fd()) & FD_CLOEXEC,
        0,
        "duplicated SharedMemfd fd must have FD_CLOEXEC set"
    );

    let custom_id = RegionId(BackingRegistry::next_id());
    let shared_entry = registry.get(shared.id).expect("shared entry");
    registry.register(
        custom_id,
        BackingEntry {
            fd: shared_entry.fd,
            fd_offset: ps as u64,
            base: 0,
            len: ps,
            kind: RegionKind::SharedMemfd,
        },
    );
    let (_custom_fd, custom_len, custom_off) = registry
        .dup_shared_memfd(custom_id)
        .expect("dup_shared_memfd with non-zero offset");
    assert_eq!(custom_len, ps);
    assert_eq!(custom_off, ps as u64);
    registry.unregister(custom_id);

    let payload = b"rvisor-dup-shared-memfd";
    // SAFETY: `shared.base` points to `ps * 2` writable bytes while `shared` is live.
    unsafe {
        std::ptr::copy_nonoverlapping(payload.as_ptr(), shared.base as *mut u8, payload.len());
    }
    host.release_region(shared.id).expect("release_region");
    assert!(not_shareable(registry.dup_shared_memfd(shared.id)));

    let file = File::from(dup_fd);
    let mut buf = vec![0u8; payload.len()];
    file.read_exact_at(&mut buf, 0)
        .expect("dup_fd must remain readable after release_region");
    assert_eq!(&buf, payload);

    let priv_anon = host.alloc_region(ps).expect("alloc_region");
    assert!(not_shareable(registry.dup_shared_memfd(priv_anon.id)));
    host.release_region(priv_anon.id).expect("release_region");

    let tmp = tempfile::Builder::new()
        .prefix("rvisor-dup-shared-memfd-private-file-")
        .tempdir()
        .expect("create unique temp dir");
    let path = tmp.path().join("backing.bin");
    fs::write(&path, vec![0x22u8; ps]).expect("write temp file");
    let src = host
        .register_readonly_path(&path)
        .expect("register_readonly_path");
    let priv_file = host
        .map_readonly_private(src, 0, ps)
        .expect("map_readonly_private");
    assert!(not_shareable(registry.dup_shared_memfd(priv_file.id)));
    host.release_region(priv_file.id).expect("release_region");
    host.unregister_source(src).expect("unregister_source");

    assert!(not_shareable(registry.dup_shared_memfd(RegionId(u64::MAX))));
    let neg_id = RegionId(BackingRegistry::next_id());
    registry.register(
        neg_id,
        BackingEntry {
            fd: -1,
            fd_offset: 0,
            base: 0,
            len: ps,
            kind: RegionKind::SharedMemfd,
        },
    );
    assert!(not_shareable(registry.dup_shared_memfd(neg_id)));
    registry.unregister(neg_id);
}
