//! Three-column runtime comparison scoreboard (`native` | `runsc` | `rvisor`).
//!
//! Per `AGENTS.md` ("gVisor is the comparison point"), measures the exact same
//! static workload binary in the same run on the same machine across:
//! 1. **native Linux** (host kernel directly)
//! 2. **`runsc`** (gVisor comparator, recording exact `runsc --version` and `--platform`)
//! 3. **`rvisor`** (`rvisor-warden --run <elf>`, or empty with reason when not supplied)
//!
//! Covers all required dimensions:
//! - Start-up latency (`startup_ms`)
//! - Syscall cost (`getpid` tight loop, `syscall_ns`; and through a libc-shaped
//!   `mov $nr, %eax; syscall` site that syscall-patching runtimes rewrite, `syscall_libc_ns`)
//! - Page-fault cost (`mmap` anonymous + touch 4 KiB pages, `page_fault_us`)
//! - Memory per sandbox (`VmRSS` KiB inside guest + host-side sandbox footprint note)
//! - Snapshot and restore (`snapshot_ms`, `restore_ms` — empty/N/A for native, explicit reason when unavailable)
//! - In-sandbox loopback TCP (`tcp_rtt_us` 64 B ping-pong p50, `tcp_bulk_mbps` 16 MiB one way)

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::drain::{
    ChildGuard, escape_json, extract_json_f64, extract_json_object, percentile, write_atomic,
};

/// Freestanding zero-libc multi-arch (`x86_64` and `aarch64`) static ELF64 probe
/// inspired by `crates/rvisor-kernel-platform/benches/guests/scoreboard_guest.c` (Issue #200).
///
/// Uses ONLY Gate-G1 raw Linux syscalls on its hot paths (`write`, `mmap`, `munmap`,
/// `getpid`, `clock_gettime`, `nanosleep`, `exit_group`), with optional best-effort
/// `/proc/self/status` inspection (`openat`/`read`/`close`, returning `-1` cleanly
/// on `-ENOSYS`). The `tcp` mode adds sockets and epoll and prints `tcp_error=<stage> errno=<n>`
/// and exits 4 when the runner lacks them. Zero libc startup noise (~15 KiB static binary), so the exact
/// same binary runs across native Linux, gVisor `runsc`, and `rvisor-warden --run`.
const PROBE_WORKLOAD_FREESTANDING_C: &str = r#"
typedef __UINT64_TYPE__ uint64_t;
typedef __INT64_TYPE__ int64_t;
typedef __UINT8_TYPE__ uint8_t;
typedef __UINTPTR_TYPE__ uintptr_t;

#if defined(__linux__) && defined(__x86_64__)
#define SYS_READ            0L
#define SYS_WRITE           1L
#define SYS_CLOSE           3L
#define SYS_LSEEK           8L
#define SYS_MMAP            9L
#define SYS_MUNMAP          11L
#define SYS_RT_SIGPROCMASK  14L
#define SYS_MINCORE         27L
#define SYS_NANOSLEEP       35L
#define SYS_GETPID          39L
#define SYS_RT_SIGTIMEDWAIT 128L
#define SYS_CLOCK_GETTIME   228L
#define SYS_EXIT_GROUP      231L
#define SYS_OPENAT          257L
#define SYS_SOCKET        41L
#define SYS_CONNECT       42L
#define SYS_BIND          49L
#define SYS_LISTEN        50L
#define SYS_GETSOCKNAME   51L
#define SYS_SETSOCKOPT    54L
#define SYS_GETSOCKOPT    55L
#define SYS_EPOLL_CTL     233L
#define SYS_EPOLL_PWAIT   281L
#define SYS_ACCEPT4       288L
#define SYS_EPOLL_CREATE1 291L
#define EPOLL_PACKED __attribute__((packed))

static inline int64_t raw_syscall0(int64_t nr) {
    int64_t ret;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static inline int64_t raw_syscall1(int64_t nr, int64_t a0) {
    int64_t ret;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static inline int64_t raw_syscall2(int64_t nr, int64_t a0, int64_t a1) {
    int64_t ret;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0), "S"(a1)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static inline int64_t raw_syscall3(int64_t nr, int64_t a0, int64_t a1, int64_t a2) {
    int64_t ret;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0), "S"(a1), "d"(a2)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static inline int64_t raw_syscall4(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3) {
    int64_t ret;
    register int64_t r10 __asm__("r10") = a3;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0), "S"(a1), "d"(a2), "r"(r10)
        : "rcx", "r11", "memory"
    );
    return ret;
}

static inline int64_t raw_syscall6(
    int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3, int64_t a4, int64_t a5
) {
    int64_t ret;
    register int64_t r10 __asm__("r10") = a3;
    register int64_t r8 __asm__("r8") = a4;
    register int64_t r9 __asm__("r9") = a5;
    __asm__ volatile(
        "syscall"
        : "=a"(ret)
        : "a"(nr), "D"(a0), "S"(a1), "d"(a2), "r"(r10), "r"(r8), "r"(r9)
        : "rcx", "r11", "memory"
    );
    return ret;
}

/* `getpid` at a site shaped like the glibc/musl wrappers' `mov $nr, %eax; syscall`. */
static inline int64_t getpid_libc_site(void) {
    int64_t ret;
    __asm__ volatile("mov $39, %%eax\n\tsyscall" : "=a"(ret) : : "rcx", "r11", "memory");
    return ret;
}

#elif defined(__linux__) && defined(__aarch64__)
#define SYS_OPENAT          56L
#define SYS_CLOSE           57L
#define SYS_LSEEK           62L
#define SYS_READ            63L
#define SYS_WRITE           64L
#define SYS_EXIT_GROUP      94L
#define SYS_NANOSLEEP       101L
#define SYS_CLOCK_GETTIME   113L
#define SYS_RT_SIGPROCMASK  135L
#define SYS_RT_SIGTIMEDWAIT 137L
#define SYS_GETPID          172L
#define SYS_MUNMAP          215L
#define SYS_MMAP            222L
#define SYS_MINCORE         232L
#define SYS_EPOLL_CREATE1 20L
#define SYS_EPOLL_CTL     21L
#define SYS_EPOLL_PWAIT   22L
#define SYS_SOCKET        198L
#define SYS_BIND          200L
#define SYS_LISTEN        201L
#define SYS_CONNECT       203L
#define SYS_GETSOCKNAME   204L
#define SYS_SETSOCKOPT    208L
#define SYS_GETSOCKOPT    209L
#define SYS_ACCEPT4       242L
#define EPOLL_PACKED

static inline int64_t raw_syscall0(int64_t nr) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0");
    __asm__ volatile("svc #0" : "=r"(x0) : "r"(x8) : "memory");
    return x0;
}

static inline int64_t raw_syscall1(int64_t nr, int64_t a0) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8) : "memory");
    return x0;
}

static inline int64_t raw_syscall2(int64_t nr, int64_t a0, int64_t a1) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1) : "memory");
    return x0;
}

static inline int64_t raw_syscall3(int64_t nr, int64_t a0, int64_t a1, int64_t a2) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    register int64_t x2 __asm__("x2") = a2;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2) : "memory");
    return x0;
}

static inline int64_t raw_syscall4(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    register int64_t x2 __asm__("x2") = a2;
    register int64_t x3 __asm__("x3") = a3;
    __asm__ volatile("svc #0" : "+r"(x0) : "r"(x8), "r"(x1), "r"(x2), "r"(x3) : "memory");
    return x0;
}

static inline int64_t raw_syscall6(
    int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3, int64_t a4, int64_t a5
) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    register int64_t x2 __asm__("x2") = a2;
    register int64_t x3 __asm__("x3") = a3;
    register int64_t x4 __asm__("x4") = a4;
    register int64_t x5 __asm__("x5") = a5;
    __asm__ volatile(
        "svc #0"
        : "+r"(x0)
        : "r"(x8), "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5)
        : "memory"
    );
    return x0;
}

static inline int64_t getpid_libc_site(void) {
    return raw_syscall0(SYS_GETPID);
}

#else
#error "freestanding probe requires Linux x86_64 or aarch64"
#endif

#define CLOCK_MONOTONIC 1L
#define PROT_READ       1L
#define PROT_WRITE      2L
#define MAP_PRIVATE     0x02L
#define MAP_ANONYMOUS   0x20L
#define AT_FDCWD        -100L
#define O_RDONLY        0L
#define SEEK_END        2L
#define SIG_BLOCK       0L
#define SIGUSR1         10L

struct timespec_k {
    int64_t tv_sec;
    int64_t tv_nsec;
};

void *memset(void *dst, int c, unsigned long n) {
    volatile unsigned char *p = (volatile unsigned char *)dst;
    for (unsigned long i = 0; i < n; i++) p[i] = (unsigned char)c;
    return dst;
}

void *memcpy(void *dst, const void *src, unsigned long n) {
    volatile unsigned char *d = (volatile unsigned char *)dst;
    const volatile unsigned char *s = (const volatile unsigned char *)src;
    for (unsigned long i = 0; i < n; i++) d[i] = s[i];
    return dst;
}

static uint64_t mono_ns(void) {
    struct timespec_k ts;
    ts.tv_sec = 0;
    ts.tv_nsec = 0;
    raw_syscall2(SYS_CLOCK_GETTIME, CLOCK_MONOTONIC, (int64_t)&ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static int str_eq(const char *a, const char *b) {
    while (*a && *b) {
        if (*a != *b) return 0;
        a++;
        b++;
    }
    return *a == *b;
}

static uint64_t parse_u64(const char *s, uint64_t fallback) {
    if (!s || !*s) return fallback;
    uint64_t v = 0;
    while (*s >= '0' && *s <= '9') {
        v = v * 10ULL + (uint64_t)(*s - '0');
        s++;
    }
    return v > 0 ? v : fallback;
}

static char *append_str(char *p, const char *s) {
    while (*s) *p++ = *s++;
    return p;
}

static char *append_u64(char *p, uint64_t v) {
    char tmp[32];
    int n = 0;
    if (v == 0) {
        *p++ = '0';
        return p;
    }
    while (v > 0) {
        tmp[n++] = (char)('0' + (v % 10ULL));
        v /= 10ULL;
    }
    while (n > 0) *p++ = tmp[--n];
    return p;
}

static char *append_hex_u64(char *p, uint64_t v) {
    for (int shift = 60; shift >= 0; shift -= 4) {
        uint64_t nib = (v >> shift) & 0xfULL;
        *p++ = (char)(nib < 10ULL ? ('0' + nib) : ('a' + (nib - 10ULL)));
    }
    return p;
}

static char *append_i64(char *p, int64_t v) {
    if (v < 0) {
        *p++ = '-';
        uint64_t uv = (uint64_t)(-(v + 1)) + 1ULL;
        return append_u64(p, uv);
    }
    return append_u64(p, (uint64_t)v);
}

static char *append_fixed_pair(char *p, uint64_t whole, uint64_t frac, int frac_digits) {
    p = append_u64(p, whole);
    *p++ = '.';
    for (int i = frac_digits - 1; i >= 0; i--) {
        uint64_t div = 1;
        for (int j = 0; j < i; j++) div *= 10ULL;
        *p++ = (char)('0' + ((frac / div) % 10ULL));
    }
    return p;
}

static void write_stdout(const char *buf, uint64_t len) {
    uint64_t off = 0;
    while (off < len) {
        int64_t n = raw_syscall3(SYS_WRITE, 1, (int64_t)(buf + off), (int64_t)(len - off));
        if (n <= 0) break;
        off += (uint64_t)n;
    }
}

static int64_t read_vmrss_kib(void) {
    int64_t fd = raw_syscall4(SYS_OPENAT, AT_FDCWD, (int64_t)"/proc/self/status", O_RDONLY, 0);
    if (fd < 0) return -1;
    char buf[4096];
    int64_t total = 0;
    while (total < (int64_t)(sizeof(buf) - 1)) {
        int64_t n = raw_syscall3(
            SYS_READ, fd, (int64_t)(buf + total), (int64_t)(sizeof(buf) - 1) - total
        );
        if (n <= 0) break;
        total += n;
    }
    raw_syscall1(SYS_CLOSE, fd);
    buf[total] = '\0';
    const char *p = buf;
    while (*p) {
        if (p[0] == 'V' && p[1] == 'm' && p[2] == 'R' && p[3] == 'S' && p[4] == 'S' && p[5] == ':') {
            p += 6;
            while (*p == ' ' || *p == '\t') p++;
            if (*p >= '0' && *p <= '9') {
                int64_t val = 0;
                while (*p >= '0' && *p <= '9') {
                    val = val * 10 + (int64_t)(*p - '0');
                    p++;
                }
                return val;
            }
            return -1;
        }
        while (*p && *p != '\n') p++;
        if (*p == '\n') p++;
    }
    return -1;
}

#define AF_INET       2L
#define SOCK_STREAM   1L
#define SOCK_NONBLOCK 0x800L
#define SOCK_CLOEXEC  0x80000L
#define SOL_SOCKET    1L
#define SO_ERROR      4L
#define IPPROTO_TCP   6L
#define TCP_NODELAY   1L
#define EINTR         4L
#define EAGAIN        11L
#define EINPROGRESS   115L
#define EPOLL_CTL_ADD 1L
#define EPOLL_CTL_DEL 2L
#define EPOLL_CTL_MOD 3L
#define EPOLLIN       1U
#define EPOLLOUT      4U
#define TCP_MAX_ITERS 4096ULL
#define TCP_CHUNK     16384ULL

struct sockaddr_in_k {
    unsigned short family;
    unsigned short port;
    uint8_t addr[4];
    uint8_t zero[8];
};

struct epoll_event_k {
    unsigned int events;
    uint64_t data;
} EPOLL_PACKED;

static int tcp_fail(const char *stage, int64_t ret) {
    char out[96];
    char *p = append_str(out, "tcp_error=");
    p = append_str(p, stage);
    p = append_str(p, " errno=");
    p = append_i64(p, -ret);
    *p++ = '\n';
    write_stdout(out, (uint64_t)(p - out));
    return 4;
}

static int64_t tcp_wait(int64_t epfd, struct epoll_event_k *ev) {
    for (;;) {
        int64_t n = raw_syscall6(SYS_EPOLL_PWAIT, epfd, (int64_t)ev, 4, 5000, 0, 8);
        if (n != -EINTR) return n == 0 ? -EAGAIN : n;
    }
}

static int64_t tcp_ctl(int64_t epfd, int64_t op, int64_t fd, unsigned int events, uint64_t tag) {
    struct epoll_event_k ev;
    ev.events = events;
    ev.data = tag;
    return raw_syscall4(SYS_EPOLL_CTL, epfd, op, fd, (int64_t)&ev);
}

static int64_t tcp_nodelay(int64_t fd) {
    int one = 1;
    return raw_syscall6(SYS_SETSOCKOPT, fd, IPPROTO_TCP, TCP_NODELAY, (int64_t)&one, 4, 0);
}

static int64_t tcp_read_full(int64_t epfd, int64_t fd, uint8_t *buf, uint64_t len) {
    struct epoll_event_k ev[4];
    uint64_t got = 0;
    while (got < len) {
        int64_t n = tcp_wait(epfd, ev);
        if (n < 0) return n;
        int64_t r = raw_syscall3(SYS_READ, fd, (int64_t)(buf + got), (int64_t)(len - got));
        if (r == -EAGAIN || r == -EINTR) continue;
        if (r <= 0) return r == 0 ? -1 : r;
        got += (uint64_t)r;
    }
    return 0;
}

/* Single-threaded loopback pair over nonblocking sockets and epoll, the same syscall
   pattern as the network swath's `guest_tcp_3col` loopback guest. */
static int run_tcp(uint64_t warmup, uint64_t iters, uint64_t bulk_bytes) {
    if (iters == 0 || iters > TCP_MAX_ITERS) return 3;
    uint64_t samples_bytes = TCP_MAX_ITERS * sizeof(uint64_t);
    uint64_t arena_len = samples_bytes + TCP_CHUNK + TCP_CHUNK;
    int64_t arena = raw_syscall6(
        SYS_MMAP, 0, (int64_t)arena_len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0
    );
    if ((uint64_t)arena >= (uint64_t)-4095LL) return tcp_fail("mmap", arena);
    uint64_t *tcp_samples = (uint64_t *)(uintptr_t)arena;
    uint8_t *tcp_tx = (uint8_t *)(uintptr_t)arena + samples_bytes;
    uint8_t *tcp_rx = tcp_tx + TCP_CHUNK;

    int rc = 0;
    int64_t lfd = -1, cfd = -1, epfd = -1, sfd = -1;
    lfd = raw_syscall3(SYS_SOCKET, AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (lfd < 0) { rc = tcp_fail("socket", lfd); goto out; }
    struct sockaddr_in_k addr;
    memset(&addr, 0, sizeof(addr));
    addr.family = AF_INET;
    addr.addr[0] = 127;
    addr.addr[3] = 1;
    int64_t r = raw_syscall3(SYS_BIND, lfd, (int64_t)&addr, sizeof(addr));
    if (r < 0) { rc = tcp_fail("bind", r); goto out; }
    unsigned int alen = sizeof(addr);
    r = raw_syscall3(SYS_GETSOCKNAME, lfd, (int64_t)&addr, (int64_t)&alen);
    if (r < 0) { rc = tcp_fail("getsockname", r); goto out; }
    r = raw_syscall2(SYS_LISTEN, lfd, 16);
    if (r < 0) { rc = tcp_fail("listen", r); goto out; }
    cfd = raw_syscall3(SYS_SOCKET, AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (cfd < 0) { rc = tcp_fail("socket", cfd); goto out; }
    r = tcp_nodelay(cfd);
    if (r < 0) { rc = tcp_fail("setsockopt", r); goto out; }
    r = raw_syscall3(SYS_CONNECT, cfd, (int64_t)&addr, sizeof(addr));
    if (r < 0 && r != -EINPROGRESS) { rc = tcp_fail("connect", r); goto out; }
    int connected = r == 0;
    epfd = raw_syscall1(SYS_EPOLL_CREATE1, 0);
    if (epfd < 0) { rc = tcp_fail("epoll_create1", epfd); goto out; }
    r = tcp_ctl(epfd, EPOLL_CTL_ADD, lfd, EPOLLIN, 1);
    if (r == 0) r = tcp_ctl(epfd, EPOLL_CTL_ADD, cfd, connected ? EPOLLIN : EPOLLOUT, 2);
    if (r < 0) { rc = tcp_fail("epoll_ctl", r); goto out; }

    struct epoll_event_k ev[4];
    while (sfd < 0 || !connected) {
        if (sfd < 0) {
            sfd = raw_syscall4(SYS_ACCEPT4, lfd, 0, 0, SOCK_NONBLOCK | SOCK_CLOEXEC);
            if (sfd < 0 && sfd != -EAGAIN) { rc = tcp_fail("accept4", sfd); goto out; }
            if (sfd >= 0 && connected) break;
        }
        int64_t n = tcp_wait(epfd, ev);
        if (n < 0) { rc = tcp_fail("epoll_pwait", n); goto out; }
        for (int64_t i = 0; i < n; i++) {
            if (ev[i].data != 2 || connected) continue;
            int err = -1;
            unsigned int elen = 4;
            r = raw_syscall6(SYS_GETSOCKOPT, cfd, SOL_SOCKET, SO_ERROR, (int64_t)&err, (int64_t)&elen, 0);
            if (r < 0 || err != 0) { rc = tcp_fail("connect", r < 0 ? r : -err); goto out; }
            r = tcp_ctl(epfd, EPOLL_CTL_MOD, cfd, EPOLLIN, 2);
            if (r < 0) { rc = tcp_fail("epoll_ctl", r); goto out; }
            connected = 1;
        }
    }
    r = tcp_nodelay(sfd);
    if (r == 0) r = tcp_ctl(epfd, EPOLL_CTL_DEL, lfd, 0, 0);
    if (r == 0) r = tcp_ctl(epfd, EPOLL_CTL_ADD, sfd, EPOLLIN, 3);
    if (r < 0) { rc = tcp_fail("epoll_ctl", r); goto out; }

    uint8_t ping[64], srv[64], cli[64];
    memset(ping, 0xA5, sizeof(ping));
    for (uint64_t i = 0; i < warmup + iters; i++) {
        ping[0] = (uint8_t)i;
        uint64_t t0 = mono_ns();
        r = raw_syscall3(SYS_WRITE, cfd, (int64_t)ping, 64);
        if (r != 64) { rc = tcp_fail("write", r < 0 ? r : -5); goto out; }
        r = tcp_read_full(epfd, sfd, srv, 64);
        if (r < 0) { rc = tcp_fail("read", r); goto out; }
        r = raw_syscall3(SYS_WRITE, sfd, (int64_t)srv, 64);
        if (r != 64) { rc = tcp_fail("write", r < 0 ? r : -5); goto out; }
        r = tcp_read_full(epfd, cfd, cli, 64);
        if (r < 0) { rc = tcp_fail("read", r); goto out; }
        uint64_t dt = mono_ns() - t0;
        if (cli[0] != ping[0] || cli[63] != 0xA5) { rc = tcp_fail("echo", -5); goto out; }
        if (i >= warmup) tcp_samples[i - warmup] = dt;
    }
    for (uint64_t i = 1; i < iters; i++) {
        uint64_t v = tcp_samples[i];
        uint64_t j = i;
        while (j > 0 && tcp_samples[j - 1] > v) {
            tcp_samples[j] = tcp_samples[j - 1];
            j--;
        }
        tcp_samples[j] = v;
    }

    for (uint64_t i = 0; i < TCP_CHUNK; i++) tcp_tx[i] = (uint8_t)(i * 131U + 17U);
    r = tcp_ctl(epfd, EPOLL_CTL_MOD, cfd, EPOLLOUT, 2);
    if (r < 0) { rc = tcp_fail("epoll_ctl", r); goto out; }
    uint64_t sent = 0, recvd = 0;
    uint64_t t0 = mono_ns();
    while (recvd < bulk_bytes) {
        int64_t n = tcp_wait(epfd, ev);
        if (n < 0) { rc = tcp_fail("epoll_pwait", n); goto out; }
        for (int64_t i = 0; i < n; i++) {
            if (ev[i].data == 3) {
                while (recvd < bulk_bytes) {
                    r = raw_syscall3(SYS_READ, sfd, (int64_t)tcp_rx, TCP_CHUNK);
                    if (r == -EAGAIN) break;
                    if (r == -EINTR) continue;
                    if (r <= 0) { rc = tcp_fail("read", r == 0 ? -5 : r); goto out; }
                    recvd += (uint64_t)r;
                }
            } else if (ev[i].data == 2 && sent < bulk_bytes) {
                while (sent < bulk_bytes) {
                    uint64_t off = sent % TCP_CHUNK;
                    uint64_t want = TCP_CHUNK - off;
                    if (want > bulk_bytes - sent) want = bulk_bytes - sent;
                    r = raw_syscall3(SYS_WRITE, cfd, (int64_t)(tcp_tx + off), (int64_t)want);
                    if (r == -EAGAIN) break;
                    if (r == -EINTR) continue;
                    if (r <= 0) { rc = tcp_fail("write", r == 0 ? -5 : r); goto out; }
                    sent += (uint64_t)r;
                }
                if (sent >= bulk_bytes) tcp_ctl(epfd, EPOLL_CTL_DEL, cfd, 0, 0);
            }
        }
    }
    uint64_t bulk_ns = mono_ns() - t0;

    char out[192];
    char *p = append_str(out, "tcp_rtt_p50_ns=");
    p = append_u64(p, tcp_samples[iters / 2]);
    p = append_str(p, " tcp_rtt_p99_ns=");
    p = append_u64(p, tcp_samples[(iters * 99ULL) / 100ULL]);
    p = append_str(p, " iters=");
    p = append_u64(p, iters);
    p = append_str(p, " bulk_bytes=");
    p = append_u64(p, bulk_bytes);
    p = append_str(p, " bulk_ns=");
    p = append_u64(p, bulk_ns);
    *p++ = '\n';
    write_stdout(out, (uint64_t)(p - out));

out:
    if (sfd >= 0) raw_syscall1(SYS_CLOSE, sfd);
    if (cfd >= 0) raw_syscall1(SYS_CLOSE, cfd);
    if (lfd >= 0) raw_syscall1(SYS_CLOSE, lfd);
    if (epfd >= 0) raw_syscall1(SYS_CLOSE, epfd);
    raw_syscall2(SYS_MUNMAP, arena, (int64_t)arena_len);
    return rc;
}

static int run_main(int argc, char **argv) {
    char out[256];
    char *p = out;

    if (argc < 2 || str_eq(argv[1], "noop")) {
        return 0;
    }

    if (str_eq(argv[1], "hello")) {
        write_stdout("hello\n", 6);
        return 0;
    }

    int libc_site = str_eq(argv[1], "syscall-libc");
    if (str_eq(argv[1], "syscall") || libc_site) {
        uint64_t iters = (argc >= 3) ? parse_u64(argv[2], 200000ULL) : 200000ULL;
        uint64_t sink = 0;
        uint64_t t0 = 0;
        if (libc_site) {
            for (uint64_t i = 0; i < 500ULL; i++) {
                sink += (uint64_t)getpid_libc_site();
            }
            t0 = mono_ns();
            for (uint64_t i = 0; i < iters; i++) {
                sink += (uint64_t)getpid_libc_site();
            }
        } else {
            for (uint64_t i = 0; i < 500ULL; i++) {
                sink += (uint64_t)raw_syscall0(SYS_GETPID);
            }
            t0 = mono_ns();
            for (uint64_t i = 0; i < iters; i++) {
                sink += (uint64_t)raw_syscall0(SYS_GETPID);
            }
        }
        uint64_t dt = mono_ns() - t0;
        if (sink == 0xffffffffffffffffULL) return 99;
        uint64_t whole = dt / iters;
        uint64_t rem = dt % iters;
        uint64_t frac = (rem * 100ULL + (iters / 2ULL)) / iters;
        if (frac >= 100ULL) {
            whole += 1ULL;
            frac -= 100ULL;
        }
        p = append_str(p, "syscall_ns=");
        p = append_fixed_pair(p, whole, frac, 2);
        p = append_str(p, " iters=");
        p = append_u64(p, iters);
        p = append_str(p, " total_ns=");
        p = append_u64(p, dt);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return 0;
    }

    if (str_eq(argv[1], "pagefault")) {
        uint64_t pages = (argc >= 3) ? parse_u64(argv[2], 1024ULL) : 1024ULL;
        if (pages > (1ULL << 40)) return 3;
        uint64_t len = pages * 4096ULL;
        uint64_t t_mmap0 = mono_ns();
        int64_t mapped = raw_syscall6(
            SYS_MMAP, 0, (int64_t)len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0
        );
        if ((uint64_t)mapped >= (uint64_t)-4095LL) return 2;
        uint64_t t_touch0 = mono_ns();
        volatile uint8_t *buf = (volatile uint8_t *)(uintptr_t)mapped;
        for (uint64_t i = 0; i < pages; i++) {
            buf[i * 4096ULL] = (uint8_t)(i & 0xffU);
        }
        uint64_t t_end = mono_ns();
        raw_syscall2(SYS_MUNMAP, mapped, (int64_t)len);

        uint64_t dt_touch = t_end - t_touch0;
        uint64_t dt_total = t_end - t_mmap0;
        uint64_t touch_x1000 = (dt_touch + (pages / 2ULL)) / pages;
        uint64_t total_x1000 = (dt_total + (pages / 2ULL)) / pages;

        p = append_str(p, "page_fault_us=");
        p = append_fixed_pair(p, touch_x1000 / 1000ULL, touch_x1000 % 1000ULL, 3);
        p = append_str(p, " mmap_and_fault_us=");
        p = append_fixed_pair(p, total_x1000 / 1000ULL, total_x1000 % 1000ULL, 3);
        p = append_str(p, " pages=");
        p = append_u64(p, pages);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return 0;
    }

    if (str_eq(argv[1], "tcp")) {
        uint64_t warmup = (argc >= 3) ? parse_u64(argv[2], 50ULL) : 50ULL;
        uint64_t iters = (argc >= 4) ? parse_u64(argv[3], 1000ULL) : 1000ULL;
        uint64_t bulk = (argc >= 5) ? parse_u64(argv[4], 16777216ULL) : 16777216ULL;
        return run_tcp(warmup, iters, bulk);
    }

    if (str_eq(argv[1], "memory")) {
        int64_t rss = read_vmrss_kib();
        p = append_str(p, "rss_kib=");
        p = append_i64(p, rss);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return 0;
    }

    if (str_eq(argv[1], "hold")) {
        int64_t rss = read_vmrss_kib();
        p = append_str(p, "ready rss_kib=");
        p = append_i64(p, rss);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        char buf[16];
        int64_t n = raw_syscall3(SYS_READ, 0, (int64_t)buf, (int64_t)sizeof(buf));
        if (n < 0) {
            /* Gate G1 warden has no stdin pipe yet (`-ENOSYS`); sleep cleanly until SIGTERM. */
            struct timespec_k req;
            req.tv_sec = 0;
            req.tv_nsec = 50000000L;
            for (int i = 0; i < 100; i++) {
                int64_t sr = raw_syscall2(SYS_NANOSLEEP, (int64_t)&req, 0);
                if (sr < 0) break;
            }
        }
        return 0;
    }

    if (str_eq(argv[1], "sleep")) {
        uint64_t ms = (argc >= 3) ? parse_u64(argv[2], 60000ULL) : 60000ULL;
        uint64_t slices = (ms + 49ULL) / 50ULL;
        struct timespec_k req;
        req.tv_sec = 0;
        req.tv_nsec = 50000000L;
        for (uint64_t i = 0; i < slices; i++) {
            int64_t sr = raw_syscall2(SYS_NANOSLEEP, (int64_t)&req, 0);
            if (sr < 0) break;
        }
        return 0;
    }

    if (str_eq(argv[1], "snapshot")) {
        uint64_t pages = (argc >= 3) ? parse_u64(argv[2], 1024ULL) : 1024ULL;
        if (pages > (1ULL << 40)) return 3;
        uint64_t len = pages * 4096ULL;
        int64_t mapped = raw_syscall6(
            SYS_MMAP, 0, (int64_t)len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0
        );
        if ((uint64_t)mapped >= (uint64_t)-4095LL) return 2;
        volatile uint8_t *buf = (volatile uint8_t *)(uintptr_t)mapped;
        for (uint64_t i = 0; i < pages; i++) {
            buf[i * 4096ULL] = (uint8_t)(((i ^ 0x5AU) & 0xffU) | 1U);
        }
        uint64_t naps = (argc >= 4) ? parse_u64(argv[3], 200ULL) : 200ULL;
        p = append_str(p, "ready pages=");
        p = append_u64(p, pages);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        struct timespec_k req;
        req.tv_sec = 0;
        req.tv_nsec = 50000000L;
        for (uint64_t i = 0; i < naps; i++) {
            int64_t sr = raw_syscall2(SYS_NANOSLEEP, (int64_t)&req, 0);
            if (sr < 0) break;
        }
        raw_syscall2(SYS_MUNMAP, mapped, (int64_t)len);
        return 0;
    }

    if (str_eq(argv[1], "snapshot-verify")) {
        uint64_t pages = (argc >= 3) ? parse_u64(argv[2], 1024ULL) : 1024ULL;
        if (pages > (1ULL << 40)) return 3;
        uint64_t len = pages * 4096ULL;
        int64_t mapped = raw_syscall6(
            SYS_MMAP, 0, (int64_t)len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0
        );
        if ((uint64_t)mapped >= (uint64_t)-4095LL) return 2;

        uint64_t sigmask = 1ULL << (SIGUSR1 - 1);
        raw_syscall4(SYS_RT_SIGPROCMASK, SIG_BLOCK, (int64_t)&sigmask, 0, 8);

        volatile uint64_t *buf = (volatile uint64_t *)(uintptr_t)mapped;
        uint64_t expected = 0x123456789abcdef0ULL;
        for (uint64_t i = 0; i < pages; i++) {
            uint64_t v0 = ((i ^ 0x9e3779b97f4a7c15ULL) * 0xbf58476d1ce4e5b9ULL) | 1ULL;
            uint64_t v1 = v0 ^ 0x55aa55aa55aa55aaULL;
            buf[i * 512ULL] = v0;
            buf[i * 512ULL + 511ULL] = v1;
            expected = ((expected << 7) | (expected >> 57)) ^ v0;
            expected = ((expected << 11) | (expected >> 53)) ^ v1;
        }

        p = append_str(p, "ready pages=");
        p = append_u64(p, pages);
        p = append_str(p, " expected=");
        p = append_hex_u64(p, expected);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));

        char ch = 0;
        int woken = 0;
        for (;;) {
            int64_t rr = raw_syscall3(SYS_READ, 0, (int64_t)&ch, 1);
            if (rr > 0) {
                woken = 1;
                break;
            }
            if (rr == -EINTR) continue;
            break;
        }
        if (!woken) {
            struct timespec_k ts;
            ts.tv_sec = 1800;
            ts.tv_nsec = 0;
            for (;;) {
                int64_t sr = raw_syscall4(SYS_RT_SIGTIMEDWAIT, (int64_t)&sigmask, 0, (int64_t)&ts, 8);
                if (sr == SIGUSR1) {
                    woken = 1;
                    break;
                }
                if (sr == -EINTR) continue;
                break;
            }
        }
        if (!woken) {
            raw_syscall2(SYS_MUNMAP, mapped, (int64_t)len);
            return 4;
        }

        uint64_t t0 = mono_ns();
        uint64_t checksum = 0x123456789abcdef0ULL;
        uint64_t mismatches = 0;
        for (uint64_t i = 0; i < pages; i++) {
            uint64_t v0 = ((i ^ 0x9e3779b97f4a7c15ULL) * 0xbf58476d1ce4e5b9ULL) | 1ULL;
            uint64_t v1 = v0 ^ 0x55aa55aa55aa55aaULL;
            uint64_t g0 = buf[i * 512ULL];
            uint64_t g1 = buf[i * 512ULL + 511ULL];
            if (g0 != v0 || g1 != v1) mismatches++;
            checksum = ((checksum << 7) | (checksum >> 57)) ^ g0;
            checksum = ((checksum << 11) | (checksum >> 53)) ^ g1;
        }
        uint64_t scan_ns = mono_ns() - t0;

        p = out;
        p = append_str(p, "verified pages=");
        p = append_u64(p, pages);
        p = append_str(p, " mismatches=");
        p = append_u64(p, mismatches);
        p = append_str(p, " checksum=");
        p = append_hex_u64(p, checksum);
        p = append_str(p, " scan_ns=");
        p = append_u64(p, scan_ns);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));

        raw_syscall2(SYS_MUNMAP, mapped, (int64_t)len);
        return (mismatches == 0 && checksum == expected) ? 0 : 5;
    }

    if (str_eq(argv[1], "residency")) {
        /* Read newline-separated file paths from stdin and sample page-cache residency via mincore(2). */
        uint8_t vec[16384];
        char inbuf[4096];
        char pathbuf[4096];
        uint64_t path_len = 0;
        uint64_t resident_pages = 0;
        uint64_t total_pages = 0;
        uint64_t total_bytes = 0;
        uint64_t files = 0;
        uint64_t errors = 0;
        const uint64_t win_pages = 16384ULL;
        const uint64_t win_bytes = win_pages * 4096ULL;

        for (;;) {
            int64_t n = raw_syscall3(SYS_READ, 0, (int64_t)inbuf, (int64_t)sizeof(inbuf));
            if (n < 0) {
                if (n == -EINTR) continue;
                errors++;
                break;
            }
            for (int64_t k = 0; k <= n; k++) {
                int at_end = (k == n);
                if (!at_end && inbuf[k] != '\n' && inbuf[k] != '\r') {
                    if (path_len + 1 < sizeof(pathbuf)) {
                        pathbuf[path_len++] = inbuf[k];
                    }
                    continue;
                }
                if (at_end && n > 0) break;
                if (path_len == 0) {
                    if (n == 0) break;
                    continue;
                }
                pathbuf[path_len] = '\0';
                path_len = 0;

                int64_t fd = raw_syscall4(SYS_OPENAT, AT_FDCWD, (int64_t)pathbuf, O_RDONLY, 0);
                if (fd < 0) {
                    errors++;
                    continue;
                }
                int64_t sz = raw_syscall3(SYS_LSEEK, fd, 0, SEEK_END);
                if (sz < 0) {
                    raw_syscall1(SYS_CLOSE, fd);
                    errors++;
                    continue;
                }
                files++;
                uint64_t ulen = (uint64_t)sz;
                total_bytes += ulen;
                uint64_t off = 0;
                while (off < ulen) {
                    uint64_t rem = ulen - off;
                    uint64_t chunk = rem > win_bytes ? win_bytes : rem;
                    uint64_t chunk_pages = (chunk + 4095ULL) / 4096ULL;
                    int64_t addr = raw_syscall6(
                        SYS_MMAP, 0, (int64_t)chunk, PROT_READ, MAP_PRIVATE, fd, (int64_t)off
                    );
                    if ((uint64_t)addr >= (uint64_t)-4095LL) {
                        errors++;
                        break;
                    }
                    int64_t mr = raw_syscall3(SYS_MINCORE, addr, (int64_t)chunk, (int64_t)vec);
                    if (mr < 0) {
                        raw_syscall2(SYS_MUNMAP, addr, (int64_t)chunk);
                        errors++;
                        break;
                    }
                    total_pages += chunk_pages;
                    for (uint64_t pi = 0; pi < chunk_pages; pi++) {
                        if (vec[pi] & 1U) resident_pages++;
                    }
                    raw_syscall2(SYS_MUNMAP, addr, (int64_t)chunk);
                    off += chunk;
                }
                raw_syscall1(SYS_CLOSE, fd);
                if (n == 0) break;
            }
            if (n == 0) break;
        }

        p = append_str(p, "residency_pages=");
        p = append_u64(p, resident_pages);
        p = append_str(p, " total_pages=");
        p = append_u64(p, total_pages);
        p = append_str(p, " total_bytes=");
        p = append_u64(p, total_bytes);
        p = append_str(p, " files=");
        p = append_u64(p, files);
        p = append_str(p, " errors=");
        p = append_u64(p, errors);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return errors == 0 ? 0 : 6;
    }

    return 1;
}

__attribute__((used, noreturn))
void c_start(uint64_t *sp) {
    int argc = (int)sp[0];
    char **argv = (char **)(sp + 1);
    int code = run_main(argc, argv);
    raw_syscall1(SYS_EXIT_GROUP, code);
    __builtin_unreachable();
}

#if defined(__x86_64__)
__asm__(
    ".text\n"
    ".global _start\n"
    ".type _start, @function\n"
    "_start:\n"
    "  xor %rbp, %rbp\n"
    "  mov %rsp, %rdi\n"
    "  and $-16, %rsp\n"
    "  call c_start\n"
    "  ud2\n"
    ".size _start, .-_start\n"
);
#elif defined(__aarch64__)
__asm__(
    ".text\n"
    ".global _start\n"
    ".type _start, @function\n"
    "_start:\n"
    "  mov x29, #0\n"
    "  mov x0, sp\n"
    "  and sp, x0, #-16\n"
    "  bl c_start\n"
    "  brk #0\n"
    ".size _start, .-_start\n"
);
#endif
"#;

/// Portable libc fallback C probe for non-Linux or unsupported-architecture hosts.
const PROBE_WORKLOAD_LIBC_C: &str = r#"
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static long read_vmrss_kib(void) {
    FILE *f = fopen("/proc/self/status", "r");
    if (!f) {
        struct rusage ru;
        if (getrusage(RUSAGE_SELF, &ru) == 0) {
#ifdef __APPLE__
            return ru.ru_maxrss / 1024;
#else
            return ru.ru_maxrss;
#endif
        }
        return -1;
    }
    char line[256];
    long rss = -1;
    while (fgets(line, sizeof(line), f)) {
        if (strncmp(line, "VmRSS:", 6) == 0) {
            rss = strtol(line + 6, NULL, 10);
            break;
        }
    }
    fclose(f);
    return rss;
}

int main(int argc, char **argv) {
    if (argc < 2 || strcmp(argv[1], "noop") == 0) {
        return 0;
    }
    int libc_site = strcmp(argv[1], "syscall-libc") == 0;
    if (strcmp(argv[1], "syscall") == 0 || libc_site) {
        long iters = (argc >= 3) ? strtol(argv[2], NULL, 10) : 200000;
        if (iters < 1) iters = 1;
        volatile long sink = 0;
        uint64_t t0 = now_ns();
        for (long i = 0; i < iters; i++) {
            sink += libc_site ? getpid() : syscall(SYS_getpid);
        }
        uint64_t dt = now_ns() - t0;
        (void)sink;
        printf("syscall_ns=%.2f\n", (double)dt / (double)iters);
        return 0;
    }
    if (strcmp(argv[1], "pagefault") == 0) {
        long pages = (argc >= 3) ? strtol(argv[2], NULL, 10) : 1024;
        if (pages < 1) pages = 1;
        if ((unsigned long long)pages > (1ULL << 40)) return 3;
        size_t len = (size_t)pages * 4096ULL;
        uint64_t t0 = now_ns();
        char *buf = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (buf == MAP_FAILED) {
            fprintf(stderr, "mmap failed: %d\n", errno);
            return 2;
        }
        volatile char *vbuf = (volatile char *)buf;
        for (long i = 0; i < pages; i++) {
            vbuf[(size_t)i * 4096ULL] = (char)(i & 0xff);
        }
        uint64_t dt = now_ns() - t0;
        munmap(buf, len);
        printf("page_fault_us=%.3f\n", ((double)dt / 1000.0) / (double)pages);
        return 0;
    }
    if (strcmp(argv[1], "memory") == 0) {
        long rss = read_vmrss_kib();
        printf("rss_kib=%ld\n", rss);
        return 0;
    }
    if (strcmp(argv[1], "hold") == 0) {
        long rss = read_vmrss_kib();
        printf("ready rss_kib=%ld\n", rss);
        fflush(stdout);
        char buf[16];
        (void)read(0, buf, sizeof(buf));
        return 0;
    }
    if (strcmp(argv[1], "snapshot") == 0) {
        long pages = (argc >= 3) ? strtol(argv[2], NULL, 10) : 1024;
        if (pages < 1) pages = 1;
        if ((unsigned long long)pages > (1ULL << 40)) return 3;
        size_t len = (size_t)pages * 4096ULL;
        char *buf = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (buf == MAP_FAILED) return 2;
        volatile char *vbuf = (volatile char *)buf;
        for (long i = 0; i < pages; i++) {
            vbuf[(size_t)i * 4096ULL] = (char)(((i ^ 0x5A) & 0xff) | 1);
        }
        long naps = (argc >= 4) ? strtol(argv[3], NULL, 10) : 200;
        printf("ready pages=%ld\n", pages);
        fflush(stdout);
        struct timespec req = {0, 50000000L};
        for (long i = 0; i < naps; i++) {
            if (nanosleep(&req, NULL) < 0) break;
        }
        munmap(buf, len);
        return 0;
    }
    if (strcmp(argv[1], "snapshot-verify") == 0) {
        long pages = (argc >= 3) ? strtol(argv[2], NULL, 10) : 1024;
        if (pages < 1) pages = 1;
        if ((unsigned long long)pages > (1ULL << 40)) return 3;
        size_t len = (size_t)pages * 4096ULL;
        void *mapped = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (mapped == MAP_FAILED) return 2;
        sigset_t set;
        sigemptyset(&set);
        sigaddset(&set, SIGUSR1);
        sigprocmask(SIG_BLOCK, &set, NULL);
        volatile uint64_t *buf = (volatile uint64_t *)mapped;
        uint64_t expected = 0x123456789abcdef0ULL;
        for (uint64_t i = 0; i < (uint64_t)pages; i++) {
            uint64_t v0 = ((i ^ 0x9e3779b97f4a7c15ULL) * 0xbf58476d1ce4e5b9ULL) | 1ULL;
            uint64_t v1 = v0 ^ 0x55aa55aa55aa55aaULL;
            buf[i * 512ULL] = v0;
            buf[i * 512ULL + 511ULL] = v1;
            expected = ((expected << 7) | (expected >> 57)) ^ v0;
            expected = ((expected << 11) | (expected >> 53)) ^ v1;
        }
        printf("ready pages=%ld expected=%016llx\n", pages, (unsigned long long)expected);
        fflush(stdout);
        char ch = 0;
        ssize_t rr = read(0, &ch, 1);
        if (rr <= 0) {
            int sig = 0;
            if (sigwait(&set, &sig) != 0 || sig != SIGUSR1) {
                munmap(mapped, len);
                return 4;
            }
        }
        uint64_t t0 = now_ns();
        uint64_t checksum = 0x123456789abcdef0ULL;
        uint64_t mismatches = 0;
        for (uint64_t i = 0; i < (uint64_t)pages; i++) {
            uint64_t v0 = ((i ^ 0x9e3779b97f4a7c15ULL) * 0xbf58476d1ce4e5b9ULL) | 1ULL;
            uint64_t v1 = v0 ^ 0x55aa55aa55aa55aaULL;
            uint64_t g0 = buf[i * 512ULL];
            uint64_t g1 = buf[i * 512ULL + 511ULL];
            if (g0 != v0 || g1 != v1) mismatches++;
            checksum = ((checksum << 7) | (checksum >> 57)) ^ g0;
            checksum = ((checksum << 11) | (checksum >> 53)) ^ g1;
        }
        uint64_t scan_ns = now_ns() - t0;
        printf(
            "verified pages=%ld mismatches=%llu checksum=%016llx scan_ns=%llu\n",
            pages,
            (unsigned long long)mismatches,
            (unsigned long long)checksum,
            (unsigned long long)scan_ns
        );
        fflush(stdout);
        munmap(mapped, len);
        return (mismatches == 0 && checksum == expected) ? 0 : 5;
    }
    return 1;
}
"#;

/// Configuration for the 3-column runtime scoreboard (`rvisor-bench runtime`).
#[derive(Clone, Debug)]
pub struct RuntimeBenchConfig {
    /// Number of startup iterations per runner.
    pub startup_iters: usize,
    /// Number of `getpid` iterations for syscall cost.
    pub syscall_iters: usize,
    /// Number of 4 KiB pages touched for page-fault cost.
    pub pagefault_pages: usize,
    /// Path to `runsc` binary (auto-detected from PATH if None).
    pub runsc_bin: Option<PathBuf>,
    /// `runsc --platform=<name>` (default `"systrap"`).
    pub runsc_platform: String,
    /// Optional path to `rvisor-warden` binary (`--run <elf>`).
    pub warden_bin: Option<PathBuf>,
    /// `RVISOR_PLATFORM` values to measure, one `rvisor` column each (empty: warden default).
    pub rvisor_platforms: Vec<String>,
    /// Optional prebuilt static probe binary (otherwise compiled into a fresh temp dir).
    pub probe_bin: Option<PathBuf>,
    /// Skip `runsc` execution (useful in unit tests or hosts without gVisor).
    pub skip_runsc: bool,
}

impl Default for RuntimeBenchConfig {
    fn default() -> Self {
        Self {
            startup_iters: 10,
            syscall_iters: 200_000,
            pagefault_pages: 1_024,
            runsc_bin: None,
            runsc_platform: "systrap".to_owned(),
            warden_bin: None,
            rvisor_platforms: Vec::new(),
            probe_bin: None,
            skip_runsc: false,
        }
    }
}

/// Measurement cell for one metric under one runtime column.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricCell {
    Measured {
        value: f64,
        unit: &'static str,
        detail: Option<String>,
    },
    Empty {
        reason: String,
    },
}

impl MetricCell {
    pub fn measured(value: f64, unit: &'static str, detail: Option<String>) -> Self {
        Self::Measured {
            value,
            unit,
            detail,
        }
    }

    pub fn empty(reason: impl Into<String>) -> Self {
        Self::Empty {
            reason: reason.into(),
        }
    }

    pub fn display(&self) -> String {
        match self {
            Self::Measured {
                value,
                unit,
                detail: Some(d),
            } => format!("{value:.2} {unit} ({d})"),
            Self::Measured {
                value,
                unit,
                detail: None,
            } => format!("{value:.2} {unit}"),
            Self::Empty { reason } => format!("({reason})"),
        }
    }

    pub fn json_value(&self) -> String {
        match self {
            Self::Measured {
                value,
                unit,
                detail,
            } => {
                let extra = match detail {
                    Some(d) => format!(",\"detail\":\"{}\"", escape_json(d)),
                    None => String::new(),
                };
                format!(
                    "{{\"status\":\"measured\",\"value\":{value:.3},\"unit\":\"{unit}\"{extra}}}"
                )
            }
            Self::Empty { reason } => {
                format!(
                    "{{\"status\":\"empty\",\"reason\":\"{}\"}}",
                    escape_json(reason)
                )
            }
        }
    }

    pub fn value_opt(&self) -> Option<f64> {
        match self {
            Self::Measured { value, .. } => Some(*value),
            Self::Empty { .. } => None,
        }
    }
}

/// Complete column results for one runtime (`native`, `runsc`, or `rvisor`).
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeColumn {
    pub name: &'static str,
    pub release: Option<String>,
    pub platform: Option<String>,
    pub startup_ms: MetricCell,
    pub syscall_ns: MetricCell,
    /// `getpid` through a `mov $nr, %eax; syscall` site, the shape libc wrappers emit.
    pub syscall_libc_ns: MetricCell,
    pub page_fault_us: MetricCell,
    pub memory_kib: MetricCell,
    pub snapshot_ms: MetricCell,
    pub restore_ms: MetricCell,
    pub tcp_rtt_us: MetricCell,
    pub tcp_bulk_mbps: MetricCell,
}

impl RuntimeColumn {
    pub fn unavailable(
        name: &'static str,
        release: Option<String>,
        platform: Option<String>,
        reason: impl Into<String>,
    ) -> Self {
        let r = reason.into();
        Self {
            name,
            release,
            platform,
            startup_ms: MetricCell::empty(r.clone()),
            syscall_ns: MetricCell::empty(r.clone()),
            syscall_libc_ns: MetricCell::empty(r.clone()),
            page_fault_us: MetricCell::empty(r.clone()),
            memory_kib: MetricCell::empty(r.clone()),
            snapshot_ms: MetricCell::empty(r.clone()),
            restore_ms: MetricCell::empty(r.clone()),
            tcp_rtt_us: MetricCell::empty(r.clone()),
            tcp_bulk_mbps: MetricCell::empty(r),
        }
    }

    /// JSON key: `rvisor` for the warden default platform, `rvisor-<platform>` otherwise.
    pub fn key(&self) -> String {
        match &self.platform {
            Some(p) if self.name == "rvisor" && p != "auto" => format!("rvisor-{p}"),
            _ => self.name.to_owned(),
        }
    }

    fn format_json(&self) -> String {
        let rel = match &self.release {
            Some(r) => format!("\"{}\"", escape_json(r)),
            None => "null".to_owned(),
        };
        let plat = match &self.platform {
            Some(p) => format!("\"{}\"", escape_json(p)),
            None => "null".to_owned(),
        };
        format!(
            "{{\"name\":\"{}\",\"release\":{rel},\"platform\":{plat},\"startup_ms\":{},\"syscall_ns\":{},\"syscall_libc_ns\":{},\"page_fault_us\":{},\"memory_kib\":{},\"snapshot_ms\":{},\"restore_ms\":{},\"tcp_rtt_us\":{},\"tcp_bulk_mbps\":{}}}",
            self.name,
            self.startup_ms.json_value(),
            self.syscall_ns.json_value(),
            self.syscall_libc_ns.json_value(),
            self.page_fault_us.json_value(),
            self.memory_kib.json_value(),
            self.snapshot_ms.json_value(),
            self.restore_ms.json_value(),
            self.tcp_rtt_us.json_value(),
            self.tcp_bulk_mbps.json_value(),
        )
    }
}

type CellOf = fn(&RuntimeColumn) -> &MetricCell;

/// Full 3-column runtime scoreboard report.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeBenchReport {
    pub binary_version: String,
    pub host_os: &'static str,
    pub host_arch: &'static str,
    pub host_cpus: usize,
    pub workload_kind: String,
    pub startup_iters: usize,
    pub syscall_iters: usize,
    pub pagefault_pages: usize,
    pub native: RuntimeColumn,
    pub runsc: RuntimeColumn,
    pub rvisor: Vec<RuntimeColumn>,
}

impl RuntimeBenchReport {
    /// Format a Markdown/ASCII 3-column comparison table (`native | runsc | rvisor`).
    pub fn format_table(&self) -> String {
        let runsc_hdr = match (&self.runsc.release, &self.runsc.platform) {
            (Some(rel), Some(plat)) => format!("runsc ({rel}, --platform={plat})"),
            (None, Some(plat)) => format!("runsc (--platform={plat})"),
            _ => "runsc".to_owned(),
        };
        let mut out = String::new();
        out.push_str("=== rvisor 3-column runtime scoreboard (native | runsc | rvisor) ===\n");
        out.push_str(&format!(
            "host: {}/{} ({} CPUs) | binary_version: {} | workload: {} | startup_iters={} | syscall_iters={} | pagefault_pages={}\n\n",
            self.host_os,
            self.host_arch,
            self.host_cpus,
            self.binary_version,
            self.workload_kind,
            self.startup_iters,
            self.syscall_iters,
            self.pagefault_pages
        ));
        let mut header = format!("| Metric | native (host) | {runsc_hdr} |");
        let mut rule = "|---|---|---|".to_owned();
        for col in &self.rvisor {
            match &col.platform {
                Some(p) => header.push_str(&format!(" rvisor (RVISOR_PLATFORM={p}) |")),
                None => header.push_str(" rvisor |"),
            }
            rule.push_str("---|");
        }
        out.push_str(&format!("{header}\n{rule}\n"));
        let rows: [(&str, CellOf); 9] = [
            ("Start-up (p50)", |c| &c.startup_ms),
            ("Syscall (`getpid`)", |c| &c.syscall_ns),
            ("Syscall (`getpid`, libc-shaped site)", |c| {
                &c.syscall_libc_ns
            }),
            ("Page fault (4 KiB anon)", |c| &c.page_fault_us),
            ("Memory per sandbox (host PSS)", |c| &c.memory_kib),
            ("Snapshot", |c| &c.snapshot_ms),
            ("Restore", |c| &c.restore_ms),
            (
                "Loopback TCP 64 B RTT (p50, in-sandbox; runsc --network=none keeps netstack loopback)",
                |c| &c.tcp_rtt_us,
            ),
            ("Loopback TCP bulk (16 MiB one way, in-sandbox)", |c| {
                &c.tcp_bulk_mbps
            }),
        ];
        for (label, cell) in rows {
            let mut line = format!(
                "| {label} | {} | {} |",
                cell(&self.native).display(),
                cell(&self.runsc).display()
            );
            for col in &self.rvisor {
                line.push_str(&format!(" {} |", cell(col).display()));
            }
            out.push_str(&line);
            out.push('\n');
        }
        out
    }

    pub fn format_json(&self) -> String {
        let rvisor: String = self
            .rvisor
            .iter()
            .map(|c| format!(",\"{}\":{}", escape_json(&c.key()), c.format_json()))
            .collect();
        format!(
            "{{\"scoreboard\":\"runtime\",\"binary_version\":\"{}\",\"host_os\":\"{}\",\"host_arch\":\"{}\",\"host_cpus\":{},\"workload_kind\":\"{}\",\"startup_iters\":{},\"syscall_iters\":{},\"pagefault_pages\":{},\"columns\":{{\"native\":{},\"runsc\":{}{}}}}}",
            escape_json(&self.binary_version),
            self.host_os,
            self.host_arch,
            self.host_cpus,
            escape_json(&self.workload_kind),
            self.startup_iters,
            self.syscall_iters,
            self.pagefault_pages,
            self.native.format_json(),
            self.runsc.format_json(),
            rvisor,
        )
    }

    pub fn save_json(&self, path: &Path) -> Result<(), String> {
        write_atomic(path, &(self.format_json() + "\n"))
    }

    pub fn compare_baseline_file(&self, baseline_path: &Path) -> Result<String, String> {
        let raw = fs::read_to_string(baseline_path).map_err(|e| {
            format!(
                "failed to read runtime baseline `{}`: {e}",
                baseline_path.display()
            )
        })?;
        let columns_obj = extract_json_object(&raw, "\"columns\":")
            .ok_or_else(|| "baseline JSON missing `columns` object".to_owned())?;
        let mut out = format!(
            "--- Runtime Comparison vs Baseline ({}) ---\n",
            baseline_path.display()
        );
        for col in [&self.native, &self.runsc].into_iter().chain(&self.rvisor) {
            let col_name = col.key();
            let section_key = format!("\"{col_name}\":");
            let Some(col_obj) = extract_json_object(columns_obj, &section_key) else {
                continue;
            };
            for (field, current_cell, unit) in [
                ("startup_ms", &col.startup_ms, "ms"),
                ("syscall_ns", &col.syscall_ns, "ns"),
                ("syscall_libc_ns", &col.syscall_libc_ns, "ns"),
                ("page_fault_us", &col.page_fault_us, "us"),
                ("memory_kib", &col.memory_kib, "KiB"),
                ("snapshot_ms", &col.snapshot_ms, "ms"),
                ("restore_ms", &col.restore_ms, "ms"),
                ("tcp_rtt_us", &col.tcp_rtt_us, "us"),
                ("tcp_bulk_mbps", &col.tcp_bulk_mbps, "Mbps"),
            ] {
                let field_key = format!("\"{field}\":");
                let Some(metric_obj) = extract_json_object(col_obj, &field_key) else {
                    continue;
                };
                if !metric_obj.contains("\"status\":\"measured\"") {
                    continue;
                }
                if let (Some(cur), Some(base)) = (
                    current_cell.value_opt(),
                    extract_json_f64(metric_obj, "\"value\":"),
                ) {
                    let pct = if base > 0.0 {
                        ((cur - base) / base) * 100.0
                    } else {
                        0.0
                    };
                    out.push_str(&format!(
                        "  {col_name}.{field:<14}: {cur:.3} {unit} vs {base:.3} {unit} ({:+.3} {unit} / {:+.1}%)\n",
                        cur - base,
                        pct
                    ));
                }
            }
        }
        Ok(out)
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create temp dir `{}`: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) enum ProbeArtifact {
    FullStatic { path: PathBuf, freestanding: bool },
    NoopOnly(PathBuf),
}

/// Run the 3-column runtime scoreboard (`native | runsc | rvisor`).
pub fn run_runtime_scoreboard(cfg: &RuntimeBenchConfig) -> Result<RuntimeBenchReport, String> {
    if cfg.startup_iters == 0 {
        return Err("--startup-iters must be >= 1".to_owned());
    }
    if cfg.syscall_iters == 0 {
        return Err("--syscall-iters must be >= 1".to_owned());
    }
    if cfg.pagefault_pages == 0 {
        return Err("--pagefault-pages must be >= 1".to_owned());
    }

    let tmp = TempDirGuard::new("rvisor-runtime-bench")?;
    let probe = prepare_probe_binary(cfg, tmp.path())?;
    let workload_kind = match &probe {
        ProbeArtifact::FullStatic {
            freestanding: true, ..
        } => "freestanding-static-elf (zero-libc: noop, getpid, mmap-fault, VmRSS, loopback TCP)"
            .to_owned(),
        ProbeArtifact::FullStatic {
            freestanding: false,
            ..
        } => "static-elf-probe (libc: noop, getpid, mmap-fault, VmRSS)".to_owned(),
        ProbeArtifact::NoopOnly(p) => format!("fallback-binary ({})", p.display()),
    };

    // 1. Native Linux column
    let native = measure_runner(
        "native",
        None,
        None,
        &probe,
        cfg,
        tmp.path(),
        |bin, args| {
            let mut cmd = Command::new(bin);
            cmd.args(args);
            cmd
        },
    );

    // 2. gVisor `runsc` column
    let runsc = if cfg.skip_runsc {
        RuntimeColumn::unavailable(
            "runsc",
            None,
            Some(cfg.runsc_platform.clone()),
            "skipped via --skip-runsc",
        )
    } else if let Some(runsc_path) = resolve_runsc_bin(cfg.runsc_bin.as_deref()) {
        let version = probe_runsc_version(&runsc_path);
        let runsc_root = tmp.path().join("runsc-root");
        let _ = fs::create_dir_all(&runsc_root);
        let platform = cfg.runsc_platform.clone();
        let mut col = measure_runner(
            "runsc",
            version,
            Some(platform.clone()),
            &probe,
            cfg,
            tmp.path(),
            |bin, args| {
                let mut cmd = Command::new(&runsc_path);
                cmd.arg(format!("--root={}", runsc_root.display()))
                    .arg(format!("--platform={platform}"))
                    .arg("--rootless")
                    .arg("--ignore-cgroups")
                    .arg("--network=none")
                    .arg("do")
                    .arg("-quiet")
                    .arg(bin)
                    .args(args);
                cmd
            },
        );
        let (snap_cell, rest_cell) =
            measure_runsc_snapshot_restore(&runsc_path, &platform, &probe, cfg, tmp.path());
        col.snapshot_ms = snap_cell;
        col.restore_ms = rest_cell;
        col
    } else {
        RuntimeColumn::unavailable(
            "runsc",
            None,
            Some(cfg.runsc_platform.clone()),
            "runsc not found in PATH",
        )
    };

    // 3. `rvisor` columns (`rvisor-warden --run <elf>`), one per `RVISOR_PLATFORM`.
    let platforms: Vec<Option<&str>> = if cfg.rvisor_platforms.is_empty() {
        vec![None]
    } else {
        cfg.rvisor_platforms
            .iter()
            .map(|p| Some(p.as_str()))
            .collect()
    };
    let rvisor = platforms
        .into_iter()
        .map(|plat| measure_rvisor(cfg, plat, &probe, tmp.path()))
        .collect();

    Ok(RuntimeBenchReport {
        binary_version: rvisor_protocol::BINARY_VERSION_TAG.to_owned(),
        host_os: std::env::consts::OS,
        host_arch: std::env::consts::ARCH,
        host_cpus: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        workload_kind,
        startup_iters: cfg.startup_iters,
        syscall_iters: cfg.syscall_iters,
        pagefault_pages: cfg.pagefault_pages,
        native,
        runsc,
        rvisor,
    })
}

fn measure_rvisor(
    cfg: &RuntimeBenchConfig,
    plat: Option<&str>,
    probe: &ProbeArtifact,
    tmp_dir: &Path,
) -> RuntimeColumn {
    let label = Some(plat.unwrap_or("auto").to_owned());
    let Some(warden_bin) = cfg.warden_bin.as_deref() else {
        return RuntimeColumn::unavailable(
            "rvisor",
            None,
            label,
            "rvisor-warden not supplied (pass --warden-bin <path>)",
        );
    };
    if !warden_bin.is_file() {
        return RuntimeColumn::unavailable(
            "rvisor",
            None,
            label,
            format!("warden binary not found at {}", warden_bin.display()),
        );
    }
    let warden_cmd = || {
        let mut cmd = Command::new(warden_bin);
        match plat {
            Some(p) => cmd.env("RVISOR_PLATFORM", p),
            None => cmd.env_remove("RVISOR_PLATFORM"),
        };
        cmd
    };
    let mut col = measure_runner(
        "rvisor",
        Some("rvisor-warden".to_owned()),
        label,
        probe,
        cfg,
        tmp_dir,
        |bin, args| {
            let mut cmd = warden_cmd();
            cmd.arg("--run").arg(bin);
            if !args.is_empty() {
                cmd.arg("--").args(args);
            }
            cmd
        },
    );
    let (snap_cell, rest_cell) = measure_rvisor_snapshot_restore(warden_cmd, probe, cfg, tmp_dir);
    col.snapshot_ms = snap_cell;
    col.restore_ms = rest_cell;
    col
}

pub(crate) fn prepare_probe_binary(
    cfg: &RuntimeBenchConfig,
    tmp_dir: &Path,
) -> Result<ProbeArtifact, String> {
    if let Some(ref explicit) = cfg.probe_bin {
        if !explicit.is_file() {
            return Err(format!("probe binary not found: {}", explicit.display()));
        }
        return Ok(ProbeArtifact::FullStatic {
            path: fs::canonicalize(explicit).unwrap_or_else(|_| explicit.clone()),
            freestanding: false,
        });
    }

    let out_bin = tmp_dir.join("rvisor_runtime_probe");

    // 1. Prefer the freestanding zero-libc static ELF64 probe on Linux x86_64/aarch64
    // so the exact same ~9.5 KiB binary runs under native Linux, `runsc`, and Gate-G1
    // `rvisor-warden --run` without glibc CRT startup syscalls (Issue #200).
    if cfg!(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) {
        let free_src = tmp_dir.join("probe_freestanding.c");
        fs::write(&free_src, PROBE_WORKLOAD_FREESTANDING_C)
            .map_err(|e| format!("failed to write freestanding probe source: {e}"))?;
        for cc in ["gcc", "cc", "clang"] {
            let status = Command::new(cc)
                .args([
                    "-O2",
                    "-ffreestanding",
                    "-static",
                    "-nostdlib",
                    "-no-pie",
                    "-fno-stack-protector",
                    "-fno-builtin",
                    "-o",
                ])
                .arg(&out_bin)
                .arg(&free_src)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok_and(|s| s.success()) && out_bin.is_file() {
                return Ok(ProbeArtifact::FullStatic {
                    path: fs::canonicalize(&out_bin).unwrap_or(out_bin),
                    freestanding: true,
                });
            }
        }
    }

    // 2. Fallback: compile the portable libc C probe statically (or dynamically on non-Linux).
    let src_path = tmp_dir.join("probe.c");
    fs::write(&src_path, PROBE_WORKLOAD_LIBC_C)
        .map_err(|e| format!("failed to write probe source: {e}"))?;

    for cc in ["gcc", "cc", "clang"] {
        let mut cmd = Command::new(cc);
        cmd.arg("-O2");
        if cfg!(target_os = "linux") {
            cmd.arg("-static");
        }
        let status = cmd
            .arg("-o")
            .arg(&out_bin)
            .arg(&src_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) && out_bin.is_file() {
            return Ok(ProbeArtifact::FullStatic {
                path: fs::canonicalize(&out_bin).unwrap_or(out_bin),
                freestanding: false,
            });
        }
    }

    // 3. Graceful fallback if no C compiler is installed on the host.
    for candidate in ["/bin/true", "/usr/bin/true"] {
        let p = PathBuf::from(candidate);
        if p.is_file() {
            return Ok(ProbeArtifact::NoopOnly(p));
        }
    }
    Err("could not compile static C probe and `/bin/true` was not found".to_owned())
}

pub(crate) fn resolve_runsc_bin(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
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

pub(crate) fn probe_runsc_version(runsc_bin: &Path) -> Option<String> {
    let out = Command::new(runsc_bin)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(crate) fn run_cmd_capture(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(String, Duration), String> {
    use std::io::Read;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut child_guard = ChildGuard::new(child);
    let mut stdout_pipe = child_guard.inner_mut().stdout.take();
    let mut stderr_pipe = child_guard.inner_mut().stderr.take();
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
        match child_guard.inner_mut().try_wait() {
            Ok(Some(status)) => {
                child_guard.mark_reaped();
                break status;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    child_guard.kill_and_wait();
                    // Detach reader threads on timeout so a lingering grandchild holding
                    // the inherited pipe write end cannot hang the benchmark harness.
                    return Err(format!("timed out after {:?}", timeout));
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
                child_guard.kill_and_wait();
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        let why = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        return Err(format!("exited with {status}: {}", why.trim()));
    }
    Ok((String::from_utf8_lossy(&stdout_bytes).into_owned(), elapsed))
}

/// Measure host-side process-tree VmRSS (KiB) of a live idle sandbox by running
/// `probe hold`, waiting for its `ready rss_kib=<n>` line, summing `VmRSS` across
/// the spawned PID and all Linux descendants via `/proc`, then closing stdin.
fn measure_host_sandbox_rss<F>(bin_path: &Path, make_cmd: &F) -> Option<MetricCell>
where
    F: Fn(&Path, &[&str]) -> Command,
{
    if !cfg!(target_os = "linux") {
        return None;
    }
    use std::io::{BufRead, BufReader};
    let mut cmd = make_cmd(bin_path, &["hold"]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = cmd.spawn().ok()?;
    let mut child_guard = ChildGuard::new(child);
    let root_pid = child_guard.inner_mut().id();
    let stdin_pipe = child_guard.inner_mut().stdin.take();
    let stdout_pipe = child_guard.inner_mut().stdout.take()?;

    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let reader_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout_pipe);
        let mut line = String::new();
        let res = reader.read_line(&mut line).ok().map(|_| line);
        let _ = tx.send(res);
    });

    let recv_res = rx.recv_timeout(Duration::from_secs(10));
    let reader_finished = recv_res.is_ok();
    let ready_line = recv_res.ok().flatten();
    let result = if let Some(line) = ready_line
        && line.trim_start().starts_with("ready")
    {
        let guest_rss = line
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("rss_kib="))
            .and_then(|v| v.parse::<i64>().ok());
        // Sample host PSS / RssAnon / VmRSS across child + all Linux descendants while live.
        let mem = sum_linux_process_tree_memory_kib(root_pid);
        if mem.headline_kib > 0 {
            let mut parts = vec![format!(
                "procs={}, anon={} KiB, rss={} KiB",
                mem.proc_count, mem.anon_kib, mem.rss_kib
            )];
            if !mem.used_pss {
                parts.push("VmRSS fallback".to_owned());
            }
            if let Some(g) = guest_rss
                && g >= 0
            {
                parts.push(format!("guest_rss={g} KiB"));
            }
            Some(MetricCell::measured(
                mem.headline_kib as f64,
                "KiB",
                Some(parts.join(", ")),
            ))
        } else {
            None
        }
    } else {
        None
    };

    // Closing stdin lets native/`runsc` `probe hold` exit immediately; if the runner
    // (such as Gate-G1 `rvisor-warden` without stdin pipe) is still waiting in `nanosleep`,
    // forward SIGTERM so it can tear down its stub cleanly before falling back to SIGKILL.
    drop(stdin_pipe);
    let eof_deadline = Instant::now() + Duration::from_millis(200);
    let mut reaped = false;
    while Instant::now() < eof_deadline {
        match child_guard.inner_mut().try_wait() {
            Ok(Some(_)) => {
                child_guard.mark_reaped();
                reaped = true;
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break,
        }
    }
    if !reaped {
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &root_pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let term_deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < term_deadline {
                match child_guard.inner_mut().try_wait() {
                    Ok(Some(_)) => {
                        child_guard.mark_reaped();
                        reaped = true;
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        }
        if !reaped {
            child_guard.kill_and_wait();
        }
    }
    if reader_finished {
        let _ = reader_thread.join();
    }
    result
}

struct ProcessTreeMemory {
    headline_kib: u64,
    rss_kib: u64,
    anon_kib: u64,
    proc_count: usize,
    used_pss: bool,
}

fn sum_linux_process_tree_memory_kib(root_pid: u32) -> ProcessTreeMemory {
    use std::collections::{HashMap, HashSet, VecDeque};
    let mut children_by_ppid: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut mem_by_pid: HashMap<u32, (u64, u64)> = HashMap::new();

    let Ok(entries) = fs::read_dir("/proc") else {
        return ProcessTreeMemory {
            headline_kib: 0,
            rss_kib: 0,
            anon_kib: 0,
            proc_count: 0,
            used_pss: false,
        };
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut ppid: Option<u32> = None;
        let mut rss: u64 = 0;
        let mut anon: u64 = 0;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse::<u32>().ok();
            } else if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("RssAnon:") {
                anon = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
            }
        }
        if let Some(p) = ppid {
            children_by_ppid.entry(p).or_default().push(pid);
        }
        mem_by_pid.insert(pid, (rss, anon));
    }

    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    if mem_by_pid.contains_key(&root_pid) {
        seen.insert(root_pid);
        queue.push_back(root_pid);
    }
    let mut total_headline = 0u64;
    let mut total_rss = 0u64;
    let mut total_anon = 0u64;
    let mut count = 0usize;
    let mut all_pss = true;
    while let Some(pid) = queue.pop_front() {
        if let Some(&(rss, anon)) = mem_by_pid.get(&pid) {
            total_rss = total_rss.saturating_add(rss);
            total_anon = total_anon.saturating_add(anon);
            let pss = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                .ok()
                .and_then(|rollup| {
                    rollup.lines().find_map(|line| {
                        line.strip_prefix("Pss:")?
                            .split_whitespace()
                            .next()?
                            .parse::<u64>()
                            .ok()
                    })
                });
            match pss {
                Some(p) => total_headline = total_headline.saturating_add(p),
                None => {
                    all_pss = false;
                    total_headline = total_headline.saturating_add(rss);
                }
            }
        }
        count += 1;
        if let Some(kids) = children_by_ppid.get(&pid) {
            for &kid in kids {
                if seen.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    ProcessTreeMemory {
        headline_kib: total_headline,
        rss_kib: total_rss,
        anon_kib: total_anon,
        proc_count: count,
        used_pss: all_pss && count > 0,
    }
}

fn measure_runner<F>(
    name: &'static str,
    release: Option<String>,
    platform: Option<String>,
    probe: &ProbeArtifact,
    cfg: &RuntimeBenchConfig,
    _tmp_dir: &Path,
    make_cmd: F,
) -> RuntimeColumn
where
    F: Fn(&Path, &[&str]) -> Command,
{
    let (bin_path, has_full_probe) = match probe {
        ProbeArtifact::FullStatic { path, .. } => (path.as_path(), true),
        ProbeArtifact::NoopOnly(p) => (p.as_path(), false),
    };

    // 1. Start-up latency (`noop` or `/bin/true`).
    let noop_args: &[&str] = if has_full_probe { &["noop"] } else { &[] };
    // Warmup once so executable pages are hot in page cache across all runners.
    if let Err(err) = run_cmd_capture(make_cmd(bin_path, noop_args), Duration::from_secs(15)) {
        return RuntimeColumn::unavailable(name, release, platform, err);
    }

    let mut startup_ms_samples = Vec::with_capacity(cfg.startup_iters);
    let mut startup_err = None;
    for _ in 0..cfg.startup_iters {
        match run_cmd_capture(make_cmd(bin_path, noop_args), Duration::from_secs(15)) {
            Ok((_, dt)) => startup_ms_samples.push(dt.as_secs_f64() * 1000.0),
            Err(e) => {
                startup_err = Some(e);
                break;
            }
        }
    }
    let startup_ms = if let Some(err) = startup_err {
        MetricCell::empty(err)
    } else {
        startup_ms_samples.sort_by(|a, b| a.total_cmp(b));
        let p50 = percentile(&startup_ms_samples, 50.0);
        let min = startup_ms_samples.first().copied().unwrap_or(0.0);
        let max = startup_ms_samples.last().copied().unwrap_or(0.0);
        MetricCell::measured(p50, "ms", Some(format!("min={min:.2}, max={max:.2}")))
    };

    let (syscall_ns, syscall_libc_ns, page_fault_us, memory_kib) = if !has_full_probe {
        let reason = "requires static C compiler (`gcc`/`cc`) to build micro-probe";
        (
            MetricCell::empty(reason),
            MetricCell::empty(reason),
            MetricCell::empty(reason),
            MetricCell::empty(reason),
        )
    } else {
        let iters_s = cfg.syscall_iters.to_string();
        let [syscall_cell, syscall_libc_cell] = ["syscall", "syscall-libc"].map(|mode| {
            match run_cmd_capture(
                make_cmd(bin_path, &[mode, &iters_s]),
                Duration::from_secs(30),
            ) {
                Ok((out, _)) => match parse_kv_f64(&out, "syscall_ns=") {
                    Some(v) => MetricCell::measured(v, "ns/call", None),
                    None => MetricCell::empty(format!("unexpected probe output: {}", out.trim())),
                },
                Err(e) => MetricCell::empty(e),
            }
        });

        let pages_s = cfg.pagefault_pages.to_string();
        let pf_cell = match run_cmd_capture(
            make_cmd(bin_path, &["pagefault", &pages_s]),
            Duration::from_secs(30),
        ) {
            Ok((out, _)) => match parse_kv_f64(&out, "page_fault_us=") {
                Some(v) => {
                    let detail = parse_kv_f64(&out, "mmap_and_fault_us=")
                        .map(|tot| format!("mmap+fault={tot:.2} us/4KiB"));
                    MetricCell::measured(v, "us/4KiB", detail)
                }
                None => MetricCell::empty(format!("unexpected probe output: {}", out.trim())),
            },
            Err(e) => MetricCell::empty(e),
        };

        let mem_cell = if let Some(host_rss) = measure_host_sandbox_rss(bin_path, &make_cmd) {
            host_rss
        } else {
            match run_cmd_capture(make_cmd(bin_path, &["memory"]), Duration::from_secs(15)) {
                Ok((out, _)) => match parse_kv_f64(&out, "rss_kib=") {
                    Some(v) if v >= 0.0 => {
                        MetricCell::measured(v, "KiB", Some("guest-only fallback".to_owned()))
                    }
                    _ => MetricCell::empty(format!("VmRSS unavailable: {}", out.trim())),
                },
                Err(e) => MetricCell::empty(e),
            }
        };

        (syscall_cell, syscall_libc_cell, pf_cell, mem_cell)
    };

    let (snapshot_ms, restore_ms) = if name == "native" {
        (
            MetricCell::empty("no meaning for native host process"),
            MetricCell::empty("no meaning for native host process"),
        )
    } else {
        (
            MetricCell::empty("not measured"),
            MetricCell::empty("not measured"),
        )
    };

    let (tcp_rtt_us, tcp_bulk_mbps) = if has_full_probe {
        measure_tcp(bin_path, &make_cmd)
    } else {
        let reason = "requires static C compiler (`gcc`/`cc`) to build micro-probe";
        (MetricCell::empty(reason), MetricCell::empty(reason))
    };

    RuntimeColumn {
        name,
        release,
        platform,
        startup_ms,
        syscall_ns,
        syscall_libc_ns,
        page_fault_us,
        memory_kib,
        snapshot_ms,
        restore_ms,
        tcp_rtt_us,
        tcp_bulk_mbps,
    }
}

const TCP_RTT_WARMUP: usize = 50;
const TCP_RTT_ITERS: usize = 1_000;
const TCP_BULK_BYTES: usize = 16 << 20;

/// In-sandbox loopback TCP: 64 B ping-pong RTT and one-way bulk over one connected pair.
fn measure_tcp<F>(bin_path: &Path, make_cmd: &F) -> (MetricCell, MetricCell)
where
    F: Fn(&Path, &[&str]) -> Command,
{
    let (warmup, iters, bulk) = (
        TCP_RTT_WARMUP.to_string(),
        TCP_RTT_ITERS.to_string(),
        TCP_BULK_BYTES.to_string(),
    );
    let out = match run_cmd_capture(
        make_cmd(bin_path, &["tcp", &warmup, &iters, &bulk]),
        Duration::from_secs(60),
    ) {
        Ok((out, _)) => out,
        Err(e) => {
            let e = if e.contains("tcp_error=") {
                e
            } else {
                format!("probe `tcp` mode failed: {e}")
            };
            return (MetricCell::empty(e.clone()), MetricCell::empty(e));
        }
    };
    let kv = |k| parse_kv_f64(&out, k);
    match (
        kv("tcp_rtt_p50_ns="),
        kv("tcp_rtt_p99_ns="),
        kv("bulk_bytes="),
        kv("bulk_ns="),
    ) {
        (Some(p50), Some(p99), Some(bytes), Some(ns)) if ns > 0.0 => (
            MetricCell::measured(
                p50 / 1000.0,
                "us",
                Some(format!("p99={:.2} us, n={iters}", p99 / 1000.0)),
            ),
            MetricCell::measured(
                bytes * 8.0 * 1000.0 / ns,
                "Mbps",
                Some(format!("{:.2} ms", ns / 1e6)),
            ),
        ),
        _ => {
            let msg = format!("unexpected probe output: {}", out.trim());
            (MetricCell::empty(msg.clone()), MetricCell::empty(msg))
        }
    }
}

const SNAPSHOT_BENCH_TRIALS: usize = 3;

/// Measure `runsc` OCI `checkpoint` and `restore --background=true --detach` inside an
/// unprivileged Linux user+mount namespace (`unshare -Urm`) on the exact same static probe
/// binary (`probe snapshot <pagefault_pages>`).
///
/// Running standard `runsc create`/`checkpoint`/`restore` inside `unshare -Urm` (without
/// `--rootless`, which `runsc create` explicitly rejects) requires neither `root` nor
/// `/etc/docker/daemon.json` edits. All container stdio is redirected to files so daemonized
/// sentry/gofer children never hold open parent pipe descriptors, and an `EXIT` trap always
/// forces container deletion.
fn measure_runsc_snapshot_restore(
    runsc_path: &Path,
    platform: &str,
    probe: &ProbeArtifact,
    cfg: &RuntimeBenchConfig,
    tmp_dir: &Path,
) -> (MetricCell, MetricCell) {
    if !cfg!(target_os = "linux") {
        let reason = "runsc OCI checkpoint/restore requires Linux";
        return (MetricCell::empty(reason), MetricCell::empty(reason));
    }
    let ProbeArtifact::FullStatic { path: bin_path, .. } = probe else {
        let reason = "requires static C probe (`snapshot` mode)";
        return (MetricCell::empty(reason), MetricCell::empty(reason));
    };
    let pages = cfg.pagefault_pages;
    let samples = match runsc_checkpoint_restore_samples(
        runsc_path,
        platform,
        bin_path,
        pages,
        200,
        SNAPSHOT_BENCH_TRIALS,
        tmp_dir,
    ) {
        Ok(s) => s,
        Err(msg) => return (MetricCell::empty(msg.clone()), MetricCell::empty(msg)),
    };
    let mut snap_samples: Vec<f64> = samples.iter().map(|s| s.checkpoint_ms).collect();
    let mut rest_samples: Vec<f64> = samples.iter().map(|s| s.restore_ms).collect();
    let last_ckpt_bytes = samples.last().map_or(0, |s| s.checkpoint_bytes);

    snap_samples.sort_by(|a, b| a.total_cmp(b));
    rest_samples.sort_by(|a, b| a.total_cmp(b));
    let snap_p50 = percentile(&snap_samples, 50.0);
    let snap_min = snap_samples.first().copied().unwrap_or(0.0);
    let snap_max = snap_samples.last().copied().unwrap_or(0.0);
    let rest_p50 = percentile(&rest_samples, 50.0);
    let rest_min = rest_samples.first().copied().unwrap_or(0.0);
    let rest_max = rest_samples.last().copied().unwrap_or(0.0);
    let ckpt_kib = last_ckpt_bytes / 1024;

    (
        MetricCell::measured(
            snap_p50,
            "ms",
            Some(format!(
                "min={snap_min:.2}, max={snap_max:.2}, pages={pages}, ckpt={ckpt_kib} KiB, unshare -Urm"
            )),
        ),
        MetricCell::measured(
            rest_p50,
            "ms",
            Some(format!(
                "min={rest_min:.2}, max={rest_max:.2}, background=true, unshare -Urm"
            )),
        ),
    )
}

/// One rootless `runsc checkpoint` + `runsc restore` of `probe snapshot <pages> <naps>`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunscCheckpointSample {
    pub(crate) checkpoint_ms: f64,
    pub(crate) restore_ms: f64,
    pub(crate) checkpoint_bytes: u64,
}

/// Build a minimal rootless OCI `config.json` for `probe snapshot <pages> <naps>`.
pub(crate) fn runsc_oci_config(pages: usize, naps: u64) -> String {
    format!(
        concat!(
            "{{\n",
            "  \"ociVersion\": \"1.0.0\",\n",
            "  \"process\": {{\n",
            "    \"terminal\": false,\n",
            "    \"user\": {{ \"uid\": 0, \"gid\": 0 }},\n",
            "    \"args\": [\"/probe\", \"snapshot\", \"{pages}\", \"{naps}\"],\n",
            "    \"env\": [\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\"],\n",
            "    \"cwd\": \"/\",\n",
            "    \"capabilities\": {{ \"bounding\": [], \"effective\": [], \"inheritable\": [], \"permitted\": [] }},\n",
            "    \"rlimits\": [{{ \"type\": \"RLIMIT_NOFILE\", \"hard\": 1024, \"soft\": 1024 }}],\n",
            "    \"noNewPrivileges\": true\n",
            "  }},\n",
            "  \"root\": {{ \"path\": \"rootfs\", \"readonly\": false }},\n",
            "  \"hostname\": \"rvisor-bench\",\n",
            "  \"mounts\": [\n",
            "    {{ \"destination\": \"/proc\", \"type\": \"proc\", \"source\": \"proc\" }},\n",
            "    {{ \"destination\": \"/dev\", \"type\": \"tmpfs\", \"source\": \"tmpfs\" }},\n",
            "    {{ \"destination\": \"/tmp\", \"type\": \"tmpfs\", \"source\": \"tmpfs\" }}\n",
            "  ],\n",
            "  \"linux\": {{\n",
            "    \"namespaces\": [\n",
            "      {{ \"type\": \"pid\" }},\n",
            "      {{ \"type\": \"ipc\" }},\n",
            "      {{ \"type\": \"uts\" }},\n",
            "      {{ \"type\": \"mount\" }}\n",
            "    ]\n",
            "  }}\n",
            "}}\n"
        ),
        pages = pages,
        naps = naps
    )
}

/// Run `samples` checkpoint/restore cycles of the static probe under `runsc`, each in its own
/// bundle and `--root`, inside `unshare -Urm` (see [`measure_runsc_snapshot_restore`]).
pub(crate) fn runsc_checkpoint_restore_samples(
    runsc_path: &Path,
    platform: &str,
    bin_path: &Path,
    pages: usize,
    naps: u64,
    samples: usize,
    tmp_dir: &Path,
) -> Result<Vec<RunscCheckpointSample>, String> {
    runsc_checkpoint_restore_samples_with_timeout(
        runsc_path,
        platform,
        bin_path,
        pages,
        naps,
        samples,
        tmp_dir,
        Duration::from_secs(20),
    )
}

/// Same as [`runsc_checkpoint_restore_samples`] with an explicit per-sample timeout
/// (used for large dirty memory sizes such as 64 MiB / 256 MiB / 4 GiB).
#[allow(clippy::too_many_arguments)]
pub(crate) fn runsc_checkpoint_restore_samples_with_timeout(
    runsc_path: &Path,
    platform: &str,
    bin_path: &Path,
    pages: usize,
    naps: u64,
    samples: usize,
    tmp_dir: &Path,
    timeout: Duration,
) -> Result<Vec<RunscCheckpointSample>, String> {
    let oci_config = runsc_oci_config(pages, naps);
    let wait_iters = (timeout.as_secs().max(10) * 100).max(2500);

    const SCRIPT: &str = r#"
set -eu
RUNSC="$1"
PLAT="$2"
ROOT="$3"
BUNDLE="$4"
CKPT="$5"
OUT1="$6"
OUT2="$7"
ERRF="$8"
WAIT_ITERS="$9"
C1="rvb-src"
C2="rvb-dst"
cleanup() {
  "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C1" >/dev/null 2>&1 || true
  "$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C2" >/dev/null 2>&1 || true
}
trap cleanup EXIT

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none create --bundle "$BUNDLE" "$C1" >"$OUT1" 2>"$ERRF"
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none start "$C1" >>"$ERRF" 2>&1

READY=0
i=0
while [ "$i" -lt "$WAIT_ITERS" ]; do
  if grep -q "ready" "$OUT1" 2>/dev/null; then
    READY=1
    break
  fi
  sleep 0.005
  i=$((i + 1))
done
if [ "$READY" -ne 1 ]; then
  echo "guest did not print ready within timeout" >&2
  cat "$ERRF" >&2 || true
  exit 1
fi

T0=$(date +%s%N)
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none checkpoint --image-path="$CKPT" "$C1" >>"$ERRF" 2>&1
T1=$(date +%s%N)

CKPT_BYTES=0
for f in "$CKPT"/*; do
  if [ -f "$f" ]; then
    SZ=$(wc -c < "$f")
    CKPT_BYTES=$((CKPT_BYTES + SZ))
  fi
done

"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none delete -force "$C1" >>"$ERRF" 2>&1

T2=$(date +%s%N)
"$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none restore --bundle "$BUNDLE" --image-path="$CKPT" --background=true --detach "$C2" >"$OUT2" 2>>"$ERRF"
T3=$(date +%s%N)

STATE=$("$RUNSC" --root="$ROOT" --platform="$PLAT" --ignore-cgroups --network=none state "$C2" 2>>"$ERRF")
echo "$STATE" | grep -q '"status": "running"'

CKPT_NS=$((T1 - T0))
REST_NS=$((T3 - T2))
echo "ckpt_ns=$CKPT_NS restore_ns=$REST_NS ckpt_bytes=$CKPT_BYTES"
"#;

    let mut out = Vec::with_capacity(samples);
    for trial in 0..samples {
        let trial_dir = tmp_dir.join(format!("runsc-ckpt-t{trial}"));
        let bundle_dir = trial_dir.join("bundle");
        let rootfs_dir = bundle_dir.join("rootfs");
        let root_dir = trial_dir.join("root");
        let ckpt_dir = trial_dir.join("ckpt");
        let out1 = trial_dir.join("out1.log");
        let out2 = trial_dir.join("out2.log");
        let errf = trial_dir.join("err.log");

        let setup_res = (|| -> Result<(), String> {
            fs::create_dir_all(&rootfs_dir).map_err(|e| format!("create rootfs dir: {e}"))?;
            fs::create_dir_all(&root_dir).map_err(|e| format!("create root dir: {e}"))?;
            fs::create_dir_all(&ckpt_dir).map_err(|e| format!("create ckpt dir: {e}"))?;
            fs::copy(bin_path, rootfs_dir.join("probe"))
                .map_err(|e| format!("copy probe into bundle: {e}"))?;
            fs::write(bundle_dir.join("config.json"), &oci_config)
                .map_err(|e| format!("write OCI config.json: {e}"))?;
            Ok(())
        })();
        if let Err(err) = setup_res {
            return Err(format!("OCI bundle setup failed: {err}"));
        }

        let mut cmd = Command::new("unshare");
        cmd.args(["-Urm", "--", "sh", "-c", SCRIPT, "_"])
            .arg(runsc_path)
            .arg(platform)
            .arg(&root_dir)
            .arg(&bundle_dir)
            .arg(&ckpt_dir)
            .arg(&out1)
            .arg(&out2)
            .arg(&errf)
            .arg(wait_iters.to_string());

        match run_cmd_capture(cmd, timeout) {
            Ok((stdout, _)) => {
                let ckpt_ns = parse_kv_f64(&stdout, "ckpt_ns=");
                let rest_ns = parse_kv_f64(&stdout, "restore_ns=");
                let ckpt_bytes = parse_kv_f64(&stdout, "ckpt_bytes=");
                match (ckpt_ns, rest_ns) {
                    (Some(c), Some(r)) if c > 0.0 && r > 0.0 => {
                        out.push(RunscCheckpointSample {
                            checkpoint_ms: c / 1_000_000.0,
                            restore_ms: r / 1_000_000.0,
                            checkpoint_bytes: ckpt_bytes.map_or(0, |b| b as u64),
                        });
                    }
                    _ => {
                        return Err(format!(
                            "unexpected runsc checkpoint/restore output: {}",
                            stdout.trim()
                        ));
                    }
                }
            }
            Err(err) => {
                let err_detail = fs::read_to_string(&errf)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                let full_err = match err_detail {
                    Some(d) => format!("{err}; {d}"),
                    None => err,
                };
                let short = full_err.lines().next().unwrap_or(&full_err);
                return Err(format!("unshare -Urm OCI checkpoint unavailable: {short}"));
            }
        }
    }
    Ok(out)
}

/// Measure live `rvisor-warden` snapshot and lazy restore via
/// `rvisor-warden --run <probe> --snapshot-roundtrip <blob-dir> -- snapshot <pages>`.
///
/// Falls back cleanly to empty cells with an explicit reason if the supplied `rvisor-warden`
/// binary does not support `--snapshot-roundtrip` yet.
fn measure_rvisor_snapshot_restore(
    warden_cmd: impl Fn() -> Command,
    probe: &ProbeArtifact,
    cfg: &RuntimeBenchConfig,
    tmp_dir: &Path,
) -> (MetricCell, MetricCell) {
    let ProbeArtifact::FullStatic { path: bin_path, .. } = probe else {
        let reason = "requires static C probe (`snapshot` mode)";
        return (MetricCell::empty(reason), MetricCell::empty(reason));
    };

    let pages = cfg.pagefault_pages;
    let pages_s = pages.to_string();
    let mut snap_samples = Vec::with_capacity(SNAPSHOT_BENCH_TRIALS);
    let mut rest_samples = Vec::with_capacity(SNAPSHOT_BENCH_TRIALS);
    let mut stw_samples = Vec::with_capacity(SNAPSHOT_BENCH_TRIALS);
    let mut last_data_bytes = 0u64;

    for trial in 0..SNAPSHOT_BENCH_TRIALS {
        let blob_dir = tmp_dir.join(format!("warden-ckpt-t{trial}"));
        let mut cmd = warden_cmd();
        cmd.arg("--run")
            .arg(bin_path)
            .arg("--snapshot-roundtrip")
            .arg(&blob_dir)
            .arg("--")
            .arg("snapshot")
            .arg(&pages_s);

        match run_cmd_capture(cmd, Duration::from_secs(30)) {
            Ok((stdout, _)) => {
                let s_ms = parse_kv_f64(&stdout, "snapshot_ms=");
                let r_ms = parse_kv_f64(&stdout, "restore_ms=");
                match (s_ms, r_ms) {
                    (Some(s), Some(r)) => {
                        snap_samples.push(s);
                        rest_samples.push(r);
                        if let Some(stw) = parse_kv_f64(&stdout, "stw_ms=") {
                            stw_samples.push(stw);
                        }
                        if let Some(b) = parse_kv_f64(&stdout, "data_bytes=") {
                            last_data_bytes = b as u64;
                        }
                    }
                    _ => {
                        let msg = format!(
                            "unexpected warden --snapshot-roundtrip output: {}",
                            stdout.trim()
                        );
                        return (MetricCell::empty(msg.clone()), MetricCell::empty(msg));
                    }
                }
            }
            Err(err) => {
                let short = err.lines().next().unwrap_or(&err);
                let msg = format!("warden snapshot CLI unavailable ({short})");
                return (MetricCell::empty(msg.clone()), MetricCell::empty(msg));
            }
        }
    }

    snap_samples.sort_by(|a, b| a.total_cmp(b));
    rest_samples.sort_by(|a, b| a.total_cmp(b));
    stw_samples.sort_by(|a, b| a.total_cmp(b));

    let snap_p50 = percentile(&snap_samples, 50.0);
    let snap_min = snap_samples.first().copied().unwrap_or(0.0);
    let snap_max = snap_samples.last().copied().unwrap_or(0.0);
    let rest_p50 = percentile(&rest_samples, 50.0);
    let rest_min = rest_samples.first().copied().unwrap_or(0.0);
    let rest_max = rest_samples.last().copied().unwrap_or(0.0);
    let mut snap_detail = format!("min={snap_min:.2}, max={snap_max:.2}, pages={pages}");
    if !stw_samples.is_empty() {
        let stw_p50 = percentile(&stw_samples, 50.0);
        snap_detail.push_str(&format!(", stw={stw_p50:.2} ms"));
    }
    if last_data_bytes > 0 {
        snap_detail.push_str(&format!(", data={} KiB", last_data_bytes / 1024));
    }

    (
        MetricCell::measured(snap_p50, "ms", Some(snap_detail)),
        MetricCell::measured(
            rest_p50,
            "ms",
            Some(format!("min={rest_min:.2}, max={rest_max:.2}, lazy")),
        ),
    )
}

pub(crate) fn parse_kv_f64(stdout: &str, prefix: &str) -> Option<f64> {
    for line in stdout.lines() {
        for tok in line.split_whitespace() {
            if let Some(val) = tok.strip_prefix(prefix)
                && let Ok(parsed) = val.parse::<f64>()
                && parsed.is_finite()
            {
                return Some(parsed);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_kv_f64_handles_multi_token_lines_and_rejects_non_finite() {
        assert_eq!(
            parse_kv_f64(
                "syscall_ns=81.20 iters=100000 total_ns=8120000\n",
                "syscall_ns="
            ),
            Some(81.20)
        );
        assert_eq!(
            parse_kv_f64(
                "page_fault_us=1.226 mmap_and_fault_us=1.289 pages=1024\n",
                "mmap_and_fault_us="
            ),
            Some(1.289)
        );
        assert_eq!(parse_kv_f64("syscall_ns=NaN\n", "syscall_ns="), None);
        assert_eq!(parse_kv_f64("syscall_ns=inf\n", "syscall_ns="), None);
        assert_eq!(parse_kv_f64("syscall_ns=-inf\n", "syscall_ns="), None);
    }

    #[cfg(unix)]
    #[test]
    fn measure_tcp_parses_probe_output_and_keeps_the_probe_reason_for_empty_cells() {
        let run = |script: &'static str| {
            measure_tcp(Path::new("unused"), &move |_: &Path, _: &[&str]| {
                let mut cmd = Command::new("sh");
                cmd.args(["-c", script]);
                cmd
            })
        };
        let reason = |cell: &MetricCell| match cell {
            MetricCell::Empty { reason } => reason.clone(),
            other => panic!("expected an empty cell, got {other:?}"),
        };

        let (rtt, bulk) = run(
            "echo tcp_rtt_p50_ns=11000 tcp_rtt_p99_ns=29000 iters=1000 bulk_bytes=16777216 bulk_ns=8000000",
        );
        assert_eq!(
            rtt,
            MetricCell::measured(11.0, "us", Some("p99=29.00 us, n=1000".to_owned()))
        );
        assert_eq!(
            bulk,
            MetricCell::measured(16777.216, "Mbps", Some("8.00 ms".to_owned()))
        );

        let (rtt, bulk) = run("echo tcp_error=socket errno=38; exit 4");
        assert!(reason(&rtt).ends_with("tcp_error=socket errno=38"));
        assert_eq!(reason(&rtt), reason(&bulk));

        let (rtt, bulk) = run("exit 1");
        assert!(reason(&rtt).starts_with("probe `tcp` mode failed: "));
        assert_eq!(reason(&rtt), reason(&bulk));
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn freestanding_probe_elf_has_no_bss_and_valid_pt_load_segments() {
        const PT_LOAD: u32 = 1;
        const PF_W: u32 = 2;

        let tmp = TempDirGuard::new("rvisor-probe-elf").expect("create temp dir");
        let probe = prepare_probe_binary(&RuntimeBenchConfig::default(), tmp.path())
            .expect("compile freestanding probe");
        let ProbeArtifact::FullStatic { path, freestanding } = probe else {
            panic!("expected FullStatic probe on Linux x86_64/aarch64");
        };
        assert!(
            freestanding,
            "expected freestanding probe on Linux x86_64/aarch64"
        );

        let elf = fs::read(&path).expect("read compiled probe ELF");
        assert!(elf.len() >= 64, "ELF header truncated: {} bytes", elf.len());
        assert_eq!(&elf[0..4], b"\x7fELF", "missing ELF magic");
        assert_eq!(elf[4], 2, "expected ELFCLASS64");
        assert_eq!(elf[5], 1, "expected little-endian ELFDATA2LSB");

        let read_u16 = |off: usize| u16::from_le_bytes([elf[off], elf[off + 1]]);
        let read_u32 =
            |off: usize| u32::from_le_bytes([elf[off], elf[off + 1], elf[off + 2], elf[off + 3]]);
        let read_u64 = |off: usize| {
            u64::from_le_bytes([
                elf[off],
                elf[off + 1],
                elf[off + 2],
                elf[off + 3],
                elf[off + 4],
                elf[off + 5],
                elf[off + 6],
                elf[off + 7],
            ])
        };

        let e_phoff = usize::try_from(read_u64(32)).expect("e_phoff fits usize");
        let e_phentsize = usize::from(read_u16(54));
        let e_phnum = usize::from(read_u16(56));
        assert!(
            e_phentsize >= 56,
            "unexpected ELF64 e_phentsize: {e_phentsize}"
        );
        assert!(e_phnum > 0, "ELF has no program headers");
        let table_end = e_phoff
            .checked_add(e_phnum.checked_mul(e_phentsize).expect("phdr table size"))
            .expect("phdr table end");
        assert!(
            table_end <= elf.len(),
            "program header table extends past EOF ({table_end} > {})",
            elf.len()
        );

        let mut pt_load_count = 0usize;
        for idx in 0..e_phnum {
            let off = e_phoff + idx * e_phentsize;
            let p_type = read_u32(off);
            if p_type != PT_LOAD {
                continue;
            }
            pt_load_count += 1;
            let p_flags = read_u32(off + 4);
            let p_offset = read_u64(off + 8);
            let p_vaddr = read_u64(off + 16);
            let p_filesz = read_u64(off + 32);
            let p_memsz = read_u64(off + 40);

            assert_eq!(
                p_memsz, p_filesz,
                "PT_LOAD[{idx}] has .bss tail (p_memsz={p_memsz:#x} != p_filesz={p_filesz:#x}), which triggers gVisor mapSegment EFAULT on arm64"
            );
            assert_eq!(
                p_vaddr % 4096,
                p_offset % 4096,
                "PT_LOAD[{idx}] has misaligned p_vaddr={p_vaddr:#x} vs p_offset={p_offset:#x}"
            );
            assert!(
                p_offset
                    .checked_add(p_filesz)
                    .expect("p_offset + p_filesz overflow")
                    <= elf.len() as u64,
                "PT_LOAD[{idx}] extends past EOF (p_offset={p_offset:#x}, p_filesz={p_filesz:#x}, file_len={:#x})",
                elf.len()
            );
            assert_eq!(
                p_flags & PF_W,
                0,
                "PT_LOAD[{idx}] is writable (p_flags={p_flags:#x}); freestanding probe should have no writable segments"
            );
        }
        assert!(pt_load_count >= 1, "expected at least one PT_LOAD segment");
    }
}
