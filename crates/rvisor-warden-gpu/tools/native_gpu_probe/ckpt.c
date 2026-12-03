// GPU checkpoint probe: CUDA driver checkpoint API result codes and timings on a child
// holding device memory, refusal with unified memory present, Custom Storage symbol
// presence, and whether freezing the target during a Custom Storage copy deadlocks.
// Every step prints its CUresult and keeps going. Checkpoint and Custom Storage entry
// points are resolved with dlsym so an older driver reports them absent.
//
// Modes:
//   ckpt symbols                 driver version and checkpoint symbol presence
//   ckpt hold [MiB]              allocate, print "READY pid=N", verify on a stdin line
//   ckpt serve [MiB]             allocate, print "READY ...", then launch the kernel in a loop
//                                and print one "OP" line per launch with both clocks; after
//                                the first launch and after any gap longer than
//                                CKPT_SERVE_GAP_MS (250) also check every byte and print a
//                                "FULL" line. CKPT_SERVE_PERIOD_MS (10) between launches,
//                                exit 0 after CKPT_SERVE_MAX_S (900). Needs CKPT_PTX.
//   ckpt state <pid>             print cuCheckpointProcessGetState(pid)
//   ckpt cycle <helper> [MiB]    run hold -> helper quiesce -> state -> helper resume -> state -> verify
//   ckpt api [MiB]               lock / checkpoint / restore / unlock on a forked child
//   ckpt uvm [lock]              the same with cuMemAllocManaged memory in the child;
//                                with "lock", lock and unlock only (no checkpoint attempt)
//   ckpt maps                    /dev/nvidia* mappings of a child without and with managed
//                                memory, as /proc/<pid>/maps shows them
//   ckpt custom [MiB] [freeze]   Custom Storage checkpoint+restore (CUDA 13.4+ headers);
//                                with "freeze", SIGSTOP the child during each copy
//
// With CKPT_PTX=<file> (ckpt_kernel.cu built with nvcc -ptx) the child launches a kernel over
// its device memory before the sequence and again after it, and verifies the result.
//
// -DNO_CUSTOM_STORAGE builds without the Custom Storage test (fallback if it fails to
// compile against the installed headers).
//
// Build: cc -O2 -I"$CUDA_HOME/include" ckpt.c -o ckpt -L"$CUDA_HOME/lib64/stubs" -lcuda -ldl -lpthread
#define _GNU_SOURCE
#include <cuda.h>
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#if CUDA_VERSION < 12080
#error "ckpt.c needs CUDA 12.8+ headers (cuCheckpoint* types)"
#endif

#define WATCHDOG_S 30

static double now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return ts.tv_sec * 1e3 + ts.tv_nsec / 1e6;
}

static const char *errname(CUresult r) {
    const char *s = NULL;
    return cuGetErrorName(r, &s) == CUDA_SUCCESS && s ? s : "?";
}

static CUresult report(const char *what, CUresult r, double t0) {
    printf("  %-34s %s (%d) %.2f ms\n", what, errname(r), (int)r, now_ms() - t0);
    fflush(stdout);
    return r;
}

#define FN(name) static __typeof__(&name) p_##name
FN(cuCheckpointProcessGetState);
FN(cuCheckpointProcessLock);
FN(cuCheckpointProcessCheckpoint);
FN(cuCheckpointProcessRestore);
FN(cuCheckpointProcessUnlock);
FN(cuCheckpointProcessGetRestoreThreadId);
static void *p_operation_complete;

static int load(void) {
    void *lib = dlopen("libcuda.so.1", RTLD_NOW | RTLD_GLOBAL);
    if (!lib) {
        printf("  dlopen libcuda.so.1: %s\n", dlerror());
        return 0;
    }
#define LOAD(name) p_##name = (__typeof__(p_##name))dlsym(lib, #name)
    LOAD(cuCheckpointProcessGetState);
    LOAD(cuCheckpointProcessLock);
    LOAD(cuCheckpointProcessCheckpoint);
    LOAD(cuCheckpointProcessRestore);
    LOAD(cuCheckpointProcessUnlock);
    LOAD(cuCheckpointProcessGetRestoreThreadId);
    p_operation_complete = dlsym(lib, "cuCheckpointOperationComplete");
    return p_cuCheckpointProcessGetState && p_cuCheckpointProcessLock &&
           p_cuCheckpointProcessCheckpoint && p_cuCheckpointProcessRestore &&
           p_cuCheckpointProcessUnlock;
}

static int symbols(void) {
    int ver = 0;
    double t0 = now_ms();
    report("cuInit", cuInit(0), t0);
    printf("  cuDriverGetVersion: %s -> %d\n", errname(cuDriverGetVersion(&ver)), ver);
    printf("  compiled against CUDA_VERSION %d\n", CUDA_VERSION);
    int all = load();
    const char *names[] = {"cuCheckpointProcessGetState", "cuCheckpointProcessLock",
                           "cuCheckpointProcessCheckpoint", "cuCheckpointProcessRestore",
                           "cuCheckpointProcessUnlock", "cuCheckpointProcessGetRestoreThreadId",
                           "cuCheckpointOperationComplete"};
    void *lib = dlopen("libcuda.so.1", RTLD_NOW);
    for (size_t i = 0; i < sizeof names / sizeof *names; i++)
        printf("  dlsym %-38s %s\n", names[i], lib && dlsym(lib, names[i]) ? "present" : "absent");
    return all ? 0 : 1;
}

static const char *state(pid_t pid) {
    static char buf[64];
    CUprocessState st;
    CUresult r = p_cuCheckpointProcessGetState(pid, &st);
    if (r != CUDA_SUCCESS) {
        snprintf(buf, sizeof buf, "GetState=%s", errname(r));
        return buf;
    }
    const char *names[] = {"RUNNING", "LOCKED", "CHECKPOINTED", "FAILED"};
    snprintf(buf, sizeof buf, "%d(%s)", (int)st, st < 4 ? names[st] : "other");
    return buf;
}

// Device memory (and optionally managed memory) that the child fills and later verifies.
struct hold {
    CUdeviceptr dev;
    size_t size;
    int *managed;
    size_t managed_n;
    CUfunction add_one;
    unsigned char launches;
};

static unsigned char pattern_byte(size_t pos) {
    uint64_t x = (uint64_t)pos * 0x9e3779b97f4a7c15ULL;
    x = (x ^ (x >> 30)) * 0xbf58476d1ce4e5b9ULL;
    return (unsigned char)((x >> 56) ^ 0xcdU);
}

// One launch of add_one over the device memory; 0 with no kernel loaded.
static CUresult hold_launch(struct hold *h) {
    if (!h->add_one) return CUDA_SUCCESS;
    void *args[] = {&h->dev, &h->size};
    CUresult r = cuLaunchKernel(h->add_one, (unsigned)((h->size + 255) / 256), 1, 1, 256, 1, 1, 0, 0, args, 0);
    if (!r) r = cuCtxSynchronize();
    if (!r) h->launches++;
    return r;
}

static int hold_alloc(struct hold *h, size_t mib, int managed) {
    CUdevice d;
    CUcontext ctx;
    CUresult r;
    h->size = mib << 20;
    if ((r = cuInit(0)) || (r = cuDeviceGet(&d, 0)) || (r = cuDevicePrimaryCtxRetain(&ctx, d)) ||
        (r = cuCtxSetCurrent(ctx)) || (r = cuMemAlloc(&h->dev, h->size))) {
        printf("  child alloc: %s (%d)\n", errname(r), (int)r);
        return 0;
    }
    size_t chunk = h->size < (64 << 20) ? h->size : (64 << 20);
    if (chunk > 0) {
        unsigned char *buf = malloc(chunk);
        if (!buf) {
            printf("  child alloc: host malloc failed\n");
            return 0;
        }
        for (size_t off = 0; off < h->size; off += chunk) {
            size_t n = h->size - off < chunk ? h->size - off : chunk;
            for (size_t i = 0; i < n; i++) buf[i] = pattern_byte(off + i);
            r = cuMemcpyHtoD(h->dev + off, buf, n);
            if (r) {
                printf("  child fill cuMemcpyHtoD: %s (%d)\n", errname(r), (int)r);
                free(buf);
                return 0;
            }
        }
        free(buf);
    }
    const char *ptx = getenv("CKPT_PTX");
    CUmodule mod;
    if (ptx && *ptx &&
        ((r = cuModuleLoad(&mod, ptx)) || (r = cuModuleGetFunction(&h->add_one, mod, "add_one")) ||
         (r = hold_launch(h)))) {
        printf("  child kernel before the sequence: %s (%d)\n", errname(r), (int)r);
        return 0;
    }
    if (managed) {
        h->managed_n = (64 << 20) / sizeof(int);
        r = cuMemAllocManaged((CUdeviceptr *)&h->managed, h->managed_n * sizeof(int),
                              CU_MEM_ATTACH_GLOBAL);
        if (r) {
            printf("  child cuMemAllocManaged: %s (%d)\n", errname(r), (int)r);
            return 0;
        }
        for (size_t i = 0; i < h->managed_n; i++) h->managed[i] = (int)i;
    }
    return cuCtxSynchronize() == CUDA_SUCCESS;
}

// Every byte against the pattern after h->launches launches.
static size_t hold_check_mismatches(struct hold *h, int *copy_ok) {
    *copy_ok = 1;
    size_t chunk = h->size < (64 << 20) ? h->size : (64 << 20);
    unsigned char *buf = chunk ? malloc(chunk) : NULL;
    if (chunk && !buf) {
        *copy_ok = 0;
        return h->size;
    }
    size_t mismatches = 0;
    unsigned char delta = h->launches;
    for (size_t off = 0; off < h->size; off += chunk) {
        size_t n = h->size - off < chunk ? h->size - off : chunk;
        CUresult r = cuMemcpyDtoH(buf, h->dev + off, n);
        if (r) {
            printf("  child verify cuMemcpyDtoH: %s (%d)\n", errname(r), (int)r);
            *copy_ok = 0;
            mismatches += n;
            break;
        }
        for (size_t i = 0; i < n; i++) {
            if (buf[i] != (unsigned char)(pattern_byte(off + i) + delta)) mismatches++;
        }
    }
    for (size_t i = 0; i < h->managed_n; i++) {
        if (h->managed[i] != (int)i) mismatches++;
    }
    free(buf);
    return mismatches;
}

static size_t hold_verify_mismatches(struct hold *h, int *copy_ok) {
    CUresult k = hold_launch(h);
    if (k) {
        printf("  child kernel after the sequence: %s (%d)\n", errname(k), (int)k);
        *copy_ok = 0;
        return h->size ? h->size : 1;
    }
    return hold_check_mismatches(h, copy_ok);
}

static int hold_verify(struct hold *h) {
    int copy_ok = 0;
    size_t mismatches = hold_verify_mismatches(h, &copy_ok);
    return copy_ok && mismatches == 0;
}

static int hold_main(size_t mib, int managed) {
    struct hold h = {0};
    if (!hold_alloc(&h, mib, managed)) return 1;
    printf("READY pid=%d mib=%zu\n", getpid(), mib);
    fflush(stdout);
    char line[64];
    if (!fgets(line, sizeof line, stdin)) return 1;
    int copy_ok = 0;
    size_t mismatches = hold_verify_mismatches(&h, &copy_ok);
    int ok = copy_ok && mismatches == 0;
    printf("VERIFY %s mismatches=%zu\n", ok ? "ok" : "FAIL", mismatches);
    fflush(stdout);
    return ok ? 0 : 1;
}

static uint64_t clock_ns(clockid_t id) {
    struct timespec ts;
    clock_gettime(id, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static uint64_t env_u64(const char *name, uint64_t fallback) {
    const char *v = getenv(name);
    char *end = NULL;
    if (!v || !*v) return fallback;
    unsigned long long n = strtoull(v, &end, 10);
    return end && !*end ? n : fallback;
}

#define SERVE_WINDOW ((size_t)64 << 10)

// One window of device memory, at a position that moves with seq, against the pattern after
// h->launches launches. Its FNV-1a digest goes to *digest. SIZE_MAX when the copy failed.
static size_t serve_sample(struct hold *h, uint64_t seq, unsigned char *buf, uint64_t *digest) {
    size_t n = h->size < SERVE_WINDOW ? h->size : SERVE_WINDOW;
    size_t windows = n ? h->size / n : 1;
    size_t off = (size_t)((seq * 0x9e3779b97f4a7c15ULL) % windows) * n;
    if (n && cuMemcpyDtoH(buf, h->dev + off, n)) return SIZE_MAX;
    size_t mismatches = 0;
    uint64_t d = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) {
        if (buf[i] != (unsigned char)(pattern_byte(off + i) + h->launches)) mismatches++;
        d = (d ^ buf[i]) * 0x100000001b3ULL;
    }
    *digest = d;
    return mismatches;
}

static int serve_main(size_t mib) {
    const char *ptx = getenv("CKPT_PTX");
    if (!ptx || !*ptx) {
        printf("serve needs CKPT_PTX\n");
        return 2;
    }
    uint64_t period_ns = env_u64("CKPT_SERVE_PERIOD_MS", 10) * 1000000ULL;
    uint64_t gap_ns = env_u64("CKPT_SERVE_GAP_MS", 250) * 1000000ULL;
    uint64_t max_ns = env_u64("CKPT_SERVE_MAX_S", 900) * 1000000000ULL;
    struct hold h = {0};
    unsigned char *buf = malloc(SERVE_WINDOW);
    if (!buf || !hold_alloc(&h, mib, 0)) return 1;
    int driver = 0;
    cuDriverGetVersion(&driver);
    printf("READY pid=%d mib=%zu dev_bytes=%zu cuda_driver=%d\n", getpid(), mib, h.size, driver);
    uint64_t began = clock_ns(CLOCK_MONOTONIC);
    uint64_t last_mono = 0, last_real = 0;
    for (uint64_t seq = 0;; seq++) {
        uint64_t mono_start = clock_ns(CLOCK_MONOTONIC);
        CUresult r = hold_launch(&h);
        uint64_t digest = 0;
        size_t bad = r ? 0 : serve_sample(&h, seq, buf, &digest);
        uint64_t mono_done = clock_ns(CLOCK_MONOTONIC), real_done = clock_ns(CLOCK_REALTIME);
        if (r || bad) {
            printf("OP seq=%llu launches=%u launch=%s (%d) mismatches=%zu FAIL\n",
                   (unsigned long long)seq, (unsigned)h.launches, errname(r), (int)r, bad);
            return 1;
        }
        printf("OP seq=%llu launches=%u mono_start_ns=%llu mono_done_ns=%llu real_done_ns=%llu "
               "digest=%016llx ok\n",
               (unsigned long long)seq, (unsigned)h.launches, (unsigned long long)mono_start,
               (unsigned long long)mono_done, (unsigned long long)real_done,
               (unsigned long long)digest);
        // Either clock: a restore may carry one of them across the pause.
        if (seq == 0 || mono_done - last_mono > gap_ns || real_done - last_real > gap_ns) {
            int copy_ok = 0;
            size_t mismatches = hold_check_mismatches(&h, &copy_ok);
            int ok = copy_ok && mismatches == 0;
            mono_done = clock_ns(CLOCK_MONOTONIC);
            real_done = clock_ns(CLOCK_REALTIME);
            printf("FULL seq=%llu launches=%u mismatches=%zu mono_done_ns=%llu real_done_ns=%llu %s\n",
                   (unsigned long long)seq, (unsigned)h.launches, mismatches,
                   (unsigned long long)mono_done, (unsigned long long)real_done, ok ? "ok" : "FAIL");
            if (!ok) return 1;
        }
        last_mono = mono_done;
        last_real = real_done;
        if (mono_done - began > max_ns) {
            printf("DONE ops=%llu\n", (unsigned long long)seq + 1);
            return 0;
        }
        struct timespec nap = {(time_t)(period_ns / 1000000000ULL), (long)(period_ns % 1000000000ULL)};
        nanosleep(&nap, NULL);
    }
}

static const char *state_name_lower(CUprocessState st) {
    static const char *const names[] = {"running", "locked", "checkpointed", "failed"};
    return (unsigned)st < 4 ? names[(unsigned)st] : "unknown";
}

static int state_main(pid_t pid) {
    if (pid <= 0) {
        printf("error=invalid_pid pid=%d\n", (int)pid);
        return 2;
    }
    if (!load()) {
        printf("error=load_libcuda\n");
        return 4;
    }
    CUresult r = cuInit(0);
    if (r != CUDA_SUCCESS) {
        printf("error=cuInit rc=%d name=%s\n", (int)r, errname(r));
        return 1;
    }
    CUprocessState st = (CUprocessState)0;
    r = p_cuCheckpointProcessGetState(pid, &st);
    if (r != CUDA_SUCCESS) {
        printf("error=cuCheckpointProcessGetState rc=%d name=%s\n", (int)r, errname(r));
        return 1;
    }
    printf("state=%s (%d)\n", state_name_lower(st), (int)st);
    return 0;
}

#define CYCLE_WATCHDOG_S 90
#define CYCLE_QUIESCE_TIMEOUT_MS "15000"

static volatile sig_atomic_t g_cycle_abort_sig = 0;

static void cycle_sig_handler(int sig) {
    g_cycle_abort_sig = sig;
}

static int remaining_ms(double deadline) {
    if (g_cycle_abort_sig) return 0;
    double rem = deadline - now_ms();
    if (rem <= 0.0) return 0;
    return rem > 1e9 ? 1000000000 : (int)rem;
}

static void sanitize_line(char *s) {
    size_t len = strlen(s);
    while (len > 0 && (s[len - 1] == '\n' || s[len - 1] == '\r' || s[len - 1] == ' '))
        s[--len] = '\0';
    for (size_t i = 0; i < len; i++) {
        if (s[i] == '\n' || s[i] == '\r' || s[i] == '\t') s[i] = ' ';
        else if (s[i] == '"') s[i] = '\'';
    }
}

struct subcmd_res {
    int exit_code;
    int term_sig;
    int timed_out;
    const char *failed_syscall;
    int failed_errno;
    char out[1024];
    char err[1024];
};

static void append_buf(char *dst, size_t cap, size_t *len, const char *src, ssize_t n) {
    if (n <= 0 || *len + 1 >= cap) return;
    size_t avail = cap - 1 - *len;
    size_t take = (size_t)n < avail ? (size_t)n : avail;
    memcpy(dst + *len, src, take);
    *len += take;
    dst[*len] = '\0';
}

static void close_fd(int *fd) {
    if (*fd >= 0) {
        close(*fd);
        *fd = -1;
    }
}

static void decode_status(int st, int *rc, int *sig) {
    if (WIFEXITED(st)) *rc = WEXITSTATUS(st);
    else if (WIFSIGNALED(st)) *sig = WTERMSIG(st);
}

static int wait_pid_ms(pid_t pid, int *status, int ms, int honor_abort) {
    double end = now_ms() + ms;
    for (;;) {
        pid_t w = waitpid(pid, status, WNOHANG);
        if (w == pid) return 1;
        if (w < 0 && errno != EINTR) return -1;
        if ((honor_abort && g_cycle_abort_sig) || now_ms() >= end) return 0;
        usleep(10000);
    }
}

static int parse_u64_field(const char *p, size_t *out) {
    if (*p < '0' || *p > '9') return 0;
    char *end = NULL;
    errno = 0;
    unsigned long long v = strtoull(p, &end, 10);
    if (errno || end == p || (*end != '\0' && *end != ' ')) return 0;
    *out = (size_t)v;
    return 1;
}

static int parse_unique_u64_field(const char *line, const char *key, size_t *out) {
    size_t klen = strlen(key);
    int found = 0;
    const char *p = line;
    while (*p) {
        while (*p == ' ') p++;
        if (!*p) break;
        const char *tok = p;
        while (*p && *p != ' ') p++;
        if ((size_t)(p - tok) >= klen && strncmp(tok, key, klen) == 0) {
            size_t val = 0;
            if (found || !parse_u64_field(tok + klen, &val)) return 0;
            *out = val;
            found = 1;
        }
    }
    return found;
}

static void run_subcmd(const char *const argv[], int use_path, int close_fd1, int close_fd2,
                       double deadline, struct subcmd_res *res) {
    memset(res, 0, sizeof *res);
    res->exit_code = -1;
    if (remaining_ms(deadline) <= 0) {
        res->timed_out = 1;
        return;
    }

    int out_p[2] = {-1, -1}, err_p[2] = {-1, -1};
    if (pipe(out_p) != 0 || pipe(err_p) != 0) {
        res->failed_syscall = "pipe";
        res->failed_errno = errno;
        close_fd(&out_p[0]);
        close_fd(&out_p[1]);
        return;
    }

    pid_t pid = fork();
    if (pid < 0) {
        res->failed_syscall = "fork";
        res->failed_errno = errno;
        close(out_p[0]);
        close(out_p[1]);
        close(err_p[0]);
        close(err_p[1]);
        return;
    }
    if (pid == 0) {
        if (close_fd1 >= 0) close(close_fd1);
        if (close_fd2 >= 0) close(close_fd2);
        int devnull = open("/dev/null", O_RDONLY);
        if (devnull >= 0) {
            dup2(devnull, STDIN_FILENO);
            if (devnull > STDERR_FILENO) close(devnull);
        }
        dup2(out_p[1], STDOUT_FILENO);
        dup2(err_p[1], STDERR_FILENO);
        close(out_p[0]);
        close(out_p[1]);
        close(err_p[0]);
        close(err_p[1]);
        if (use_path) execvp(argv[0], (char *const *)argv);
        else execv(argv[0], (char *const *)argv);
        int e = errno;
        fprintf(stderr, "exec(%s) errno=%d (%s)\n", argv[0], e, strerror(e));
        _exit(127);
    }

    close(out_p[1]);
    close(err_p[1]);

    struct pollfd pfds[2] = {
        {.fd = out_p[0], .events = POLLIN},
        {.fd = err_p[0], .events = POLLIN},
    };
    char *bufs[2] = {res->out, res->err};
    size_t caps[2] = {sizeof res->out, sizeof res->err};
    size_t lens[2] = {0, 0};
    int reaped = 0, status = 0;
    char tmp[512];

    while (pfds[0].fd >= 0 || pfds[1].fd >= 0 || !reaped) {
        if (!reaped) {
            pid_t w = waitpid(pid, &status, WNOHANG);
            if (w == pid) reaped = 1;
            else if (w < 0 && errno != EINTR) {
                res->failed_syscall = "waitpid";
                res->failed_errno = errno;
                break;
            }
        }
        int rem = remaining_ms(deadline);
        if (rem <= 0) {
            res->timed_out = 1;
            break;
        }
        if (pfds[0].fd < 0 && pfds[1].fd < 0) {
            if (!reaped) usleep(10000);
            continue;
        }
        int pr = poll(pfds, 2, reaped ? 20 : (rem < 50 ? rem : 50));
        if (pr < 0) {
            if (errno == EINTR) continue;
            res->failed_syscall = "poll";
            res->failed_errno = errno;
            break;
        }
        if (pr == 0) {
            if (reaped) break;
            continue;
        }
        for (int i = 0; i < 2; i++) {
            if (pfds[i].fd >= 0 && (pfds[i].revents & (POLLIN | POLLHUP | POLLERR))) {
                ssize_t n = read(pfds[i].fd, tmp, sizeof tmp);
                if (n > 0) append_buf(bufs[i], caps[i], &lens[i], tmp, n);
                else if (n == 0 || (n < 0 && errno != EINTR)) pfds[i].fd = -1;
            }
        }
    }

    close(out_p[0]);
    close(err_p[0]);
    if (!reaped) {
        kill(pid, SIGKILL);
        reaped = wait_pid_ms(pid, &status, 1000, 0) == 1;
    }
    if (reaped) decode_status(status, &res->exit_code, &res->term_sig);
    sanitize_line(res->out);
    sanitize_line(res->err);
}

static int read_until_prefix(int fd, const char *prefix, double deadline, char *out, size_t cap,
                             int *eof_out, int *timed_out, int *sys_errno) {
    size_t plen = strlen(prefix);
    char line[512];
    *eof_out = *timed_out = *sys_errno = 0;
    out[0] = '\0';
    for (;;) {
        size_t len = 0;
        for (;;) {
            int rem = remaining_ms(deadline);
            if (rem <= 0) {
                *timed_out = 1;
                return 0;
            }
            struct pollfd pfd = {.fd = fd, .events = POLLIN};
            int pr = poll(&pfd, 1, rem < 50 ? rem : 50);
            if (pr < 0) {
                if (errno == EINTR) continue;
                *sys_errno = errno;
                return 0;
            }
            if (pr == 0) continue;
            char c;
            ssize_t n = read(fd, &c, 1);
            if (n < 0) {
                if (errno == EINTR) continue;
                *sys_errno = errno;
                return 0;
            }
            if (n == 0) {
                if (len == 0) {
                    *eof_out = 1;
                    return 0;
                }
                break;
            }
            if (c == '\n') break;
            if (len + 1 < sizeof line) line[len++] = c;
        }
        line[len] = '\0';
        sanitize_line(line);
        snprintf(out, cap, "%s", line);
        if (strncmp(line, prefix, plen) == 0) return 1;
    }
}

static void cleanup_target(pid_t target_pid, int *to_fd, int *from_fd,
                           const char *helper_path, int maybe_quiesced) {
    close_fd(to_fd);
    close_fd(from_fd);
    if (target_pid <= 0) return;

    int st = 0;
    int r = wait_pid_ms(target_pid, &st, 0, 0);
    if (r == 1 || (r < 0 && errno == ECHILD)) return;

    kill(target_pid, SIGCONT);
    kill(target_pid, SIGKILL);
    r = wait_pid_ms(target_pid, &st, 2000, 0);
    if (r == 1 || (r < 0 && errno == ECHILD)) return;

    if (maybe_quiesced && helper_path) {
        char pid_str[32];
        snprintf(pid_str, sizeof pid_str, "%d", (int)target_pid);
        const char *rargv[] = {helper_path, "resume", "--pid", pid_str, NULL};
        struct subcmd_res rres;
        g_cycle_abort_sig = 0;
        run_subcmd(rargv, 0, -1, -1, now_ms() + 5000.0, &rres);
        kill(target_pid, SIGCONT);
        kill(target_pid, SIGKILL);
        wait_pid_ms(target_pid, &st, 2000, 0);
    }
}

static void emit_step_fail(const char *step, const char *fmt, ...) {
    char msg[1536];
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(msg, sizeof msg, fmt, ap);
    va_end(ap);
    printf("step=%s %s\nckpt_cycle: FAIL step=%s %s\n", step, msg, step, msg);
    fflush(stdout);
}

static void print_subcmd(const char *prefix, const char *step, const char *extra,
                         const struct subcmd_res *r, double ms) {
    if (r->failed_syscall) {
        printf("%sstep=%s syscall=%s errno=%d (%s) ms=%.2f\n",
               prefix, step, r->failed_syscall, r->failed_errno, strerror(r->failed_errno), ms);
    } else {
        printf("%sstep=%s%s exit=%d sig=%d timeout=%d ms=%.2f out=\"%s\"",
               prefix, step, extra, r->exit_code, r->term_sig, r->timed_out, ms, r->out);
        if (r->err[0]) printf(" err=\"%s\"", r->err);
        putchar('\n');
    }
    fflush(stdout);
}

static int run_cycle_step(const char *step, const char *const argv[], int use_path,
                          const char *expect_prefix, const char *fail_extra,
                          int close_fd1, int close_fd2, double deadline, double *ms_out) {
    struct subcmd_res res;
    double t0 = now_ms();
    run_subcmd(argv, use_path, close_fd1, close_fd2, deadline, &res);
    double ms = now_ms() - t0;
    if (ms_out) *ms_out = ms;
    print_subcmd("", step, "", &res, ms);
    int bad = res.failed_syscall || res.timed_out || res.term_sig || res.exit_code != 0 ||
              (expect_prefix && strncmp(res.out, expect_prefix, strlen(expect_prefix)) != 0);
    if (bad) {
        print_subcmd("ckpt_cycle: FAIL ", step, fail_extra, &res, ms);
        return 0;
    }
    return 1;
}

static int cycle_main(const char *self_exe, const char *helper_path, size_t mib) {
    struct sigaction sa = {0};
    sa.sa_handler = cycle_sig_handler;
    sigaction(SIGALRM, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);
    g_cycle_abort_sig = 0;

    alarm(CYCLE_WATCHDOG_S);
    double deadline = now_ms() + CYCLE_WATCHDOG_S * 1000.0;

    int to_child[2] = {-1, -1}, from_child[2] = {-1, -1};
    pid_t target_pid = -1;
    int maybe_quiesced = 0;

    double t0 = now_ms();
    if (pipe(to_child) != 0 || pipe(from_child) != 0) {
        int e = errno;
        close_fd(&to_child[0]);
        emit_step_fail("spawn_target", "syscall=pipe errno=%d (%s) ms=%.2f",
                       e, strerror(e), now_ms() - t0);
        goto fail;
    }

    char mib_str[32];
    snprintf(mib_str, sizeof mib_str, "%zu", mib);
    target_pid = fork();
    if (target_pid < 0) {
        int e = errno;
        close(to_child[0]);
        close(from_child[1]);
        emit_step_fail("spawn_target", "syscall=fork errno=%d (%s) ms=%.2f",
                       e, strerror(e), now_ms() - t0);
        goto fail;
    }
    if (target_pid == 0) {
        dup2(to_child[0], STDIN_FILENO);
        dup2(from_child[1], STDOUT_FILENO);
        dup2(from_child[1], STDERR_FILENO);
        close(to_child[0]);
        close(to_child[1]);
        close(from_child[0]);
        close(from_child[1]);
        const char *hargv[] = {self_exe, "hold", mib_str, NULL};
        execvp(self_exe, (char *const *)hargv);
        int e = errno;
        fprintf(stderr, "exec(%s hold) errno=%d (%s)\n", self_exe, e, strerror(e));
        _exit(127);
    }
    close_fd(&to_child[0]);
    close_fd(&from_child[1]);

    char out[512];
    int eof = 0, timed_out = 0, sys_errno = 0;
    int got_ready = read_until_prefix(from_child[0], "READY ", deadline, out, sizeof out,
                                      &eof, &timed_out, &sys_errno);
    double spawn_ms = now_ms() - t0;
    if (!got_ready) {
        int st = 0, rc = -1, sig = 0;
        if (waitpid(target_pid, &st, WNOHANG) == target_pid) {
            target_pid = -1;
            decode_status(st, &rc, &sig);
        }
        printf("step=spawn_target failed eof=%d timeout=%d errno=%d exit=%d sig=%d ms=%.2f out=\"%s\"\n",
               eof, timed_out, sys_errno, rc, sig, spawn_ms, out);
        printf("ckpt_cycle: FAIL step=spawn_target eof=%d timeout=%d errno=%d exit=%d sig=%d ms=%.2f out=\"%s\"\n",
               eof, timed_out, sys_errno, rc, sig, spawn_ms, out);
        fflush(stdout);
        goto fail;
    }
    size_t parsed_pid = 0;
    pid_t ready_pid = (strncmp(out, "READY pid=", 10) == 0 && parse_u64_field(out + 10, &parsed_pid) &&
                       parsed_pid > 0 && parsed_pid <= (size_t)INT_MAX)
                          ? (pid_t)parsed_pid
                          : 0;
    if (ready_pid != target_pid) {
        emit_step_fail("spawn_target", "pid_mismatch fork_pid=%d ready_pid=%d ms=%.2f",
                       (int)target_pid, (int)ready_pid, spawn_ms);
        goto fail;
    }
    printf("step=spawn_target ok pid=%d mib=%zu ms=%.2f\n", (int)target_pid, mib, spawn_ms);
    fflush(stdout);

    char pid_str[32];
    snprintf(pid_str, sizeof pid_str, "%d", (int)target_pid);

    double quiesce_ms = 0.0, resume_ms = 0.0;
    maybe_quiesced = 1;
    const char *qargv[] = {
        helper_path, "quiesce", "--timeout-ms", CYCLE_QUIESCE_TIMEOUT_MS, "--pid", pid_str, NULL};
    if (!run_cycle_step("quiesce", qargv, 0, NULL, "", to_child[1], from_child[0], deadline,
                        &quiesce_ms))
        goto fail;

    const char *sargv[] = {self_exe, "state", pid_str, NULL};
    if (!run_cycle_step("state_after_quiesce", sargv, 1, "state=checkpointed",
                        " expected=checkpointed", to_child[1], from_child[0], deadline, NULL))
        goto fail;

    const char *rargv[] = {helper_path, "resume", "--pid", pid_str, NULL};
    if (!run_cycle_step("resume", rargv, 0, NULL, "", to_child[1], from_child[0], deadline,
                        &resume_ms))
        goto fail;

    if (!run_cycle_step("state_after_resume", sargv, 1, "state=running", " expected=running",
                        to_child[1], from_child[0], deadline, NULL))
        goto fail;
    maybe_quiesced = 0;

    t0 = now_ms();
    const char msg[] = "verify\n";
    for (size_t sent = 0; sent < sizeof(msg) - 1;) {
        ssize_t w = write(to_child[1], msg + sent, (sizeof(msg) - 1) - sent);
        if (w > 0) {
            sent += (size_t)w;
        } else if (w < 0 && errno == EINTR) {
            if (remaining_ms(deadline) <= 0) {
                emit_step_fail("verify", "timeout=1 ms=%.2f", now_ms() - t0);
                goto fail;
            }
        } else {
            int e = w < 0 ? errno : EIO;
            emit_step_fail("verify", "syscall=write errno=%d (%s) ms=%.2f",
                           e, strerror(e), now_ms() - t0);
            goto fail;
        }
    }
    close_fd(&to_child[1]);

    int got_verify = read_until_prefix(from_child[0], "VERIFY ", deadline, out, sizeof out,
                                       &eof, &timed_out, &sys_errno);
    close_fd(&from_child[0]);

    int target_st = 0, target_reaped = 0;
    int wr = wait_pid_ms(target_pid, &target_st, remaining_ms(deadline), 1);
    if (wr == 1) {
        target_reaped = 1;
        target_pid = -1;
    } else if (wr < 0) {
        if (!sys_errno) sys_errno = errno;
    } else {
        timed_out = 1;
    }
    double verify_ms = now_ms() - t0;

    int target_rc = -1, target_sig = 0;
    if (target_reaped) decode_status(target_st, &target_rc, &target_sig);

    int verify_ok = 0;
    size_t mismatches = 1;
    if (got_verify) {
        size_t parsed = 0;
        int mm_ok = parse_unique_u64_field(out, "mismatches=", &parsed);
        if (mm_ok) mismatches = parsed;
        if (mm_ok && strncmp(out, "VERIFY ok ", 10) == 0 && mismatches == 0) verify_ok = 1;
    }

    printf("step=verify exit=%d sig=%d timeout=%d mismatches=%zu ms=%.2f out=\"%s\"\n",
           target_rc, target_sig, timed_out, mismatches, verify_ms, out);
    fflush(stdout);

    if (!verify_ok || !target_reaped || target_rc != 0 || target_sig != 0 || timed_out || sys_errno) {
        printf("ckpt_cycle: FAIL step=verify exit=%d sig=%d timeout=%d errno=%d mismatches=%zu ms=%.2f out=\"%s\"\n",
               target_rc, target_sig, timed_out, sys_errno, mismatches, verify_ms, out);
        fflush(stdout);
        goto fail;
    }

    alarm(0);
    printf("ckpt_cycle: OK quiesce_ms=%.2f resume_ms=%.2f mismatches=0\n", quiesce_ms, resume_ms);
    fflush(stdout);
    return 0;

fail:
    alarm(0);
    cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, maybe_quiesced);
    return 1;
}

static int wait_byte(int sock, int secs, char *out) {
    struct pollfd p = {.fd = sock, .events = POLLIN};
    return poll(&p, 1, secs * 1000) == 1 && read(sock, out, 1) == 1;
}

struct child {
    pid_t pid;
    int sock;
};

// Forks before the parent touches CUDA (CUDA is not fork-safe).
static int spawn(struct child *c, size_t mib, int managed) {
    int sv[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) return 0;
    c->pid = fork();
    if (c->pid == 0) {
        close(sv[1]);
        struct hold h = {0};
        char b = hold_alloc(&h, mib, managed) ? 'R' : 'E';
        if (write(sv[0], &b, 1) != 1 || b == 'E') _exit(1);
        if (!wait_byte(sv[0], 600, &b)) _exit(1);
        b = hold_verify(&h) ? '1' : '0';
        _exit(write(sv[0], &b, 1) == 1 && b == '1' ? 0 : 1);
    }
    close(sv[0]);
    c->sock = sv[1];
    char b = 0;
    if (!wait_byte(c->sock, 120, &b) || b != 'R') {
        printf("  child pid=%d failed to allocate (%c)\n", c->pid, b ? b : '-');
        return 0;
    }
    const char *ptx = getenv("CKPT_PTX");
    printf("  child pid=%d holds %zu MiB device memory%s%s\n", c->pid, mib,
           managed ? " + 64 MiB managed (UVM)" : "",
           ptx && *ptx ? "; kernel launched before, and again before verify" : "");
    return 1;
}

static void finish(struct child *c) {
    char b = 'V';
    int ok = write(c->sock, &b, 1) == 1 && wait_byte(c->sock, 120, &b);
    printf("  child verify after the sequence: %s\n", ok ? (b == '1' ? "ok" : "FAIL") : "no reply");
    kill(c->pid, SIGCONT);
    if (wait_pid_ms(c->pid, NULL, 10000, 0) == 0) {
        kill(c->pid, SIGKILL);
        waitpid(c->pid, NULL, 0);
        printf("  child killed (did not exit)\n");
    }
    close(c->sock);
}

static int api(size_t mib, int managed, int lock_only) {
    struct child c;
    if (!spawn(&c, mib, managed)) return 1;
    if (!load()) {
        printf("  checkpoint driver API absent in libcuda.so.1\n");
        finish(&c);
        return 1;
    }
    double t0 = now_ms();
    report("parent cuInit", cuInit(0), t0);
    printf("  state before: %s\n", state(c.pid));
    CUcheckpointLockArgs la;
    memset(&la, 0, sizeof la);
    la.timeoutMs = 10000;
    double pause0 = now_ms();
    CUresult lock = report("cuCheckpointProcessLock", p_cuCheckpointProcessLock(c.pid, &la), pause0);
    printf("  state: %s\n", state(c.pid));
    if (p_cuCheckpointProcessGetRestoreThreadId) {
        int tid = 0;
        t0 = now_ms();
        report("cuCheckpointProcessGetRestoreThreadId",
               p_cuCheckpointProcessGetRestoreThreadId(c.pid, &tid), t0);
        printf("  restore thread tid=%d\n", tid);
    }
    CUcheckpointCheckpointArgs ca;
    memset(&ca, 0, sizeof ca);
    CUresult ckpt = CUDA_ERROR_UNKNOWN;
    if (!lock_only) {
        t0 = now_ms();
        ckpt = report("cuCheckpointProcessCheckpoint", p_cuCheckpointProcessCheckpoint(c.pid, &ca), t0);
        printf("  state: %s\n", state(c.pid));
    }
    if (ckpt == CUDA_SUCCESS) {
        t0 = now_ms();
        report("cuCheckpointProcessRestore", p_cuCheckpointProcessRestore(c.pid, NULL), t0);
        printf("  state: %s\n", state(c.pid));
    }
    if (lock == CUDA_SUCCESS) {
        t0 = now_ms();
        report("cuCheckpointProcessUnlock", p_cuCheckpointProcessUnlock(c.pid, NULL), t0);
        printf("  state: %s\n", state(c.pid));
        printf("  lock->unlock pause: %.2f ms\n", now_ms() - pause0);
    }
    finish(&c);
    return 0;
}

// Counts and sizes only: addresses are not printed.
static int maps_of(struct child *c, const char *label) {
    char path[64], line[512];
    snprintf(path, sizeof path, "/proc/%d/maps", c->pid);
    FILE *f = fopen(path, "r");
    if (!f) {
        printf("  %s: cannot read %s: %s\n", label, path, strerror(errno));
        return 1;
    }
    unsigned long uvm_n = 0, uvm_kib = 0, other_n = 0, other_kib = 0;
    while (fgets(line, sizeof line, f)) {
        unsigned long lo, hi;
        if (!strstr(line, "/dev/nvidia") || sscanf(line, "%lx-%lx", &lo, &hi) != 2) continue;
        const char *uvm = strstr(line, "/dev/nvidia-uvm");
        if (uvm && (uvm[15] == '\n' || uvm[15] == ' ' || !uvm[15])) uvm_n++, uvm_kib += (hi - lo) >> 10;
        else other_n++, other_kib += (hi - lo) >> 10;
    }
    fclose(f);
    printf("  %s: /dev/nvidia-uvm mappings=%lu (%lu KiB), other /dev/nvidia* mappings=%lu (%lu KiB)\n",
           label, uvm_n, uvm_kib, other_n, other_kib);
    return 0;
}

static int maps(void) {
    for (int managed = 0; managed < 2; managed++) {
        struct child c;
        if (!spawn(&c, 64, managed)) return 1;
        int rc = maps_of(&c, managed ? "device + managed memory" : "device memory only");
        finish(&c);
        if (rc) return rc;
    }
    return 0;
}

#if CUDA_VERSION >= 13040 && !defined(NO_CUSTOM_STORAGE)
typedef __typeof__(&cuCheckpointOperationComplete) op_complete_fn;

// The device<->host copy and cuCheckpointOperationComplete, run on a worker thread so a
// hang is observable.
struct job {
    CUcheckpointCustomStorageInfo *info;
    void **host;
    int restore;
    volatile int done;
    CUresult rc;
    const char *where;
    double ms;
};

static void *copy_job(void *arg) {
    struct job *j = arg;
    double t0 = now_ms();
    CUresult r = CUDA_SUCCESS;
    for (unsigned i = 0; r == CUDA_SUCCESS && i < j->info->deviceCount; i++) {
        CUcheckpointCustomStoragePerDeviceData *gpu = &j->info->perDeviceData[i];
        CUcontext ctx;
        if ((r = cuStreamGetCtx(gpu->stream, &ctx)) || (r = cuCtxSetCurrent(ctx))) {
            j->where = "context";
            break;
        }
        if (j->restore) {
            j->where = "cuMemcpyHtoDAsync";
            r = cuMemcpyHtoDAsync(gpu->devPtr, j->host[i], gpu->size, gpu->stream);
        } else {
            j->where = "cuMemAllocHost/cuMemcpyDtoHAsync";
            if (!(r = cuMemAllocHost(&j->host[i], gpu->size)) &&
                !(r = cuMemcpyDtoHAsync(j->host[i], gpu->devPtr, gpu->size, gpu->stream)))
                r = cuStreamSynchronize(gpu->stream);
        }
    }
    if (r == CUDA_SUCCESS) {
        j->where = "cuCheckpointOperationComplete";
        r = ((op_complete_fn)p_operation_complete)(j->info->handle);
    }
    j->rc = r;
    j->ms = now_ms() - t0;
    __atomic_store_n(&j->done, 1, __ATOMIC_SEQ_CST);
    return NULL;
}

static int wait_job(struct job *j, int secs) {
    for (int i = 0; i < secs * 100; i++) {
        if (__atomic_load_n(&j->done, __ATOMIC_SEQ_CST)) return 1;
        usleep(10000);
    }
    return 0;
}

static void freeze(pid_t pid) {
    int st = 0;
    kill(pid, SIGSTOP);
    int stopped = waitpid(pid, &st, WUNTRACED) == pid && WIFSTOPPED(st);
    printf("  target frozen with SIGSTOP: %s\n", stopped ? "yes" : "no");
}

// Returns 1 if the job completed (possibly only after thawing the target).
static int run_job(struct job *j, pid_t pid, int frozen) {
    pthread_t t;
    pthread_create(&t, NULL, copy_job, j);
    pthread_detach(t);
    int done = wait_job(j, WATCHDOG_S);
    if (!done) {
        printf("  TIMEOUT: copy+OperationComplete not done after %d s%s (stuck in %s)\n",
               WATCHDOG_S, frozen ? " with the target frozen" : "", j->where);
        if (frozen) {
            kill(pid, SIGCONT);
            done = wait_job(j, WATCHDOG_S);
            printf("  after SIGCONT: %s\n", done ? "completed" : "still stuck");
        }
    } else if (frozen) {
        kill(pid, SIGCONT);
    }
    if (done)
        printf("  %s copy+OperationComplete: %s (%d) at %s, %.2f ms%s\n",
               j->restore ? "restore" : "checkpoint", errname(j->rc), (int)j->rc, j->where,
               j->ms, frozen ? " (target frozen throughout)" : "");
    return done;
}

static int custom(size_t mib, int frz) {
    struct child c;
    if (!spawn(&c, mib, 0)) return 1;
    if (!load() || !p_operation_complete) {
        printf("  cuCheckpointOperationComplete absent in libcuda.so.1: Custom Storage unavailable\n");
        finish(&c);
        return 0;
    }
    double t0 = now_ms();
    report("parent cuInit", cuInit(0), t0);
    int n = 0;
    cuDeviceGetCount(&n);
    for (int i = 0; i < n; i++) {
        CUdevice d;
        CUcontext ctx;
        cuDeviceGet(&d, i);
        t0 = now_ms();
        report("parent cuDevicePrimaryCtxRetain", cuDevicePrimaryCtxRetain(&ctx, d), t0);
    }
    void *host[64] = {0};
    double pause0 = now_ms();
    if (report("cuCheckpointProcessLock", p_cuCheckpointProcessLock(c.pid, NULL), pause0)) {
        finish(&c);
        return 1;
    }
    CUcheckpointCustomStorageInfo *info = NULL;
    CUcheckpointCheckpointArgs ca;
    memset(&ca, 0, sizeof ca);
    ca.customStorageInfo_out = &info;
    t0 = now_ms();
    CUresult r = report("cuCheckpointProcessCheckpoint(custom)",
                        p_cuCheckpointProcessCheckpoint(c.pid, &ca), t0);
    printf("  state: %s\n", state(c.pid));
    if (r || !info || info->deviceCount > 64) {
        printf("  no Custom Storage info (info=%p)\n", (void *)info);
        p_cuCheckpointProcessUnlock(c.pid, NULL);
        finish(&c);
        return 1;
    }
    // The driver owns info and may free it in cuCheckpointOperationComplete.
    unsigned ndev = info->deviceCount;
    for (unsigned i = 0; i < ndev; i++)
        printf("  device %u: %zu bytes to copy\n", i, (size_t)info->perDeviceData[i].size);
    if (frz) freeze(c.pid);
    struct job ck = {.info = info, .host = host, .restore = 0, .where = "start"};
    if (!run_job(&ck, c.pid, frz) || ck.rc) {
        finish(&c);
        _exit(1);
    }
    printf("  state: %s\n", state(c.pid));
    CUcheckpointCustomStorageInfo *rinfo = NULL;
    CUcheckpointRestoreArgs ra;
    memset(&ra, 0, sizeof ra);
    ra.customStorageInfo_out = &rinfo;
    t0 = now_ms();
    r = report("cuCheckpointProcessRestore(custom)", p_cuCheckpointProcessRestore(c.pid, &ra), t0);
    printf("  state: %s\n", state(c.pid));
    if (r || !rinfo || rinfo->deviceCount != ndev) {
        finish(&c);
        _exit(1);
    }
    if (frz) freeze(c.pid);
    struct job rs = {.info = rinfo, .host = host, .restore = 1, .where = "start"};
    if (!run_job(&rs, c.pid, frz) || rs.rc) {
        finish(&c);
        _exit(1);
    }
    t0 = now_ms();
    report("cuCheckpointProcessUnlock", p_cuCheckpointProcessUnlock(c.pid, NULL), t0);
    printf("  state: %s\n", state(c.pid));
    printf("  lock->unlock pause: %.2f ms\n", now_ms() - pause0);
    for (unsigned i = 0; i < ndev; i++) cuMemFreeHost(host[i]);
    finish(&c);
    return 0;
}
#else
static int custom(size_t mib, int frz) {
    (void)mib;
    (void)frz;
    int present = load() && p_operation_complete;
    printf("  Custom Storage test not compiled (CUDA_VERSION %d, needs 13040+ headers); "
           "cuCheckpointOperationComplete in libcuda.so.1: %s\n",
           CUDA_VERSION, present ? "present" : "absent");
    return 0;
}
#endif

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IOLBF, 0);
    const char *mode = argc > 1 ? argv[1] : "";
    size_t mib = argc > 2 ? strtoul(argv[2], NULL, 10) : 256;
    if (!strcmp(mode, "symbols")) return symbols();
    if (!strcmp(mode, "hold")) return hold_main(mib, argc > 3 && !strcmp(argv[3], "managed"));
    if (!strcmp(mode, "serve")) return serve_main(mib);
    if (!strcmp(mode, "state")) {
        if (argc < 3) {
            fprintf(stderr, "usage: ckpt state <pid>\n");
            return 2;
        }
        return state_main((pid_t)strtol(argv[2], NULL, 10));
    }
    if (!strcmp(mode, "cycle")) {
        if (argc < 3) {
            fprintf(stderr, "usage: ckpt cycle <helper-path> [MiB]\n");
            return 2;
        }
        size_t cycle_mib = argc > 3 ? strtoul(argv[3], NULL, 10) : 64;
        return cycle_main(argv[0], argv[2], cycle_mib);
    }
    if (!strcmp(mode, "api")) return api(mib, 0, 0);
    if (!strcmp(mode, "uvm")) return api(64, 1, argc > 2 && !strcmp(argv[2], "lock"));
    if (!strcmp(mode, "maps")) return maps();
    if (!strcmp(mode, "custom")) return custom(mib, argc > 3 && !strcmp(argv[3], "freeze"));
    fprintf(stderr,
            "usage: ckpt symbols|hold [MiB]|serve [MiB]|state <pid>|cycle <helper> [MiB]|api [MiB]|uvm [lock]|maps|custom [MiB] [freeze]\n");
    return 2;
}
