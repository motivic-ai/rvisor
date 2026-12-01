// GPU checkpoint probe: CUDA driver checkpoint API result codes and timings on a child
// holding device memory, refusal with unified memory present, Custom Storage symbol
// presence, and whether freezing the target during a Custom Storage copy deadlocks.
// Every step prints its CUresult and keeps going. Checkpoint and Custom Storage entry
// points are resolved with dlsym so an older driver reports them absent.
//
// Modes:
//   ckpt symbols                 driver version and checkpoint symbol presence
//   ckpt hold [MiB]              allocate, print "READY pid=N", verify on a stdin line
//   ckpt state <pid>             print cuCheckpointProcessGetState(pid)
//   ckpt cycle <helper> [MiB]    run hold -> helper quiesce -> state -> helper resume -> state -> verify
//   ckpt api [MiB]               lock / checkpoint / restore / unlock on a forked child
//   ckpt uvm                     the same with cuMemAllocManaged memory in the child
//   ckpt custom [MiB] [freeze]   Custom Storage checkpoint+restore (CUDA 13.4+ headers);
//                                with "freeze", SIGSTOP the child during each copy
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
#include <poll.h>
#include <pthread.h>
#include <signal.h>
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

#define PATTERN 0xCD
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
};

static int hold_alloc(struct hold *h, size_t mib, int managed) {
    CUdevice d;
    CUcontext ctx;
    CUresult r;
    h->size = mib << 20;
    if ((r = cuInit(0)) || (r = cuDeviceGet(&d, 0)) || (r = cuDevicePrimaryCtxRetain(&ctx, d)) ||
        (r = cuCtxSetCurrent(ctx)) || (r = cuMemAlloc(&h->dev, h->size)) ||
        (r = cuMemsetD8(h->dev, PATTERN, h->size))) {
        printf("  child alloc: %s (%d)\n", errname(r), (int)r);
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

static size_t hold_verify_mismatches(struct hold *h, int *copy_ok) {
    size_t chunk = 64 << 20;
    unsigned char *buf = malloc(chunk);
    if (!buf) {
        *copy_ok = 0;
        return h->size;
    }
    *copy_ok = 1;
    size_t mismatches = 0;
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
            if (buf[i] != PATTERN) mismatches++;
        }
    }
    for (size_t i = 0; i < h->managed_n; i++) {
        if (h->managed[i] != (int)i) mismatches++;
    }
    free(buf);
    return mismatches;
}

static int hold_verify(struct hold *h) {
    int copy_ok = 0;
    size_t mismatches = hold_verify_mismatches(h, &copy_ok);
    return copy_ok && mismatches == 0;
}

static int hold_main(size_t mib) {
    struct hold h = {0};
    if (!hold_alloc(&h, mib, 0)) return 1;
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

static void run_subcmd(const char *const argv[], int use_path, int close_fd1, int close_fd2,
                       double deadline, struct subcmd_res *res) {
    memset(res, 0, sizeof *res);
    res->exit_code = -1;

    int out_p[2] = {-1, -1};
    int err_p[2] = {-1, -1};
    if (pipe(out_p) != 0) {
        res->failed_syscall = "pipe";
        res->failed_errno = errno;
        return;
    }
    if (pipe(err_p) != 0) {
        res->failed_syscall = "pipe";
        res->failed_errno = errno;
        close(out_p[0]);
        close(out_p[1]);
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

    size_t out_len = 0, err_len = 0;
    int out_open = 1, err_open = 1;
    int reaped = 0;
    int status = 0;
    char tmp[512];

    while (out_open || err_open || !reaped) {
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
            if (!reaped) {
                kill(pid, SIGKILL);
                for (int i = 0; i < 100; i++) {
                    pid_t w = waitpid(pid, &status, WNOHANG);
                    if (w == pid || (w < 0 && errno == ECHILD)) {
                        reaped = 1;
                        break;
                    }
                    usleep(10000);
                }
            }
            break;
        }

        if (!out_open && !err_open) {
            if (!reaped) usleep(10000);
            continue;
        }

        struct pollfd pfds[2];
        int nfds = 0;
        int out_idx = -1, err_idx = -1;
        if (out_open) {
            out_idx = nfds;
            pfds[nfds].fd = out_p[0];
            pfds[nfds].events = POLLIN;
            nfds++;
        }
        if (err_open) {
            err_idx = nfds;
            pfds[nfds].fd = err_p[0];
            pfds[nfds].events = POLLIN;
            nfds++;
        }
        int slice = reaped ? 20 : (rem < 50 ? rem : 50);
        int pr = poll(pfds, (nfds_t)nfds, slice);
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
        if (out_idx >= 0 && (pfds[out_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            ssize_t n = read(out_p[0], tmp, sizeof tmp);
            if (n > 0) append_buf(res->out, sizeof res->out, &out_len, tmp, n);
            else if (n == 0 || (n < 0 && errno != EINTR)) out_open = 0;
        }
        if (err_idx >= 0 && (pfds[err_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
            ssize_t n = read(err_p[0], tmp, sizeof tmp);
            if (n > 0) append_buf(res->err, sizeof res->err, &err_len, tmp, n);
            else if (n == 0 || (n < 0 && errno != EINTR)) err_open = 0;
        }
    }

    close(out_p[0]);
    close(err_p[0]);

    if (reaped) {
        if (WIFEXITED(status)) res->exit_code = WEXITSTATUS(status);
        else if (WIFSIGNALED(status)) res->term_sig = WTERMSIG(status);
    }
    sanitize_line(res->out);
    sanitize_line(res->err);
}

struct line_reader {
    int fd;
    char buf[4096];
    size_t len;
};

static int read_line_until(struct line_reader *lr, double deadline, char *line, size_t cap,
                           int *eof_out, int *timed_out, int *sys_errno) {
    *eof_out = 0;
    *timed_out = 0;
    *sys_errno = 0;
    for (;;) {
        char *nl = memchr(lr->buf, '\n', lr->len);
        if (nl) {
            size_t linelen = (size_t)(nl - lr->buf);
            size_t copy = linelen < cap - 1 ? linelen : cap - 1;
            memcpy(line, lr->buf, copy);
            line[copy] = '\0';
            size_t rem_len = lr->len - (linelen + 1);
            memmove(lr->buf, nl + 1, rem_len);
            lr->len = rem_len;
            sanitize_line(line);
            return 1;
        }
        if (lr->len >= sizeof lr->buf - 1) {
            size_t copy = lr->len < cap - 1 ? lr->len : cap - 1;
            memcpy(line, lr->buf, copy);
            line[copy] = '\0';
            lr->len = 0;
            sanitize_line(line);
            return 1;
        }
        int rem = remaining_ms(deadline);
        if (rem <= 0) {
            *timed_out = 1;
            return 0;
        }
        struct pollfd pfd = {.fd = lr->fd, .events = POLLIN};
        int slice = rem < 50 ? rem : 50;
        int pr = poll(&pfd, 1, slice);
        if (pr < 0) {
            if (errno == EINTR) continue;
            *sys_errno = errno;
            return 0;
        }
        if (pr == 0) continue;
        ssize_t n = read(lr->fd, lr->buf + lr->len, sizeof lr->buf - 1 - lr->len);
        if (n > 0) {
            lr->len += (size_t)n;
            continue;
        }
        if (n < 0 && errno == EINTR) continue;
        if (n < 0) {
            *sys_errno = errno;
            return 0;
        }
        if (lr->len > 0) {
            size_t copy = lr->len < cap - 1 ? lr->len : cap - 1;
            memcpy(line, lr->buf, copy);
            line[copy] = '\0';
            lr->len = 0;
            sanitize_line(line);
            return 1;
        }
        *eof_out = 1;
        return 0;
    }
}

static void cleanup_target(pid_t target_pid, int *to_fd, int *from_fd,
                           const char *helper_path, int maybe_quiesced) {
    if (*to_fd >= 0) {
        close(*to_fd);
        *to_fd = -1;
    }
    if (*from_fd >= 0) {
        close(*from_fd);
        *from_fd = -1;
    }
    if (target_pid <= 0) return;

    int st = 0;
    pid_t w = waitpid(target_pid, &st, WNOHANG);
    if (w == target_pid || (w < 0 && errno == ECHILD)) return;

    kill(target_pid, SIGCONT);
    kill(target_pid, SIGKILL);
    for (int i = 0; i < 100; i++) {
        w = waitpid(target_pid, &st, WNOHANG);
        if (w == target_pid || (w < 0 && errno == ECHILD)) return;
        usleep(20000);
    }

    if (maybe_quiesced && helper_path) {
        char pid_str[32];
        snprintf(pid_str, sizeof pid_str, "%d", (int)target_pid);
        const char *rargv[] = {helper_path, "resume", "--pid", pid_str, NULL};
        struct subcmd_res rres;
        g_cycle_abort_sig = 0;
        run_subcmd(rargv, 0, -1, -1, now_ms() + 5000.0, &rres);
        kill(target_pid, SIGCONT);
        kill(target_pid, SIGKILL);
        for (int i = 0; i < 100; i++) {
            w = waitpid(target_pid, &st, WNOHANG);
            if (w == target_pid || (w < 0 && errno == ECHILD)) return;
            usleep(20000);
        }
    }
}

static void print_step_subcmd(const char *step, const struct subcmd_res *r, double ms) {
    if (r->failed_syscall) {
        printf("step=%s syscall=%s errno=%d (%s) ms=%.2f\n",
               step, r->failed_syscall, r->failed_errno, strerror(r->failed_errno), ms);
    } else if (r->err[0]) {
        printf("step=%s exit=%d sig=%d timeout=%d ms=%.2f out=\"%s\" err=\"%s\"\n",
               step, r->exit_code, r->term_sig, r->timed_out, ms, r->out, r->err);
    } else {
        printf("step=%s exit=%d sig=%d timeout=%d ms=%.2f out=\"%s\"\n",
               step, r->exit_code, r->term_sig, r->timed_out, ms, r->out);
    }
    fflush(stdout);
}

static void print_fail_subcmd(const char *step, const char *extra, const struct subcmd_res *r,
                              double ms) {
    if (r->failed_syscall) {
        printf("ckpt_cycle: FAIL step=%s syscall=%s errno=%d (%s) ms=%.2f\n",
               step, r->failed_syscall, r->failed_errno, strerror(r->failed_errno), ms);
    } else if (r->err[0]) {
        printf("ckpt_cycle: FAIL step=%s%s exit=%d sig=%d timeout=%d ms=%.2f out=\"%s\" err=\"%s\"\n",
               step, extra, r->exit_code, r->term_sig, r->timed_out, ms, r->out, r->err);
    } else {
        printf("ckpt_cycle: FAIL step=%s%s exit=%d sig=%d timeout=%d ms=%.2f out=\"%s\"\n",
               step, extra, r->exit_code, r->term_sig, r->timed_out, ms, r->out);
    }
    fflush(stdout);
}

static int cycle_main(const char *self_exe, const char *helper_path, size_t mib) {
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = cycle_sig_handler;
    sigaction(SIGALRM, &sa, NULL);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);
    signal(SIGPIPE, SIG_IGN);
    g_cycle_abort_sig = 0;

    alarm(CYCLE_WATCHDOG_S);
    double deadline = now_ms() + CYCLE_WATCHDOG_S * 1000.0;

    int to_child[2] = {-1, -1};
    int from_child[2] = {-1, -1};
    pid_t target_pid = -1;
    int maybe_quiesced = 0;

    double t0 = now_ms();
    if (pipe(to_child) != 0) {
        int e = errno;
        printf("ckpt_cycle: FAIL step=spawn_target syscall=pipe errno=%d (%s) ms=%.2f\n",
               e, strerror(e), now_ms() - t0);
        alarm(0);
        return 1;
    }
    if (pipe(from_child) != 0) {
        int e = errno;
        close(to_child[0]);
        close(to_child[1]);
        printf("ckpt_cycle: FAIL step=spawn_target syscall=pipe errno=%d (%s) ms=%.2f\n",
               e, strerror(e), now_ms() - t0);
        alarm(0);
        return 1;
    }

    char mib_str[32];
    snprintf(mib_str, sizeof mib_str, "%zu", mib);
    target_pid = fork();
    if (target_pid < 0) {
        int e = errno;
        close(to_child[0]);
        close(to_child[1]);
        close(from_child[0]);
        close(from_child[1]);
        printf("ckpt_cycle: FAIL step=spawn_target syscall=fork errno=%d (%s) ms=%.2f\n",
               e, strerror(e), now_ms() - t0);
        alarm(0);
        return 1;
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
    close(to_child[0]);
    to_child[0] = -1;
    close(from_child[1]);
    from_child[1] = -1;

    struct line_reader lr;
    memset(&lr, 0, sizeof lr);
    lr.fd = from_child[0];

    char line[512] = "";
    char last_out[512] = "";
    int got_ready = 0;
    int ready_pid = 0;
    int eof = 0, timed_out = 0, sys_errno = 0;
    while (read_line_until(&lr, deadline, line, sizeof line, &eof, &timed_out, &sys_errno)) {
        snprintf(last_out, sizeof last_out, "%s", line);
        if (strncmp(line, "READY ", 6) == 0) {
            sscanf(line, "READY pid=%d", &ready_pid);
            got_ready = 1;
            break;
        }
    }
    double spawn_ms = now_ms() - t0;
    if (!got_ready) {
        int st = 0;
        int rc = -1, sig = 0;
        if (waitpid(target_pid, &st, WNOHANG) == target_pid) {
            if (WIFEXITED(st)) rc = WEXITSTATUS(st);
            else if (WIFSIGNALED(st)) sig = WTERMSIG(st);
        }
        printf("step=spawn_target failed eof=%d timeout=%d errno=%d exit=%d sig=%d ms=%.2f out=\"%s\"\n",
               eof, timed_out, sys_errno, rc, sig, spawn_ms, last_out);
        printf("ckpt_cycle: FAIL step=spawn_target eof=%d timeout=%d errno=%d exit=%d sig=%d ms=%.2f out=\"%s\"\n",
               eof, timed_out, sys_errno, rc, sig, spawn_ms, last_out);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
        return 1;
    }
    if (ready_pid > 0 && ready_pid != (int)target_pid) {
        printf("step=spawn_target pid_mismatch fork_pid=%d ready_pid=%d ms=%.2f\n",
               (int)target_pid, ready_pid, spawn_ms);
        printf("ckpt_cycle: FAIL step=spawn_target pid_mismatch fork_pid=%d ready_pid=%d ms=%.2f\n",
               (int)target_pid, ready_pid, spawn_ms);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
        return 1;
    }
    printf("step=spawn_target ok pid=%d mib=%zu ms=%.2f\n", (int)target_pid, mib, spawn_ms);
    fflush(stdout);

    char pid_str[32];
    snprintf(pid_str, sizeof pid_str, "%d", (int)target_pid);

    struct subcmd_res qres;
    maybe_quiesced = 1;
    t0 = now_ms();
    const char *qargv[] = {
        helper_path, "quiesce", "--timeout-ms", CYCLE_QUIESCE_TIMEOUT_MS, "--pid", pid_str, NULL};
    run_subcmd(qargv, 0, to_child[1], from_child[0], deadline, &qres);
    double quiesce_ms = now_ms() - t0;
    print_step_subcmd("quiesce", &qres, quiesce_ms);
    if (qres.failed_syscall || qres.timed_out || qres.term_sig || qres.exit_code != 0) {
        print_fail_subcmd("quiesce", "", &qres, quiesce_ms);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, maybe_quiesced);
        return 1;
    }

    struct subcmd_res sqres;
    t0 = now_ms();
    const char *sqargv[] = {self_exe, "state", pid_str, NULL};
    run_subcmd(sqargv, 1, to_child[1], from_child[0], deadline, &sqres);
    double sq_ms = now_ms() - t0;
    print_step_subcmd("state_after_quiesce", &sqres, sq_ms);
    if (sqres.failed_syscall || sqres.timed_out || sqres.term_sig || sqres.exit_code != 0 ||
        strncmp(sqres.out, "state=checkpointed", 18) != 0) {
        print_fail_subcmd("state_after_quiesce", " expected=checkpointed", &sqres, sq_ms);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, maybe_quiesced);
        return 1;
    }

    struct subcmd_res rres;
    t0 = now_ms();
    const char *rargv[] = {helper_path, "resume", "--pid", pid_str, NULL};
    run_subcmd(rargv, 0, to_child[1], from_child[0], deadline, &rres);
    double resume_ms = now_ms() - t0;
    print_step_subcmd("resume", &rres, resume_ms);
    if (rres.failed_syscall || rres.timed_out || rres.term_sig || rres.exit_code != 0) {
        print_fail_subcmd("resume", "", &rres, resume_ms);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, maybe_quiesced);
        return 1;
    }
    maybe_quiesced = 0;

    struct subcmd_res srres;
    t0 = now_ms();
    const char *srargv[] = {self_exe, "state", pid_str, NULL};
    run_subcmd(srargv, 1, to_child[1], from_child[0], deadline, &srres);
    double sr_ms = now_ms() - t0;
    print_step_subcmd("state_after_resume", &srres, sr_ms);
    if (srres.failed_syscall || srres.timed_out || srres.term_sig || srres.exit_code != 0 ||
        strncmp(srres.out, "state=running", 13) != 0) {
        print_fail_subcmd("state_after_resume", " expected=running", &srres, sr_ms);
        alarm(0);
        cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
        return 1;
    }

    t0 = now_ms();
    const char msg[] = "verify\n";
    size_t sent = 0;
    while (sent < sizeof(msg) - 1) {
        ssize_t w = write(to_child[1], msg + sent, (sizeof(msg) - 1) - sent);
        if (w > 0) {
            sent += (size_t)w;
        } else if (w < 0 && errno == EINTR) {
            if (remaining_ms(deadline) <= 0) {
                printf("ckpt_cycle: FAIL step=verify timeout=1 ms=%.2f\n", now_ms() - t0);
                alarm(0);
                cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
                return 1;
            }
        } else {
            int e = errno;
            printf("ckpt_cycle: FAIL step=verify syscall=write errno=%d (%s) ms=%.2f\n",
                   e, strerror(e), now_ms() - t0);
            alarm(0);
            cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
            return 1;
        }
    }
    close(to_child[1]);
    to_child[1] = -1;

    char verify_line[512] = "";
    int got_verify = 0;
    last_out[0] = '\0';
    while (read_line_until(&lr, deadline, line, sizeof line, &eof, &timed_out, &sys_errno)) {
        snprintf(last_out, sizeof last_out, "%s", line);
        if (strncmp(line, "VERIFY ", 7) == 0) {
            snprintf(verify_line, sizeof verify_line, "%s", line);
            got_verify = 1;
            break;
        }
    }
    close(from_child[0]);
    from_child[0] = -1;

    int target_st = 0;
    int target_reaped = 0;
    while (!target_reaped) {
        pid_t w = waitpid(target_pid, &target_st, WNOHANG);
        if (w == target_pid) {
            target_reaped = 1;
            break;
        }
        if (w < 0 && errno != EINTR) {
            sys_errno = errno;
            break;
        }
        if (remaining_ms(deadline) <= 0) {
            timed_out = 1;
            break;
        }
        usleep(10000);
    }
    double verify_ms = now_ms() - t0;

    int target_rc = -1, target_sig = 0;
    if (target_reaped) {
        if (WIFEXITED(target_st)) target_rc = WEXITSTATUS(target_st);
        else if (WIFSIGNALED(target_st)) target_sig = WTERMSIG(target_st);
    }

    int verify_ok = 0;
    size_t mismatches = 1;
    if (got_verify) {
        const char *mm = strstr(verify_line, "mismatches=");
        if (mm) mismatches = strtoul(mm + 11, NULL, 10);
        if (strncmp(verify_line, "VERIFY ok", 9) == 0 && mismatches == 0) verify_ok = 1;
    }

    const char *vout = got_verify ? verify_line : last_out;
    printf("step=verify exit=%d sig=%d timeout=%d mismatches=%zu ms=%.2f out=\"%s\"\n",
           target_rc, target_sig, timed_out, mismatches, verify_ms, vout);
    fflush(stdout);

    if (!verify_ok || !target_reaped || target_rc != 0 || target_sig != 0 || timed_out || sys_errno) {
        printf("ckpt_cycle: FAIL step=verify exit=%d sig=%d timeout=%d errno=%d mismatches=%zu ms=%.2f out=\"%s\"\n",
               target_rc, target_sig, timed_out, sys_errno, mismatches, verify_ms, vout);
        alarm(0);
        if (!target_reaped) cleanup_target(target_pid, &to_child[1], &from_child[0], helper_path, 0);
        return 1;
    }

    alarm(0);
    printf("ckpt_cycle: OK quiesce_ms=%.2f resume_ms=%.2f mismatches=0\n", quiesce_ms, resume_ms);
    fflush(stdout);
    return 0;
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
    printf("  child pid=%d holds %zu MiB device memory%s\n", c->pid, mib,
           managed ? " + 64 MiB managed (UVM)" : "");
    return 1;
}

static void finish(struct child *c) {
    char b = 'V';
    int ok = write(c->sock, &b, 1) == 1 && wait_byte(c->sock, 120, &b);
    printf("  child verify after the sequence: %s\n", ok ? (b == '1' ? "ok" : "FAIL") : "no reply");
    kill(c->pid, SIGCONT);
    for (int i = 0; i < 100 && waitpid(c->pid, NULL, WNOHANG) == 0; i++) usleep(100000);
    if (waitpid(c->pid, NULL, WNOHANG) == 0) {
        kill(c->pid, SIGKILL);
        waitpid(c->pid, NULL, 0);
        printf("  child killed (did not exit)\n");
    }
    close(c->sock);
}

static int api(size_t mib, int managed) {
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
    t0 = now_ms();
    CUresult ckpt = report("cuCheckpointProcessCheckpoint",
                           p_cuCheckpointProcessCheckpoint(c.pid, &ca), t0);
    printf("  state: %s\n", state(c.pid));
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
    for (unsigned i = 0; i < info->deviceCount; i++)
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
    if (r || !rinfo || rinfo->deviceCount != info->deviceCount) {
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
    for (unsigned i = 0; i < info->deviceCount; i++) cuMemFreeHost(host[i]);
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
    if (!strcmp(mode, "hold")) return hold_main(mib);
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
    if (!strcmp(mode, "api")) return api(mib, 0);
    if (!strcmp(mode, "uvm")) return api(64, 1);
    if (!strcmp(mode, "custom")) return custom(mib, argc > 3 && !strcmp(argv[3], "freeze"));
    fprintf(stderr,
            "usage: ckpt symbols|hold [MiB]|state <pid>|cycle <helper> [MiB]|api [MiB]|uvm|custom [MiB] [freeze]\n");
    return 2;
}
