// A fixture for the "another process holds the card" case of native_gpu_scrub_worker.sh: one
// CUDA context with 256 MiB of device memory, held until this process is told to stop or the
// process that started it dies. Not a measurement.
//
//   holder <pid of the process that starts it>
//
// Prints "HOLDING pid=<pid> mib=256" once the allocation exists.
#include <cuda.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/prctl.h>
#include <unistd.h>

static void fail(const char *what, int rc) {
    printf("error=%s rc=%d\n", what, rc);
    fflush(stdout);
    _exit(3);
}

static void must(CUresult r, const char *what) {
    if (r != CUDA_SUCCESS) fail(what, (int)r);
}

int main(int argc, char **argv) {
    // The check after the request: a holder whose starter died before it does not start on the
    // card.
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) != 0) fail("prctl", -1);
    if (argc != 2 || (long)getppid() != strtol(argv[1], NULL, 10)) fail("the starter is gone", -1);
    CUdevice dev;
    CUcontext ctx;
    CUdeviceptr mem;
    must(cuInit(0), "cuInit");
    must(cuDeviceGet(&dev, 0), "cuDeviceGet");
    must(cuDevicePrimaryCtxRetain(&ctx, dev), "cuDevicePrimaryCtxRetain");
    must(cuCtxSetCurrent(ctx), "cuCtxSetCurrent");
    must(cuMemAlloc(&mem, (size_t)256 << 20), "cuMemAlloc");
    printf("HOLDING pid=%d mib=256\n", (int)getpid());
    fflush(stdout);
    for (;;) pause();
}
