// GPU checkpoint probe: CUDA driver checkpoint API result codes and timings on a child
// holding device memory, refusal with unified memory present, Custom Storage symbol
// presence, and whether freezing the target during a Custom Storage copy deadlocks.
// Every step prints its CUresult and keeps going. Checkpoint and Custom Storage entry
// points are resolved with dlsym so an older driver reports them absent.
//
// Modes:
//   ckpt symbols                 driver version and checkpoint symbol presence
//   ckpt hold [MiB]              allocate, print "READY pid=N", verify on a stdin line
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
    CUfunction add_one;
    unsigned char launches;
};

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
        (r = cuCtxSetCurrent(ctx)) || (r = cuMemAlloc(&h->dev, h->size)) ||
        (r = cuMemsetD8(h->dev, PATTERN, h->size))) {
        printf("  child alloc: %s (%d)\n", errname(r), (int)r);
        return 0;
    }
    const char *ptx = getenv("CKPT_PTX");
    CUmodule mod;
    if (ptx && *ptx && ((r = cuModuleLoad(&mod, ptx)) || (r = cuModuleGetFunction(&h->add_one, mod, "add_one")) ||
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

static int hold_verify(struct hold *h) {
    size_t chunk = 64 << 20;
    unsigned char *buf = malloc(chunk);
    int ok = buf != NULL;
    CUresult k = hold_launch(h);
    if (k) {
        printf("  child kernel after the sequence: %s (%d)\n", errname(k), (int)k);
        ok = 0;
    }
    unsigned char want = (unsigned char)(PATTERN + h->launches);
    for (size_t off = 0; ok && off < h->size; off += chunk) {
        size_t n = h->size - off < chunk ? h->size - off : chunk;
        CUresult r = cuMemcpyDtoH(buf, h->dev + off, n);
        if (r) {
            printf("  child verify cuMemcpyDtoH: %s (%d)\n", errname(r), (int)r);
            ok = 0;
        }
        for (size_t i = 0; ok && i < n; i++) ok = buf[i] == want;
    }
    for (size_t i = 0; ok && i < h->managed_n; i++) ok = h->managed[i] == (int)i;
    free(buf);
    return ok;
}

static int hold_main(size_t mib) {
    struct hold h = {0};
    if (!hold_alloc(&h, mib, 0)) return 1;
    printf("READY pid=%d mib=%zu\n", getpid(), mib);
    fflush(stdout);
    char line[64];
    if (!fgets(line, sizeof line, stdin)) return 1;
    int ok = hold_verify(&h);
    printf("VERIFY %s\n", ok ? "ok" : "FAIL");
    return ok ? 0 : 1;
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
    for (int i = 0; i < 100 && waitpid(c->pid, NULL, WNOHANG) == 0; i++) usleep(100000);
    if (waitpid(c->pid, NULL, WNOHANG) == 0) {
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
    if (!strcmp(mode, "hold")) return hold_main(mib);
    if (!strcmp(mode, "api")) return api(mib, 0, 0);
    if (!strcmp(mode, "uvm")) return api(64, 1, argc > 2 && !strcmp(argv[2], "lock"));
    if (!strcmp(mode, "maps")) return maps();
    if (!strcmp(mode, "custom")) return custom(mib, argc > 3 && !strcmp(argv[3], "freeze"));
    fprintf(stderr, "usage: ckpt symbols|hold [MiB]|api [MiB]|uvm [lock]|maps|custom [MiB] [freeze]\n");
    return 2;
}
