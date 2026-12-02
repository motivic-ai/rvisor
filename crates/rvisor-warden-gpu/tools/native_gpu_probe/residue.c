// Device memory residue probe: does memory written by one process come back to the next, and
// what does overwriting all of it cost?
//
// Modes:
//   residue verify <MiB|max>                 fill, then scan the same allocation: the control
//                                            that shows a scan sees what a fill wrote
//   residue fill <MiB|max> [exit|free|kill]  allocate, write a marker into every 4 KiB of it,
//                                            print "FILLED ...", then exit without freeing
//                                            (default), free first, or raise SIGKILL
//   residue scan <MiB|max>                   allocate, read all of it without writing first,
//                                            print "SCAN ..." with what was found
//   residue reuse <MiB|max>                  fill, free, allocate and scan again in one process
//   residue sweep                            allocate all that cuMemAlloc will give, in pieces
//                                            from 1 GiB down to 2 MiB, and scan it
//   residue scrub                            allocate the same way, set every word to zero on
//                                            the device, read all of it back, print "SCRUB ..."
//
// "max" is the card's free memory less 512 MiB; sizes are rounded down to 64 MiB. A filled
// 4 KiB holds 512 words MARK ^ (index in those 4 KiB), so a page that comes back at another
// address is still recognised. A scan counts 4 KiB runs whose words all match, words that
// match, and words that are not zero.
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
#include <time.h>

#define MARK 0x5ca1ab1e0ddba11dULL
#define PAGE_WORDS 512
#define CHUNK ((size_t)64 << 20)
#define MAX_PIECES 4096

struct found {
    size_t words, nonzero, marked, pages;
    long long first;
};

static void must(CUresult r, const char *what) {
    if (r == CUDA_SUCCESS) return;
    const char *name = NULL;
    cuGetErrorName(r, &name);
    printf("error=%s rc=%d name=%s\n", what, (int)r, name ? name : "?");
    exit(1);
}

static double now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec * 1e3 + (double)t.tv_nsec / 1e6;
}

static size_t size_arg(const char *arg) {
    size_t free_b, total_b;
    must(cuMemGetInfo(&free_b, &total_b), "cuMemGetInfo");
    size_t bytes = strcmp(arg, "max") == 0 ? free_b - ((size_t)512 << 20)
                                           : (size_t)strtoull(arg, NULL, 10) << 20;
    return bytes / CHUNK * CHUNK;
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
    for (size_t size = (size_t)1 << 30; size >= (size_t)2 << 20 && n < MAX_PIECES;) {
        if (cuMemAlloc(&piece[n], size) == CUDA_SUCCESS) {
            piece_len[n++] = size;
            *covered += size;
        } else {
            size >>= 1;
        }
    }
    return n;
}

static void sweep(int zero_first, uint64_t *buf) {
    size_t free_before, free_after, total, covered;
    must(cuMemGetInfo(&free_before, &total), "cuMemGetInfo");
    size_t n = take_all(&covered);
    must(cuMemGetInfo(&free_after, &total), "cuMemGetInfo");
    double t0 = now_ms();
    for (size_t i = 0; zero_first && i < n; i++)
        must(cuMemsetD32(piece[i], 0, piece_len[i] / 4), "cuMemsetD32");
    must(cuCtxSynchronize(), "cuCtxSynchronize");
    double t1 = now_ms();
    struct found f = {.first = -1};
    for (size_t i = 0; i < n; i++) scan(piece[i], piece_len[i], buf, &f);
    double t2 = now_ms();
    printf("%s total_mib=%zu free_before_mib=%zu covered_mib=%zu pieces=%zu left_free_kib=%zu "
           "set_ms=%.0f read_ms=%.0f\n",
           zero_first ? "SCRUB" : "SWEEP", total >> 20, free_before >> 20, covered >> 20, n,
           free_after >> 10, t1 - t0, t2 - t1);
    report(zero_first ? "SCRUBBED" : "SWEPT", &f);
}

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "";
    int whole = strcmp(mode, "sweep") == 0 || strcmp(mode, "scrub") == 0;
    if (argc < (whole ? 2 : 3)) {
        printf("usage: residue verify|fill|scan|reuse <MiB|max> [exit|free|kill] | residue "
               "sweep|scrub\n");
        return 2;
    }
    const char *end = argc > 3 ? argv[3] : "exit";
    CUdevice d;
    CUcontext ctx;
    CUdeviceptr dev;
    must(cuInit(0), "cuInit");
    must(cuDeviceGet(&d, 0), "cuDeviceGet");
    must(cuDevicePrimaryCtxRetain(&ctx, d), "cuDevicePrimaryCtxRetain");
    must(cuCtxSetCurrent(ctx), "cuCtxSetCurrent");
    uint64_t *buf = malloc(CHUNK);
    if (!buf) {
        printf("error=malloc\n");
        return 1;
    }
    if (whole) {
        sweep(strcmp(mode, "scrub") == 0, buf);
        return 0;
    }
    size_t bytes = size_arg(argv[2]);
    if (!bytes) {
        printf("error=size\n");
        return 1;
    }
    struct found f = {.first = -1};
    must(cuMemAlloc(&dev, bytes), "cuMemAlloc");
    if (strcmp(mode, "scan") == 0) {
        scan(dev, bytes, buf, &f);
        report("SCAN", &f);
    } else if (strcmp(mode, "verify") == 0) {
        fill(dev, bytes, buf);
        scan(dev, bytes, buf, &f);
        report("VERIFY", &f);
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
