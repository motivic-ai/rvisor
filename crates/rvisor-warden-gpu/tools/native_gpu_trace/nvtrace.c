// LD_PRELOAD recorder for what a process asks of the NVIDIA device nodes.
//
//   cc -O2 -fPIC -shared -DNVT_TABLES='"nvtrace_tables.h"' -o libnvtrace.so nvtrace.c -ldl
//   NVTRACE_OUT=trace.txt LD_PRELOAD=./libnvtrace.so nvidia-smi
//
// One text record per line is appended to $NVTRACE_OUT (never stdout). Recorded paths are
// the colon-separated prefixes in $NVTRACE_PATHS (default /dev/nvidia). Layout tables come
// from `nv_trace_audit --shim-tables`; without them only the ioctl's own block is recorded.
//
// The hooks take no lock and never allocate from the heap: scratch space is an anonymous
// mapping per record, user memory is read through process_vm_readv (a bad pointer is a
// short read, not a fault), and every internal call is a raw syscall so no hook adds a
// cancellation point. Any internal failure passes the call through unrecorded.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>

#define NVT_NONE 0xffffffffu

// A pointer field at `ptr_off` of the `size`-byte block of frontend ioctl `nr`. Its
// target's length is the u32 at `len_off`, else the NVT_CLASS size of the u32 at
// `class_off`, else `len_fixed`. Followed only if the u32 at `cond_off` is `cond_val`.
// `inner_nr_off` marks an enclosed ioctl whose number is the u32 there.
struct nvt_nested {
    uint32_t nr, size, ptr_off, len_off, class_off, len_fixed, cond_off, cond_val, inner_nr_off;
};
struct nvt_size {
    uint32_t key, size;
};

#ifdef NVT_TABLES
#include NVT_TABLES
#else
#define NVT_PROFILE "none"
#define NVT_MAGIC 0u
static const struct nvt_nested NVT_NESTED[] = {{0, 0, 0, 0, 0, 0, 0, 0, 0}};
static const struct nvt_size NVT_UVM[] = {{0, 0}};
static const struct nvt_size NVT_CLASS[] = {{0, 0}};
#define NVT_EMPTY 1
#endif
#define COUNT(a) (sizeof(a) / sizeof((a)[0]))

#define NFD 4096
#define NMAP 1024
#define MAX_REGIONS 6
#define MAX_REGION_BYTES (1u << 20)
#define GUESS_BYTES 1024u

static int (*real_ioctl)(int, unsigned long, void *);
static int (*real_openat)(int, const char *, int, mode_t);
static int (*real_close)(int);
static int (*real_dup)(int);
static int (*real_dup2)(int, int);
static int (*real_dup3)(int, int, int);
static int (*real_fcntl)(int, int, long);
static void *(*real_mmap)(void *, size_t, int, int, int, off_t);
static int (*real_munmap)(void *, size_t);
static int (*real_poll)(struct pollfd *, nfds_t, int);
static int (*real_ppoll)(struct pollfd *, nfds_t, const struct timespec *, const sigset_t *);
static int (*real_epoll_ctl)(int, int, int, struct epoll_event *);
static long (*real_syscall)(long, ...);

static atomic_int inited, on, out_fd = -1, cur_pid, no_pvm, map_full;
static atomic_ulong seq;
static char out_path[1024], paths_buf[1024];
static const char *prefixes[16];
static dev_t out_dev;
static ino_t out_ino;
static _Atomic unsigned char fdstate[NFD]; // 0 unknown, 1 other, 2 recorded
static _Atomic uintptr_t map_addr[NMAP];

#define rsys(...) real_syscall(__VA_ARGS__)

static char *put_str(char *p, const char *s) {
    while (*s) *p++ = *s++;
    return p;
}

static char *put_hex(char *p, unsigned long v) {
    char t[16];
    int n = 0;
    do t[n++] = "0123456789abcdef"[v & 15];
    while (v >>= 4);
    while (n) *p++ = t[--n];
    return p;
}

static char *put_dec(char *p, long v) {
    char t[20];
    int n = 0;
    unsigned long u = v < 0 ? -(unsigned long)v : (unsigned long)v;
    if (v < 0) *p++ = '-';
    do t[n++] = '0' + u % 10;
    while (u /= 10);
    while (n) *p++ = t[--n];
    return p;
}

static char *put_bytes(char *p, const unsigned char *b, size_t n) {
    if (!n) *p++ = '-';
    for (size_t i = 0; i < n; i++) {
        *p++ = "0123456789abcdef"[b[i] >> 4];
        *p++ = "0123456789abcdef"[b[i] & 15];
    }
    return p;
}

static void open_out(void) {
    int fd = rsys(SYS_openat, AT_FDCWD, out_path, O_WRONLY | O_APPEND | O_CREAT | O_CLOEXEC, 0600);
    if (fd < 0) return;
    // Out of the low numbers the program expects to get for its own descriptors.
    int hi = rsys(SYS_fcntl, fd, F_DUPFD_CLOEXEC, 1000);
    if (hi >= 0) {
        rsys(SYS_close, fd);
        fd = hi;
    }
    struct stat st;
    if (fstat(fd, &st)) {
        rsys(SYS_close, fd);
        return;
    }
    out_dev = st.st_dev;
    out_ino = st.st_ino;
    out_fd = fd;
}

static void emit(const char *line, size_t n) {
    struct stat st;
    int fd = out_fd;
    // The program may have closed or reused our descriptor number.
    if (fd < 0 || fstat(fd, &st) || st.st_dev != out_dev || st.st_ino != out_ino) {
        out_fd = -1;
        open_out();
        if ((fd = out_fd) < 0) return;
    }
    rsys(SYS_write, fd, line, n);
}

static char *head(char *p, char type, int pid) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    *p++ = type;
    *p++ = ' ';
    p = put_dec(p, pid);
    *p++ = ' ';
    p = put_dec(p, rsys(SYS_gettid));
    *p++ = ' ';
    p = put_dec(p, atomic_fetch_add(&seq, 1));
    *p++ = ' ';
    p = put_dec(p, ts.tv_sec * 1000000000L + ts.tv_nsec);
    *p++ = ' ';
    return p;
}

// Current pid; a change since the last record means this is a forked child.
static int me(void) {
    int pid = rsys(SYS_getpid), old = cur_pid;
    if (pid != old && atomic_compare_exchange_strong(&cur_pid, &old, pid)) {
        char b[128], *p = head(b, 'F', pid);
        p = put_dec(p, old);
        *p++ = '\n';
        emit(b, p - b);
    }
    return pid;
}

static size_t safe_copy(void *dst, uintptr_t src, size_t len) {
    if (!src || !len) return 0;
    if (!no_pvm) {
        struct iovec l = {dst, len}, r = {(void *)src, len};
        long n = rsys(SYS_process_vm_readv, (long)cur_pid, &l, 1L, &r, 1L, 0L);
        if (n >= 0) return n;
        if (errno == EFAULT) {
            size_t to_page = 4096 - (src & 4095);
            if (to_page >= len) return 0;
            l.iov_len = r.iov_len = to_page;
            n = rsys(SYS_process_vm_readv, (long)cur_pid, &l, 1L, &r, 1L, 0L);
            return n > 0 ? n : 0;
        }
        no_pvm = 1;
    }
    // A pipe write faults soft too.
    int p[2];
    size_t done = 0;
    if (rsys(SYS_pipe2, p, O_CLOEXEC | O_NONBLOCK)) return 0;
    while (done < len) {
        size_t c = len - done < 4096 ? len - done : 4096;
        long w = rsys(SYS_write, p[1], src + done, c);
        if (w <= 0 || rsys(SYS_read, p[0], (char *)dst + done, w) != w) break;
        done += w;
    }
    rsys(SYS_close, p[0]);
    rsys(SYS_close, p[1]);
    return done;
}

static int matches(const char *path) {
    for (int i = 0; i < 16 && prefixes[i]; i++)
        if (!strncmp(path, prefixes[i], strlen(prefixes[i]))) return 1;
    return 0;
}

static void init(void) {
    int e = errno;
    if (atomic_exchange(&inited, 1)) return;
    real_syscall = dlsym(RTLD_NEXT, "syscall");
    real_ioctl = dlsym(RTLD_NEXT, "ioctl");
    real_openat = dlsym(RTLD_NEXT, "openat");
    real_close = dlsym(RTLD_NEXT, "close");
    real_dup = dlsym(RTLD_NEXT, "dup");
    real_dup2 = dlsym(RTLD_NEXT, "dup2");
    real_dup3 = dlsym(RTLD_NEXT, "dup3");
    real_fcntl = dlsym(RTLD_NEXT, "fcntl");
    real_mmap = dlsym(RTLD_NEXT, "mmap");
    real_munmap = dlsym(RTLD_NEXT, "munmap");
    real_poll = dlsym(RTLD_NEXT, "poll");
    real_ppoll = dlsym(RTLD_NEXT, "ppoll");
    real_epoll_ctl = dlsym(RTLD_NEXT, "epoll_ctl");
    const char *out = getenv("NVTRACE_OUT"), *paths = getenv("NVTRACE_PATHS");
    if (!out || !*out || strlen(out) >= sizeof(out_path)) goto done;
    strcpy(out_path, out);
    if (!paths || !*paths || strlen(paths) >= sizeof(paths_buf)) paths = "/dev/nvidia";
    strcpy(paths_buf, paths);
    int n = 0;
    for (char *s = paths_buf; s && *s && n < 15;) {
        char *c = strchr(s, ':');
        if (c) *c = 0;
        if (*s) prefixes[n++] = s;
        s = c ? c + 1 : 0;
    }
    open_out();
    if (out_fd < 0) goto done;
    cur_pid = rsys(SYS_getpid);
    char b[256], *p = head(b, 'X', cur_pid);
    p = put_dec(p, rsys(SYS_getppid));
    p = put_str(p, " nvtrace=1 profile=" NVT_PROFILE);
    *p++ = '\n';
    emit(b, p - b);
    on = 1;
done:
    errno = e;
}

__attribute__((constructor)) static void ctor(void) { init(); }

// Is `fd` one of the recorded device nodes? Unknown descriptors are resolved through
// /proc and announced with an `A` record.
static int tracked(int fd) {
    if (!on || fd < 0) return 0;
    unsigned char s = fd < NFD ? fdstate[fd] : 0;
    if (s) return s == 2;
    char link[40], path[512], *p = put_str(link, "/proc/self/fd/");
    p = put_dec(p, fd);
    *p = 0;
    long n = rsys(SYS_readlinkat, AT_FDCWD, link, path, sizeof(path) - 1);
    if (n < 0) return 0;
    path[n] = 0;
    s = matches(path) ? 2 : 1;
    if (fd < NFD) fdstate[fd] = s;
    if (s == 2) {
        char b[700], *q = head(b, 'A', me());
        q = put_dec(q, fd);
        *q++ = ' ';
        q = put_str(q, path);
        *q++ = '\n';
        emit(b, q - b);
    }
    return s == 2;
}

static void forget(int fd) {
    if (fd >= 0 && fd < NFD) fdstate[fd] = 0;
}

struct region {
    uintptr_t addr;
    uint32_t len;
};

static uint32_t table_size(const struct nvt_size *t, size_t n, uint32_t key) {
    for (size_t i = 0; i < n; i++)
        if (t[i].key == key && t[i].size) return t[i].size;
    return 0;
}

static int peek32(uintptr_t addr, uint32_t off, uint32_t *v) {
    return off != NVT_NONE && safe_copy(v, addr + off, 4) == 4;
}

// Appends the blocks that frontend ioctl `nr`'s block at `addr` points to.
static int plan(uint32_t nr, uintptr_t addr, uint32_t size, struct region *r, int n, int depth) {
    for (size_t i = 0; i < COUNT(NVT_NESTED) && n < MAX_REGIONS; i++) {
        const struct nvt_nested *d = &NVT_NESTED[i];
        uint32_t v, len = 0, cls;
        uint64_t ptr;
        if (!d->size || d->nr != nr || d->size != size) continue;
        if (d->cond_off != NVT_NONE && (!peek32(addr, d->cond_off, &v) || v != d->cond_val)) continue;
        if (safe_copy(&ptr, addr + d->ptr_off, 8) != 8 || !ptr) continue;
        if (!peek32(addr, d->len_off, &len)) len = 0;
        if (!len && peek32(addr, d->class_off, &cls)) len = table_size(NVT_CLASS, COUNT(NVT_CLASS), cls);
        if (!len) len = d->len_fixed;
        if (!len) continue;
        r[n].addr = ptr;
        r[n++].len = len;
        if (depth < 1 && peek32(addr, d->inner_nr_off, &v)) n = plan(v, ptr, len, r, n, depth + 1);
    }
    return n;
}

static long traced_ioctl(int fd, unsigned long req, void *arg, int raw) {
    int e0 = errno;
    if (!tracked(fd)) {
        errno = e0;
        return raw ? rsys(SYS_ioctl, fd, req, arg) : real_ioctl(fd, req, arg);
    }
    int pid = me();
    struct region r[MAX_REGIONS];
    int n = 1;
    char how = 'i'; // i: _IOC size, t: UVM table, g: guessed
    uint32_t dir = (req >> 30) & 3, size = (req >> 16) & 0x3fff, type = (req >> 8) & 0xff;
    r[0].addr = (uintptr_t)arg;
    if (!dir || !size) {
        size = req >> 32 ? 0 : table_size(NVT_UVM, COUNT(NVT_UVM), (uint32_t)req);
        how = size ? 't' : 'g';
        if (!size) size = GUESS_BYTES;
    }
    r[0].len = size;
    if (how == 'i' && type == NVT_MAGIC) n = plan(req & 0xff, r[0].addr, size, r, 1, 0);

    size_t total = 0;
    for (int i = 0; i < n; i++) {
        if (r[i].len > MAX_REGION_BYTES) r[i].len = MAX_REGION_BYTES;
        total += r[i].len;
    }
    size_t cap = 6 * total + 64 * n + 256;
    unsigned char *buf = real_mmap(0, cap, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) {
        errno = e0;
        return raw ? rsys(SYS_ioctl, fd, req, arg) : real_ioctl(fd, req, arg);
    }
    unsigned char *pre = buf, *post = buf + total;
    char *line = (char *)buf + 2 * total, *p = head(line, 'I', pid);
    size_t got[MAX_REGIONS], off = 0;
    for (int i = 0; i < n; off += r[i++].len) got[i] = safe_copy(pre + off, r[i].addr, r[i].len);

    errno = e0;
    long ret = raw ? rsys(SYS_ioctl, fd, req, arg) : real_ioctl(fd, req, arg);
    int e1 = errno;

    p = put_dec(p, fd);
    *p++ = ' ';
    p = put_hex(p, req);
    *p++ = ' ';
    p = put_dec(p, ret);
    *p++ = ' ';
    p = put_dec(p, ret < 0 ? e1 : 0);
    *p++ = ' ';
    *p++ = how;
    if (raw) *p++ = 's';
    off = 0;
    for (int i = 0; i < n; off += r[i++].len) {
        size_t after = safe_copy(post + off, r[i].addr, r[i].len);
        *p++ = ' ';
        p = put_hex(p, r[i].addr);
        *p++ = ':';
        p = put_dec(p, r[i].len);
        *p++ = ':';
        p = put_bytes(p, pre + off, got[i]);
        *p++ = ':';
        p = put_bytes(p, post + off, after);
    }
    *p++ = '\n';
    emit(line, p - line);
    real_munmap(buf, cap);
    errno = e1;
    return ret;
}

int ioctl(int fd, unsigned long req, ...) {
    va_list ap;
    va_start(ap, req);
    void *arg = va_arg(ap, void *);
    va_end(ap);
    init();
    return traced_ioctl(fd, req, arg, 0);
}

static int traced_close(int fd, int raw) {
    int e0 = errno, was = on && fd >= 0 && fd < NFD && fdstate[fd] == 2;
    forget(fd);
    errno = e0;
    int ret = raw ? rsys(SYS_close, fd) : real_close(fd);
    if (was) {
        int e1 = errno;
        char b[160], *p = head(b, 'C', me());
        p = put_dec(p, fd);
        *p++ = ' ';
        p = put_dec(p, ret);
        *p++ = '\n';
        emit(b, p - b);
        errno = e1;
    }
    return ret;
}

int close(int fd) {
    init();
    return traced_close(fd, 0);
}

long syscall(long nr, ...) {
    va_list ap;
    long a[6];
    va_start(ap, nr);
    for (int i = 0; i < 6; i++) a[i] = va_arg(ap, long);
    va_end(ap);
    init();
    if (nr == SYS_ioctl) return traced_ioctl(a[0], a[1], (void *)a[2], 1);
    if (nr == SYS_close) return traced_close(a[0], 1);
    return real_syscall(nr, a[0], a[1], a[2], a[3], a[4], a[5]);
}

static int traced_open(int dirfd, const char *path, int flags, mode_t mode) {
    int fd = real_openat(dirfd, path, flags, mode);
    int e1 = errno;
    forget(fd);
    if (on && path && path[0] == '/' && matches(path) && strlen(path) < 512) {
        if (fd >= 0 && fd < NFD) fdstate[fd] = 2;
        char b[700], *p = head(b, 'O', me());
        p = put_dec(p, fd);
        *p++ = ' ';
        p = put_hex(p, flags);
        *p++ = ' ';
        p = put_dec(p, fd < 0 ? e1 : 0);
        *p++ = ' ';
        p = put_str(p, path);
        *p++ = '\n';
        emit(b, p - b);
    }
    errno = e1;
    return fd;
}

#define OPEN_MODE(last)                           \
    mode_t mode = 0;                              \
    if (flags & (O_CREAT | __O_TMPFILE)) {        \
        va_list ap;                               \
        va_start(ap, last);                       \
        mode = va_arg(ap, mode_t);                \
        va_end(ap);                               \
    }                                             \
    init();

int open(const char *path, int flags, ...) {
    OPEN_MODE(flags)
    return traced_open(AT_FDCWD, path, flags, mode);
}
int open64(const char *path, int flags, ...) {
    OPEN_MODE(flags)
    return traced_open(AT_FDCWD, path, flags, mode);
}
int openat(int dirfd, const char *path, int flags, ...) {
    OPEN_MODE(flags)
    return traced_open(dirfd, path, flags, mode);
}
int openat64(int dirfd, const char *path, int flags, ...) {
    OPEN_MODE(flags)
    return traced_open(dirfd, path, flags, mode);
}
int __open_2(const char *path, int flags) {
    init();
    return traced_open(AT_FDCWD, path, flags, 0);
}
int __open64_2(const char *path, int flags) {
    init();
    return traced_open(AT_FDCWD, path, flags, 0);
}
int __openat_2(int dirfd, const char *path, int flags) {
    init();
    return traced_open(dirfd, path, flags, 0);
}
int __openat64_2(int dirfd, const char *path, int flags) {
    init();
    return traced_open(dirfd, path, flags, 0);
}

static int duped(int old, int new, int was) {
    int e1 = errno;
    forget(new);
    if (was && new >= 0) {
        if (new < NFD) fdstate[new] = 2;
        char b[160], *p = head(b, 'D', me());
        p = put_dec(p, old);
        *p++ = ' ';
        p = put_dec(p, new);
        *p++ = '\n';
        emit(b, p - b);
    }
    errno = e1;
    return new;
}

int dup(int fd) {
    init();
    int was = tracked(fd);
    return duped(fd, real_dup(fd), was);
}
int dup2(int fd, int to) {
    init();
    int was = tracked(fd);
    return duped(fd, real_dup2(fd, to), was && fd != to);
}
int dup3(int fd, int to, int flags) {
    init();
    int was = tracked(fd);
    return duped(fd, real_dup3(fd, to, flags), was);
}
int fcntl(int fd, int cmd, ...) {
    va_list ap;
    va_start(ap, cmd);
    long arg = va_arg(ap, long);
    va_end(ap);
    init();
    if (cmd != F_DUPFD && cmd != F_DUPFD_CLOEXEC) return real_fcntl(fd, cmd, arg);
    int was = tracked(fd);
    return duped(fd, real_fcntl(fd, cmd, arg), was);
}
int fcntl64(int fd, int cmd, ...) __attribute__((alias("fcntl")));

void *mmap(void *addr, size_t len, int prot, int flags, int fd, off_t off) {
    init();
    int e0 = errno, was = !(flags & MAP_ANONYMOUS) && tracked(fd);
    errno = e0;
    void *ret = real_mmap(addr, len, prot, flags, fd, off);
    if (!was) return ret;
    int e1 = errno;
    if (ret != MAP_FAILED) {
        int i = 0;
        for (uintptr_t z = 0; i < NMAP && !atomic_compare_exchange_strong(&map_addr[i], &z, (uintptr_t)ret); z = 0) i++;
        if (i == NMAP) map_full = 1;
    }
    char b[320], *p = head(b, 'M', me());
    p = put_dec(p, fd);
    *p++ = ' ';
    p = put_hex(p, (uintptr_t)addr);
    *p++ = ' ';
    p = put_dec(p, len);
    *p++ = ' ';
    p = put_hex(p, prot);
    *p++ = ' ';
    p = put_hex(p, flags);
    *p++ = ' ';
    p = put_hex(p, off);
    *p++ = ' ';
    p = put_hex(p, ret == MAP_FAILED ? 0 : (uintptr_t)ret);
    *p++ = ' ';
    p = put_dec(p, ret == MAP_FAILED ? e1 : 0);
    *p++ = '\n';
    emit(b, p - b);
    errno = e1;
    return ret;
}
void *mmap64(void *addr, size_t len, int prot, int flags, int fd, off_t off) __attribute__((alias("mmap")));

int munmap(void *addr, size_t len) {
    init();
    int hit = 0;
    uintptr_t a = (uintptr_t)addr;
    if (on)
        for (int i = 0; i < NMAP; i++) {
            uintptr_t m = map_addr[i];
            if (m && m >= a && m - a < len && atomic_compare_exchange_strong(&map_addr[i], &m, 0)) hit = 1;
        }
    int ret = real_munmap(addr, len);
    if (hit || (on && map_full)) {
        int e1 = errno;
        char b[200], *p = head(b, 'U', me());
        p = put_hex(p, a);
        *p++ = ' ';
        p = put_dec(p, len);
        *p++ = ' ';
        p = put_dec(p, ret);
        *p++ = hit ? '\n' : ' ';
        if (!hit) p = put_str(p, "untracked\n");
        emit(b, p - b);
        errno = e1;
    }
    return ret;
}

static int any_tracked(struct pollfd *fds, nfds_t n) {
    int e0 = errno, hit = 0;
    for (nfds_t i = 0; fds && i < n && i < 256; i++) hit |= tracked(fds[i].fd);
    errno = e0;
    return hit;
}

static int polled(struct pollfd *fds, nfds_t n, long timeout_ms, int ret) {
    int e1 = errno;
    char b[1024], *p = head(b, 'P', me());
    p = put_dec(p, timeout_ms);
    *p++ = ' ';
    p = put_dec(p, ret);
    *p++ = ' ';
    p = put_dec(p, n);
    for (nfds_t i = 0; i < n && i < 256 && p < b + sizeof(b) - 64; i++) {
        if (!tracked(fds[i].fd)) continue;
        *p++ = ' ';
        p = put_dec(p, fds[i].fd);
        *p++ = ':';
        p = put_hex(p, (unsigned short)fds[i].events);
        *p++ = ':';
        p = put_hex(p, ret < 0 ? 0 : (unsigned short)fds[i].revents);
    }
    *p++ = '\n';
    emit(b, p - b);
    errno = e1;
    return ret;
}

int poll(struct pollfd *fds, nfds_t n, int timeout) {
    init();
    if (!any_tracked(fds, n)) return real_poll(fds, n, timeout);
    return polled(fds, n, timeout, real_poll(fds, n, timeout));
}
int __poll_chk(struct pollfd *fds, nfds_t n, int timeout, size_t fdslen) {
    (void)fdslen;
    return poll(fds, n, timeout);
}
int ppoll(struct pollfd *fds, nfds_t n, const struct timespec *ts, const sigset_t *mask) {
    init();
    if (!any_tracked(fds, n)) return real_ppoll(fds, n, ts, mask);
    long ms = ts ? ts->tv_sec * 1000L + ts->tv_nsec / 1000000L : -1;
    return polled(fds, n, ms, real_ppoll(fds, n, ts, mask));
}

int epoll_ctl(int epfd, int op, int fd, struct epoll_event *ev) {
    init();
    int e0 = errno, was = tracked(fd);
    uint32_t events = was && ev ? ev->events : 0;
    errno = e0;
    int ret = real_epoll_ctl(epfd, op, fd, ev);
    if (!was) return ret;
    int e1 = errno;
    char b[200], *p = head(b, 'E', me());
    p = put_dec(p, fd);
    *p++ = ' ';
    p = put_dec(p, op);
    *p++ = ' ';
    p = put_hex(p, events);
    *p++ = ' ';
    p = put_dec(p, ret);
    *p++ = '\n';
    emit(b, p - b);
    errno = e1;
    return ret;
}
