/*
 * Freestanding static Linux guest benchmark binary (x86-64 and arm64) for the
 * 3-column (native Linux | runsc | rvisor) syscall and page-fault scoreboard.
 *
 * Compiled with:
 *   cc -O2 -static -nostdlib -no-pie -fno-stack-protector -fno-builtin -o scoreboard_guest scoreboard_guest.c
 *
 * Uses ONLY 6 raw Linux syscalls (all implemented in Gate G1 rvisor-kernel-sys):
 *   x86-64:  SYS_write (1),  SYS_mmap (9),   SYS_munmap (11),  SYS_getpid (39),
 *            SYS_clock_gettime (228), SYS_exit_group (231).
 *   aarch64: SYS_write (64), SYS_mmap (222), SYS_munmap (215), SYS_getpid (172),
 *            SYS_clock_gettime (113), SYS_exit_group (94).
 *
 * Zero libc startup noise (no brk/arch_prctl/ioctl/fstat/rseq/openat), so the exact
 * same static ELF64 binary (about 9.8 KiB on x86-64, 4 KiB on arm64) executes identically under native Linux, gVisor
 * `runsc` (--platform=systrap|kvm|ptrace), rvisor platform backends, and rvisor-warden.
 *
 * Usage:
 *   scoreboard_guest noop                 (immediate exit 0; startup latency probe)
 *   scoreboard_guest syscall [iters]      (default iters=100000, warmup=500)
 *   scoreboard_guest pagefault [pages]    (default pages=1024 -> 4 MiB anonymous mmap)
 *   scoreboard_guest writeio [iters]      (default iters=20000, warmup=500; 16B write to fd 2)
 */

#include <stdint.h>

#if defined(__x86_64__)
#define SYS_WRITE         1L
#define SYS_MMAP          9L
#define SYS_MUNMAP        11L
#define SYS_GETPID        39L
#define SYS_CLOCK_GETTIME 228L
#define SYS_EXIT_GROUP    231L
#elif defined(__aarch64__)
#define SYS_WRITE         64L
#define SYS_MMAP          222L
#define SYS_MUNMAP        215L
#define SYS_GETPID        172L
#define SYS_CLOCK_GETTIME 113L
#define SYS_EXIT_GROUP    94L
#else
#error "scoreboard_guest.c supports Linux x86_64 and aarch64"
#endif

#define CLOCK_MONOTONIC   1L
#define PROT_READ         1L
#define PROT_WRITE        2L
#define MAP_PRIVATE       0x02L
#define MAP_ANONYMOUS     0x20L

struct timespec_k {
    int64_t tv_sec;
    int64_t tv_nsec;
};

#if defined(__x86_64__)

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

static inline int64_t raw_syscall6(
    int64_t nr,
    int64_t a0,
    int64_t a1,
    int64_t a2,
    int64_t a3,
    int64_t a4,
    int64_t a5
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

#elif defined(__aarch64__)

static inline int64_t raw_syscall0(int64_t nr) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0");
    __asm__ volatile(
        "svc #0"
        : "=r"(x0)
        : "r"(x8)
        : "memory"
    );
    return x0;
}

static inline int64_t raw_syscall1(int64_t nr, int64_t a0) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    __asm__ volatile(
        "svc #0"
        : "+r"(x0)
        : "r"(x8)
        : "memory"
    );
    return x0;
}

static inline int64_t raw_syscall2(int64_t nr, int64_t a0, int64_t a1) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    __asm__ volatile(
        "svc #0"
        : "+r"(x0)
        : "r"(x8), "r"(x1)
        : "memory"
    );
    return x0;
}

static inline int64_t raw_syscall3(int64_t nr, int64_t a0, int64_t a1, int64_t a2) {
    register int64_t x8 __asm__("x8") = nr;
    register int64_t x0 __asm__("x0") = a0;
    register int64_t x1 __asm__("x1") = a1;
    register int64_t x2 __asm__("x2") = a2;
    __asm__ volatile(
        "svc #0"
        : "+r"(x0)
        : "r"(x8), "r"(x1), "r"(x2)
        : "memory"
    );
    return x0;
}

static inline int64_t raw_syscall6(
    int64_t nr,
    int64_t a0,
    int64_t a1,
    int64_t a2,
    int64_t a3,
    int64_t a4,
    int64_t a5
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

#endif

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
    while (*s) {
        *p++ = *s++;
    }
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
    while (n > 0) {
        *p++ = tmp[--n];
    }
    return p;
}

static char *append_fixed(char *p, uint64_t scaled, int frac_digits) {
    uint64_t scale = 1;
    for (int i = 0; i < frac_digits; i++) scale *= 10ULL;
    p = append_u64(p, scaled / scale);
    *p++ = '.';
    uint64_t rem = scaled % scale;
    for (int i = frac_digits - 1; i >= 0; i--) {
        uint64_t div = 1;
        for (int j = 0; j < i; j++) div *= 10ULL;
        *p++ = (char)('0' + ((rem / div) % 10ULL));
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

static int run_main(int argc, char **argv) {
    char out[256];
    char *p = out;

    if (argc >= 2 && str_eq(argv[1], "noop")) {
        return 0;
    }

    if (argc < 2 || str_eq(argv[1], "syscall")) {
        uint64_t iters = (argc >= 3) ? parse_u64(argv[2], 100000ULL) : 100000ULL;
        uint64_t sink = 0;
        for (uint64_t i = 0; i < 500ULL; i++) {
            sink += (uint64_t)raw_syscall0(SYS_GETPID);
        }
        uint64_t t0 = mono_ns();
        for (uint64_t i = 0; i < iters; i++) {
            sink += (uint64_t)raw_syscall0(SYS_GETPID);
        }
        uint64_t dt = mono_ns() - t0;
        if (sink == 0xffffffffffffffffULL) {
            return 99;
        }
        /* syscall_ns with 2 fractional digits */
        uint64_t ns_x100 = (dt * 100ULL + (iters / 2ULL)) / iters;
        p = append_str(p, "syscall_ns=");
        p = append_fixed(p, ns_x100, 2);
        p = append_str(p, " iters=");
        p = append_u64(p, iters);
        p = append_str(p, " total_ns=");
        p = append_u64(p, dt);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return 0;
    }

    if (str_eq(argv[1], "writeio")) {
        uint64_t iters = (argc >= 3) ? parse_u64(argv[2], 20000ULL) : 20000ULL;
        const char payload[16] = "rvisor-k2-io!!!\n";
        uint64_t sink = 0;
        for (uint64_t i = 0; i < 500ULL; i++) {
            int64_t n = raw_syscall3(SYS_WRITE, 2, (int64_t)payload, 16);
            if (n != 16) return 3;
            sink += (uint64_t)n;
        }
        uint64_t t0 = mono_ns();
        for (uint64_t i = 0; i < iters; i++) {
            int64_t n = raw_syscall3(SYS_WRITE, 2, (int64_t)payload, 16);
            if (n != 16) return 4;
            sink += (uint64_t)n;
        }
        uint64_t dt = mono_ns() - t0;
        if (sink == 0ULL) {
            return 98;
        }
        uint64_t ns_x100 = (dt * 100ULL + (iters / 2ULL)) / iters;
        p = append_str(p, "writeio_ns=");
        p = append_fixed(p, ns_x100, 2);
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
        uint64_t len = pages * 4096ULL;

        uint64_t t_mmap0 = mono_ns();
        int64_t mapped = raw_syscall6(
            SYS_MMAP,
            0,
            (int64_t)len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0
        );
        if (mapped < 0 && mapped > -4096) {
            return 2;
        }
        uint64_t t_touch0 = mono_ns();
        volatile uint8_t *buf = (volatile uint8_t *)(uintptr_t)mapped;
        for (uint64_t i = 0; i < pages; i++) {
            buf[i * 4096ULL] = (uint8_t)(i & 0xffU);
        }
        uint64_t t_end = mono_ns();
        raw_syscall2(SYS_MUNMAP, mapped, (int64_t)len);

        uint64_t dt_touch = t_end - t_touch0;
        uint64_t dt_total = t_end - t_mmap0;
        /* page_fault_us = dt_ns / (pages * 1000) -> x1000 = dt_ns / pages */
        uint64_t touch_us_x1000 = (dt_touch + (pages / 2ULL)) / pages;
        uint64_t total_us_x1000 = (dt_total + (pages / 2ULL)) / pages;

        p = append_str(p, "page_fault_us=");
        p = append_fixed(p, touch_us_x1000, 3);
        p = append_str(p, " mmap_and_fault_us=");
        p = append_fixed(p, total_us_x1000, 3);
        p = append_str(p, " pages=");
        p = append_u64(p, pages);
        p = append_str(p, " touch_ns=");
        p = append_u64(p, dt_touch);
        p = append_str(p, " total_ns=");
        p = append_u64(p, dt_total);
        *p++ = '\n';
        write_stdout(out, (uint64_t)(p - out));
        return 0;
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
__attribute__((naked, noreturn))
void _start(void) {
    __asm__ volatile(
        "xor %rbp, %rbp\n"
        "mov %rsp, %rdi\n"
        "and $-16, %rsp\n"
        "call c_start\n"
        "ud2\n"
    );
}
#elif defined(__aarch64__)
__asm__(
    ".pushsection .text\n"
    ".global _start\n"
    ".type _start, %function\n"
    "_start:\n"
    "    mov x29, xzr\n"
    "    mov x30, xzr\n"
    "    mov x0, sp\n"
    "    and sp, x0, #-16\n"
    "    bl c_start\n"
    "    udf #0\n"
    ".size _start, .-_start\n"
    ".popsection\n"
);
#endif
