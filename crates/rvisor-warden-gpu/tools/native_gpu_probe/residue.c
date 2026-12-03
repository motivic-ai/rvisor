// Device memory residue probe: does memory written by one process come back to the next, and
// what does overwriting all of it cost?
//
// Modes:
//   residue verify <MiB|max>                 fill, then scan the same allocation: the control
//                                            that shows a scan sees what a fill wrote; exit 1
//                                            unless every word carries the marker
//   residue fill <MiB|max> [exit|free|kill]  allocate, write a marker into every 4 KiB of it,
//                                            print "FILLED ...", then exit without freeing
//                                            (default), free first, or raise SIGKILL
//   residue scan <MiB|max>                   allocate, read all of it without writing first,
//                                            print "SCAN ..." with what was found
//   residue reuse <MiB|max>                  fill, free, allocate and scan again in one process
//   residue sweep                            allocate all that cuMemAlloc will give, in pieces
//                                            from 1 GiB down to 2 MiB, and scan it
//   residue scrub                            allocate the same way, set every word to a
//                                            pattern and read the start of each piece (the
//                                            control for the set), set every word to zero,
//                                            read all of it back, print "SCRUB ..."; exit 1 on
//                                            a failed control or a word that is not zero
//
// "max" is the card's free memory less 512 MiB; sizes are rounded down to 64 MiB. A filled
// 4 KiB holds 512 words MARK ^ (index in those 4 KiB), so a page that comes back at another
// address is still recognised. A scan counts 4 KiB runs whose words all match, words that
// match, and words that are not zero; the host buffer is filled with a non-zero byte before
// every copy of a scan, so a copy that delivered nothing does not read as zero. sweep and
// scrub exit 1 when no piece could be taken or the pieces cover less than the free memory
// less 64 MiB.
//
// Times: init_ms is entry to main to a current context; alloc_ms taking the pieces and one
// memory query; pattern_ms the pattern set, a synchronize and 4 KiB read from each piece;
// set_ms the zero set and a synchronize; read_ms overwriting the host buffer, the copies to
// pageable host memory and the word-by-word scan; total_ms entry to main through the last
// scan. The report and the teardown are in none of them.
//
// Covers memory from cuMemAlloc on device 0 only: not cuMemAllocManaged, not pinned host
// memory, not what the driver keeps for itself or leaves free below 2 MiB.
//
// Build: cc -O2 -I"$CUDA_HOME/include" residue.c -o residue -L"$CUDA_HOME/lib64/stubs" -lcuda
#define _GNU_SOURCE
#include <cuda.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <time.h>
#include <unistd.h>

#define MARK 0x5ca1ab1e0ddba11dULL
#define PATTERN 0xa5c3f00dU
#define PAGE_WORDS 512
#define CHUNK ((size_t)64 << 20)
#define MAX_PIECES 4096

struct found {
    size_t words, nonzero, marked, pages;
    long long first;
};

static void fail(const char *what) {
    printf("error=%s\n", what);
    exit(1);
}

static void must(CUresult r, const char *what) {
    if (r == CUDA_SUCCESS) return;
    const char *name = NULL;
    cuGetErrorName(r, &name);
    printf("error=%s rc=%d name=%s\n", what, (int)r, name ? name : "?");
    exit(1);
}

static double now_ms(void) {
    struct timespec t;
    if (clock_gettime(CLOCK_MONOTONIC, &t) != 0) fail("clock_gettime");
    return (double)t.tv_sec * 1e3 + (double)t.tv_nsec / 1e6;
}

static size_t size_arg(const char *arg) {
    size_t free_b, total_b, reserve = (size_t)512 << 20;
    must(cuMemGetInfo(&free_b, &total_b), "cuMemGetInfo");
    if (strcmp(arg, "max") == 0) return free_b > reserve ? (free_b - reserve) / CHUNK * CHUNK : 0;
    if (!*arg || strlen(arg) > 7 || strspn(arg, "0123456789") != strlen(arg)) return 0;
    return ((size_t)strtoull(arg, NULL, 10) << 20) / CHUNK * CHUNK;
}

static void fill(CUdeviceptr dev, size_t bytes, uint64_t *buf) {
    for (size_t i = 0; i < CHUNK / 8; i++) buf[i] = MARK ^ (i % PAGE_WORDS);
    for (size_t off = 0; off < bytes; off += CHUNK)
        must(cuMemcpyHtoD(dev + off, buf, CHUNK), "cuMemcpyHtoD");
    must(cuCtxSynchronize(), "cuCtxSynchronize");
    printf("FILLED mib=%zu\n", bytes >> 20);
    fflush(stdout);
}

// `bytes` is a multiple of 4 KiB.
static void scan(CUdeviceptr dev, size_t bytes, uint64_t *buf, struct found *f) {
    for (size_t off = 0; off < bytes; off += CHUNK) {
        size_t step = bytes - off < CHUNK ? bytes - off : CHUNK;
        memset(buf, 0xa5, step);
        must(cuMemcpyDtoH(buf, dev + off, step), "cuMemcpyDtoH");
        for (size_t p = 0; p < step / 8; p += PAGE_WORDS) {
            size_t hit = 0;
            for (size_t i = 0; i < PAGE_WORDS; i++) {
                uint64_t w = buf[p + i];
                if (w && f->first < 0) f->first = (long long)(f->words + p + i) * 8;
                f->nonzero += w != 0;
                hit += w == (MARK ^ i);
            }
            f->marked += hit;
            f->pages += hit == PAGE_WORDS;
        }
        f->words += step / 8;
    }
}

static void report(const char *tag, const struct found *f) {
    printf("%s mib=%zu words=%zu nonzero_words=%zu marked_words=%zu marked_4k=%zu "
           "first_nonzero_offset=%lld\n",
           tag, f->words >> 17, f->words, f->nonzero, f->marked, f->pages, f->first);
    fflush(stdout);
}

static CUdeviceptr piece[MAX_PIECES];
static size_t piece_len[MAX_PIECES];

static size_t take_all(size_t *covered) {
    size_t n = 0;
    *covered = 0;
    for (size_t size = (size_t)1 << 30; size >= (size_t)2 << 20;) {
        if (n == MAX_PIECES) fail("more pieces than the probe holds");
        CUresult r = cuMemAlloc(&piece[n], size);
        if (r == CUDA_SUCCESS) {
            piece_len[n++] = size;
            *covered += size;
        } else if (r == CUDA_ERROR_OUT_OF_MEMORY) {
            size >>= 1;
        } else {
            must(r, "cuMemAlloc piece");
        }
    }
    if (!n) fail("no piece could be allocated");
    return n;
}

// Pieces whose first 4 KiB do not read back as the pattern just set on the whole piece.
static size_t unset_pieces(size_t n) {
    uint32_t head[1024];
    size_t bad = 0;
    for (size_t i = 0; i < n; i++) {
        memset(head, 0, sizeof head);
        must(cuMemcpyDtoH(head, piece[i], sizeof head), "cuMemcpyDtoH pattern");
        size_t hit = 0;
        for (size_t w = 0; w < 1024; w++) hit += head[w] == PATTERN;
        bad += hit != 1024;
    }
    return bad;
}

static int sweep(int scrub, uint64_t *buf, double start_ms, double init_ms) {
    size_t free_before, free_after, total, covered, unset = 0;
    must(cuMemGetInfo(&free_before, &total), "cuMemGetInfo");
    double t0 = now_ms();
    size_t n = take_all(&covered);
    must(cuMemGetInfo(&free_after, &total), "cuMemGetInfo");
    double t1 = now_ms();
    if (scrub) {
        for (size_t i = 0; i < n; i++)
            must(cuMemsetD32(piece[i], PATTERN, piece_len[i] / 4), "cuMemsetD32 pattern");
        must(cuCtxSynchronize(), "cuCtxSynchronize");
        unset = unset_pieces(n);
    }
    double t2 = now_ms();
    for (size_t i = 0; scrub && i < n; i++)
        must(cuMemsetD32(piece[i], 0, piece_len[i] / 4), "cuMemsetD32");
    must(cuCtxSynchronize(), "cuCtxSynchronize");
    double t3 = now_ms();
    struct found f = {.first = -1};
    for (size_t i = 0; i < n; i++) scan(piece[i], piece_len[i], buf, &f);
    double t4 = now_ms();
    int short_cover = covered + ((size_t)64 << 20) < free_before;
    printf("%s total_mib=%zu free_before_mib=%zu covered_mib=%zu pieces=%zu left_free_kib=%zu "
           "pattern_unset_pieces=%zu init_ms=%.0f alloc_ms=%.0f pattern_ms=%.0f set_ms=%.0f "
           "read_ms=%.0f total_ms=%.0f\n",
           scrub ? "SCRUB" : "SWEEP", total >> 20, free_before >> 20, covered >> 20, n,
           free_after >> 10, unset, init_ms, t1 - t0, t2 - t1, t3 - t2, t4 - t3, t4 - start_ms);
    report(scrub ? "SCRUBBED" : "SWEPT", &f);
    if (short_cover) printf("error=covered less than the free memory less 64 MiB\n");
    if (scrub && unset) printf("error=the pattern was not read back from %zu pieces\n", unset);
    if (scrub && f.nonzero) printf("error=%zu words are not zero after the scrub\n", f.nonzero);
    return short_cover || (scrub && (unset || f.nonzero));
}

int main(int argc, char **argv) {
    double start_ms = now_ms();
    // Whoever runs the probe may be killed while it holds the card; it then goes too. A
    // runner that names itself in RESIDUE_PARENT is checked after the request, so a probe
    // whose runner died before it does not start on the card.
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) != 0) fail("prctl");
    const char *parent = getenv("RESIDUE_PARENT");
    if (parent && (long)getppid() != strtol(parent, NULL, 10)) fail("the runner is gone");
    const char *mode = argc > 1 ? argv[1] : "";
    int whole = strcmp(mode, "sweep") == 0 || strcmp(mode, "scrub") == 0;
    int fills = strcmp(mode, "fill") == 0;
    const char *end = fills && argc == 4 ? argv[3] : "exit";
    int known_end = !strcmp(end, "exit") || !strcmp(end, "free") || !strcmp(end, "kill");
    if (!known_end || (whole ? argc != 2 : argc != 3 && !(fills && argc == 4))) {
        printf("usage: residue verify|fill|scan|reuse <MiB|max> [exit|free|kill] | residue "
               "sweep|scrub\n");
        return 2;
    }
    CUdevice d;
    CUcontext ctx;
    CUdeviceptr dev;
    must(cuInit(0), "cuInit");
    must(cuDeviceGet(&d, 0), "cuDeviceGet");
    must(cuDevicePrimaryCtxRetain(&ctx, d), "cuDevicePrimaryCtxRetain");
    must(cuCtxSetCurrent(ctx), "cuCtxSetCurrent");
    double init_ms = now_ms() - start_ms;
    uint64_t *buf = malloc(CHUNK);
    if (!buf) fail("malloc");
    if (whole) return sweep(strcmp(mode, "scrub") == 0, buf, start_ms, init_ms);
    size_t bytes = size_arg(argv[2]);
    if (!bytes) fail("size: a whole number of MiB of at least 64, or max with 512 MiB to spare");
    struct found f = {.first = -1};
    must(cuMemAlloc(&dev, bytes), "cuMemAlloc");
    if (strcmp(mode, "scan") == 0) {
        scan(dev, bytes, buf, &f);
        report("SCAN", &f);
    } else if (strcmp(mode, "verify") == 0) {
        fill(dev, bytes, buf);
        scan(dev, bytes, buf, &f);
        report("VERIFY", &f);
        if (f.marked != f.words) fail("the control did not read back every marker");
    } else if (strcmp(mode, "reuse") == 0) {
        fill(dev, bytes, buf);
        must(cuMemFree(dev), "cuMemFree");
        must(cuMemAlloc(&dev, bytes), "cuMemAlloc again");
        scan(dev, bytes, buf, &f);
        report("SCAN", &f);
    } else if (strcmp(mode, "fill") == 0) {
        fill(dev, bytes, buf);
        if (strcmp(end, "free") == 0) must(cuMemFree(dev), "cuMemFree");
        if (strcmp(end, "kill") == 0) raise(SIGKILL);
    } else {
        printf("error=mode %s\n", mode);
        return 2;
    }
    return 0;
}
