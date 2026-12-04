#![forbid(unsafe_code)]

//! Synthetic large-image measurement harness for `build_root_disk` (300 MiB / 20k files and
//! 1 GiB / 100k files).
//!
//! Run with:
//! ```sh
//! cargo bench -p rvisor-image --bench vivid_disk_measure
//! ```

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../tests/support/vivid_images.rs"]
mod vivid_images;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_blob::LocalDirStore;
    use rvisor_image::{
        RootDiskOptions, RootDiskTools, build_root_disk_with_tools, min_root_disk_size,
        root_disk_tools,
    };

    use super::vivid_images::build_synthetic_image;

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

    pub fn measure_synthetic_large_images() {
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
}

fn main() {
    #[cfg(target_os = "linux")]
    linux::measure_synthetic_large_images();
    #[cfg(not(target_os = "linux"))]
    println!(
        "skipping Linux vivid_disk_measure benchmark on {}",
        std::env::consts::OS
    );
}
