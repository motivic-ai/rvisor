// Device memory residue probe: does memory written by one process come back to the next?
//
// Modes:
//   residue fill <MiB|max> [exit|free|kill]  allocate, write a marker into every 4 KiB of it,
//                                            print "FILLED ...", then exit without freeing
//                                            (default), free first, or raise SIGKILL
//   residue scan <MiB|max>                   allocate, read all of it without writing first,
//                                            print "SCAN ..." with what was found
//   residue reuse <MiB|max>                  fill, free, allocate and scan again in one process
//
// "max" is the card's free memory less 512 MiB; sizes are rounded down to 64 MiB. A filled
// 4 KiB holds 512 words MARK ^ (index in those 4 KiB), so a page that comes back at another
// address is still recognised. scan counts 4 KiB runs whose words all match, words that
// match, and words that are not zero.
//
// Build: cc -O2 -I"$CUDA_HOME/include" residue.c -o residue -L"$CUDA_HOME/lib64/stubs" -lcuda
#define _GNU_SOURCE
#include <cuda.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MARK 0x5ca1ab1e0ddba11dULL
#define PAGE_WORDS 512
#define CHUNK ((size_t)64 << 20)

static void must(CUresult r, const char *what) {
    if (r == CUDA_SUCCESS) return;
    const char *name = NULL;
    cuGetErrorName(r, &name);
    printf("error=%s rc=%d name=%s\n", what, (int)r, name ? name : "?");
    exit(1);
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

static void scan(CUdeviceptr dev, size_t bytes, uint64_t *buf) {
    size_t nonzero = 0, marked = 0, pages = 0;
    long long first = -1;
    for (size_t off = 0; off < bytes; off += CHUNK) {
        must(cuMemcpyDtoH(buf, dev + off, CHUNK), "cuMemcpyDtoH");
        for (size_t p = 0; p < CHUNK / 8; p += PAGE_WORDS) {
            size_t hit = 0;
            for (size_t i = 0; i < PAGE_WORDS; i++) {
                uint64_t w = buf[p + i];
                if (w && first < 0) first = (long long)(off + (p + i) * 8);
                nonzero += w != 0;
                hit += w == (MARK ^ i);
            }
            marked += hit;
            pages += hit == PAGE_WORDS;
        }
    }
    printf("SCAN mib=%zu words=%zu nonzero_words=%zu marked_words=%zu marked_4k=%zu "
           "first_nonzero_offset=%lld\n",
           bytes >> 20, bytes / 8, nonzero, marked, pages, first);
    fflush(stdout);
}

int main(int argc, char **argv) {
    if (argc < 3) {
        printf("usage: residue fill|scan|reuse <MiB|max> [exit|free|kill]\n");
        return 2;
    }
    const char *mode = argv[1], *end = argc > 3 ? argv[3] : "exit";
    CUdevice d;
    CUcontext ctx;
    CUdeviceptr dev;
    must(cuInit(0), "cuInit");
    must(cuDeviceGet(&d, 0), "cuDeviceGet");
    must(cuDevicePrimaryCtxRetain(&ctx, d), "cuDevicePrimaryCtxRetain");
    must(cuCtxSetCurrent(ctx), "cuCtxSetCurrent");
    size_t bytes = size_arg(argv[2]);
    uint64_t *buf = malloc(CHUNK);
    if (!bytes || !buf) {
        printf("error=size bytes=%zu\n", bytes);
        return 1;
    }
    must(cuMemAlloc(&dev, bytes), "cuMemAlloc");
    if (strcmp(mode, "scan") == 0) {
        scan(dev, bytes, buf);
    } else if (strcmp(mode, "reuse") == 0) {
        fill(dev, bytes, buf);
        must(cuMemFree(dev), "cuMemFree");
        must(cuMemAlloc(&dev, bytes), "cuMemAlloc again");
        scan(dev, bytes, buf);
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
