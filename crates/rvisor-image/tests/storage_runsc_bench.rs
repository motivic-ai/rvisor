#![forbid(unsafe_code)]

//! Three-column storage guest workload benchmark (`native | runsc | rvisor`).
//!
//! Per `AGENTS.md` ("gVisor is the comparison point"), runs the exact same static
//! Linux ELF workload binary back-to-back on the same host across:
//! 1. **native Linux** (host kernel directly)
//! 2. **`runsc`** (gVisor comparator, `--platform=systrap`, recording exact `runsc --version`)
//! 3. **`rvisor`** (optional `RVISOR_WARDEN_BIN`, or empty with explicit reason until wired)
//!
//! Covers three storage guest workloads:
//! 1. **Image rootfs (`rootfs`)**: tree materialized from a real `rvisor-blob` + `rvisor-image`
//!    (`RVIM`) ingested image (200 nested files + 4 MiB payload). Measures sequential read,
//!    random 4 KiB `pread`, directory metadata walk, small-file create/write, and small-file
//!    create/write/`fsync`.
//! 2. **Shared volume (`volume`)**: SQLite-style `fcntl(F_SETLKW)` + 4 KiB `pwrite` + unlock
//!    (with and without `fdatasync`), 500-file/20-dir tree creation, and verified 4 MiB
//!    sequential write + read-back throughput. Under `runsc`, mounts the volume with
//!    `-force-overlay=false -volume=<dir>` (`cache=remote_revalidating,directfs`).
//! 3. **Cold start from blobs (`coldstart`)**: 4 MiB payload materialized via `LocalDirStore` +
//!    `ImageReader`, measuring end-to-end spawn + open + read + XOR checksum + exit (plus
//!    in-guest read time) under both cold (`POSIX_FADV_DONTNEED`) and warm host page cache.
//!
//! Run the full 3-run release benchmark with one command:
//! ```sh
//! cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Under `debug_assertions` (e.g. `cargo xtask test rvisor-image`), counts and payload sizes
//! scale down so the ignored benchmark test executes cleanly as a fast regression check.

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rvisor_blob::{LocalDirStore, hex_encode};
use rvisor_image::{ImageConfig, ImageInodeId, ImageReader, IngestOptions, InodeKind, ingest_dir};

/// Self-contained static C workload binary compiled once (`-O2 -static`) and
/// executed identically under native Linux, `runsc`, and (when wired) `rvisor-warden`.
const STORAGE_WORKLOAD_C: &str = r#"
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
    struct timespec ts;
    if (clock_gettime(CLOCK_MONOTONIC, &ts) != 0) {
        perror("clock_gettime");
        exit(10);
    }
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int write_all_fd(int fd, const unsigned char *buf, size_t len) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = write(fd, buf + done, len - done);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        done += (size_t)n;
    }
    return 0;
}

static int pwrite_all_fd(int fd, const unsigned char *buf, size_t len, off_t off) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = pwrite(fd, buf + done, len - done, off + (off_t)done);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        done += (size_t)n;
    }
    return 0;
}

static int pread_all_fd(int fd, unsigned char *buf, size_t len, off_t off) {
    size_t done = 0;
    while (done < len) {
        ssize_t n = pread(fd, buf + done, len - done, off + (off_t)done);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) return -1;
        done += (size_t)n;
    }
    return 0;
}

static int fcntl_lock_retry(int fd, int cmd, struct flock *fl) {
    for (;;) {
        if (fcntl(fd, cmd, fl) == 0) return 0;
        if (errno == EINTR) continue;
        return -1;
    }
}

struct xor64_state {
    uint64_t acc;
    unsigned char tail[8];
    size_t tail_len;
};

static void xor64_update(struct xor64_state *st, const unsigned char *buf, size_t len) {
    size_t i = 0;
    if (st->tail_len > 0) {
        size_t need = 8 - st->tail_len;
        size_t take = len < need ? len : need;
        memcpy(st->tail + st->tail_len, buf, take);
        st->tail_len += take;
        i += take;
        if (st->tail_len == 8) {
            uint64_t v = 0;
            memcpy(&v, st->tail, 8);
            st->acc ^= v;
            st->tail_len = 0;
        }
    }
    for (; i + 8 <= len; i += 8) {
        uint64_t v = 0;
        memcpy(&v, buf + i, 8);
        st->acc ^= v;
    }
    if (i < len) {
        st->tail_len = len - i;
        memcpy(st->tail, buf + i, st->tail_len);
    }
}

static uint64_t xor64_finish(struct xor64_state *st) {
    if (st->tail_len > 0) {
        uint64_t v = 0;
        memcpy(&v, st->tail, st->tail_len);
        st->acc ^= v;
        st->tail_len = 0;
    }
    return st->acc;
}

static int walk_tree(const char *dir, size_t *files_seen, uint64_t *bytes_seen) {
    DIR *d = opendir(dir);
    if (!d) {
        perror("opendir");
        return -1;
    }
    struct dirent *de;
    char path[1024];
    while ((de = readdir(d)) != NULL) {
        if (strcmp(de->d_name, ".") == 0 || strcmp(de->d_name, "..") == 0) {
            continue;
        }
        int written = snprintf(path, sizeof(path), "%s/%s", dir, de->d_name);
        if (written < 0 || (size_t)written >= sizeof(path)) {
            closedir(d);
            return -1;
        }
        struct stat st;
        if (lstat(path, &st) != 0) {
            perror("lstat");
            closedir(d);
            return -1;
        }
        if (S_ISDIR(st.st_mode)) {
            if (walk_tree(path, files_seen, bytes_seen) != 0) {
                closedir(d);
                return -1;
            }
        } else {
            (*files_seen)++;
            (*bytes_seen) += (uint64_t)st.st_size;
        }
    }
    closedir(d);
    return 0;
}

static int cmd_evict(const char *path) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        perror("open evict");
        return 1;
    }
    int rc = posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED);
    close(fd);
    if (rc != 0) {
        fprintf(stderr, "posix_fadvise failed: %d\n", rc);
        return 2;
    }
    return 0;
}

static int cmd_coldstart(const char *path) {
    unsigned char buf[65536];
    uint64_t t0 = now_ns();
    int fd = open(path, O_RDONLY);
    if (fd < 0) {
        perror("open coldstart");
        return 1;
    }
    size_t total = 0;
    struct xor64_state xst;
    memset(&xst, 0, sizeof(xst));
    for (;;) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n < 0) {
            if (errno == EINTR) continue;
            perror("read coldstart");
            close(fd);
            return 2;
        }
        if (n == 0) break;
        total += (size_t)n;
        xor64_update(&xst, buf, (size_t)n);
    }
    close(fd);
    uint64_t checksum = xor64_finish(&xst);
    uint64_t dt = now_ns() - t0;
    printf("coldstart_bytes=%zu\n", total);
    printf("coldstart_checksum=%016llx\n", (unsigned long long)checksum);
    printf("coldstart_read_ms=%.4f\n", (double)dt / 1e6);
    return 0;
}

static int cmd_rootfs(const char *ro_dir, const char *rw_dir, long rand_ops, long small_writes, long small_fsyncs) {
    char payload_path[512];
    char etc_path[512];
    char sw_dir[512];
    char fs_dir[512];
    snprintf(payload_path, sizeof(payload_path), "%s/usr/lib/payload.bin", ro_dir);
    snprintf(etc_path, sizeof(etc_path), "%s/etc", ro_dir);
    snprintf(sw_dir, sizeof(sw_dir), "%s/sw", rw_dir);
    snprintf(fs_dir, sizeof(fs_dir), "%s/fs", rw_dir);
    if (mkdir(sw_dir, 0755) != 0 && errno != EEXIST) { perror("mkdir sw"); return 1; }
    if (mkdir(fs_dir, 0755) != 0 && errno != EEXIST) { perror("mkdir fs"); return 1; }

    /* 1. Sequential read of payload in 64 KiB chunks. */
    unsigned char chunk[65536];
    uint64_t t0 = now_ns();
    int fd = open(payload_path, O_RDONLY);
    if (fd < 0) { perror("open payload seq"); return 2; }
    size_t payload_bytes = 0;
    struct xor64_state xst;
    memset(&xst, 0, sizeof(xst));
    for (;;) {
        ssize_t n = read(fd, chunk, sizeof(chunk));
        if (n < 0) {
            if (errno == EINTR) continue;
            perror("read payload seq");
            close(fd);
            return 3;
        }
        if (n == 0) break;
        payload_bytes += (size_t)n;
        xor64_update(&xst, chunk, (size_t)n);
    }
    close(fd);
    uint64_t payload_xor = xor64_finish(&xst);
    uint64_t dt_seq = now_ns() - t0;
    if (dt_seq == 0) dt_seq = 1;
    if (payload_bytes < 4096) {
        fprintf(stderr, "payload too small: %zu\n", payload_bytes);
        return 4;
    }

    /* 2. Random 4 KiB preads across payload. */
    unsigned char page[4096];
    fd = open(payload_path, O_RDONLY);
    if (fd < 0) { perror("open payload rand"); return 5; }
    size_t num_pages = payload_bytes / 4096;
    uint64_t rng = 0x9e3779b97f4a7c15ULL;
    uint64_t rand_xor = 0;
    t0 = now_ns();
    for (long i = 0; i < rand_ops; i++) {
        rng = rng * 6364136223846793005ULL + 1442695040888963407ULL;
        off_t off = (off_t)((rng >> 32) % num_pages) * 4096;
        if (pread_all_fd(fd, page, sizeof(page), off) != 0) {
            perror("pread");
            close(fd);
            return 6;
        }
        rand_xor ^= page[0];
    }
    uint64_t dt_rand = now_ns() - t0;
    close(fd);

    /* 3. Metadata walk (opendir/readdir + lstat) across nested files. */
    size_t walk_files = 0;
    uint64_t walk_bytes = 0;
    t0 = now_ns();
    if (walk_tree(etc_path, &walk_files, &walk_bytes) != 0) {
        return 7;
    }
    uint64_t dt_walk = now_ns() - t0;

    /* 4. Small-file (4 KiB) open(O_CREAT|O_TRUNC) + write + close. */
    for (size_t i = 0; i < sizeof(page); i++) {
        page[i] = (unsigned char)((i * 31 + 17) & 0xff);
    }
    char fpath[1024];
    t0 = now_ns();
    for (long i = 0; i < small_writes; i++) {
        snprintf(fpath, sizeof(fpath), "%s/w_%04ld.bin", sw_dir, i);
        int wfd = open(fpath, O_CREAT | O_TRUNC | O_WRONLY, 0644);
        if (wfd < 0) { perror("open small write"); return 8; }
        page[0] = (unsigned char)(i & 0xff);
        if (write_all_fd(wfd, page, sizeof(page)) != 0) {
            perror("write small");
            close(wfd);
            return 9;
        }
        if (close(wfd) != 0) {
            perror("close small write");
            return 22;
        }
    }
    uint64_t dt_sw = now_ns() - t0;

    /* 5. Small-file (4 KiB) open + write + fsync + close. */
    t0 = now_ns();
    for (long i = 0; i < small_fsyncs; i++) {
        snprintf(fpath, sizeof(fpath), "%s/fs_%04ld.bin", fs_dir, i);
        int wfd = open(fpath, O_CREAT | O_TRUNC | O_WRONLY, 0644);
        if (wfd < 0) { perror("open small fsync"); return 10; }
        page[0] = (unsigned char)((i + 7) & 0xff);
        if (write_all_fd(wfd, page, sizeof(page)) != 0) {
            perror("write small fsync");
            close(wfd);
            return 11;
        }
        if (fsync(wfd) != 0) {
            perror("fsync small");
            close(wfd);
            return 12;
        }
        if (close(wfd) != 0) {
            perror("close small fsync");
            return 23;
        }
    }
    uint64_t dt_fs = now_ns() - t0;

    double seq_ms = (double)dt_seq / 1e6;
    double seq_mibs = ((double)payload_bytes / (1024.0 * 1024.0)) / ((double)dt_seq / 1e9);
    printf("rootfs_payload_bytes=%zu\n", payload_bytes);
    printf("rootfs_payload_xor=%016llx\n", (unsigned long long)payload_xor);
    printf("rootfs_rand_xor=%llu\n", (unsigned long long)rand_xor);
    printf("rootfs_seq_read_mibs=%.3f\n", seq_mibs);
    printf("rootfs_seq_read_ms=%.4f\n", seq_ms);
    printf("rootfs_rand_read_us=%.4f\n", ((double)dt_rand / 1000.0) / (double)rand_ops);
    printf("rootfs_walk_files=%zu\n", walk_files);
    printf("rootfs_walk_bytes=%llu\n", (unsigned long long)walk_bytes);
    printf("rootfs_walk_ms=%.4f\n", (double)dt_walk / 1e6);
    printf("rootfs_small_write_us=%.4f\n", ((double)dt_sw / 1000.0) / (double)small_writes);
    printf("rootfs_small_fsync_us=%.4f\n", ((double)dt_fs / 1000.0) / (double)small_fsyncs);
    return 0;
}

static int cmd_volume(
    const char *vol_dir,
    long lock_iters,
    long lock_fsync_iters,
    long tree_dirs,
    long tree_files_per_dir,
    long seq_bytes_total
) {
    char lock_path[512];
    char tree_root[512];
    char seq_path[512];
    snprintf(lock_path, sizeof(lock_path), "%s/lockdb.bin", vol_dir);
    snprintf(tree_root, sizeof(tree_root), "%s/tree", vol_dir);
    snprintf(seq_path, sizeof(seq_path), "%s/seq_rw.bin", vol_dir);

    /* Pre-allocate 64 KiB (16 x 4 KiB pages) so lock txns measure steady-state overwrites. */
    int lfd = open(lock_path, O_CREAT | O_TRUNC | O_RDWR, 0644);
    if (lfd < 0) { perror("open lockdb"); return 1; }
    unsigned char page[4096];
    memset(page, 0x5a, sizeof(page));
    for (int p = 0; p < 16; p++) {
        if (pwrite_all_fd(lfd, page, sizeof(page), (off_t)p * 4096) != 0) {
            perror("prealloc lockdb");
            close(lfd);
            return 2;
        }
    }
    if (fdatasync(lfd) != 0) {
        perror("prealloc fdatasync");
        close(lfd);
        return 3;
    }

    /* 1. SQLite-style fcntl(F_SETLKW, F_WRLCK) -> 4 KiB pwrite -> fcntl(F_UNLCK). */
    uint64_t t0 = now_ns();
    for (long i = 0; i < lock_iters; i++) {
        off_t off = (off_t)(i % 16) * 4096;
        struct flock fl;
        memset(&fl, 0, sizeof(fl));
        fl.l_type = F_WRLCK;
        fl.l_whence = SEEK_SET;
        fl.l_start = off;
        fl.l_len = 4096;
        if (fcntl_lock_retry(lfd, F_SETLKW, &fl) != 0) { perror("fcntl WRLCK"); close(lfd); return 4; }
        page[0] = (unsigned char)(i & 0xff);
        page[4095] = (unsigned char)((i >> 3) & 0xff);
        if (pwrite_all_fd(lfd, page, sizeof(page), off) != 0) { perror("pwrite lock"); close(lfd); return 5; }
        fl.l_type = F_UNLCK;
        if (fcntl_lock_retry(lfd, F_SETLK, &fl) != 0) { perror("fcntl UNLCK"); close(lfd); return 6; }
    }
    uint64_t dt_lock = now_ns() - t0;

    /* 2. fcntl(F_SETLKW, F_WRLCK) -> 4 KiB pwrite -> fdatasync -> fcntl(F_UNLCK). */
    t0 = now_ns();
    for (long i = 0; i < lock_fsync_iters; i++) {
        off_t off = (off_t)(i % 16) * 4096;
        struct flock fl;
        memset(&fl, 0, sizeof(fl));
        fl.l_type = F_WRLCK;
        fl.l_whence = SEEK_SET;
        fl.l_start = off;
        fl.l_len = 4096;
        if (fcntl_lock_retry(lfd, F_SETLKW, &fl) != 0) { perror("fcntl WRLCK fsync"); close(lfd); return 7; }
        page[0] = (unsigned char)((i + 19) & 0xff);
        if (pwrite_all_fd(lfd, page, sizeof(page), off) != 0) { perror("pwrite lock fsync"); close(lfd); return 8; }
        if (fdatasync(lfd) != 0) { perror("fdatasync lock"); close(lfd); return 9; }
        fl.l_type = F_UNLCK;
        if (fcntl_lock_retry(lfd, F_SETLK, &fl) != 0) { perror("fcntl UNLCK fsync"); close(lfd); return 10; }
    }
    uint64_t dt_lock_fs = now_ns() - t0;
    if (close(lfd) != 0) { perror("close lockdb"); return 24; }

    /* 3. Create tree_dirs x tree_files_per_dir small (1 KiB) files. */
    if (mkdir(tree_root, 0755) != 0 && errno != EEXIST) { perror("mkdir tree_root"); return 11; }
    unsigned char small_buf[1024];
    for (size_t i = 0; i < sizeof(small_buf); i++) {
        small_buf[i] = (unsigned char)((i * 13 + 3) & 0xff);
    }
    char sub[640];
    char fpath[1024];
    long created = 0;
    t0 = now_ns();
    for (long d = 0; d < tree_dirs; d++) {
        snprintf(sub, sizeof(sub), "%s/d%02ld", tree_root, d);
        if (mkdir(sub, 0755) != 0) { perror("mkdir sub"); return 12; }
        for (long f = 0; f < tree_files_per_dir; f++) {
            snprintf(fpath, sizeof(fpath), "%s/f%03ld.dat", sub, f);
            int fd = open(fpath, O_CREAT | O_TRUNC | O_WRONLY, 0644);
            if (fd < 0) { perror("open tree file"); return 13; }
            small_buf[0] = (unsigned char)((d ^ f) & 0xff);
            if (write_all_fd(fd, small_buf, sizeof(small_buf)) != 0) {
                perror("write tree file");
                close(fd);
                return 14;
            }
            if (close(fd) != 0) { perror("close tree file"); return 25; }
            created++;
        }
    }
    uint64_t dt_tree = now_ns() - t0;

    /* 4. Sequential write + read-back verification. */
    unsigned char wbuf[65536];
    unsigned char rbuf[65536];
    if (seq_bytes_total <= 0 || (seq_bytes_total % (long)sizeof(wbuf)) != 0) {
        fprintf(stderr, "seq_bytes_total must be a positive multiple of 65536\n");
        return 15;
    }
    long chunks = seq_bytes_total / (long)sizeof(wbuf);
    for (size_t i = 0; i < sizeof(wbuf); i++) {
        wbuf[i] = (unsigned char)((i * 29 + 7) & 0xff);
    }

    t0 = now_ns();
    int sfd = open(seq_path, O_CREAT | O_TRUNC | O_WRONLY, 0644);
    if (sfd < 0) { perror("open seq write"); return 16; }
    for (long c = 0; c < chunks; c++) {
        wbuf[0] = (unsigned char)(c & 0xff);
        wbuf[sizeof(wbuf) - 1] = (unsigned char)((c * 7) & 0xff);
        if (write_all_fd(sfd, wbuf, sizeof(wbuf)) != 0) {
            perror("write seq");
            close(sfd);
            return 17;
        }
    }
    if (close(sfd) != 0) { perror("close seq write"); return 26; }
    uint64_t t_mid = now_ns();

    sfd = open(seq_path, O_RDONLY);
    if (sfd < 0) { perror("open seq read"); return 18; }
    for (long c = 0; c < chunks; c++) {
        wbuf[0] = (unsigned char)(c & 0xff);
        wbuf[sizeof(wbuf) - 1] = (unsigned char)((c * 7) & 0xff);
        size_t got = 0;
        while (got < sizeof(rbuf)) {
            ssize_t n = read(sfd, rbuf + got, sizeof(rbuf) - got);
            if (n < 0) {
                if (errno == EINTR) continue;
                perror("read seq");
                close(sfd);
                return 19;
            }
            if (n == 0) {
                fprintf(stderr, "unexpected EOF in seq read\n");
                close(sfd);
                return 20;
            }
            got += (size_t)n;
        }
        if (memcmp(rbuf, wbuf, sizeof(wbuf)) != 0) {
            fprintf(stderr, "seq verify mismatch at chunk %ld\n", c);
            close(sfd);
            return 21;
        }
    }
    close(sfd);
    uint64_t t1 = now_ns();

    uint64_t dt_seq_rw = t1 - t0;
    if (dt_seq_rw == 0) dt_seq_rw = 1;
    double total_io_mib = (2.0 * (double)seq_bytes_total) / (1024.0 * 1024.0);
    double seq_rw_mibs = total_io_mib / ((double)dt_seq_rw / 1e9);

    printf("vol_lock_write_unlock_us=%.4f\n", ((double)dt_lock / 1000.0) / (double)lock_iters);
    printf("vol_lock_write_fsync_us=%.4f\n", ((double)dt_lock_fs / 1000.0) / (double)lock_fsync_iters);
    printf("vol_tree_files=%ld\n", created);
    printf("vol_create_tree_ms=%.4f\n", (double)dt_tree / 1e6);
    printf("vol_seq_rw_mibs=%.3f\n", seq_rw_mibs);
    printf("vol_seq_write_ms=%.4f\n", (double)(t_mid - t0) / 1e6);
    printf("vol_seq_read_ms=%.4f\n", (double)(t1 - t_mid) / 1e6);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: storage_workload <evict|coldstart|rootfs|volume> ...\n");
        return 2;
    }
    if (strcmp(argv[1], "evict") == 0 && argc == 3) {
        return cmd_evict(argv[2]);
    }
    if (strcmp(argv[1], "coldstart") == 0 && argc == 3) {
        return cmd_coldstart(argv[2]);
    }
    if (strcmp(argv[1], "rootfs") == 0 && argc == 7) {
        return cmd_rootfs(
            argv[2],
            argv[3],
            strtol(argv[4], NULL, 10),
            strtol(argv[5], NULL, 10),
            strtol(argv[6], NULL, 10)
        );
    }
    if (strcmp(argv[1], "volume") == 0 && argc == 8) {
        return cmd_volume(
            argv[2],
            strtol(argv[3], NULL, 10),
            strtol(argv[4], NULL, 10),
            strtol(argv[5], NULL, 10),
            strtol(argv[6], NULL, 10),
            strtol(argv[7], NULL, 10)
        );
    }
    fprintf(stderr, "invalid arguments for mode '%s' (argc=%d)\n", argv[1], argc);
    return 2;
}
"#;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "rvisor-storage-runsc-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create fresh temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// RAII child guard ensuring no spawned child process leaks on panic or timeout.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child.as_mut().expect("child present")
    }

    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

#[derive(Clone, Debug)]
struct CompiledWorkload {
    bin_path: PathBuf,
    compiler: String,
    size_bytes: u64,
}

fn compile_workload(
    tmp_dir: &Path,
    allow_dynamic_fallback: bool,
) -> Result<CompiledWorkload, String> {
    let src_path = tmp_dir.join("storage_workload.c");
    let out_bin = tmp_dir.join("rvisor_storage_workload");
    fs::write(&src_path, STORAGE_WORKLOAD_C)
        .map_err(|e| format!("failed to write C workload source: {e}"))?;

    let mut errors = Vec::new();
    for cc in ["musl-gcc", "gcc", "cc", "clang"] {
        let output = Command::new(cc)
            .args(["-O2", "-static", "-Wall", "-Wextra", "-o"])
            .arg(&out_bin)
            .arg(&src_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        match output {
            Ok(out) if out.status.success() && out_bin.is_file() => {
                let canon = fs::canonicalize(&out_bin).unwrap_or(out_bin);
                let size_bytes = fs::metadata(&canon).map(|m| m.len()).unwrap_or(0);
                return Ok(CompiledWorkload {
                    bin_path: canon,
                    compiler: format!("{cc} (-static)"),
                    size_bytes,
                });
            }
            Ok(out) => {
                errors.push(format!(
                    "{cc} (-static): rc={:?} stderr={}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Err(e) => {
                errors.push(format!("{cc} (-static): {e}"));
            }
        }
    }

    if allow_dynamic_fallback {
        for cc in ["gcc", "cc", "clang"] {
            let output = Command::new(cc)
                .args(["-O2", "-Wall", "-Wextra", "-o"])
                .arg(&out_bin)
                .arg(&src_path)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output();
            match output {
                Ok(out) if out.status.success() && out_bin.is_file() => {
                    let canon = fs::canonicalize(&out_bin).unwrap_or(out_bin);
                    let size_bytes = fs::metadata(&canon).map(|m| m.len()).unwrap_or(0);
                    return Ok(CompiledWorkload {
                        bin_path: canon,
                        compiler: format!("{cc} (dynamic fallback)"),
                        size_bytes,
                    });
                }
                Ok(out) => {
                    errors.push(format!(
                        "{cc} (dynamic): rc={:?} stderr={}",
                        out.status.code(),
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                Err(e) => {
                    errors.push(format!("{cc} (dynamic): {e}"));
                }
            }
        }
    }

    Err(format!(
        "failed to compile C workload ({})",
        errors.join("; ")
    ))
}

fn run_cmd_capture(mut cmd: Command, timeout: Duration) -> Result<(String, Duration), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut guard = ChildGuard::new(child);

    let mut stdout_pipe = guard.child_mut().stdout.take();
    let mut stderr_pipe = guard.child_mut().stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let mut polls = 0u32;
    let status = loop {
        match guard.child_mut().try_wait() {
            Ok(Some(st)) => {
                guard.disarm();
                break st;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    drop(guard);
                    // Detach reader threads instead of joining so a leaked grandchild holding
                    // pipe write FDs cannot block the timeout path.
                    drop(out_handle);
                    drop(err_handle);
                    return Err(format!("command timed out after {timeout:?}"));
                }
                polls = polls.saturating_add(1);
                if polls <= 20 {
                    std::thread::yield_now();
                } else if polls <= 60 {
                    std::thread::sleep(Duration::from_micros(50));
                } else if polls <= 100 {
                    std::thread::sleep(Duration::from_micros(250));
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Err(e) => {
                drop(guard);
                drop(out_handle);
                drop(err_handle);
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "exited with {status}: {}",
            String::from_utf8_lossy(&stderr_bytes).trim()
        ));
    }
    Ok((String::from_utf8_lossy(&stdout_bytes).into_owned(), elapsed))
}

fn parse_kv_map(stdout: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in stdout.lines() {
        if let Some((k, v)) = line.trim().split_once('=') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

fn kv_f64(map: &BTreeMap<String, String>, key: &str) -> Result<f64, String> {
    let raw = map
        .get(key)
        .ok_or_else(|| format!("missing key `{key}` in workload output"))?;
    raw.parse::<f64>()
        .map_err(|e| format!("invalid f64 for `{key}` (`{raw}`): {e}"))
}

fn kv_usize(map: &BTreeMap<String, String>, key: &str) -> Result<usize, String> {
    let raw = map
        .get(key)
        .ok_or_else(|| format!("missing key `{key}` in workload output"))?;
    raw.parse::<usize>()
        .map_err(|e| format!("invalid usize for `{key}` (`{raw}`): {e}"))
}

fn kv_u64(map: &BTreeMap<String, String>, key: &str) -> Result<u64, String> {
    let raw = map
        .get(key)
        .ok_or_else(|| format!("missing key `{key}` in workload output"))?;
    raw.parse::<u64>()
        .map_err(|e| format!("invalid u64 for `{key}` (`{raw}`): {e}"))
}

fn expected_rootfs_rand_xor(payload: &[u8], rand_ops: usize) -> u64 {
    let num_pages = payload.len() / 4096;
    let mut rng: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut rand_xor: u64 = 0;
    for _ in 0..rand_ops {
        rng = rng
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let page_idx = ((rng >> 32) as usize) % num_pages;
        rand_xor ^= u64::from(payload[page_idx * 4096]);
    }
    rand_xor
}

fn xor_checksum_le64(data: &[u8]) -> u64 {
    let mut acc = 0u64;
    let (chunks, rem) = data.as_chunks::<8>();
    for chunk in chunks {
        acc ^= u64::from_le_bytes(*chunk);
    }
    if !rem.is_empty() {
        let mut arr = [0u8; 8];
        arr[..rem.len()].copy_from_slice(rem);
        acc ^= u64::from_le_bytes(arr);
    }
    acc
}

fn build_deterministic_payload(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let mut state = 0x243f_6a88_85a3_08d3u64;
    let (chunks, tail) = buf.as_chunks_mut::<8>();
    for (idx, chunk) in chunks.iter_mut().enumerate() {
        if idx % 16 < 3 {
            // Structured ELF/table-like words.
            *chunk = ((idx as u64).wrapping_mul(0x0001_0001_0001_0001)).to_le_bytes();
        } else {
            // SplitMix64 stream.
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            *chunk = z.to_le_bytes();
        }
    }
    for (i, byte) in tail.iter_mut().enumerate() {
        *byte = (i as u8).wrapping_mul(37);
    }
    buf
}

fn materialize_image_node(
    reader: &ImageReader,
    store: &LocalDirStore,
    ino: ImageInodeId,
    dest_path: &Path,
) -> Result<(), String> {
    let meta = reader
        .getattr(ino)
        .map_err(|e| format!("getattr({ino:?}): {e}"))?;
    match meta.kind {
        InodeKind::Directory => {
            fs::create_dir_all(dest_path)
                .map_err(|e| format!("create_dir_all({}): {e}", dest_path.display()))?;
            let entries = reader
                .readdir(ino)
                .map_err(|e| format!("readdir({ino:?}): {e}"))?;
            for entry in entries {
                let name = entry
                    .name_str()
                    .ok_or_else(|| "non-UTF-8 entry name in test image".to_owned())?;
                materialize_image_node(reader, store, entry.inode, &dest_path.join(name))?;
            }
        }
        InodeKind::Regular => {
            let bytes = reader
                .read_file(store, ino)
                .map_err(|e| format!("read_file({ino:?}): {e}"))?;
            let mut file = File::create(dest_path)
                .map_err(|e| format!("create({}): {e}", dest_path.display()))?;
            file.write_all(&bytes)
                .map_err(|e| format!("write({}): {e}", dest_path.display()))?;
            file.sync_all()
                .map_err(|e| format!("sync_all({}): {e}", dest_path.display()))?;
        }
        other => {
            return Err(format!("unexpected inode kind in fixture: {other:?}"));
        }
    }
    Ok(())
}

struct ImageFixture {
    rootfs_dir: PathBuf,
    coldstart_payload_path: PathBuf,
    payload_bytes: usize,
    payload_xor: u64,
    expected_rand_xor: u64,
    nested_files: usize,
    nested_bytes: u64,
    image_id_hex: String,
    inode_count: usize,
    blob_ref_count: usize,
    ingest_ms: f64,
    materialize_ms: f64,
}

/// Build a source tree, ingest it through `rvisor_blob::LocalDirStore` + `rvisor_image::ingest_dir`
/// into an `RVIM` image, then materialize both the rootfs tree and cold-start payload file back out
/// via `rvisor_image::ImageReader`.
fn prepare_rvim_fixture(
    base_dir: &Path,
    payload_bytes: usize,
    etc_dirs: usize,
    files_per_dir: usize,
    rootfs_rand_ops: usize,
) -> Result<ImageFixture, String> {
    let src_dir = base_dir.join("rvim_src");
    let store_dir = base_dir.join("blob_store");
    let rootfs_dir = base_dir.join("rootfs_tree");
    fs::create_dir_all(src_dir.join("usr/lib"))
        .map_err(|e| format!("mkdir usr/lib failed: {e}"))?;

    let payload = build_deterministic_payload(payload_bytes);
    let payload_xor = xor_checksum_le64(&payload);
    let expected_rand_xor = expected_rootfs_rand_xor(&payload, rootfs_rand_ops);
    fs::write(src_dir.join("usr/lib/payload.bin"), &payload)
        .map_err(|e| format!("write src payload failed: {e}"))?;

    let mut nested_bytes = 0u64;
    for d in 0..etc_dirs {
        let sub = src_dir.join("etc").join(format!("d{d:02}"));
        fs::create_dir_all(&sub).map_err(|e| format!("mkdir etc sub failed: {e}"))?;
        for f in 0..files_per_dir {
            let file_len = 512 + ((d * files_per_dir + f) % 7) * 512;
            nested_bytes += file_len as u64;
            let mut data = vec![0u8; file_len];
            for (i, b) in data.iter_mut().enumerate() {
                *b = ((d * 31 + f * 17 + i) & 0xff) as u8;
            }
            fs::write(sub.join(format!("f{f:02}.dat")), &data)
                .map_err(|e| format!("write nested file failed: {e}"))?;
        }
    }

    let store = LocalDirStore::open(&store_dir).map_err(|e| format!("open LocalDirStore: {e}"))?;
    let t_ingest = Instant::now();
    let ingest = ingest_dir(
        &store,
        &src_dir,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .map_err(|e| format!("ingest_dir failed: {e}"))?;
    let ingest_ms = t_ingest.elapsed().as_secs_f64() * 1000.0;

    let t_mat = Instant::now();
    let reader =
        ImageReader::load(&store, &ingest.image_id).map_err(|e| format!("ImageReader: {e}"))?;
    materialize_image_node(&reader, &store, reader.root_inode(), &rootfs_dir)?;

    // Also materialize the cold-start payload file directly from ImageReader + LocalDirStore.
    let payload_ino = reader
        .resolve_path("/usr/lib/payload.bin")
        .map_err(|e| format!("resolve_path payload: {e}"))?
        .ok_or_else(|| "payload missing from ingested RVIM image".to_owned())?;
    let read_back = reader
        .read_file(&store, payload_ino)
        .map_err(|e| format!("read_file payload: {e}"))?;
    if read_back.len() != payload_bytes || xor_checksum_le64(&read_back) != payload_xor {
        return Err("RVIM round-trip payload verification failed".to_owned());
    }

    let coldstart_payload_path = base_dir.join("coldstart_payload.bin");
    {
        let mut f = File::create(&coldstart_payload_path)
            .map_err(|e| format!("create coldstart payload: {e}"))?;
        f.write_all(&read_back)
            .map_err(|e| format!("write coldstart payload: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("sync coldstart payload: {e}"))?;
    }
    let materialize_ms = t_mat.elapsed().as_secs_f64() * 1000.0;

    // Remove staging src_dir so only materialized rootfs + store remain.
    let _ = fs::remove_dir_all(&src_dir);

    Ok(ImageFixture {
        rootfs_dir,
        coldstart_payload_path,
        payload_bytes,
        payload_xor,
        expected_rand_xor,
        nested_files: etc_dirs * files_per_dir,
        nested_bytes,
        image_id_hex: hex_encode(&ingest.image_id.digest),
        inode_count: reader.inode_count(),
        blob_ref_count: reader.refs().len(),
        ingest_ms,
        materialize_ms,
    })
}

#[derive(Clone, Debug)]
struct BenchParams {
    runs: usize,
    payload_bytes: usize,
    etc_dirs: usize,
    etc_files_per_dir: usize,
    rootfs_rand_ops: usize,
    rootfs_small_writes: usize,
    rootfs_small_fsyncs: usize,
    vol_lock_iters: usize,
    vol_lock_fsync_iters: usize,
    vol_tree_dirs: usize,
    vol_tree_files_per_dir: usize,
    vol_seq_bytes: usize,
    coldstart_iters: usize,
}

impl BenchParams {
    #[cfg(not(debug_assertions))]
    fn release_full() -> Self {
        Self {
            runs: 3,
            payload_bytes: 4 * 1024 * 1024,
            etc_dirs: 10,
            etc_files_per_dir: 20,
            rootfs_rand_ops: 1_000,
            rootfs_small_writes: 200,
            rootfs_small_fsyncs: 50,
            vol_lock_iters: 200,
            vol_lock_fsync_iters: 50,
            vol_tree_dirs: 20,
            vol_tree_files_per_dir: 25,
            vol_seq_bytes: 4 * 1024 * 1024,
            coldstart_iters: 10,
        }
    }

    #[cfg(debug_assertions)]
    fn debug_fast() -> Self {
        Self {
            runs: 1,
            payload_bytes: 256 * 1024,
            etc_dirs: 4,
            etc_files_per_dir: 5,
            rootfs_rand_ops: 64,
            rootfs_small_writes: 16,
            rootfs_small_fsyncs: 4,
            vol_lock_iters: 20,
            vol_lock_fsync_iters: 4,
            vol_tree_dirs: 4,
            vol_tree_files_per_dir: 5,
            vol_seq_bytes: 256 * 1024,
            coldstart_iters: 2,
        }
    }

    fn smoke() -> Self {
        Self {
            runs: 1,
            payload_bytes: 128 * 1024,
            etc_dirs: 2,
            etc_files_per_dir: 5,
            rootfs_rand_ops: 32,
            rootfs_small_writes: 8,
            rootfs_small_fsyncs: 2,
            vol_lock_iters: 10,
            vol_lock_fsync_iters: 2,
            vol_tree_dirs: 2,
            vol_tree_files_per_dir: 5,
            vol_seq_bytes: 128 * 1024,
            coldstart_iters: 2,
        }
    }
}

#[derive(Clone, Debug)]
struct RunSample {
    rootfs_seq_read_mibs: f64,
    rootfs_seq_read_ms: f64,
    rootfs_rand_read_us: f64,
    rootfs_walk_ms: f64,
    rootfs_small_write_us: f64,
    rootfs_small_fsync_us: f64,
    vol_lock_write_unlock_us: f64,
    vol_lock_write_fsync_us: f64,
    vol_create_tree_ms: f64,
    vol_seq_rw_mibs: f64,
    coldstart_cold_wall_ms: f64,
    coldstart_cold_read_ms: f64,
    coldstart_warm_wall_ms: f64,
    coldstart_warm_read_ms: f64,
}

#[derive(Clone, Copy, Debug)]
enum WorkloadKind {
    Rootfs,
    Volume,
    Coldstart,
}

#[derive(Clone, Debug)]
enum RunnerKind {
    Native,
    Runsc {
        bin: PathBuf,
        root_dir: PathBuf,
        platform: String,
    },
    RvisorWarden {
        bin: PathBuf,
        extra_args: Vec<String>,
    },
}

impl RunnerKind {
    fn build_command(
        &self,
        workload_kind: WorkloadKind,
        workload_bin: &Path,
        mount_dir: Option<&Path>,
        args: &[String],
    ) -> Command {
        match self {
            Self::Native => {
                let mut cmd = Command::new(workload_bin);
                cmd.args(args);
                cmd
            }
            Self::Runsc {
                bin,
                root_dir,
                platform,
            } => {
                let mut cmd = Command::new(bin);
                cmd.arg(format!("--root={}", root_dir.display()))
                    .arg(format!("--platform={platform}"))
                    .arg("--rootless")
                    .arg("--ignore-cgroups")
                    .arg("--network=none");
                match workload_kind {
                    WorkloadKind::Rootfs => {
                        // Disable runsc do's in-memory tmpfs overlay so small-file writes and
                        // fsyncs persist through gVisor directfs (`cache=fscache`) to the exact
                        // same host ext4 backing filesystem as native Linux.
                        cmd.arg("--overlay2=none")
                            .arg("do")
                            .arg("-quiet")
                            .arg("-force-overlay=false");
                    }
                    WorkloadKind::Volume => {
                        // Mount the volume directory with gVisor's shared-volume mount semantics
                        // (`cache=remote_revalidating,directfs`, no overlay).
                        cmd.arg("--overlay2=none")
                            .arg("do")
                            .arg("-quiet")
                            .arg("-force-overlay=false");
                        if let Some(vol) = mount_dir {
                            cmd.arg(format!("-volume={}", vol.display()));
                        }
                    }
                    WorkloadKind::Coldstart => {
                        // Standard rootless `runsc do` matching `rvisor-bench runtime` & `e2e/run_e2e.py`.
                        cmd.arg("do").arg("-quiet");
                    }
                }
                cmd.arg(workload_bin).args(args);
                cmd
            }
            Self::RvisorWarden { bin, extra_args } => {
                let mut cmd = Command::new(bin);
                cmd.args(extra_args).arg("--run").arg(workload_bin);
                if !args.is_empty() {
                    cmd.arg("--").args(args);
                }
                cmd
            }
        }
    }
}

fn median_f64(values: &[f64]) -> f64 {
    assert!(!values.is_empty());
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

fn min_max_median(values: &[f64]) -> (f64, f64, f64) {
    assert!(!values.is_empty());
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let min = sorted[0];
    let max = sorted[sorted.len() - 1];
    let med = median_f64(&sorted);
    (med, min, max)
}

fn execute_one_run(
    runner: &RunnerKind,
    workload_bin: &Path,
    fixture: &ImageFixture,
    scratch_root: &Path,
    params: &BenchParams,
) -> Result<RunSample, String> {
    let run_rootfs_rw = scratch_root.join("rootfs_rw");
    let run_vol_dir = scratch_root.join("vol");
    fs::create_dir_all(&run_rootfs_rw).map_err(|e| format!("mkdir rootfs_rw: {e}"))?;
    fs::create_dir_all(&run_vol_dir).map_err(|e| format!("mkdir vol: {e}"))?;

    // Warm the rootfs payload file into host page cache before Workload 1 so all 3 runs measure
    // steady-state rootfs I/O consistently (Workload 3 measures cold vs warm cache explicitly).
    let rootfs_payload_path = fixture.rootfs_dir.join("usr/lib/payload.bin");
    let _ = run_cmd_capture(
        RunnerKind::Native.build_command(
            WorkloadKind::Coldstart,
            workload_bin,
            None,
            &[
                "coldstart".to_owned(),
                rootfs_payload_path.display().to_string(),
            ],
        ),
        Duration::from_secs(30),
    )?;

    // --- Workload 1: Image rootfs ---
    let rootfs_args = vec![
        "rootfs".to_owned(),
        fixture.rootfs_dir.display().to_string(),
        run_rootfs_rw.display().to_string(),
        params.rootfs_rand_ops.to_string(),
        params.rootfs_small_writes.to_string(),
        params.rootfs_small_fsyncs.to_string(),
    ];
    let (rootfs_out, _) = run_cmd_capture(
        runner.build_command(WorkloadKind::Rootfs, workload_bin, None, &rootfs_args),
        Duration::from_secs(120),
    )?;
    let rmap = parse_kv_map(&rootfs_out);
    let got_bytes = kv_usize(&rmap, "rootfs_payload_bytes")?;
    if got_bytes != fixture.payload_bytes {
        return Err(format!(
            "rootfs payload bytes mismatch: got {got_bytes}, expected {}",
            fixture.payload_bytes
        ));
    }
    let expected_xor_hex = format!("{:016x}", fixture.payload_xor);
    if rmap.get("rootfs_payload_xor").map(String::as_str) != Some(expected_xor_hex.as_str()) {
        return Err(format!(
            "rootfs payload checksum mismatch: got {:?}, expected {}",
            rmap.get("rootfs_payload_xor"),
            expected_xor_hex
        ));
    }
    let got_rand_xor = kv_u64(&rmap, "rootfs_rand_xor")?;
    if got_rand_xor != fixture.expected_rand_xor {
        return Err(format!(
            "rootfs rand_xor mismatch: got {got_rand_xor}, expected {}",
            fixture.expected_rand_xor
        ));
    }
    let got_walk_files = kv_usize(&rmap, "rootfs_walk_files")?;
    if got_walk_files != fixture.nested_files {
        return Err(format!(
            "rootfs walk file count mismatch: got {got_walk_files}, expected {}",
            fixture.nested_files
        ));
    }
    let got_walk_bytes = kv_u64(&rmap, "rootfs_walk_bytes")?;
    if got_walk_bytes != fixture.nested_bytes {
        return Err(format!(
            "rootfs walk bytes mismatch: got {got_walk_bytes}, expected {}",
            fixture.nested_bytes
        ));
    }

    // --- Workload 2: Shared volume ---
    let vol_args = vec![
        "volume".to_owned(),
        run_vol_dir.display().to_string(),
        params.vol_lock_iters.to_string(),
        params.vol_lock_fsync_iters.to_string(),
        params.vol_tree_dirs.to_string(),
        params.vol_tree_files_per_dir.to_string(),
        params.vol_seq_bytes.to_string(),
    ];
    let (vol_out, _) = run_cmd_capture(
        runner.build_command(
            WorkloadKind::Volume,
            workload_bin,
            Some(&run_vol_dir),
            &vol_args,
        ),
        Duration::from_secs(120),
    )?;
    let vmap = parse_kv_map(&vol_out);
    let got_tree_files = kv_usize(&vmap, "vol_tree_files")?;
    let expected_tree_files = params.vol_tree_dirs * params.vol_tree_files_per_dir;
    if got_tree_files != expected_tree_files {
        return Err(format!(
            "volume tree file count mismatch: got {got_tree_files}, expected {expected_tree_files}"
        ));
    }

    // --- Workload 3: Cold start from blobs (cold vs warm host page cache) ---
    let payload_arg = fixture.coldstart_payload_path.display().to_string();
    let cs_args = vec!["coldstart".to_owned(), payload_arg.clone()];
    let evict_args = vec!["evict".to_owned(), payload_arg];

    // Warmup one invocation of the runner itself so the runner binary is hot in cache while only
    // the backing payload file switches between cold (`POSIX_FADV_DONTNEED`) and warm page cache.
    let _ = run_cmd_capture(
        runner.build_command(WorkloadKind::Coldstart, workload_bin, None, &cs_args),
        Duration::from_secs(60),
    )?;

    let mut cold_walls = Vec::with_capacity(params.coldstart_iters);
    let mut cold_reads = Vec::with_capacity(params.coldstart_iters);
    for _ in 0..params.coldstart_iters {
        let _ = run_cmd_capture(
            RunnerKind::Native.build_command(
                WorkloadKind::Coldstart,
                workload_bin,
                None,
                &evict_args,
            ),
            Duration::from_secs(15),
        )?;
        let (out, wall) = run_cmd_capture(
            runner.build_command(WorkloadKind::Coldstart, workload_bin, None, &cs_args),
            Duration::from_secs(60),
        )?;
        let cmap = parse_kv_map(&out);
        if kv_usize(&cmap, "coldstart_bytes")? != fixture.payload_bytes
            || cmap.get("coldstart_checksum").map(String::as_str) != Some(expected_xor_hex.as_str())
        {
            return Err(format!(
                "coldstart (cold) verification failed: output={}",
                out.trim()
            ));
        }
        cold_walls.push(wall.as_secs_f64() * 1000.0);
        cold_reads.push(kv_f64(&cmap, "coldstart_read_ms")?);
    }

    let mut warm_walls = Vec::with_capacity(params.coldstart_iters);
    let mut warm_reads = Vec::with_capacity(params.coldstart_iters);
    for _ in 0..params.coldstart_iters {
        // Pre-read payload natively so host page cache is warm before every timed iteration.
        let _ = run_cmd_capture(
            RunnerKind::Native.build_command(WorkloadKind::Coldstart, workload_bin, None, &cs_args),
            Duration::from_secs(15),
        )?;
        let (out, wall) = run_cmd_capture(
            runner.build_command(WorkloadKind::Coldstart, workload_bin, None, &cs_args),
            Duration::from_secs(60),
        )?;
        let cmap = parse_kv_map(&out);
        if kv_usize(&cmap, "coldstart_bytes")? != fixture.payload_bytes
            || cmap.get("coldstart_checksum").map(String::as_str) != Some(expected_xor_hex.as_str())
        {
            return Err(format!(
                "coldstart (warm) verification failed: output={}",
                out.trim()
            ));
        }
        warm_walls.push(wall.as_secs_f64() * 1000.0);
        warm_reads.push(kv_f64(&cmap, "coldstart_read_ms")?);
    }

    Ok(RunSample {
        rootfs_seq_read_mibs: kv_f64(&rmap, "rootfs_seq_read_mibs")?,
        rootfs_seq_read_ms: kv_f64(&rmap, "rootfs_seq_read_ms")?,
        rootfs_rand_read_us: kv_f64(&rmap, "rootfs_rand_read_us")?,
        rootfs_walk_ms: kv_f64(&rmap, "rootfs_walk_ms")?,
        rootfs_small_write_us: kv_f64(&rmap, "rootfs_small_write_us")?,
        rootfs_small_fsync_us: kv_f64(&rmap, "rootfs_small_fsync_us")?,
        vol_lock_write_unlock_us: kv_f64(&vmap, "vol_lock_write_unlock_us")?,
        vol_lock_write_fsync_us: kv_f64(&vmap, "vol_lock_write_fsync_us")?,
        vol_create_tree_ms: kv_f64(&vmap, "vol_create_tree_ms")?,
        vol_seq_rw_mibs: kv_f64(&vmap, "vol_seq_rw_mibs")?,
        coldstart_cold_wall_ms: median_f64(&cold_walls),
        coldstart_cold_read_ms: median_f64(&cold_reads),
        coldstart_warm_wall_ms: median_f64(&warm_walls),
        coldstart_warm_read_ms: median_f64(&warm_reads),
    })
}

fn resolve_runsc_bin() -> Option<PathBuf> {
    if env::var("RVISOR_SKIP_RUNSC")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return None;
    }
    if let Ok(explicit) = env::var("RVISOR_RUNSC_BIN") {
        let p = PathBuf::from(explicit);
        return p.is_file().then_some(p);
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("runsc");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let default = PathBuf::from("/usr/local/bin/runsc");
    default.is_file().then_some(default)
}

fn probe_runsc_version(runsc_bin: &Path) -> Option<String> {
    let out = Command::new(runsc_bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?.trim();
    if first.is_empty() {
        return None;
    }
    Some(
        first
            .strip_prefix("runsc version ")
            .unwrap_or(first)
            .to_owned(),
    )
}

fn resolve_warden_runner() -> Option<RunnerKind> {
    let raw = env::var("RVISOR_WARDEN_BIN").ok()?;
    let bin = PathBuf::from(raw.trim());
    if !bin.is_file() {
        return None;
    }
    let extra_args = env::var("RVISOR_WARDEN_EXTRA_ARGS")
        .ok()
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    Some(RunnerKind::RvisorWarden { bin, extra_args })
}

enum ColumnResult {
    Measured { runs: Vec<RunSample> },
    Empty { reason: String },
}

struct MetricSpec {
    label: &'static str,
    unit: &'static str,
    higher_is_better: bool,
    decimals: usize,
    extract: fn(&RunSample) -> f64,
}

const METRICS: &[MetricSpec] = &[
    MetricSpec {
        label: "rootfs_seq_read_mibs (4 MiB, 64 KiB chunks)",
        unit: "MiB/s",
        higher_is_better: true,
        decimals: 1,
        extract: |s| s.rootfs_seq_read_mibs,
    },
    MetricSpec {
        label: "rootfs_seq_read_ms (4 MiB total)",
        unit: "ms",
        higher_is_better: false,
        decimals: 3,
        extract: |s| s.rootfs_seq_read_ms,
    },
    MetricSpec {
        label: "rootfs_rand_read_us (1000 x 4 KiB pread)",
        unit: "us/op",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.rootfs_rand_read_us,
    },
    MetricSpec {
        label: "rootfs_walk_ms (200 nested files lstat)",
        unit: "ms",
        higher_is_better: false,
        decimals: 3,
        extract: |s| s.rootfs_walk_ms,
    },
    MetricSpec {
        label: "rootfs_small_write_us (200 x 4 KiB create+write)",
        unit: "us/file",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.rootfs_small_write_us,
    },
    MetricSpec {
        label: "rootfs_small_fsync_us (50 x 4 KiB write+fsync)",
        unit: "us/file",
        higher_is_better: false,
        decimals: 1,
        extract: |s| s.rootfs_small_fsync_us,
    },
    MetricSpec {
        label: "vol_lock_write_unlock_us (200 x fcntl+pwrite)",
        unit: "us/txn",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.vol_lock_write_unlock_us,
    },
    MetricSpec {
        label: "vol_lock_write_fsync_us (50 x fcntl+pwrite+fdatasync)",
        unit: "us/txn",
        higher_is_better: false,
        decimals: 1,
        extract: |s| s.vol_lock_write_fsync_us,
    },
    MetricSpec {
        label: "vol_create_tree_ms (500 x 1 KiB across 20 dirs)",
        unit: "ms",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.vol_create_tree_ms,
    },
    MetricSpec {
        label: "vol_seq_rw_mibs (4 MiB write + 4 MiB verified read)",
        unit: "MiB/s",
        higher_is_better: true,
        decimals: 1,
        extract: |s| s.vol_seq_rw_mibs,
    },
    MetricSpec {
        label: "coldstart_cold_wall_ms (evicted cache, spawn+4 MiB+exit)",
        unit: "ms",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.coldstart_cold_wall_ms,
    },
    MetricSpec {
        label: "coldstart_cold_read_ms (evicted cache, in-guest 4 MiB read)",
        unit: "ms",
        higher_is_better: false,
        decimals: 3,
        extract: |s| s.coldstart_cold_read_ms,
    },
    MetricSpec {
        label: "coldstart_warm_wall_ms (warm cache, spawn+4 MiB+exit)",
        unit: "ms",
        higher_is_better: false,
        decimals: 2,
        extract: |s| s.coldstart_warm_wall_ms,
    },
    MetricSpec {
        label: "coldstart_warm_read_ms (warm cache, in-guest 4 MiB read)",
        unit: "ms",
        higher_is_better: false,
        decimals: 3,
        extract: |s| s.coldstart_warm_read_ms,
    },
];

fn fmt_cell(runs: &[RunSample], spec: &MetricSpec) -> (String, f64) {
    let vals: Vec<f64> = runs.iter().map(spec.extract).collect();
    let (med, min, max) = min_max_median(&vals);
    let d = spec.decimals;
    let text = if runs.len() > 1 {
        format!("{med:.d$} {} [{min:.d$} .. {max:.d$}]", spec.unit)
    } else {
        format!("{med:.d$} {}", spec.unit)
    };
    (text, med)
}

fn print_run_line(runner_name: &str, run_idx: usize, total_runs: usize, s: &RunSample) {
    println!(
        "  [{runner_name:<6} run {run_idx}/{total_runs}] \
         rootfs(seq={:.1}MiB/s/{:.3}ms, rand={:.2}us, walk={:.3}ms, sw={:.2}us, fsync={:.1}us) | \
         vol(lock={:.2}us, lock_fsync={:.1}us, tree={:.2}ms, seq_rw={:.1}MiB/s) | \
         coldstart(cold={:.2}ms[read={:.3}ms], warm={:.2}ms[read={:.3}ms])",
        s.rootfs_seq_read_mibs,
        s.rootfs_seq_read_ms,
        s.rootfs_rand_read_us,
        s.rootfs_walk_ms,
        s.rootfs_small_write_us,
        s.rootfs_small_fsync_us,
        s.vol_lock_write_unlock_us,
        s.vol_lock_write_fsync_us,
        s.vol_create_tree_ms,
        s.vol_seq_rw_mibs,
        s.coldstart_cold_wall_ms,
        s.coldstart_cold_read_ms,
        s.coldstart_warm_wall_ms,
        s.coldstart_warm_read_ms,
    );
}

#[test]
fn storage_workload_binary_compiles_and_smoke_passes_native() {
    if !cfg!(target_os = "linux") {
        eprintln!(
            "skipping Linux static ELF storage workload smoke test on {}",
            env::consts::OS
        );
        return;
    }

    let tmp = TempDir::new("smoke");
    let compiled = compile_workload(tmp.path(), true).expect("compile C workload");
    assert!(compiled.size_bytes > 0, "compiled binary must be non-empty");

    let params = BenchParams::smoke();
    let fixture = prepare_rvim_fixture(
        tmp.path(),
        params.payload_bytes,
        params.etc_dirs,
        params.etc_files_per_dir,
        params.rootfs_rand_ops,
    )
    .expect("prepare RVIM fixture");

    let run_dir = tmp.path().join("run_native_smoke");
    fs::create_dir_all(&run_dir).expect("create run dir");
    let sample = execute_one_run(
        &RunnerKind::Native,
        &compiled.bin_path,
        &fixture,
        &run_dir,
        &params,
    )
    .expect("native storage workload smoke execution");

    assert!(sample.rootfs_seq_read_mibs > 0.0 && sample.rootfs_seq_read_mibs.is_finite());
    assert!(sample.rootfs_rand_read_us > 0.0 && sample.rootfs_rand_read_us.is_finite());
    assert!(sample.rootfs_walk_ms > 0.0 && sample.rootfs_walk_ms.is_finite());
    assert!(sample.rootfs_small_write_us > 0.0 && sample.rootfs_small_write_us.is_finite());
    assert!(sample.rootfs_small_fsync_us > 0.0 && sample.rootfs_small_fsync_us.is_finite());
    assert!(sample.vol_lock_write_unlock_us > 0.0 && sample.vol_lock_write_unlock_us.is_finite());
    assert!(sample.vol_lock_write_fsync_us > 0.0 && sample.vol_lock_write_fsync_us.is_finite());
    assert!(sample.vol_create_tree_ms > 0.0 && sample.vol_create_tree_ms.is_finite());
    assert!(sample.vol_seq_rw_mibs > 0.0 && sample.vol_seq_rw_mibs.is_finite());
    assert!(sample.coldstart_cold_wall_ms > 0.0 && sample.coldstart_cold_wall_ms.is_finite());
    assert!(sample.coldstart_warm_wall_ms > 0.0 && sample.coldstart_warm_wall_ms.is_finite());
}

#[test]
#[ignore = "benchmark: run with cargo test --release -p rvisor-image --test storage_runsc_bench -- --ignored --nocapture --test-threads=1"]
fn bench_storage_runsc_3col() {
    if !cfg!(target_os = "linux") {
        println!(
            "skipping Linux storage 3-column benchmark on {}",
            env::consts::OS
        );
        return;
    }

    #[cfg(debug_assertions)]
    let params = BenchParams::debug_fast();
    #[cfg(not(debug_assertions))]
    let params = BenchParams::release_full();

    let tmp = TempDir::new("bench3col");
    let compiled = compile_workload(tmp.path(), false).expect("compile static C workload");
    let fixture = prepare_rvim_fixture(
        tmp.path(),
        params.payload_bytes,
        params.etc_dirs,
        params.etc_files_per_dir,
        params.rootfs_rand_ops,
    )
    .expect("prepare RVIM fixture");

    let runsc_platform = env::var("RVISOR_RUNSC_PLATFORM").unwrap_or_else(|_| "systrap".to_owned());
    let runsc_bin = resolve_runsc_bin();
    let runsc_version = runsc_bin.as_deref().and_then(probe_runsc_version);

    let profile = if cfg!(debug_assertions) {
        "debug (scaled)"
    } else {
        "release (full)"
    };
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);

    println!("=== rvisor Storage Guest Workload 3-Column Benchmark (native | runsc | rvisor) ===");
    println!(
        "host: {}/{} ({cpus} logical CPUs) | profile: {profile} | runs: {}",
        env::consts::OS,
        env::consts::ARCH,
        params.runs
    );
    println!(
        "workload binary: static ELF via `{}` ({} bytes)",
        compiled.compiler, compiled.size_bytes
    );
    println!(
        "RVIM fixture: image_id={}.. ({} inodes, {} data blobs, payload={} B, nested_files={}, ingest={:.2} ms, materialize={:.2} ms)",
        &fixture.image_id_hex[..16],
        fixture.inode_count,
        fixture.blob_ref_count,
        fixture.payload_bytes,
        fixture.nested_files,
        fixture.ingest_ms,
        fixture.materialize_ms
    );
    println!(
        "runsc: {} (platform={})",
        runsc_version.as_deref().unwrap_or("not found"),
        runsc_platform
    );
    println!();

    // Execute runs interleaved (`native` then `runsc` then optional `rvisor` per run index)
    // so shared-host jitter affects all columns evenly in the same run.
    let mut native_runs = Vec::with_capacity(params.runs);
    let mut runsc_runs = Vec::with_capacity(params.runs);
    let mut runsc_err: Option<String> = None;

    let runsc_runner = runsc_bin.map(|bin| {
        let root_dir = tmp.path().join("runsc_root");
        fs::create_dir_all(&root_dir).expect("create runsc root");
        RunnerKind::Runsc {
            bin,
            root_dir,
            platform: runsc_platform.clone(),
        }
    });

    let warden_runner = resolve_warden_runner();
    let mut rvisor_runs = Vec::with_capacity(params.runs);
    let mut rvisor_err: Option<String> = None;

    println!("--- Raw Per-Run Measurements ---");
    for r in 0..params.runs {
        let run_num = r + 1;

        let native_scratch = tmp.path().join(format!("scratch_native_{r}"));
        fs::create_dir_all(&native_scratch).expect("mkdir native scratch");
        let ns = execute_one_run(
            &RunnerKind::Native,
            &compiled.bin_path,
            &fixture,
            &native_scratch,
            &params,
        )
        .expect("native workload run failed");
        print_run_line("native", run_num, params.runs, &ns);
        native_runs.push(ns);

        if let Some(ref rr) = runsc_runner
            && runsc_err.is_none()
        {
            let runsc_scratch = tmp.path().join(format!("scratch_runsc_{r}"));
            fs::create_dir_all(&runsc_scratch).expect("mkdir runsc scratch");
            match execute_one_run(rr, &compiled.bin_path, &fixture, &runsc_scratch, &params) {
                Ok(gs) => {
                    print_run_line("runsc", run_num, params.runs, &gs);
                    runsc_runs.push(gs);
                }
                Err(e) => {
                    eprintln!("  [runsc  run {run_num}/{}] unavailable: {e}", params.runs);
                    runsc_err = Some(e);
                }
            }
        }

        if let Some(ref wr) = warden_runner
            && rvisor_err.is_none()
        {
            let warden_scratch = tmp.path().join(format!("scratch_rvisor_{r}"));
            fs::create_dir_all(&warden_scratch).expect("mkdir rvisor scratch");
            match execute_one_run(wr, &compiled.bin_path, &fixture, &warden_scratch, &params) {
                Ok(rs) => {
                    print_run_line("rvisor", run_num, params.runs, &rs);
                    rvisor_runs.push(rs);
                }
                Err(e) => {
                    eprintln!("  [rvisor run {run_num}/{}] unavailable: {e}", params.runs);
                    rvisor_err = Some(e);
                }
            }
        }
    }

    let runsc_col = if runsc_runs.len() == params.runs {
        ColumnResult::Measured { runs: runsc_runs }
    } else if let Some(err) = runsc_err {
        ColumnResult::Empty { reason: err }
    } else {
        ColumnResult::Empty {
            reason: "runsc not found in PATH".to_owned(),
        }
    };

    let rvisor_col = if rvisor_runs.len() == params.runs {
        ColumnResult::Measured { runs: rvisor_runs }
    } else if let Some(err) = rvisor_err {
        ColumnResult::Empty { reason: err }
    } else {
        ColumnResult::Empty {
            reason: "rvisor-warden guest rootfs/volume/pager runtime not yet wired".to_owned(),
        }
    };

    let runsc_hdr = match &runsc_version {
        Some(ver) => format!("runsc ({ver}, --platform={runsc_platform})"),
        None => format!("runsc (--platform={runsc_platform})"),
    };

    println!();
    println!(
        "--- 3-Column Comparison Table (median [min .. max] across {} run(s)) ---",
        params.runs
    );
    println!("| Workload / Metric | native Linux | {runsc_hdr} | runsc / native | rvisor |");
    println!("|---|---|---|---|---|");
    for spec in METRICS {
        let (native_text, native_med) = fmt_cell(&native_runs, spec);
        let (runsc_text, ratio_text) = match &runsc_col {
            ColumnResult::Measured { runs } => {
                let (txt, runsc_med) = fmt_cell(runs, spec);
                let ratio = if spec.higher_is_better {
                    if runsc_med > 0.0 {
                        format!("{:.2}x slower", native_med / runsc_med)
                    } else {
                        "—".to_owned()
                    }
                } else if native_med > 0.0 {
                    format!("{:.2}x", runsc_med / native_med)
                } else {
                    "—".to_owned()
                };
                (txt, ratio)
            }
            ColumnResult::Empty { reason } => (format!("— ({reason})"), "—".to_owned()),
        };
        let rvisor_text = match &rvisor_col {
            ColumnResult::Measured { runs } => fmt_cell(runs, spec).0,
            ColumnResult::Empty { reason } => format!("— ({reason})"),
        };
        println!(
            "| {} | {} | {} | {} | {} |",
            spec.label, native_text, runsc_text, ratio_text, rvisor_text
        );
    }
}
