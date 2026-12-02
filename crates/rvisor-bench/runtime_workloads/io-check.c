#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/statfs.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

/* A private file on the workload filesystem. Report direct-I/O alignment behavior
 * and a verified sequential fallback on systems that cannot start fio. */
static double seconds(void) {
    struct timespec now;
    if (clock_gettime(CLOCK_MONOTONIC, &now)) { perror("clock_gettime"); exit(1); }
    return now.tv_sec + now.tv_nsec / 1e9;
}

static int direct_probe(const char *path, unsigned char *buf) {
    struct statfs fs;
    if (statfs(".", &fs)) { perror("statfs"); return 1; }
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR | O_DIRECT, 0600);
    int open_error = fd == -1 ? errno : 0;
    int aligned_error = 0, unaligned_error = 0;
    ssize_t aligned = -1, unaligned = -1;
    if (fd >= 0) {
        aligned = pwrite(fd, buf, 4096, 0);
        if (aligned < 0) aligned_error = errno;
        unaligned = pwrite(fd, buf, 4096, 1);
        if (unaligned < 0) unaligned_error = errno;
        if (close(fd) || unlink(path)) { perror("probe cleanup"); return 1; }
    }
    printf("{\"fstype\":\"0x%lx\",\"open_errno\":%d,\"aligned\":%zd,\"aligned_errno\":%d,\"unaligned\":%zd,\"unaligned_errno\":%d}\n", (unsigned long)fs.f_type, open_error, aligned, aligned_error, unaligned, unaligned_error);
    return 0;
}

/* Count cache residency exposed by mincore without touching the file mapping. */
static long resident_pages(int fd, size_t total) {
    const long page = sysconf(_SC_PAGESIZE);
    if (page <= 0) return -1;
    size_t n = (total + (size_t)page - 1) / (size_t)page;
    unsigned char *vec = malloc(n);
    if (!vec) return -1;
    void *mapping = mmap(NULL, total, PROT_READ, MAP_SHARED, fd, 0);
    long resident = -1;
    if (mapping != MAP_FAILED) {
        if (mincore(mapping, total, vec) == 0) {
            resident = 0;
            for (size_t i = 0; i < n; i++) resident += vec[i] & 1U;
        }
        munmap(mapping, total);
    }
    free(vec);
    return resident;
}

static int verify_read(int fd, unsigned char *buf, unsigned char *expected, size_t block, size_t total) {
    for (size_t off = 0; off < total; off += block) {
        memcpy(expected, &off, sizeof(off));
        if (pread(fd, buf, block, off) != (ssize_t)block || memcmp(buf, expected, block)) {
            fprintf(stderr, "read failed verification at offset %zu\n", off); return 1;
        }
    }
    return 0;
}

static int verify_io(const char *path, unsigned char *buf) {
    const size_t block = 128 * 1024, total = 64 * 1024 * 1024;
    unsigned char *expected = malloc(block);
    if (!expected) { perror("malloc"); return 1; }
    uint32_t seed = 1;
    for (size_t i = 0; i < block; i++) {
        seed = seed * 1664525U + 1013904223U;
        expected[i] = seed >> 24;
    }
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    if (fd < 0) { perror("create"); return 1; }
    double start = seconds();
    for (size_t off = 0; off < total; off += block) {
        memcpy(expected, &off, sizeof(off));
        if (pwrite(fd, expected, block, off) != (ssize_t)block) { perror("pwrite"); return 1; }
    }
    double written = seconds();
    if (fdatasync(fd)) { perror("fdatasync"); return 1; }
    double synced = seconds();
    if (verify_read(fd, buf, expected, block, total)) return 1;
    double read = seconds();
    long warm = resident_pages(fd, total);
    int advice = posix_fadvise(fd, 0, total, POSIX_FADV_DONTNEED);
    long after = resident_pages(fd, total);
    double advised = seconds();
    if (verify_read(fd, buf, expected, block, total)) return 1;
    double reread = seconds();
    if (close(fd) || unlink(path)) { perror("cleanup"); return 1; }
    printf("{\"bytes\":%zu,\"write_mib_s\":%.2f,\"read_verify_mib_s\":%.2f,\"fdatasync_ms\":%.4f,"
           "\"warm_read_ms\":%.3f,\"advised_read_ms\":%.3f,\"advised_read_mib_s\":%.2f,"
           "\"advice_errno\":%d,\"warm_resident_pages\":%ld,\"advised_resident_pages\":%ld}\n",
           total, 64.0/(written-start), 64.0/(read-synced), 1000*(synced-written),
           1000*(read-synced), 1000*(reread-advised), 64.0/(reread-advised), advice, warm, after);
    free(expected);
    return 0;
}

int main(int argc, char **argv) {
    if (argc != 3) return 2;
    unsigned char *buf;
    if (posix_memalign((void **)&buf, 4096, 128 * 1024)) return 1;
    memset(buf, 0x5a, 128 * 1024);
    int rc = !strcmp(argv[1], "probe") ? direct_probe(argv[2], buf) : verify_io(argv[2], buf);
    free(buf);
    return rc;
}
