use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;

use rvisor_protocol::RuntimeFsFileKind;
use tempfile::TempDir;

use super::{
    ERRNO_EBUSY, ERRNO_EEXIST, ERRNO_EINVAL, ERRNO_ENOENT, ERRNO_ENOTDIR, OpenWriteStream,
    guest_path_from_host, ls, mkdir, mv, open_read, resolve_path, rm, stat,
};

#[test]
fn resolve_path_confines_inside_root_and_rejects_traversal() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    assert_eq!(resolve_path(Some(root), "/").unwrap(), root);
    assert_eq!(
        resolve_path(Some(root), "/a/b/c.txt").unwrap(),
        root.join("a/b/c.txt")
    );
    assert_eq!(
        resolve_path(Some(root), "rel/file").unwrap(),
        root.join("rel/file")
    );

    let err = resolve_path(Some(root), "/a/../../etc/passwd").unwrap_err();
    assert_eq!(err.code, ERRNO_EINVAL);

    let err = resolve_path(Some(root), "../escape").unwrap_err();
    assert_eq!(err.code, ERRNO_EINVAL);

    assert_eq!(guest_path_from_host(Some(root), root), "/");
    assert_eq!(
        guest_path_from_host(Some(root), &root.join("sub/file.txt")),
        "/sub/file.txt"
    );
}

#[test]
fn stat_regular_dir_symlink_and_missing() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/hello.txt"), b"hello").unwrap();
    symlink("hello.txt", root.join("sub/link")).unwrap();

    let st_file = stat(Some(root), "/sub/hello.txt", true).unwrap();
    assert_eq!(st_file.kind, RuntimeFsFileKind::Regular);
    assert_eq!(st_file.size, 5);
    assert_eq!(st_file.symlink_target, None);

    let st_dir = stat(Some(root), "/sub", true).unwrap();
    assert_eq!(st_dir.kind, RuntimeFsFileKind::Directory);

    let st_link_follow = stat(Some(root), "/sub/link", true).unwrap();
    assert_eq!(st_link_follow.kind, RuntimeFsFileKind::Regular);
    assert_eq!(st_link_follow.size, 5);
    assert_eq!(st_link_follow.symlink_target, None);

    let st_link_nofollow = stat(Some(root), "/sub/link", false).unwrap();
    assert_eq!(st_link_nofollow.kind, RuntimeFsFileKind::Symlink);
    assert_eq!(
        st_link_nofollow.symlink_target.as_deref(),
        Some("hello.txt")
    );

    let missing = stat(Some(root), "/does-not-exist", true).unwrap_err();
    assert_eq!(missing.code, ERRNO_ENOENT);
}

#[test]
fn mkdir_ls_mv_rm_crud_semantics() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    mkdir(Some(root), "/d1", 0o750, false).unwrap();
    let st = stat(Some(root), "/d1", true).unwrap();
    assert_eq!(st.kind, RuntimeFsFileKind::Directory);
    assert_eq!(st.mode & 0o777, 0o750);

    mkdir(Some(root), "/d1/a/b", 0o755, true).unwrap();
    fs::write(root.join("d1/z.txt"), b"z").unwrap();
    fs::write(root.join("d1/m.txt"), b"mm").unwrap();

    let entries = ls(Some(root), "/d1").unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["a", "m.txt", "z.txt"]);
    assert_eq!(entries[0].kind, RuntimeFsFileKind::Directory);
    assert_eq!(entries[1].size, 2);

    assert_eq!(ls(Some(root), "/d1/z.txt").unwrap_err().code, ERRNO_ENOTDIR);

    // mv replace=false rejects existing dst
    assert_eq!(
        mv(Some(root), "/d1/z.txt", "/d1/m.txt", false)
            .unwrap_err()
            .code,
        ERRNO_EEXIST
    );
    // mv replace=true overwrites dst
    mv(Some(root), "/d1/z.txt", "/d1/m.txt", true).unwrap();
    assert_eq!(fs::read(root.join("d1/m.txt")).unwrap(), b"z");
    assert!(!root.join("d1/z.txt").exists());

    // rm never removes /
    assert_eq!(
        rm(Some(root), "/", true, true).unwrap_err().code,
        ERRNO_EBUSY
    );
    // rm force=true on missing succeeds
    rm(Some(root), "/no-such-file", false, true).unwrap();
    // rm recursive=true removes tree
    rm(Some(root), "/d1", true, false).unwrap();
    assert!(!root.join("d1").exists());
}

#[test]
fn write_stream_atomic_commit_abort_and_read_offset() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let mut ws =
        OpenWriteStream::open(Some(root), "/nested/out.bin", true, 0o640, true, 1).unwrap();
    ws.write_chunk(b"hello ").unwrap();
    ws.write_chunk(b"world").unwrap();
    // Target should not exist yet before finish (atomic).
    assert!(!root.join("nested/out.bin").exists());
    ws.finish().unwrap();

    assert_eq!(
        fs::read(root.join("nested/out.bin")).unwrap(),
        b"hello world"
    );
    let st = stat(Some(root), "/nested/out.bin", true).unwrap();
    assert_eq!(st.mode & 0o777, 0o640);

    // Abort leaves existing target untouched and cleans up temp file.
    let mut aborted =
        OpenWriteStream::open(Some(root), "/nested/out.bin", true, 0o600, false, 2).unwrap();
    aborted.write_chunk(b"partial").unwrap();
    aborted.abort();
    assert_eq!(
        fs::read(root.join("nested/out.bin")).unwrap(),
        b"hello world"
    );
    let remaining: Vec<_> = fs::read_dir(root.join("nested"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(remaining.len(), 1);

    // open_read with offset
    let mut f = open_read(Some(root), "/nested/out.bin", 6).unwrap();
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).unwrap();
    assert_eq!(tail, b"world");
}
