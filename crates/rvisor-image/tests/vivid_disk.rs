#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::fs::{self, Permissions};
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::LocalDirStore;
use rvisor_image::{
    ImageError, ROOT_DISK_BLOCK_SIZE, RootDiskOptions, RootDiskOverlayEntry, RootDiskOverlayKind,
    RootDiskTools, RootDiskWriter, XATTR_SECURITY_CAPABILITY, build_root_disk,
    build_root_disk_with_tools, min_root_disk_size, root_disk_key, root_disk_tools,
    root_disk_tools_in,
};

#[path = "support/vivid_images.rs"]
mod vivid_images;
use vivid_images::{ImageTreeBuilder, NodeSpec, build_synthetic_image};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-vdisk-{label}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn find_e2fsck() -> PathBuf {
    for dir in ["/usr/sbin", "/sbin", "/usr/bin", "/bin"] {
        let p = Path::new(dir).join("e2fsck");
        if p.is_file() {
            return p;
        }
    }
    PathBuf::from("e2fsck")
}

fn run_e2fsck(img: &Path) {
    let out = Command::new(find_e2fsck())
        .args(["-fn"])
        .arg(img)
        .output()
        .expect("spawn e2fsck");
    assert!(
        out.status.success(),
        "e2fsck -fn failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn ss_quote(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.push(b'"');
    for &b in bytes {
        if b == b'"' {
            out.push(b'"');
        }
        out.push(b);
    }
    out.push(b'"');
    out
}

fn run_debugfs_script(img: &Path, script: &[u8], scratch: &Path) -> Vec<u8> {
    static SCRIPT_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
    let sf = scratch.join(format!("q-{seq}.cmds"));
    fs::write(&sf, script).expect("write debugfs query script");

    let tools = root_disk_tools().expect("root_disk_tools");
    let out = Command::new(&tools.debugfs)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .arg("-f")
        .arg(&sf)
        .arg(img)
        .output()
        .expect("spawn debugfs");
    let _ = fs::remove_file(&sf);

    let stderr = String::from_utf8_lossy(&out.stderr);
    let unexpected: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("debugfs "))
        .collect();
    assert!(
        out.status.success() && unexpected.is_empty(),
        "debugfs query failed ({}): unexpected stderr={unexpected:?}\nfull stderr:\n{stderr}",
        out.status
    );
    out.stdout
}

fn run_debugfs_r(img: &Path, request: &str) -> Vec<u8> {
    let tools = root_disk_tools().expect("root_disk_tools");
    let out = Command::new(&tools.debugfs)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .arg("-R")
        .arg(request)
        .arg(img)
        .output()
        .expect("spawn debugfs -R");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let unexpected: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("debugfs "))
        .collect();
    assert!(
        out.status.success() && unexpected.is_empty(),
        "debugfs -R {request:?} failed ({}): unexpected stderr={unexpected:?}\nstderr:\n{stderr}",
        out.status
    );
    out.stdout
}

#[derive(Debug)]
struct StatInfo {
    ino: u64,
    kind: String,
    mode_octal: u32,
    uid: u32,
    gid: u32,
    size: u64,
    links: u32,
    blockcount: u64,
    mtime_hex: String,
    fast_link_dest: Option<String>,
    device_maj_min: Option<(u32, u32)>,
}

fn debugfs_stat(img: &Path, path: &[u8], scratch: &Path) -> StatInfo {
    let mut script = b"stat ".to_vec();
    script.extend_from_slice(&ss_quote(path));
    script.push(b'\n');
    let raw = run_debugfs_script(img, &script, scratch);
    let text = String::from_utf8_lossy(&raw);

    let mut ino = None;
    let mut kind = None;
    let mut mode_octal = None;
    let mut uid = None;
    let mut gid = None;
    let mut size = None;
    let mut links = None;
    let mut blockcount = None;
    let mut mtime_hex = None;
    let mut fast_link_dest = None;
    let mut device_maj_min = None;

    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("Inode:") {
            // Inode: 14   Type: character special    Mode:  0666   Flags: 0x0
            let parts: Vec<&str> = rest.split("Type:").collect();
            ino = parts[0].trim().parse().ok();
            let after_type = parts[1];
            let (t, after_mode) = after_type.split_once("Mode:").expect("Mode:");
            kind = Some(t.trim().to_owned());
            let (m, _) = after_mode.split_once("Flags:").expect("Flags:");
            mode_octal = u32::from_str_radix(m.trim().trim_start_matches('0'), 8)
                .ok()
                .or(Some(0));
        } else if let Some(rest) = l.strip_prefix("User:") {
            // User:  1000   Group:  2000   Project:     0   Size: 5
            let (u, rest) = rest.split_once("Group:").expect("Group:");
            uid = u.trim().parse().ok();
            let (g, rest) = rest.split_once("Project:").expect("Project:");
            gid = g.trim().parse().ok();
            let (_, s) = rest.split_once("Size:").expect("Size:");
            size = s.trim().parse().ok();
        } else if let Some(rest) = l.strip_prefix("Links:") {
            // Links: 2   Blockcount: 8
            let (lk, bc) = rest.split_once("Blockcount:").expect("Blockcount:");
            links = lk.trim().parse().ok();
            blockcount = bc.trim().parse().ok();
        } else if let Some(rest) = l.strip_prefix("mtime:") {
            // mtime: 0xf4865700:1d6f3455 -- Fri Jan  1 00:00:00 2100
            let hex = rest.split_whitespace().next().expect("mtime hex");
            mtime_hex = Some(hex.to_owned());
        } else if let Some(rest) = l.strip_prefix("Fast link dest:") {
            let trimmed = rest.trim();
            let unquoted = trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(trimmed);
            fast_link_dest = Some(unquoted.to_owned());
        } else if let Some(idx) = l.find("Device major/minor number:") {
            let rest = &l[idx + "Device major/minor number:".len()..];
            let tok = rest.split_whitespace().next().expect("maj:min");
            let (maj, min) = tok.split_once(':').expect("maj:min colon");
            device_maj_min = Some((maj.parse().expect("major"), min.parse().expect("minor")));
        }
    }

    StatInfo {
        ino: ino.unwrap_or_else(|| panic!("missing Inode in stat:\n{text}")),
        kind: kind.unwrap_or_else(|| panic!("missing Type in stat:\n{text}")),
        mode_octal: mode_octal.unwrap_or_else(|| panic!("missing Mode in stat:\n{text}")),
        uid: uid.unwrap_or_else(|| panic!("missing User in stat:\n{text}")),
        gid: gid.unwrap_or_else(|| panic!("missing Group in stat:\n{text}")),
        size: size.unwrap_or_else(|| panic!("missing Size in stat:\n{text}")),
        links: links.unwrap_or_else(|| panic!("missing Links in stat:\n{text}")),
        blockcount: blockcount.unwrap_or_else(|| panic!("missing Blockcount in stat:\n{text}")),
        mtime_hex: mtime_hex.unwrap_or_else(|| panic!("missing mtime in stat:\n{text}")),
        fast_link_dest,
        device_maj_min,
    }
}

fn debugfs_dump(img: &Path, path: &[u8], scratch: &Path) -> Vec<u8> {
    static DUMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = DUMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_file = scratch.join(format!("dump-{seq}.bin"));
    let mut script = b"dump ".to_vec();
    script.extend_from_slice(&ss_quote(path));
    script.push(b' ');
    script.extend_from_slice(&ss_quote(out_file.as_os_str().as_encoded_bytes()));
    script.push(b'\n');
    let _ = run_debugfs_script(img, &script, scratch);
    let bytes = fs::read(&out_file).expect("read dumped file");
    let _ = fs::remove_file(&out_file);
    bytes
}

fn debugfs_ea_list(img: &Path, path: &[u8], scratch: &Path) -> String {
    let mut script = b"ea_list ".to_vec();
    script.extend_from_slice(&ss_quote(path));
    script.push(b'\n');
    let raw = run_debugfs_script(img, &script, scratch);
    String::from_utf8_lossy(&raw).into_owned()
}

fn debugfs_ea_get(img: &Path, path: &[u8], attr: &[u8], scratch: &Path) -> Vec<u8> {
    static EA_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = EA_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_file = scratch.join(format!("ea-{seq}.bin"));
    let mut script = b"ea_get -f ".to_vec();
    script.extend_from_slice(&ss_quote(out_file.as_os_str().as_encoded_bytes()));
    script.extend_from_slice(b" ");
    script.extend_from_slice(&ss_quote(path));
    script.push(b' ');
    script.extend_from_slice(&ss_quote(attr));
    script.push(b'\n');
    let _ = run_debugfs_script(img, &script, scratch);
    let bytes = fs::read(&out_file).expect("read ea_get file");
    let _ = fs::remove_file(&out_file);
    bytes
}

fn dir_entry_count(dir: &Path) -> usize {
    match fs::read_dir(dir) {
        Ok(rd) => rd.count(),
        Err(_) => 0,
    }
}

/// Build the comprehensive test image covering all inode types, modes, owners, xattrs, hard links,
/// sparse files, symlinks, and timestamps.
fn build_rich_image(
    store: &LocalDirStore,
) -> (rvisor_blob::BlobId, rvisor_image::ImageIndex, Vec<u8>) {
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755).mtime(1_700_000_000, 0));

    // Nested directories with distinct modes, owners, mtimes, and xattrs.
    b.add_dir(
        &[b"etc", b"app"],
        NodeSpec::dir(0o750)
            .owner(100, 200)
            .mtime(315_532_800, 0) // 1980-01-01
            .xattr(b"user.dir.tag", b"nested-dir-value"),
    );
    b.add_dir(&[b"var", b"tmp"], NodeSpec::dir(0o1777).owner(0, 0));
    b.add_dir(&[b"var", b"shared"], NodeSpec::dir(0o2750).owner(500, 600));
    // Mode 0000 directory: staging must still be readable/removable by the invoking user!
    b.add_dir(
        &[b"opt", b"restricted"],
        NodeSpec::dir(0o000).owner(1234, 5678),
    );
    b.add_file(
        store,
        &[b"opt", b"restricted", b"secret"],
        b"inside-0000-dir",
        NodeSpec::file(0o000).owner(1234, 5678),
    );

    // Empty file.
    b.add_file(
        store,
        &[b"empty"],
        b"",
        NodeSpec::file(0o644).mtime(0, 0), // 1970-01-01
    );

    // Multi-megabyte file with non-block-aligned size (3 MiB + 137 bytes).
    let big_len = 3 * 1024 * 1024 + 137;
    let mut big_bytes = vec![0u8; big_len];
    for (i, byte) in big_bytes.iter_mut().enumerate() {
        *byte = ((i.wrapping_mul(131) ^ (i >> 7) ^ 0x5a) as u8) | 1;
    }
    b.add_file(
        store,
        &[b"big.bin"],
        &big_bytes,
        NodeSpec::file(0o640).owner(1000, 1000),
    );

    // Sparse-looking file of zeros (2 MiB).
    b.add_sparse_file(
        store,
        &[b"zeros.bin"],
        2 * 1024 * 1024,
        &[],
        NodeSpec::file(0o644),
    );

    // Short symlink (<= 60 bytes) and long symlink (> 60 bytes).
    b.add_symlink(
        &[b"short.lnk"],
        b"/empty",
        NodeSpec::symlink()
            .owner(42, 43)
            .xattr(b"user.sym.tag", b"short-sym"),
    );
    let long_target = format!("/etc/app/{}", "target_segment_".repeat(6));
    assert!(long_target.len() > 60);
    b.add_symlink(&[b"long.lnk"], long_target.as_bytes(), NodeSpec::symlink());

    // Hard link pair with setuid mode, non-root owner, and xattrs (security.capability + user.*).
    let vfs_cap_v2: [u8; 20] = [
        0x01, 0x00, 0x00, 0x02, // VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE
        0x00, 0x20, 0x00, 0x00, // CAP_NET_RAW
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    let hard_node = b.add_file(
        store,
        &[b"hard", b"a"],
        b"shared-hardlink-payload",
        NodeSpec::file(0o4755)
            .owner(100_000, 200_000)
            .mtime(4_102_444_800, 123_456_789) // 2100-01-01 + nsec
            .xattr(XATTR_SECURITY_CAPABILITY, vfs_cap_v2)
            .xattr(b"user.rvisor.meta", b"val\x00with\xffbinary"),
    );
    b.add_hardlink(&[b"hard", b"b"], hard_node);

    // Pre-epoch mtime (-1 = 1969-12-31 23:59:59).
    b.add_file(
        store,
        &[b"pre_epoch"],
        b"1969",
        NodeSpec::file(0o644).mtime(-1, 0),
    );

    // FIFO + hard-linked FIFO pair + char device + block device.
    let fifo = b.add_fifo(
        &[b"dev", b"pipe_a"],
        NodeSpec::file(0o640)
            .owner(10, 20)
            .xattr(b"user.fifo.tag", b"fifo-val"),
    );
    b.add_hardlink(&[b"dev", b"pipe_b"], fifo);

    b.add_char_device(
        &[b"dev", b"null"],
        1,
        3,
        NodeSpec::file(0o666)
            .owner(0, 5)
            .xattr(b"user.dev.tag", b"chr-val"),
    );
    b.add_block_device(&[b"dev", b"loop0"], 7, 0, NodeSpec::file(0o660).owner(0, 6));

    let (id, index) = b.finish(store);
    (id, index, big_bytes)
}

#[test]
fn rich_image_attributes_content_links_devices_xattrs_and_mtimes() {
    rich_image(RootDiskWriter::Tools);
}

#[test]
fn native_rich_image_attributes_content_links_devices_xattrs_and_mtimes() {
    rich_image(RootDiskWriter::Native);
}

fn rich_image(writer: RootDiskWriter) {
    let tmp = TempDir::new("rich");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let work_dir = tmp.path.join("work");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let (image_id, index, big_bytes) = build_rich_image(&store);
    let min_size = min_root_disk_size(&index, &[]).expect("min_root_disk_size");
    assert_eq!(min_size % ROOT_DISK_BLOCK_SIZE, 0);

    // Build with a 32 MiB sparse size so we can also observe sparse allocation < apparent size.
    let disk_size = min_size.max(32 * 1024 * 1024);
    let mut opts = RootDiskOptions::new(disk_size, work_dir.clone());
    opts.writer = writer;
    let out = tmp.path.join("rich.ext4");

    let stats = build_root_disk(&store, &image_id, &opts, &out).expect("build_root_disk");
    assert_eq!(stats.size_bytes, disk_size);
    assert_eq!(fs::metadata(&out).unwrap().len(), disk_size);
    assert!(
        stats.allocated_bytes < stats.size_bytes,
        "output disk should be sparse: allocated={} apparent={}",
        stats.allocated_bytes,
        stats.size_bytes
    );
    assert_eq!(dir_entry_count(&work_dir), 0, "work_dir must be cleaned up");

    // Verify filesystem cleanliness via e2fsck -fn.
    run_e2fsck(&out);

    // Verify superblock block size = 4096 via debugfs -R stats.
    let sb = String::from_utf8_lossy(&run_debugfs_r(&out, "stats")).into_owned();
    assert!(
        sb.contains("Block size:               4096"),
        "stats:\n{sb}"
    );
    if let Some(feat_line) = sb
        .lines()
        .find(|l| l.trim_start().starts_with("Filesystem features:"))
    {
        println!(
            "RICH_IMAGE: apparent={} allocated={} {}",
            stats.size_bytes,
            stats.allocated_bytes,
            feat_line.trim()
        );
    }

    // Directories: modes, owners, mtime, xattr.
    let etc_app = debugfs_stat(&out, b"/etc/app", &scratch);
    assert_eq!(etc_app.kind, "directory");
    assert_eq!(etc_app.mode_octal, 0o750);
    assert_eq!((etc_app.uid, etc_app.gid), (100, 200));
    assert_eq!(etc_app.mtime_hex, "0x12cea600:00000000");
    assert_eq!(
        debugfs_ea_get(&out, b"/etc/app", b"user.dir.tag", &scratch),
        b"nested-dir-value"
    );

    let var_tmp = debugfs_stat(&out, b"/var/tmp", &scratch);
    assert_eq!(var_tmp.mode_octal, 0o1777);

    let var_shared = debugfs_stat(&out, b"/var/shared", &scratch);
    assert_eq!(var_shared.mode_octal, 0o2750);
    assert_eq!((var_shared.uid, var_shared.gid), (500, 600));

    let restricted = debugfs_stat(&out, b"/opt/restricted", &scratch);
    assert_eq!(restricted.mode_octal, 0o000);
    assert_eq!((restricted.uid, restricted.gid), (1234, 5678));
    let secret = debugfs_stat(&out, b"/opt/restricted/secret", &scratch);
    assert_eq!(secret.mode_octal, 0o000);
    assert_eq!(
        debugfs_dump(&out, b"/opt/restricted/secret", &scratch),
        b"inside-0000-dir"
    );

    // Empty file + epoch 0 mtime.
    let empty = debugfs_stat(&out, b"/empty", &scratch);
    assert_eq!(empty.kind, "regular");
    assert_eq!(empty.size, 0);
    assert_eq!(empty.mtime_hex, "0x00000000:00000000");
    assert!(debugfs_dump(&out, b"/empty", &scratch).is_empty());

    // Multi-MiB non-block-aligned file: exact byte match.
    let big = debugfs_stat(&out, b"/big.bin", &scratch);
    assert_eq!(big.size, big_bytes.len() as u64);
    assert_eq!(big.mode_octal, 0o640);
    assert_eq!((big.uid, big.gid), (1000, 1000));
    assert_eq!(debugfs_dump(&out, b"/big.bin", &scratch), big_bytes);

    // Sparse-looking file of zeros: 2 MiB size, 0 allocated blocks, reads back all zeros.
    let zeros = debugfs_stat(&out, b"/zeros.bin", &scratch);
    assert_eq!(zeros.size, 2 * 1024 * 1024);
    assert_eq!(zeros.blockcount, 0);
    let dumped_zeros = debugfs_dump(&out, b"/zeros.bin", &scratch);
    assert_eq!(dumped_zeros.len(), 2 * 1024 * 1024);
    assert!(dumped_zeros.iter().all(|&b| b == 0));

    // Short and long symlinks.
    let short_lnk = debugfs_stat(&out, b"/short.lnk", &scratch);
    assert_eq!(short_lnk.kind, "symlink");
    assert_eq!((short_lnk.uid, short_lnk.gid), (42, 43));
    assert_eq!(short_lnk.fast_link_dest.as_deref(), Some("/empty"));
    assert_eq!(
        debugfs_ea_get(&out, b"/short.lnk", b"user.sym.tag", &scratch),
        b"short-sym"
    );

    let long_lnk = debugfs_stat(&out, b"/long.lnk", &scratch);
    assert_eq!(long_lnk.kind, "symlink");
    let expected_long = format!("/etc/app/{}", "target_segment_".repeat(6));
    assert_eq!(long_lnk.size, expected_long.len() as u64);
    assert_eq!(
        debugfs_dump(&out, b"/long.lnk", &scratch),
        expected_long.as_bytes()
    );

    // Hard link pair: same ext4 inode number, Links: 2, setuid, high uid/gid, 2100 mtime + nsec, xattrs.
    let hard_a = debugfs_stat(&out, b"/hard/a", &scratch);
    let hard_b = debugfs_stat(&out, b"/hard/b", &scratch);
    assert_eq!(hard_a.ino, hard_b.ino);
    assert_eq!(hard_a.links, 2);
    assert_eq!(hard_a.mode_octal, 0o4755);
    assert_eq!((hard_a.uid, hard_a.gid), (100_000, 200_000));
    assert_eq!(hard_a.mtime_hex, "0xf4865700:1d6f3455");
    assert_eq!(
        debugfs_dump(&out, b"/hard/b", &scratch),
        b"shared-hardlink-payload"
    );
    let ea_list = debugfs_ea_list(&out, b"/hard/a", &scratch);
    assert!(
        ea_list.contains("security.capability"),
        "ea_list:\n{ea_list}"
    );
    assert!(ea_list.contains("user.rvisor.meta"), "ea_list:\n{ea_list}");
    let expected_cap: [u8; 20] = [
        0x01, 0x00, 0x00, 0x02, 0x00, 0x20, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    ];
    assert_eq!(
        debugfs_ea_get(&out, b"/hard/a", XATTR_SECURITY_CAPABILITY, &scratch),
        expected_cap
    );
    assert_eq!(
        debugfs_ea_get(&out, b"/hard/b", b"user.rvisor.meta", &scratch),
        b"val\x00with\xffbinary"
    );

    // Pre-epoch mtime (-1 = 1969-12-31 23:59:59).
    let pre = debugfs_stat(&out, b"/pre_epoch", &scratch);
    assert_eq!(pre.mtime_hex, "0xffffffff:00000000");

    // Hard-linked FIFO + xattr.
    let pipe_a = debugfs_stat(&out, b"/dev/pipe_a", &scratch);
    let pipe_b = debugfs_stat(&out, b"/dev/pipe_b", &scratch);
    assert_eq!(pipe_a.kind, "FIFO");
    assert_eq!(pipe_a.ino, pipe_b.ino);
    assert_eq!(pipe_a.links, 2);
    assert_eq!(pipe_a.mode_octal, 0o640);
    assert_eq!((pipe_a.uid, pipe_a.gid), (10, 20));
    assert_eq!(
        debugfs_ea_get(&out, b"/dev/pipe_a", b"user.fifo.tag", &scratch),
        b"fifo-val"
    );

    // Char device + xattr + block device.
    let dev_null = debugfs_stat(&out, b"/dev/null", &scratch);
    assert_eq!(dev_null.kind, "character special");
    assert_eq!(dev_null.mode_octal, 0o666);
    assert_eq!((dev_null.uid, dev_null.gid), (0, 5));
    assert_eq!(dev_null.device_maj_min, Some((1, 3)));
    assert_eq!(
        debugfs_ea_get(&out, b"/dev/null", b"user.dev.tag", &scratch),
        b"chr-val"
    );

    let dev_loop = debugfs_stat(&out, b"/dev/loop0", &scratch);
    assert_eq!(dev_loop.kind, "block special");
    assert_eq!(dev_loop.mode_octal, 0o660);
    assert_eq!((dev_loop.uid, dev_loop.gid), (0, 6));
    assert_eq!(dev_loop.device_maj_min, Some((7, 0)));

    // Verify `ls /dev` lists all device/FIFO entries.
    let ls_dev = String::from_utf8_lossy(&run_debugfs_r(&out, "ls /dev")).into_owned();
    assert!(ls_dev.contains("null") && ls_dev.contains("pipe_a") && ls_dev.contains("loop0"));
}

#[test]
fn special_names_and_refused_names() {
    special_names_and_refused_names_with(RootDiskWriter::Tools);
}

#[test]
fn native_special_names_and_refused_names() {
    special_names_and_refused_names_with(RootDiskWriter::Native);
}

fn special_names_and_refused_names_with(writer: RootDiskWriter) {
    let tmp = TempDir::new("names");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let work_dir = tmp.path.join("work");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.add_file(
        &store,
        &[b"dir with space", b"file with space"],
        b"sp",
        NodeSpec::file(0o644),
    );
    b.add_file(
        &store,
        &[b"say \"hi\" 'now' \\ok"],
        b"qt",
        NodeSpec::file(0o644).xattr(b"user.q\"k", b"qv"),
    );
    b.add_file(
        &store,
        &["ünîcödé-日本語".as_bytes()],
        b"uni",
        NodeSpec::file(0o644),
    );
    b.add_file(&store, &[b"raw-\x80-\xff"], b"raw", NodeSpec::file(0o644));
    b.add_file(&store, &[b"-l", b"-f"], b"dash", NodeSpec::file(0o600));
    b.add_fifo(&[b"-l", b"-p"], NodeSpec::file(0o640));
    b.add_file(&store, &[b"<12>"], b"angle", NodeSpec::file(0o644));

    let name_255 = "n".repeat(255);
    b.add_file(
        &store,
        &[name_255.as_bytes()],
        b"maxname",
        NodeSpec::file(0o644),
    );

    // Deep path: 14 nested directories of 140 bytes each + leaf (~2000 bytes total).
    let deep_segs: Vec<String> = (0..14)
        .map(|i| format!("d{i:02}_{}", "x".repeat(136)))
        .collect();
    let mut deep_refs: Vec<&[u8]> = deep_segs.iter().map(|s| s.as_bytes()).collect();
    deep_refs.push(b"leaf.txt");
    b.add_file(&store, &deep_refs, b"deep-ok", NodeSpec::file(0o644));

    let (image_id, index) = b.finish(&store);
    let size = min_root_disk_size(&index, &[]).expect("min size");
    let opts = options(writer, size, work_dir.clone());
    let out = tmp.path.join("names.ext4");

    build_root_disk(&store, &image_id, &opts, &out).expect("build names disk");
    run_e2fsck(&out);

    assert_eq!(
        debugfs_dump(&out, b"/dir with space/file with space", &scratch),
        b"sp"
    );
    assert_eq!(
        debugfs_dump(&out, b"/say \"hi\" 'now' \\ok", &scratch),
        b"qt"
    );
    assert_eq!(
        debugfs_ea_get(&out, b"/say \"hi\" 'now' \\ok", b"user.q\"k", &scratch),
        b"qv"
    );
    assert_eq!(
        debugfs_dump(&out, "/ünîcödé-日本語".as_bytes(), &scratch),
        b"uni"
    );
    assert_eq!(debugfs_dump(&out, b"/raw-\x80-\xff", &scratch), b"raw");
    let dash_st = debugfs_stat(&out, b"/-l/-f", &scratch);
    assert_eq!(dash_st.mode_octal, 0o600);
    assert_eq!(debugfs_dump(&out, b"/-l/-f", &scratch), b"dash");
    let dash_fifo = debugfs_stat(&out, b"/-l/-p", &scratch);
    assert_eq!(dash_fifo.kind, "FIFO");
    assert_eq!(debugfs_dump(&out, b"/<12>", &scratch), b"angle");

    let path_255 = format!("/{name_255}");
    assert_eq!(
        debugfs_dump(&out, path_255.as_bytes(), &scratch),
        b"maxname"
    );
    let deep_abs = format!("/{}/leaf.txt", deep_segs.join("/"));
    assert_eq!(
        debugfs_dump(&out, deep_abs.as_bytes(), &scratch),
        b"deep-ok"
    );

    // Refused names: newline in path, carriage return in path, newline in xattr name.
    for (label, bad_name, bad_xattr) in [
        ("newline-name", b"bad\nname".as_slice(), None),
        ("cr-name", b"bad\rname".as_slice(), None),
        (
            "newline-xattr",
            b"ok_file".as_slice(),
            Some(b"user.bad\nkey".as_slice()),
        ),
    ] {
        let mut bad_b = ImageTreeBuilder::new();
        let mut spec = NodeSpec::file(0o644);
        if let Some(xn) = bad_xattr {
            spec = spec.xattr(xn, b"v");
        }
        bad_b.add_file(&store, &[bad_name], b"x", spec);
        let (bad_id, _) = bad_b.finish(&store);

        let bad_work = tmp.path.join(format!("work-{label}"));
        let bad_out = tmp.path.join(format!("{label}.ext4"));
        let err = build_root_disk(
            &store,
            &bad_id,
            &options(writer, 4 * 1024 * 1024, bad_work.clone()),
            &bad_out,
        )
        .expect_err("refused name must fail");
        assert!(
            matches!(err, ImageError::InvalidPath(_)),
            "{label}: expected InvalidPath, got {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("newline") || msg.contains("carriage return"),
            "{label}: error should explain refusal: {msg}"
        );
        assert!(!bad_out.exists(), "{label}: output must not exist");
        assert!(
            !bad_work.exists() || dir_entry_count(&bad_work) == 0,
            "{label}: nothing left in work_dir"
        );
    }
}

#[test]
fn overlay_add_replace_and_refusals() {
    overlay_add_replace_and_refusals_with(RootDiskWriter::Tools);
}

#[test]
fn native_overlay_add_replace_and_refusals() {
    overlay_add_replace_and_refusals_with(RootDiskWriter::Native);
}

fn overlay_add_replace_and_refusals_with(writer: RootDiskWriter) {
    let tmp = TempDir::new("overlay");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let work_dir = tmp.path.join("work");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.add_file(
        &store,
        &[b"existing.txt"],
        b"from-image",
        NodeSpec::file(0o644).owner(1000, 1000),
    );
    b.add_symlink(&[b"link.txt"], b"/existing.txt", NodeSpec::symlink());
    b.add_dir(&[b"nonempty"], NodeSpec::dir(0o755));
    b.add_file(
        &store,
        &[b"nonempty", b"child"],
        b"stay",
        NodeSpec::file(0o644),
    );
    b.add_dir(&[b"emptydir"], NodeSpec::dir(0o755));
    // Usr-merged /sbin -> usr/sbin.
    b.add_dir(&[b"usr", b"sbin"], NodeSpec::dir(0o755));
    b.add_symlink(&[b"sbin"], b"usr/sbin", NodeSpec::symlink());
    let (image_id, index) = b.finish(&store);

    let overlay = vec![
        RootDiskOverlayEntry {
            path: "/new/nested/agent".into(),
            kind: RootDiskOverlayKind::File(b"#!/bin/sh\necho agent\n".to_vec()),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
        RootDiskOverlayEntry {
            path: "/sbin/vivid-init".into(),
            kind: RootDiskOverlayKind::File(b"#!/bin/sh\nexec /new/nested/agent\n".to_vec()),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
        RootDiskOverlayEntry {
            path: "/existing.txt".into(),
            kind: RootDiskOverlayKind::File(b"from-overlay".to_vec()),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
        RootDiskOverlayEntry {
            path: "/link.txt".into(),
            kind: RootDiskOverlayKind::File(b"replaced-symlink".to_vec()),
            mode: 0o755,
            uid: 0,
            gid: 0,
        },
        RootDiskOverlayEntry {
            path: "/emptydir".into(),
            kind: RootDiskOverlayKind::File(b"replaced-empty-dir".to_vec()),
            mode: 0o644,
            uid: 0,
            gid: 0,
        },
    ];

    let size = min_root_disk_size(&index, &overlay).expect("min_root_disk_size");
    let mut opts = options(writer, size, work_dir.clone());
    opts.overlay = overlay;
    let out = tmp.path.join("overlay.ext4");

    build_root_disk(&store, &image_id, &opts, &out).expect("build overlay disk");
    run_e2fsck(&out);

    // Missing parent dirs created 0755 root:root.
    for p in [b"/new".as_slice(), b"/new/nested".as_slice()] {
        let st = debugfs_stat(&out, p, &scratch);
        assert_eq!(st.kind, "directory");
        assert_eq!(st.mode_octal, 0o755);
        assert_eq!((st.uid, st.gid), (0, 0));
    }
    let agent = debugfs_stat(&out, b"/new/nested/agent", &scratch);
    assert_eq!(agent.kind, "regular");
    assert_eq!(agent.mode_octal, 0o755);
    assert_eq!((agent.uid, agent.gid), (0, 0));
    assert_eq!(
        debugfs_dump(&out, b"/new/nested/agent", &scratch),
        b"#!/bin/sh\necho agent\n"
    );

    // Intermediate symlink /sbin -> usr/sbin followed when placing /sbin/vivid-init.
    let init = debugfs_stat(&out, b"/usr/sbin/vivid-init", &scratch);
    assert_eq!(init.kind, "regular");
    assert_eq!(init.mode_octal, 0o755);
    assert_eq!((init.uid, init.gid), (0, 0));

    // Replaced image file.
    let ex = debugfs_stat(&out, b"/existing.txt", &scratch);
    assert_eq!(ex.mode_octal, 0o755);
    assert_eq!((ex.uid, ex.gid), (0, 0));
    assert_eq!(
        debugfs_dump(&out, b"/existing.txt", &scratch),
        b"from-overlay"
    );

    // Replaced image symlink (not its target).
    let lnk = debugfs_stat(&out, b"/link.txt", &scratch);
    assert_eq!(lnk.kind, "regular");
    assert_eq!(lnk.mode_octal, 0o755);
    assert_eq!((lnk.uid, lnk.gid), (0, 0));
    assert_eq!(
        debugfs_dump(&out, b"/link.txt", &scratch),
        b"replaced-symlink"
    );

    // Replaced empty dir.
    let ed = debugfs_stat(&out, b"/emptydir", &scratch);
    assert_eq!(ed.kind, "regular");
    assert_eq!(
        debugfs_dump(&out, b"/emptydir", &scratch),
        b"replaced-empty-dir"
    );

    // Refusals: replacing non-empty directory, replacing root, escaping root, non-dir parent.
    let bad_overlays: Vec<(&str, RootDiskOverlayEntry)> = vec![
        (
            "replace-nonempty-file",
            RootDiskOverlayEntry {
                path: "/nonempty".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "replace-nonempty-symlink",
            RootDiskOverlayEntry {
                path: "/nonempty".into(),
                kind: RootDiskOverlayKind::Symlink(b"/existing.txt".to_vec()),
                mode: 0o777,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "replace-root",
            RootDiskOverlayEntry {
                path: "/".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "escape-root-leading",
            RootDiskOverlayEntry {
                path: "/../escape".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "escape-root-nested",
            RootDiskOverlayEntry {
                path: "/a/../../escape".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "escape-relative",
            RootDiskOverlayEntry {
                path: "../escape".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
        (
            "non-dir-parent",
            RootDiskOverlayEntry {
                path: "/existing.txt/child".into(),
                kind: RootDiskOverlayKind::File(b"nope".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            },
        ),
    ];

    for (label, bad_entry) in bad_overlays {
        let mut bad_opts = options(writer, 4 * 1024 * 1024, tmp.path.join(format!("w-{label}")));
        let expected_path = bad_entry.path.clone();
        bad_opts.overlay = vec![bad_entry];
        let bad_out = tmp.path.join(format!("{label}.ext4"));
        let err = build_root_disk(&store, &image_id, &bad_opts, &bad_out)
            .expect_err("bad overlay must be refused");
        assert!(
            matches!(err, ImageError::InvalidPath(_)),
            "{label}: expected InvalidPath, got {err:?}"
        );
        assert!(
            err.to_string().contains(&expected_path),
            "{label}: error must name offending path {expected_path:?}: {err}"
        );
        assert!(!bad_out.exists(), "{label}: output must not be created");
    }
}

#[test]
fn determinism_and_root_disk_key() {
    determinism_and_root_disk_key_with(RootDiskWriter::Tools);
}

#[test]
fn native_determinism_and_root_disk_key() {
    determinism_and_root_disk_key_with(RootDiskWriter::Native);
}

fn determinism_and_root_disk_key_with(writer: RootDiskWriter) {
    let tmp = TempDir::new("det");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, index, _) = build_rich_image(&store);

    let overlay = vec![RootDiskOverlayEntry {
        path: "/sbin/rvisor-vivid-agent".into(),
        kind: RootDiskOverlayKind::File(b"agent-bytes".to_vec()),
        mode: 0o755,
        uid: 0,
        gid: 0,
    }];
    let size = min_root_disk_size(&index, &overlay).expect("min size");

    let mut opts_a = options(writer, size, tmp.path.join("work_alpha"));
    opts_a.overlay = overlay.clone();
    opts_a.tool_timeout = Duration::from_secs(120);

    let mut opts_b = options(writer, size, tmp.path.join("work_beta_longer_name"));
    opts_b.overlay = overlay;
    opts_b.tool_timeout = Duration::from_secs(240);

    // Key is invariant to work_dir and tool_timeout.
    let key_a = root_disk_key(&image_id, &opts_a);
    let key_b = root_disk_key(&image_id, &opts_b);
    assert_eq!(key_a, key_b);

    // Key changes on image_id, size_bytes, overlay path, overlay bytes, overlay mode, uid, gid.
    let mut b2 = ImageTreeBuilder::new();
    b2.add_file(&store, &[b"other"], b"other", NodeSpec::file(0o644));
    let (other_image_id, _) = b2.finish(&store);
    assert_ne!(root_disk_key(&other_image_id, &opts_a), key_a);

    let mut diff_size = opts_a.clone();
    diff_size.size_bytes += ROOT_DISK_BLOCK_SIZE;
    assert_ne!(root_disk_key(&image_id, &diff_size), key_a);

    let mut diff_bytes = opts_a.clone();
    diff_bytes.overlay[0].kind = RootDiskOverlayKind::File(b"agent-bytes-v2".to_vec());
    assert_ne!(root_disk_key(&image_id, &diff_bytes), key_a);

    let mut diff_mode = opts_a.clone();
    diff_mode.overlay[0].mode = 0o700;
    assert_ne!(root_disk_key(&image_id, &diff_mode), key_a);

    let mut diff_path = opts_a.clone();
    diff_path.overlay[0].path = "/sbin/other-agent".into();
    assert_ne!(root_disk_key(&image_id, &diff_path), key_a);

    let mut diff_uid = opts_a.clone();
    diff_uid.overlay[0].uid = 1000;
    assert_ne!(root_disk_key(&image_id, &diff_uid), key_a);

    // Two builds in different work directories must be byte-for-byte identical.
    let out_a = tmp.path.join("a.ext4");
    let out_b = tmp.path.join("b.ext4");
    build_root_disk(&store, &image_id, &opts_a, &out_a).expect("build a");
    build_root_disk(&store, &image_id, &opts_b, &out_b).expect("build b");
    run_e2fsck(&out_a);

    let bytes_a = fs::read(&out_a).expect("read a");
    let bytes_b = fs::read(&out_b).expect("read b");
    assert_eq!(bytes_a.len(), bytes_b.len());
    assert_eq!(
        bytes_a, bytes_b,
        "two builds in different work directories must be byte-identical"
    );
}

#[test]
fn size_validation_min_size_and_too_small_error() {
    size_validation_min_size_and_too_small_error_with(RootDiskWriter::Tools);
}

#[test]
fn native_size_validation_min_size_and_too_small_error() {
    size_validation_min_size_and_too_small_error_with(RootDiskWriter::Native);
}

fn size_validation_min_size_and_too_small_error_with(writer: RootDiskWriter) {
    let tmp = TempDir::new("size");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, index, _) = build_rich_image(&store);

    let min_size = min_root_disk_size(&index, &[]).expect("min_root_disk_size");
    assert_eq!(min_size % ROOT_DISK_BLOCK_SIZE, 0);

    // Unaligned size is refused with nothing left behind.
    let work = tmp.path.join("work");
    let out_dir = tmp.path.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let out_unaligned = out_dir.join("unaligned.ext4");
    let err = build_root_disk(
        &store,
        &image_id,
        &options(writer, min_size + 1, work.clone()),
        &out_unaligned,
    )
    .expect_err("unaligned size must fail");
    assert!(matches!(err, ImageError::InvalidFormat(_)));
    assert_eq!(dir_entry_count(&out_dir), 0);
    assert!(!work.exists());

    // Too small size -> RootDiskTooSmall naming required >= min_size, nothing left behind.
    let out_small = out_dir.join("small.ext4");
    let too_small = min_size - ROOT_DISK_BLOCK_SIZE;
    let err = build_root_disk(
        &store,
        &image_id,
        &options(writer, too_small, work.clone()),
        &out_small,
    )
    .expect_err("too-small size must fail");
    match err {
        ImageError::RootDiskTooSmall {
            requested,
            required,
            ..
        } => {
            assert_eq!(requested, too_small);
            assert!(required >= min_size);
        }
        other => panic!("expected RootDiskTooSmall, got {other:?}"),
    }
    assert_eq!(dir_entry_count(&out_dir), 0);
    assert!(!work.exists());

    // Exact min_root_disk_size succeeds and passes e2fsck -fn!
    let out_exact = out_dir.join("exact.ext4");
    let stats = build_root_disk(
        &store,
        &image_id,
        &options(writer, min_size, work.clone()),
        &out_exact,
    )
    .expect("exact min_root_disk_size must succeed");
    assert_eq!(stats.size_bytes, min_size);
    run_e2fsck(&out_exact);

    // Budget refusals: max_inodes and max_staged_bytes.
    let mut low_inodes = options(writer, min_size, work.clone());
    low_inodes.max_inodes = 2;
    let err = build_root_disk(&store, &image_id, &low_inodes, &out_dir.join("ino.ext4"))
        .expect_err("max_inodes exceeded");
    assert!(matches!(
        err,
        ImageError::RootDiskBudgetExceeded {
            budget: "max_inodes",
            ..
        }
    ));

    let mut low_bytes = options(writer, min_size, work);
    low_bytes.max_staged_bytes = 1024;
    let err = build_root_disk(&store, &image_id, &low_bytes, &out_dir.join("bytes.ext4"))
        .expect_err("max_staged_bytes exceeded");
    assert!(matches!(
        err,
        ImageError::RootDiskBudgetExceeded {
            budget: "max_staged_bytes",
            ..
        }
    ));
}

#[test]
fn missing_tools_error_names_each_missing_binary() {
    let tmp = TempDir::new("tools");
    let make_exec = |name: &str| {
        let p = tmp.path.join(name);
        fs::write(&p, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&p, Permissions::from_mode(0o755)).unwrap();
    };

    // Empty PATH and no sbin fallbacks -> names both mke2fs and debugfs.
    let err = root_disk_tools_in(&[], &[]).expect_err("both tools missing");
    match &err {
        ImageError::MissingRootDiskTools { missing } => {
            assert_eq!(missing, &["mke2fs", "debugfs"]);
        }
        other => panic!("expected MissingRootDiskTools, got {other:?}"),
    }
    let msg = err.to_string();
    assert!(msg.contains("mke2fs") && msg.contains("debugfs"), "{msg}");

    // Only mke2fs present -> names debugfs only.
    make_exec("mke2fs");
    let err =
        root_disk_tools_in(std::slice::from_ref(&tmp.path), &[]).expect_err("debugfs missing");
    assert!(err.to_string().contains("debugfs") && !err.to_string().contains("mke2fs"));

    // Both present -> succeeds.
    make_exec("debugfs");
    let tools = root_disk_tools_in(std::slice::from_ref(&tmp.path), &[]).expect("both present");
    assert_eq!(tools.mke2fs, tmp.path.join("mke2fs"));
    assert_eq!(tools.debugfs, tmp.path.join("debugfs"));

    // Remove mke2fs -> names mke2fs only.
    fs::remove_file(tmp.path.join("mke2fs")).unwrap();
    let err = root_disk_tools_in(std::slice::from_ref(&tmp.path), &[]).expect_err("mke2fs missing");
    assert!(err.to_string().contains("mke2fs") && !err.to_string().contains("debugfs"));
}

#[test]
fn cleanup_after_injected_failure_between_mke2fs_and_debugfs() {
    let tmp = TempDir::new("cleanup");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let mut b = ImageTreeBuilder::new();
    b.add_file(&store, &[b"hello"], b"world", NodeSpec::file(0o644));
    let (image_id, index) = b.finish(&store);

    let real_tools = root_disk_tools().expect("real tools");
    let fake_debugfs = tmp.path.join("fail-debugfs.sh");
    fs::write(
        &fake_debugfs,
        b"#!/bin/sh\necho 'injected debugfs failure' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&fake_debugfs, Permissions::from_mode(0o755)).unwrap();

    let work_dir = tmp.path.join("work");
    let out_dir = tmp.path.join("out");
    fs::create_dir_all(&out_dir).unwrap();
    let out = out_dir.join("disk.ext4");

    let size = min_root_disk_size(&index, &[]).expect("min size");
    let opts = RootDiskOptions::new(size, work_dir.clone());
    let tools = RootDiskTools {
        mke2fs: real_tools.mke2fs.clone(),
        debugfs: fake_debugfs,
    };

    let err = build_root_disk_with_tools(&store, &image_id, &opts, &out, &tools)
        .expect_err("injected debugfs failure must error");
    assert!(
        matches!(
            err,
            ImageError::RootDiskToolFailed {
                tool: "debugfs",
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    assert!(
        err.to_string().contains("injected debugfs failure"),
        "{err}"
    );
    assert!(!out.exists(), "final output must not exist");
    assert_eq!(
        dir_entry_count(&out_dir),
        0,
        "temp sibling output file must be cleaned up"
    );
    assert_eq!(
        dir_entry_count(&work_dir),
        0,
        "work_dir must be cleaned up after failure"
    );

    // Also verify timeout kills hung child and cleans up promptly.
    let slow_debugfs = tmp.path.join("slow-debugfs.sh");
    fs::write(&slow_debugfs, b"#!/bin/sh\nexec sleep 10\n").unwrap();
    fs::set_permissions(&slow_debugfs, Permissions::from_mode(0o755)).unwrap();

    let mut slow_opts = RootDiskOptions::new(size, work_dir.clone());
    slow_opts.tool_timeout = Duration::from_millis(150);
    let slow_tools = RootDiskTools {
        mke2fs: real_tools.mke2fs,
        debugfs: slow_debugfs,
    };

    let t0 = Instant::now();
    let err = build_root_disk_with_tools(&store, &image_id, &slow_opts, &out, &slow_tools)
        .expect_err("timeout must error");
    let elapsed = t0.elapsed();
    assert!(
        matches!(
            err,
            ImageError::RootDiskToolFailed {
                tool: "debugfs",
                ..
            }
        ) && err.to_string().contains("timed out"),
        "expected timeout error, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "timed-out child should be killed promptly, took {elapsed:?}"
    );
    assert_eq!(dir_entry_count(&out_dir), 0);
    assert_eq!(dir_entry_count(&work_dir), 0);
}

#[test]
#[ignore = "measurement: synthetic 300 MiB / 20k files and 1 GiB / 100k files"]
fn measure_synthetic_large_images() {
    let tmp = TempDir::new("measure");
    let real_tools = root_disk_tools().expect("root_disk_tools");

    let cases = [
        ("300MiB-20k", 200usize, 100usize, 15_728usize),
        ("1GiB-100k", 500usize, 200usize, 10_752usize),
    ];

    for (label, dirs, files_per_dir, file_size) in cases {
        let case_dir = tmp.path.join(label);
        fs::create_dir_all(&case_dir).unwrap();
        let store = LocalDirStore::open(case_dir.join("store")).expect("open store");

        let gen_start = Instant::now();
        let (image_id, index) = build_synthetic_image(&store, dirs, files_per_dir, file_size);
        let gen_dur = gen_start.elapsed();

        let min_size = min_root_disk_size(&index, &[]).expect("min_root_disk_size");
        let work_dir = case_dir.join("work");
        let out = case_dir.join("disk.ext4");

        // Run 1: clean timing with real mke2fs and real debugfs.
        let mut opts = RootDiskOptions::new(min_size, work_dir.clone());
        opts.tool_timeout = Duration::from_secs(600);
        let stats = build_root_disk_with_tools(&store, &image_id, &opts, &out, &real_tools)
            .expect("build_root_disk");
        run_e2fsck(&out);

        // Run 2: measure exact peak work_dir size at the handoff between mke2fs and debugfs
        // (when staging + xattrs + debugfs script are all present on disk) without running debugfs.
        let peak_file = case_dir.join("peak.txt");
        let probe_debugfs = case_dir.join("probe-debugfs.sh");
        let probe_script = format!(
            "#!/bin/sh\n\
             apparent=$(du -sb \"{}\") \n\
             alloc=$(du -s --block-size=1 \"{}\") \n\
             printf '%s\\n%s\\n' \"$apparent\" \"$alloc\" > \"{}\"\n\
             exit 0\n",
            work_dir.display(),
            work_dir.display(),
            peak_file.display()
        );
        fs::write(&probe_debugfs, probe_script).unwrap();
        fs::set_permissions(&probe_debugfs, Permissions::from_mode(0o755)).unwrap();
        let probe_out = case_dir.join("probe.ext4");
        let probe_tools = RootDiskTools {
            mke2fs: real_tools.mke2fs.clone(),
            debugfs: probe_debugfs,
        };
        let _ = build_root_disk_with_tools(&store, &image_id, &opts, &probe_out, &probe_tools)
            .expect("probe run");
        let peak_text = fs::read_to_string(&peak_file).unwrap_or_default();
        let mut peak_lines = peak_text.lines();
        let peak_apparent: u64 = peak_lines
            .next()
            .and_then(|l| l.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let peak_alloc: u64 = peak_lines
            .next()
            .and_then(|l| l.split_whitespace().next())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let _ = fs::remove_file(&probe_out);

        let out_meta = fs::metadata(&out).unwrap();
        let total = stats.stage_duration + stats.mke2fs_duration + stats.debugfs_duration;
        println!(
            "MEASURE {label}: files={} inodes={} logical_mib={:.1} disk_mib={:.1} \
             stage_s={:.3} mke2fs_s={:.3} debugfs_s={:.3} total_s={:.3} \
             peak_work_apparent_mib={:.1} peak_work_alloc_mib={:.1} \
             out_alloc_mib={:.1} out_apparent_mib={:.1} (gen_s={:.3})",
            dirs * files_per_dir,
            stats.inode_count,
            stats.staged_bytes as f64 / (1024.0 * 1024.0),
            stats.size_bytes as f64 / (1024.0 * 1024.0),
            stats.stage_duration.as_secs_f64(),
            stats.mke2fs_duration.as_secs_f64(),
            stats.debugfs_duration.as_secs_f64(),
            total.as_secs_f64(),
            peak_apparent as f64 / (1024.0 * 1024.0),
            peak_alloc as f64 / (1024.0 * 1024.0),
            (out_meta.blocks() * 512) as f64 / (1024.0 * 1024.0),
            out_meta.len() as f64 / (1024.0 * 1024.0),
            gen_dur.as_secs_f64(),
        );
        let _ = fs::remove_dir_all(&case_dir);
    }
}

fn options(writer: RootDiskWriter, size_bytes: u64, work_dir: PathBuf) -> RootDiskOptions {
    let mut opts = RootDiskOptions::new(size_bytes, work_dir);
    opts.writer = writer;
    opts
}

fn small_disk(
    writer: RootDiskWriter,
    tmp: &TempDir,
    store: &LocalDirStore,
    image_id: &rvisor_blob::BlobId,
    work_dir: &Path,
    name: &str,
) -> PathBuf {
    let out = tmp.path.join(name);
    let opts = options(writer, 64 * 1024 * 1024, work_dir.to_path_buf());
    build_root_disk(store, image_id, &opts, &out).expect("build_root_disk");
    run_e2fsck(&out);
    out
}

#[test]
fn hard_linked_symlink_is_one_inode_with_its_metadata_under_every_name() {
    hard_linked_symlink_is_one_inode_with_its_metadata_under_every_name_with(RootDiskWriter::Tools);
}

#[test]
fn native_hard_linked_symlink_is_one_inode_with_its_metadata_under_every_name() {
    hard_linked_symlink_is_one_inode_with_its_metadata_under_every_name_with(
        RootDiskWriter::Native,
    );
}

fn hard_linked_symlink_is_one_inode_with_its_metadata_under_every_name_with(
    writer: RootDiskWriter,
) {
    let tmp = TempDir::new("symlink-links");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_dir(&[b"sub"], NodeSpec::dir(0o755));
    b.add_file(&store, &[b"target"], b"x", NodeSpec::file(0o644));
    let link = b.add_symlink(
        &[b"s1"],
        b"target",
        NodeSpec::symlink()
            .owner(4242, 4343)
            .mtime(1_234_567_890, 0)
            .xattr(b"security.selinux", b"label"),
    );
    b.add_hardlink(&[b"s2"], link);
    b.add_hardlink(&[b"sub", b"s3"], link);
    let (image_id, _) = b.finish(&store);

    let out = small_disk(
        writer,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("work"),
        "a.ext4",
    );
    let first = debugfs_stat(&out, b"/s1", &scratch);
    for path in [b"/s1".as_slice(), b"/s2", b"/sub/s3"] {
        let st = debugfs_stat(&out, path, &scratch);
        assert_eq!(
            (st.ino, st.links, st.uid, st.gid, st.kind.as_str()),
            (first.ino, 3, 4242, 4343, "symlink"),
            "{}",
            String::from_utf8_lossy(path)
        );
        assert_eq!(st.mtime_hex, first.mtime_hex);
        assert_eq!(st.fast_link_dest.as_deref(), Some("target"));
        assert_eq!(
            debugfs_ea_get(&out, path, b"security.selinux", &scratch),
            b"label"
        );
    }

    // Nothing of the build's own time or user is on the disk: a later build is the same bytes.
    std::thread::sleep(Duration::from_millis(1100));
    let again = small_disk(
        writer,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("work2"),
        "b.ext4",
    );
    assert!(fs::read(&out).unwrap() == fs::read(&again).unwrap());
}

#[test]
fn work_directory_and_output_may_be_relative_paths() {
    let tmp = TempDir::new("relative");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_file(
        &store,
        &[b"f"],
        b"x",
        NodeSpec::file(0o644).xattr(b"user.a", b"v"),
    );
    let (image_id, _) = b.finish(&store);

    // Deeper than the current directory: from a shallower one the `..` below would reach `/`
    // from inside the work directory as well, and the relative path would mean the same there.
    let cwd = std::env::current_dir().expect("current directory");
    let deep = tmp
        .path
        .join(cwd.components().map(|_| "d").collect::<PathBuf>());
    fs::create_dir_all(&deep).unwrap();
    let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    let here = up.join(deep.strip_prefix("/").expect("absolute path"));
    assert!(here.is_relative());

    let out = small_disk(
        RootDiskWriter::Tools,
        &tmp,
        &store,
        &image_id,
        &here.join("work"),
        "a.ext4",
    );
    assert_eq!(debugfs_ea_get(&out, b"/f", b"user.a", &scratch), b"v");

    let out = here.join("b.ext4");
    let opts = RootDiskOptions::new(64 * 1024 * 1024, deep.join("work2"));
    build_root_disk(&store, &image_id, &opts, &out).expect("build to a relative path");
    run_e2fsck(&out);
}

#[test]
fn names_of_one_inode_in_several_directories_are_all_on_the_disk() {
    names_of_one_inode_in_several_directories_are_all_on_the_disk_with(RootDiskWriter::Tools);
}

#[test]
fn native_names_of_one_inode_in_several_directories_are_all_on_the_disk() {
    names_of_one_inode_in_several_directories_are_all_on_the_disk_with(RootDiskWriter::Native);
}

fn names_of_one_inode_in_several_directories_are_all_on_the_disk_with(writer: RootDiskWriter) {
    let tmp = TempDir::new("links-across-dirs");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    let one_inode = |out: &Path, names: &[&[u8]], uid: u32, gid: u32, kind: &str| {
        let first = debugfs_stat(out, names[0], &scratch);
        for name in names {
            let st = debugfs_stat(out, name, &scratch);
            assert_eq!(
                (st.ino, st.links, st.uid, st.gid, st.kind.as_str()),
                (first.ino, names.len() as u32, uid, gid, kind),
                "{}",
                String::from_utf8_lossy(name)
            );
        }
    };

    // The first name is in `/a`, and nothing else in `/a` or `/z` needs the script. Alone on
    // its disk: with the second name left out the tools report nothing.
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_dir(&[b"a"], NodeSpec::dir(0o755));
    b.add_dir(&[b"z"], NodeSpec::dir(0o755));
    let plain = b.add_symlink(&[b"a", b"t"], b"x", NodeSpec::symlink().owner(3, 4));
    b.add_hardlink(&[b"z", b"t"], plain);
    let (image_id, _) = b.finish(&store);
    let out = small_disk(
        writer,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("work"),
        "a.ext4",
    );
    one_inode(&out, &[b"/a/t", b"/z/t"], 3, 4, "symlink");

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    for dir in [b"a".as_slice(), b"m", b"z"] {
        b.add_dir(&[dir], NodeSpec::dir(0o755));
    }
    b.add_dir(&[b"m", b"n"], NodeSpec::dir(0o755));
    let long_target = "t".repeat(100);
    let labelled = b.add_symlink(
        &[b"a", b"s"],
        long_target.as_bytes(),
        NodeSpec::symlink().xattr(b"security.selinux", b"label"),
    );
    b.add_hardlink(&[b"m", b"n", b"s"], labelled);
    b.add_hardlink(&[b"z", b"s"], labelled);
    let fifo = b.add_fifo(&[b"a", b"p"], NodeSpec::file(0o640).owner(5, 6));
    b.add_hardlink(&[b"z", b"p"], fifo);
    let (image_id, _) = b.finish(&store);
    let out = small_disk(
        writer,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("work"),
        "b.ext4",
    );
    let names: [&[u8]; 3] = [b"/a/s", b"/m/n/s", b"/z/s"];
    one_inode(&out, &names, 0, 0, "symlink");
    for name in names {
        assert_eq!(
            debugfs_ea_get(&out, name, b"security.selinux", &scratch),
            b"label"
        );
    }
    one_inode(&out, &[b"/a/p", b"/z/p"], 5, 6, "FIFO");
}

#[test]
fn attributes_the_host_adds_to_staged_entries_do_not_reach_the_disk() {
    let tmp = TempDir::new("host-xattrs");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_dir(&[b"d"], NodeSpec::dir(0o755));
    b.add_file(&store, &[b"f"], b"hi", NodeSpec::file(0o644));
    b.add_file(&store, &[b"d", b"g"], b"g", NodeSpec::file(0o644));
    b.add_file(
        &store,
        &[b"kept"],
        b"k",
        NodeSpec::file(0o644).xattr(b"user.keep", b"v"),
    );
    b.add_symlink(&[b"l"], b"f", NodeSpec::symlink());
    let (image_id, _) = b.finish(&store);

    // A default ACL on the work directory: every file and directory created under it inherits
    // an ACL, which `mke2fs -d` would copy onto the disk.
    let acl_dir = tmp.path.join("work-acl");
    fs::create_dir_all(&acl_dir).unwrap();
    let mut acl = vec![2u8, 0, 0, 0];
    for (tag, perm, id) in [
        (0x01u16, 7u16, u32::MAX),
        (0x02, 7, 65_534),
        (0x04, 5, u32::MAX),
        (0x10, 7, u32::MAX),
        (0x20, 5, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    rustix::fs::setxattr(
        &acl_dir,
        "system.posix_acl_default",
        &acl,
        rustix::fs::XattrFlags::empty(),
    )
    .expect("this test needs its temporary directory on a file system with POSIX ACLs");
    let probe = acl_dir.join("probe");
    fs::write(&probe, b"").unwrap();
    let mut names = [0u8; 256];
    let len = rustix::fs::llistxattr(&probe, names.as_mut_slice()).unwrap();
    assert!(
        String::from_utf8_lossy(&names[..len]).contains("system.posix_acl_access"),
        "the default ACL was not inherited, so this test would prove nothing"
    );
    fs::remove_file(&probe).unwrap();

    let with_acl = small_disk(
        RootDiskWriter::Tools,
        &tmp,
        &store,
        &image_id,
        &acl_dir,
        "acl.ext4",
    );
    for path in [b"/".as_slice(), b"/f", b"/d", b"/d/g", b"/l"] {
        let list = debugfs_ea_list(&with_acl, path, &scratch);
        assert!(
            !list.contains("Extended attributes"),
            "{} carries {list:?}",
            String::from_utf8_lossy(path)
        );
    }
    let kept = debugfs_ea_list(&with_acl, b"/kept", &scratch);
    assert!(
        kept.contains("user.keep") && !kept.contains("posix_acl"),
        "{kept:?}"
    );

    let plain = small_disk(
        RootDiskWriter::Tools,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("work-plain"),
        "plain.ext4",
    );
    assert!(fs::read(&with_acl).unwrap() == fs::read(&plain).unwrap());
}

#[test]
fn tools_run_with_the_builders_configuration_and_a_cleared_environment() {
    let tmp = TempDir::new("tool-env");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_file(&store, &[b"f"], b"hi", NodeSpec::file(0o644));
    let (image_id, _) = b.finish(&store);

    let real = root_disk_tools().expect("root_disk_tools");
    let wrap = |name: &str, tool: &Path| {
        let script = tmp.path.join(format!("{name}-wrapper"));
        fs::write(
            &script,
            format!(
                "#!/bin/sh\n/usr/bin/env > '{}'\nexec '{}' \"$@\"\n",
                tmp.path.join(format!("{name}.env")).display(),
                tool.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&script, Permissions::from_mode(0o755)).unwrap();
        script
    };
    let tools = RootDiskTools {
        mke2fs: wrap("mke2fs", &real.mke2fs),
        debugfs: wrap("debugfs", &real.debugfs),
    };
    let out = tmp.path.join("out.ext4");
    let opts = RootDiskOptions::new(64 * 1024 * 1024, tmp.path.join("work"));
    build_root_disk_with_tools(&store, &image_id, &opts, &out, &tools).expect("build");

    // What the shell itself adds is allowed; nothing of this process's environment is.
    assert!(std::env::var_os("PATH").is_some());
    let env_of = |name: &str| {
        let raw = fs::read_to_string(tmp.path.join(format!("{name}.env"))).unwrap();
        let mut vars: Vec<(String, String)> = raw
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .filter(|(k, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(&k.as_str()))
            .collect();
        vars.sort();
        vars
    };
    let fixed = |extra: &[(&str, &str)]| {
        let mut vars: Vec<(String, String)> = [
            ("E2FSPROGS_FAKE_TIME", "1700000000"),
            ("LC_ALL", "C"),
            ("TZ", "UTC"),
        ]
        .iter()
        .chain(extra)
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
        vars.sort();
        vars
    };
    assert_eq!(env_of("debugfs"), fixed(&[]));
    let mke2fs_env = env_of("mke2fs");
    let conf = mke2fs_env
        .iter()
        .find(|(k, _)| k == "MKE2FS_CONFIG")
        .map(|(_, v)| v.clone())
        .expect("MKE2FS_CONFIG is set");
    assert!(
        conf.ends_with("/mke2fs.conf") && conf.contains("/work/.vd-"),
        "{conf}"
    );
    assert_eq!(mke2fs_env, fixed(&[("MKE2FS_CONFIG", &conf)]));

    let stats = String::from_utf8_lossy(&run_debugfs_r(&out, "stats")).into_owned();
    let field = |name: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap_or_else(|| panic!("no {name} in {stats}"))
            .trim()
            .to_owned()
    };
    let mut features: Vec<String> = field("Filesystem features:")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    features.sort();
    assert_eq!(
        features,
        [
            "64bit",
            "dir_index",
            "dir_nlink",
            "ext_attr",
            "extent",
            "extra_isize",
            "filetype",
            "flex_bg",
            "has_journal",
            "huge_file",
            "large_file",
            "metadata_csum",
            "resize_inode",
            "sparse_super",
        ]
    );
    assert_eq!(field("Inode size:"), "256");
    assert_eq!(field("Inode count:"), "4096");
}

#[test]
fn device_numbers_and_paths_the_tools_cannot_take_are_refused_by_name() {
    let tmp = TempDir::new("refusals");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let build = |b: ImageTreeBuilder, label: &str| {
        let (image_id, _) = b.finish(&store);
        let opts = RootDiskOptions::new(64 * 1024 * 1024, tmp.path.join("work"));
        let out = tmp.path.join(format!("{label}.ext4"));
        let err = build_root_disk(&store, &image_id, &opts, &out).expect_err(label);
        assert!(!out.exists());
        err
    };

    for (major, minor) in [(4096, 0), (5000, 3), (1, 65_536)] {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        b.add_char_device(&[b"dev"], major, minor, NodeSpec::file(0o600));
        match build(b, "device") {
            ImageError::InvalidFormat(msg) => {
                assert!(
                    msg.contains(&format!("{major}:{minor}")) && msg.contains("/dev"),
                    "{msg}"
                );
            }
            other => panic!("unexpected error for {major}:{minor}: {other}"),
        }
    }

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let name = [b'd'; 200];
    let mut path: Vec<&[u8]> = vec![name.as_slice(); 20];
    b.add_dir(&path, NodeSpec::dir(0o755));
    // 4,091 bytes: inside what an image may hold, too long once the work directory is in front.
    let leaf = [b'l'; 70];
    path.push(leaf.as_slice());
    b.add_file(&store, &path, b"x", NodeSpec::file(0o644));
    match build(b, "long-path") {
        ImageError::InvalidPath(msg) => {
            assert!(
                msg.contains("does not fit under the work directory"),
                "{msg}"
            );
        }
        other => panic!("unexpected error for a long path: {other}"),
    }
    assert_eq!(dir_entry_count(&tmp.path.join("work")), 0);
}

fn native_disk(
    tmp: &TempDir,
    store: &LocalDirStore,
    image_id: &rvisor_blob::BlobId,
    size_bytes: u64,
    name: &str,
) -> PathBuf {
    let out = tmp.path.join(name);
    let opts = options(RootDiskWriter::Native, size_bytes, tmp.path.join("work"));
    build_root_disk(store, image_id, &opts, &out).expect("native build");
    assert!(
        !tmp.path.join("work").exists(),
        "the native writer stages nothing"
    );
    run_e2fsck(&out);
    out
}

/// The flags word of `stat`, where 0x1000 is a hash-tree directory and 0x80000 an extent map.
fn inode_flags(img: &Path, path: &str) -> u32 {
    let text = String::from_utf8_lossy(&run_debugfs_r(img, &format!("stat {path}"))).into_owned();
    let flags = text.split("Flags: 0x").nth(1).expect("Flags");
    u32::from_str_radix(flags.split_whitespace().next().expect("flags value"), 16).expect("hex")
}

#[test]
fn native_directories_past_one_block_are_hash_trees_the_checker_accepts() {
    let tmp = TempDir::new("native-dirs");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    // One block: 150 entries of 24 bytes and the two dots.
    for i in 0..150 {
        let name = format!("s{i:06}");
        b.add_file(
            &store,
            &[b"small", name.as_bytes()],
            b"",
            NodeSpec::file(0o644),
        );
    }
    // One index block over 15 leaves.
    for i in 0..3000 {
        let name = format!("m{i:06}");
        b.add_file(
            &store,
            &[b"one-level", name.as_bytes()],
            b"",
            NodeSpec::file(0o644),
        );
    }
    // 19 names of 208 bytes to a leaf: 632 leaves, more than one index block points to.
    for i in 0..12_000 {
        let name = format!("{i:0200}");
        b.add_file(
            &store,
            &[b"two-level", name.as_bytes()],
            b"",
            NodeSpec::file(0o644),
        );
    }
    // Bytes past 0x7f, which the signed and the unsigned hash take differently, and directories
    // among the entries.
    for i in 0..600u32 {
        let mut name = vec![0xff, 0x80, 0xc3, 0xa9];
        name.extend_from_slice(format!("-{i}").as_bytes());
        if i % 3 == 0 {
            b.add_dir(&[b"high-bytes", &name], NodeSpec::dir(0o700));
        } else {
            b.add_file(&store, &[b"high-bytes", &name], b"x", NodeSpec::file(0o600));
        }
    }
    let (image_id, index) = b.finish(&store);
    let size = min_root_disk_size(&index, &[]).expect("min size");
    let out = native_disk(&tmp, &store, &image_id, size, "dirs.ext4");

    assert_eq!(inode_flags(&out, "/small"), 0x8_0000);
    for dir in ["/one-level", "/two-level", "/high-bytes"] {
        assert_eq!(inode_flags(&out, dir), 0x8_1000, "{dir}");
    }
    let levels = |dir: &str| {
        let dump = String::from_utf8_lossy(&run_debugfs_r(&out, &format!("htree_dump {dir}")))
            .into_owned();
        let line = dump
            .lines()
            .find(|l| l.contains("Indirect levels:"))
            .expect("levels");
        line.rsplit(' ').next().expect("value").trim().to_owned()
    };
    assert_eq!(levels("/one-level"), "0");
    assert_eq!(levels("/two-level"), "1");

    assert_eq!(debugfs_stat(&out, b"/small", &scratch).size, 4096);
    assert_eq!(
        debugfs_stat(&out, b"/one-level/m002999", &scratch).kind,
        "regular"
    );
    let last = format!("/two-level/{:0200}", 11_999);
    assert_eq!(
        debugfs_stat(&out, last.as_bytes(), &scratch).kind,
        "regular"
    );
    let high = debugfs_stat(&out, b"/high-bytes", &scratch);
    assert_eq!(high.links, 2 + 200, "one link per subdirectory");
    assert_eq!(
        debugfs_dump(&out, b"/high-bytes/\xff\x80\xc3\xa9-599", &scratch),
        b"x"
    );
    assert_eq!(
        debugfs_stat(&out, b"/high-bytes/\xff\x80\xc3\xa9-597", &scratch).kind,
        "directory"
    );
}

#[test]
fn native_files_with_many_runs_and_a_disk_of_many_groups() {
    let tmp = TempDir::new("native-files");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    // A block of data every other block: as many extents as blocks.
    let scattered = |runs: u64| -> (u64, Vec<(u64, Vec<u8>)>) {
        let chunks = (0..runs)
            .map(|i| (i * 8192 + 5, format!("run {i}").into_bytes()))
            .collect();
        (runs * 8192, chunks)
    };
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let mut expected = Vec::new();
    // Four extents fit in the inode; six take a block; 1,500 take five blocks and one above them.
    for (name, runs, tree_blocks) in [("four", 4u64, 0u64), ("six", 6, 1), ("many", 1500, 6)] {
        let (size, chunks) = scattered(runs);
        let refs: Vec<(u64, &[u8])> = chunks
            .iter()
            .map(|(at, data)| (*at, data.as_slice()))
            .collect();
        b.add_sparse_file(
            &store,
            &[name.as_bytes()],
            size,
            &refs,
            NodeSpec::file(0o644),
        );
        let mut bytes = vec![0u8; size as usize];
        for (at, data) in &chunks {
            bytes[*at as usize..*at as usize + data.len()].copy_from_slice(data);
        }
        expected.push((name, bytes, (runs + tree_blocks) * 8));
    }
    // Pieces that meet inside a block and a zero block between data.
    b.add_sparse_file(
        &store,
        &[b"joined"],
        3 * 4096,
        &[(0, b"head".as_slice()), (4, b"-tail"), (8192, &[7u8; 100])],
        NodeSpec::file(0o644),
    );
    let (image_id, _) = b.finish(&store);

    // 16 GiB: 128 groups, and a 128 MiB journal that runs from the first into the second,
    // over the copy of the superblock there.
    let out = native_disk(&tmp, &store, &image_id, 16 << 30, "files.ext4");
    for (name, bytes, sectors) in &expected {
        let path = format!("/{name}");
        let st = debugfs_stat(&out, path.as_bytes(), &scratch);
        assert_eq!(
            (st.size, st.blockcount),
            (bytes.len() as u64, *sectors),
            "{name}"
        );
        assert!(
            debugfs_dump(&out, path.as_bytes(), &scratch) == *bytes,
            "{name}"
        );
    }
    let joined = debugfs_dump(&out, b"/joined", &scratch);
    assert_eq!(&joined[..9], b"head-tail");
    assert!(joined[9..8192].iter().all(|&b| b == 0));
    assert_eq!(&joined[8192..8292], &[7u8; 100]);
    assert_eq!(debugfs_stat(&out, b"/joined", &scratch).blockcount, 16);
    let journal = String::from_utf8_lossy(&run_debugfs_r(&out, "stat <8>")).into_owned();
    assert!(journal.contains("Size: 134217728"), "{journal}");
    // The journal is the size mke2fs gives the same disk.
    let two = native_disk(&tmp, &store, &image_id, 2 << 30, "two.ext4");
    let tools = tmp.path.join("two-tools.ext4");
    let opts = options(RootDiskWriter::Tools, 2 << 30, tmp.path.join("work-tools"));
    build_root_disk(&store, &image_id, &opts, &tools).expect("tool build");
    let journal_size = |img: &Path| {
        let stat = String::from_utf8_lossy(&run_debugfs_r(img, "stat <8>")).into_owned();
        let size = stat
            .split("Size: ")
            .nth(1)
            .expect("size")
            .split_whitespace()
            .next();
        size.expect("number").parse::<u64>().expect("number")
    };
    assert_eq!(
        (journal_size(&two), journal_size(&tools)),
        (64 << 20, 64 << 20)
    );

    // 64 GiB: 512 groups, a 512 MiB journal of more extents than its inode holds, and nothing
    // written but the metadata.
    let big = native_disk(&tmp, &store, &image_id, 64 << 30, "big.ext4");
    assert!(fs::metadata(&big).unwrap().blocks() * 512 < 64 << 20);
    assert!(debugfs_dump(&big, b"/many", &scratch) == expected[2].1);

    // A size that is not whole groups.
    let odd = native_disk(&tmp, &store, &image_id, (128 << 20) + (5 << 20), "odd.ext4");
    assert!(debugfs_dump(&odd, b"/six", &scratch) == expected[1].1);

    // A disk too small for a journal has none.
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_file(&store, &[b"f"], b"tiny", NodeSpec::file(0o644));
    let (tiny, _) = b.finish(&store);
    let features = |img: &Path| {
        let stats = String::from_utf8_lossy(&run_debugfs_r(img, "stats")).into_owned();
        let line = stats
            .lines()
            .find(|l| l.starts_with("Filesystem features:"));
        line.expect("features").to_owned()
    };
    let small = native_disk(&tmp, &store, &tiny, 6 << 20, "small.ext4");
    assert!(
        !features(&small).contains("has_journal"),
        "{}",
        features(&small)
    );
    assert!(features(&odd).contains("has_journal"), "{}", features(&odd));
    assert_eq!(debugfs_dump(&small, b"/f", &scratch), b"tiny");
}

#[test]
fn native_attributes_past_the_inode_take_a_block_and_acls_read_back() {
    let tmp = TempDir::new("native-xattrs");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    // user::rw-, user:1000:r--, group::r--, mask::r--, other::---
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, perm, id) in [
        (1u16, 6u16, u32::MAX),
        (2, 4, 1000),
        (4, 4, u32::MAX),
        (0x10, 4, u32::MAX),
        (0x20, 0, u32::MAX),
    ] {
        acl.extend_from_slice(&tag.to_le_bytes());
        acl.extend_from_slice(&perm.to_le_bytes());
        acl.extend_from_slice(&id.to_le_bytes());
    }
    let attrs: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"user.small".to_vec(), b"v".to_vec()),
        (b"user.empty".to_vec(), Vec::new()),
        (b"user.long".to_vec(), vec![0x5a; 900]),
        (b"trusted.t".to_vec(), b"trusted".to_vec()),
        (
            b"security.selinux".to_vec(),
            b"system_u:object_r:usr_t:s0\0".to_vec(),
        ),
        (b"system.posix_acl_access".to_vec(), acl.clone()),
        (b"system.posix_acl_default".to_vec(), acl),
        (b"user.b".to_vec(), vec![1; 300]),
        (b"user.a".to_vec(), vec![2; 300]),
    ];
    let with = |spec: NodeSpec| {
        attrs.iter().fold(spec, |spec, (name, value)| {
            spec.xattr(name.clone(), value.clone())
        })
    };
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_dir(&[b"dir"], with(NodeSpec::dir(0o755)));
    b.add_file(
        &store,
        &[b"dir", b"file"],
        b"data",
        with(NodeSpec::file(0o644)),
    );
    b.add_file(
        &store,
        &[b"one"],
        b"data",
        NodeSpec::file(0o644).xattr(b"user.one", b"1"),
    );
    let (image_id, _) = b.finish(&store);

    let native = native_disk(&tmp, &store, &image_id, 64 << 20, "native.ext4");
    let tools = small_disk(
        RootDiskWriter::Tools,
        &tmp,
        &store,
        &image_id,
        &tmp.path.join("w"),
        "tools.ext4",
    );
    for path in [b"/dir".as_slice(), b"/dir/file"] {
        for (name, value) in &attrs {
            let got = debugfs_ea_get(&native, path, name, &scratch);
            let mut value = value.clone();
            if name.starts_with(b"system.posix_acl") {
                // ext4 keeps no id for an entry that has none, and it reads back as 0.
                for entry in value[4..].as_chunks_mut::<8>().0 {
                    if entry[4..] == [0xff; 4] {
                        entry[4..].fill(0);
                    }
                }
            }
            assert_eq!(got, value, "{}", String::from_utf8_lossy(name));
            assert_eq!(got, debugfs_ea_get(&tools, path, name, &scratch));
        }
    }
    // The attributes and their block count against the file: 8 sectors for it, 8 for the data.
    assert_eq!(debugfs_stat(&native, b"/dir/file", &scratch).blockcount, 16);
    // What fits in the inode takes no block.
    assert_eq!(debugfs_stat(&native, b"/one", &scratch).blockcount, 8);
    assert_eq!(
        debugfs_ea_get(&native, b"/one", b"user.one", &scratch),
        b"1"
    );

    for (label, name, value) in [
        ("too much", b"user.big".as_slice(), vec![3u8; 4000]),
        (
            "not an acl",
            b"system.posix_acl_access".as_slice(),
            b"junk".to_vec(),
        ),
    ] {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        b.add_file(
            &store,
            &[b"f"],
            b"",
            NodeSpec::file(0o644)
                .xattr(b"user.a", vec![4u8; 200])
                .xattr(name, value),
        );
        let (bad, _) = b.finish(&store);
        let out = tmp.path.join("bad.ext4");
        let err = build_root_disk(
            &store,
            &bad,
            &options(RootDiskWriter::Native, 64 << 20, tmp.path.join("work")),
            &out,
        )
        .expect_err(label);
        assert!(
            matches!(err, ImageError::InvalidFormat(_)),
            "{label}: {err}"
        );
        assert_eq!(
            dir_entry_count(&tmp.path),
            5,
            "{label}: nothing new beside the output"
        );
    }
}

#[test]
fn native_lost_and_found_is_the_images_when_it_has_one() {
    let tmp = TempDir::new("native-lpf");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_file(&store, &[b"a"], b"a", NodeSpec::file(0o644));
    let (without, _) = b.finish(&store);
    let out = native_disk(&tmp, &store, &without, 64 << 20, "without.ext4");
    let made = debugfs_stat(&out, b"/lost+found", &scratch);
    assert_eq!(
        (made.ino, made.mode_octal, made.uid, made.size),
        (11, 0o700, 0, 16384)
    );
    assert_eq!(debugfs_stat(&out, b"/", &scratch).links, 3);

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_dir(&[b"lost+found"], NodeSpec::dir(0o750).owner(7, 8));
    b.add_file(
        &store,
        &[b"lost+found", b"kept"],
        b"kept",
        NodeSpec::file(0o644),
    );
    b.add_file(&store, &[b"z"], b"z", NodeSpec::file(0o644));
    let (with, _) = b.finish(&store);
    let out = native_disk(&tmp, &store, &with, 64 << 20, "with.ext4");
    let kept = debugfs_stat(&out, b"/lost+found", &scratch);
    assert_eq!(
        (kept.ino, kept.mode_octal, kept.uid, kept.gid),
        (11, 0o750, 7, 8)
    );
    assert_eq!(debugfs_dump(&out, b"/lost+found/kept", &scratch), b"kept");

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    b.add_file(&store, &[b"lost+found"], b"file", NodeSpec::file(0o644));
    let (file, _) = b.finish(&store);
    let out = tmp.path.join("file.ext4");
    let err = build_root_disk(
        &store,
        &file,
        &options(RootDiskWriter::Native, 64 << 20, tmp.path.join("work")),
        &out,
    )
    .expect_err("a file named lost+found");
    assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");

    // The same when the name is a second one of a file the walk has met already.
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let a = b.add_file(&store, &[b"a"], b"a", NodeSpec::file(0o644));
    b.add_hardlink(&[b"lost+found"], a);
    let (linked, _) = b.finish(&store);
    let out = tmp.path.join("linked.ext4");
    let err = build_root_disk(
        &store,
        &linked,
        &options(RootDiskWriter::Native, 64 << 20, tmp.path.join("work")),
        &out,
    )
    .expect_err("a second name lost+found");
    assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");
    assert!(!out.exists());
}

#[test]
fn symlink_targets_a_guest_cannot_read_back_are_refused_by_both_writers() {
    let tmp = TempDir::new("symlink-targets");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    for (target, name) in [(b"ok\0tail".as_slice(), "nul"), (b"", "empty")] {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        b.add_symlink(&[b"s"], target, NodeSpec::symlink());
        let (image_id, _) = b.finish(&store);
        for writer in [RootDiskWriter::Tools, RootDiskWriter::Native] {
            let out = tmp.path.join(format!("{name}.ext4"));
            let opts = options(writer, 64 << 20, tmp.path.join("work"));
            let err = build_root_disk(&store, &image_id, &opts, &out).expect_err(name);
            assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");
            assert_eq!(
                dir_entry_count(&tmp.path),
                1,
                "{name}: only the store is left"
            );
        }
    }

    // Such a symlink under an overlay entry is not on the disk, so the disk is built; under a
    // second name the entry does not cover, it still is, and the build is refused.
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    for (second_name, name) in [(false, "replaced"), (true, "still-linked")] {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        let bad = b.add_symlink(&[b"s"], b"ok\0tail", NodeSpec::symlink());
        if second_name {
            b.add_hardlink(&[b"t"], bad);
        }
        let (image_id, _) = b.finish(&store);
        for writer in [RootDiskWriter::Tools, RootDiskWriter::Native] {
            let out = tmp.path.join(format!("{name}.ext4"));
            let mut opts = options(writer, 64 << 20, tmp.path.join("work"));
            opts.overlay = vec![RootDiskOverlayEntry {
                path: "/s".into(),
                kind: RootDiskOverlayKind::File(b"replacement".to_vec()),
                mode: 0o644,
                uid: 0,
                gid: 0,
            }];
            let built = build_root_disk(&store, &image_id, &opts, &out);
            if second_name {
                let err = built.expect_err(name);
                assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");
            } else {
                built.expect(name);
                run_e2fsck(&out);
                assert_eq!(debugfs_dump(&out, b"/s", &scratch), b"replacement");
                fs::remove_file(&out).unwrap();
            }
        }
    }
}

#[test]
fn native_refuses_a_file_longer_than_ext4_maps_and_takes_the_longest() {
    let tmp = TempDir::new("native-longest");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    // The longest file of 4 KiB blocks Linux reads: one block short of 2^32.
    let longest = u64::from(u32::MAX) * 4096;
    let build = |size: u64, name: &str| {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        // One byte in the last block, and a hole before it.
        b.add_sparse_file(
            &store,
            &[b"long"],
            size,
            &[(size - 1, b"x".as_slice())],
            NodeSpec::file(0o644),
        );
        let (image_id, _) = b.finish(&store);
        let out = tmp.path.join(name);
        let mut opts = options(RootDiskWriter::Native, 64 << 20, tmp.path.join("work"));
        opts.max_staged_bytes = u64::MAX;
        (build_root_disk(&store, &image_id, &opts, &out), out)
    };

    let (built, out) = build(longest, "longest.ext4");
    built.expect("the longest file");
    run_e2fsck(&out);
    let st = debugfs_stat(&out, b"/long", &scratch);
    assert_eq!((st.size, st.blockcount), (longest, 8));

    let (built, out) = build(longest + 1, "longer.ext4");
    let err = built.expect_err("one byte more");
    assert!(matches!(err, ImageError::InvalidFormat(_)), "{err}");
    assert!(!out.exists());
}

#[test]
fn native_symlink_lengths_device_numbers_zero_blocks_and_a_run_past_one_extent() {
    let tmp = TempDir::new("native-edges");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();

    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    // 59 bytes stay in the inode; 60 take a block.
    let (in_inode, in_block) = ("i".repeat(59), "b".repeat(60));
    b.add_symlink(&[b"l59"], in_inode.as_bytes(), NodeSpec::symlink());
    b.add_symlink(&[b"l60"], in_block.as_bytes(), NodeSpec::symlink());
    // A major or a minor past eight bits takes the wide encoding.
    b.add_char_device(&[b"c259"], 259, 3, NodeSpec::file(0o600));
    b.add_block_device(&[b"b8"], 8, 300, NodeSpec::file(0o600));
    // A block of zeros the image stores is a hole on the disk.
    let zeros = [vec![1u8; 4096], vec![0u8; 4096], vec![2u8; 4096]].concat();
    b.add_file(&store, &[b"zeros"], &zeros, NodeSpec::file(0o644));
    // One block more than an extent holds. On a 4 GiB disk the tables and the journal fill the
    // first group, so the file starts in the second and runs on into the third.
    let piece = vec![3u8; 4 << 20];
    let mut pieces: Vec<(u64, &[u8])> = (0..32).map(|i| (i << 22, piece.as_slice())).collect();
    pieces.push((32 << 22, &piece[..4096]));
    let run_bytes = (32 << 22) + 4096;
    b.add_sparse_file(&store, &[b"run"], run_bytes, &pieces, NodeSpec::file(0o644));
    let (image_id, _) = b.finish(&store);
    let out = native_disk(&tmp, &store, &image_id, 4 << 30, "edges.ext4");

    let l59 = debugfs_stat(&out, b"/l59", &scratch);
    assert_eq!(
        (l59.fast_link_dest.as_deref(), l59.blockcount),
        (Some(in_inode.as_str()), 0)
    );
    let l60 = debugfs_stat(&out, b"/l60", &scratch);
    assert_eq!((l60.size, l60.blockcount), (60, 8));
    assert_eq!(debugfs_dump(&out, b"/l60", &scratch), in_block.as_bytes());

    let c259 = debugfs_stat(&out, b"/c259", &scratch);
    assert_eq!(c259.device_maj_min, Some((259, 3)));
    let b8 = debugfs_stat(&out, b"/b8", &scratch);
    assert_eq!(b8.device_maj_min, Some((8, 300)));

    assert_eq!(debugfs_stat(&out, b"/zeros", &scratch).blockcount, 16);
    assert!(debugfs_dump(&out, b"/zeros", &scratch) == zeros);

    // The run on the disk is cut at 32,768 blocks: one more in an extent would read as unwritten.
    let run = String::from_utf8_lossy(&run_debugfs_r(&out, "stat /run")).into_owned();
    let extents = run.split("EXTENTS:").nth(1).expect("extents").trim();
    let lengths: Vec<u64> = extents
        .split(", ")
        .map(|e| {
            let range = e.split(':').next().expect("range");
            let range = range.trim_matches(|c| c == '(' || c == ')');
            let (from, to) = range.split_once('-').unwrap_or((range, range));
            to.parse::<u64>().expect("to") - from.parse::<u64>().expect("from") + 1
        })
        .collect();
    assert_eq!(lengths, [32768, 1], "{run}");
    {
        let read = debugfs_dump(&out, b"/run", &scratch);
        assert!(read == vec![3u8; run_bytes as usize]);
    }

    // The copy of the superblock and the descriptors in the second group opens the disk too.
    let backup = Command::new(find_e2fsck())
        .args(["-fn", "-b", "32768", "-B", "4096"])
        .arg(&out)
        .output()
        .expect("spawn e2fsck");
    assert!(
        backup.status.success(),
        "{}",
        String::from_utf8_lossy(&backup.stdout)
    );

    // The superblock's copy of the journal's map ends with the journal's size: 16,384 blocks.
    let mut words = [0u8; 8];
    let disk = fs::File::open(&out).expect("open disk");
    disk.read_exact_at(&mut words, 1024 + 0x10C + 15 * 4)
        .expect("read");
    assert_eq!(words, ((16384u64 * 4096) << 32).to_le_bytes());
}

#[test]
fn native_directory_link_counts_stop_at_65000() {
    let tmp = TempDir::new("native-nlink");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let scratch = tmp.path.join("scratch");
    fs::create_dir_all(&scratch).unwrap();
    // 64,998 subdirectories make 65,000 links, the last count ext4 keeps; one more is 1.
    for (subdirs, links) in [(64_998u32, 65_000), (64_999, 1)] {
        let mut b = ImageTreeBuilder::new();
        b.root_spec(NodeSpec::dir(0o755));
        b.add_dir(&[b"d"], NodeSpec::dir(0o755));
        for i in 0..subdirs {
            let name = format!("{i:05}");
            b.add_dir(&[b"d", name.as_bytes()], NodeSpec::dir(0o755));
        }
        let (image_id, _) = b.finish(&store);
        let out = native_disk(&tmp, &store, &image_id, 1 << 30, &format!("{subdirs}.ext4"));
        assert_eq!(
            debugfs_stat(&out, b"/d", &scratch).links,
            links,
            "{subdirs}"
        );
        fs::remove_file(&out).unwrap();
    }
}

#[test]
fn native_leaves_a_file_that_has_its_temporary_name_alone() {
    let tmp = TempDir::new("native-tmp-name");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let mut b = ImageTreeBuilder::new();
    b.root_spec(NodeSpec::dir(0o755));
    let (image_id, _) = b.finish(&store);
    // The temporary sibling is named by a counter of the process; hold every name it can reach.
    let held = tmp.path.join("held");
    fs::create_dir(&held).unwrap();
    let pid = std::process::id();
    for seq in 0..4096 {
        fs::write(held.join(format!(".out.ext4.tmp-{pid}-{seq}")), b"theirs").unwrap();
    }
    let out = held.join("out.ext4");
    let opts = options(RootDiskWriter::Native, 64 << 20, tmp.path.join("work"));
    let err = build_root_disk(&store, &image_id, &opts, &out).expect_err("the name is taken");
    assert!(matches!(err, ImageError::Io(_)), "{err}");
    assert_eq!(dir_entry_count(&held), 4096);
}

#[test]
fn native_and_tool_disks_have_different_keys_and_the_same_tree() {
    let tmp = TempDir::new("native-key");
    let store = LocalDirStore::open(tmp.path.join("store")).expect("open store");
    let (image_id, index, _) = build_rich_image(&store);
    let size = min_root_disk_size(&index, &[]).expect("min size");
    let tools = options(RootDiskWriter::Tools, size, tmp.path.join("work"));
    let native = options(RootDiskWriter::Native, size, tmp.path.join("work"));
    assert_ne!(
        root_disk_key(&image_id, &tools),
        root_disk_key(&image_id, &native)
    );
    assert_eq!(
        root_disk_key(&image_id, &tools),
        root_disk_key(&image_id, &RootDiskOptions::new(size, PathBuf::new()))
    );

    // `ls -l` of every directory: inode kinds and modes, owners, sizes and names, with the inode
    // numbers and the times of the listing left out.
    let listing = |writer| {
        let out = tmp.path.join(format!("{writer:?}.ext4"));
        build_root_disk(
            &store,
            &image_id,
            &options(writer, size, tmp.path.join("work")),
            &out,
        )
        .expect("build");
        let mut lines = Vec::new();
        for dir in [
            "/",
            "/etc",
            "/etc/app",
            "/var",
            "/opt",
            "/opt/restricted",
            "/hard",
            "/dev",
        ] {
            let text =
                String::from_utf8_lossy(&run_debugfs_r(&out, &format!("ls -l {dir}"))).into_owned();
            for line in text.lines().filter(|l| !l.trim().is_empty()) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let (name, size) = (fields[fields.len() - 1], fields[5]);
                if name == "." || name == ".." || name == "lost+found" {
                    continue;
                }
                // A directory's size is its blocks, which the two lay out differently.
                let size = if fields[1].starts_with("4") { "" } else { size };
                lines.push(format!(
                    "{dir} {} {} {} {size} {name}",
                    fields[1], fields[3], fields[4]
                ));
            }
        }
        lines.sort();
        lines
    };
    let (by_tools, by_native) = (
        listing(RootDiskWriter::Tools),
        listing(RootDiskWriter::Native),
    );
    assert!(by_tools.len() > 20, "{by_tools:?}");
    assert_eq!(by_tools, by_native);
}
