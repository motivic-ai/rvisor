// A fixture for the "another process holds the card" case of issue 2306: one CUDA context
// with 256 MiB of device memory, held until this process is told to stop. Not a measurement.
// Prints "HOLDING pid=<pid> mib=256" once the allocation exists.
#include <cuda.h>
#include <signal.h>
#include <stdio.h>
#include <sys/prctl.h>
#include <unistd.h>

static void must(CUresult r, const char *what) {
    if (r != CUDA_SUCCESS) {
        printf("error=%s rc=%d\n", what, (int)r);
        fflush(stdout);
        _exit(3);
    }
}

int main(void) {
    prctl(PR_SET_PDEATHSIG, SIGKILL);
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
