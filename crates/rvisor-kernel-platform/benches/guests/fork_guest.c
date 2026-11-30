/*
 * Freestanding static x86-64 guest for the `fork_cost` benchmark: a process that
 * forks, whose child exits at once, and that waits for it, N times.
 *
 *   cc -O2 -static -nostdlib -no-pie -fno-stack-protector -fno-builtin -o fork_guest fork_guest.c
 *
 * Usage: fork_guest [forks] [dirty_pages] [child_touch_pages]
 *   forks              (default 300)  fork + child exit_group + wait4 rounds, timed as a whole
 *   dirty_pages        (default 64)   private anonymous pages the parent writes before the loop
 *                                     and one of which it rewrites after every fork, as a shell
 *                                     with a heap does
 *   child_touch_pages  (default 4)    of those pages the child writes before it exits
 *
 * Raw syscalls only: write, mmap, fork, wait4, clock_gettime, exit_group.
 * Prints `forks=<n> dirty_pages=<n> child_touch_pages=<n> total_ns=<n> ns_per_fork=<n>`.
 */

#include <stdint.h>

#define SYS_WRITE         1L
#define SYS_MMAP          9L
#define SYS_FORK          57L
#define SYS_WAIT4         61L
#define SYS_CLOCK_GETTIME 228L
#define SYS_EXIT_GROUP    231L

#define PAGE 4096UL

static inline int64_t sys6(int64_t nr, int64_t a0, int64_t a1, int64_t a2, int64_t a3, int64_t a4,
                           int64_t a5) {
    int64_t ret;
    register int64_t r10 __asm__("r10") = a3;
    register int64_t r8 __asm__("r8") = a4;
    register int64_t r9 __asm__("r9") = a5;
    __asm__ volatile("syscall"
                     : "=a"(ret)
                     : "a"(nr), "D"(a0), "S"(a1), "d"(a2), "r"(r10), "r"(r8), "r"(r9)
                     : "rcx", "r11", "memory");
    return ret;
}

static uint64_t mono_ns(void) {
    int64_t ts[2] = {0, 0};
    sys6(SYS_CLOCK_GETTIME, 1, (int64_t)ts, 0, 0, 0, 0);
    return (uint64_t)ts[0] * 1000000000ULL + (uint64_t)ts[1];
}

static uint64_t parse_u64(const char *s, uint64_t fallback) {
    if (!s || *s < '0' || *s > '9') return fallback;
    uint64_t v = 0;
    while (*s >= '0' && *s <= '9') v = v * 10 + (uint64_t)(*s++ - '0');
    return v;
}

static char *put_str(char *p, const char *s) {
    while (*s) *p++ = *s++;
    return p;
}

static char *put_u64(char *p, uint64_t v) {
    char tmp[24];
    int n = 0;
    do {
        tmp[n++] = (char)('0' + v % 10);
        v /= 10;
    } while (v);
    while (n) *p++ = tmp[--n];
    return p;
}

__attribute__((noreturn)) static void die(const char *msg, int code) {
    const char *e = msg;
    while (*e) e++;
    sys6(SYS_WRITE, 2, (int64_t)msg, e - msg, 0, 0, 0);
    sys6(SYS_EXIT_GROUP, code, 0, 0, 0, 0, 0);
    __builtin_unreachable();
}

__attribute__((noreturn, used)) static void guest_main(uint64_t *sp) {
    uint64_t argc = sp[0];
    char **argv = (char **)(sp + 1);
    uint64_t forks = parse_u64(argc > 1 ? argv[1] : 0, 300);
    uint64_t dirty = parse_u64(argc > 2 ? argv[2] : 0, 64);
    uint64_t touch = parse_u64(argc > 3 ? argv[3] : 0, 4);
    if (touch > dirty) touch = dirty;

    volatile uint8_t *heap = 0;
    if (dirty) {
        int64_t m = sys6(SYS_MMAP, 0, (int64_t)(dirty * PAGE), 3, 0x22, -1, 0);
        if (m < 0) die("fork_guest: mmap failed\n", 2);
        heap = (volatile uint8_t *)m;
        for (uint64_t i = 0; i < dirty; i++) heap[i * PAGE] = 1;
    }

    uint64_t t0 = mono_ns();
    for (uint64_t i = 0; i < forks; i++) {
        int64_t pid = sys6(SYS_FORK, 0, 0, 0, 0, 0, 0);
        if (pid < 0) die("fork_guest: fork failed\n", 3);
        if (pid == 0) {
            for (uint64_t j = 0; j < touch; j++) heap[j * PAGE] = 2;
            sys6(SYS_EXIT_GROUP, 0, 0, 0, 0, 0, 0);
        }
        if (dirty) heap[(i % dirty) * PAGE] = 3;
        int status = -1;
        if (sys6(SYS_WAIT4, pid, (int64_t)&status, 0, 0, 0, 0) != pid || status != 0)
            die("fork_guest: wait4 failed\n", 4);
    }
    uint64_t total = mono_ns() - t0;

    char buf[160];
    char *p = buf;
    p = put_u64(put_str(p, "forks="), forks);
    p = put_u64(put_str(p, " dirty_pages="), dirty);
    p = put_u64(put_str(p, " child_touch_pages="), touch);
    p = put_u64(put_str(p, " total_ns="), total);
    p = put_u64(put_str(p, " ns_per_fork="), forks ? total / forks : 0);
    *p++ = '\n';
    sys6(SYS_WRITE, 1, (int64_t)buf, p - buf, 0, 0, 0);
    sys6(SYS_EXIT_GROUP, 0, 0, 0, 0, 0, 0);
    __builtin_unreachable();
}

__asm__(".globl _start\n"
        "_start:\n"
        "  mov %rsp, %rdi\n"
        "  and $-16, %rsp\n"
        "  call guest_main\n");
