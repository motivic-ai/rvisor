// Existence proof: unified memory (cudaMallocManaged) touched by the host and by a
// kernel. Prints one result line; exit 0 only if every element was incremented.
#include <cstdio>
#include <cuda_runtime.h>

__global__ void increment(int *p, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) p[i] += 1;
}

static int fail(const char *what, cudaError_t e) {
    printf("cuda_uvm: FAIL %s: %d %s\n", what, (int)e, cudaGetErrorString(e));
    return 1;
}

int main() {
    const int n = 1 << 22;
    int *p = nullptr;
    cudaError_t e = cudaMallocManaged(&p, n * sizeof(int));
    if (e != cudaSuccess) return fail("cudaMallocManaged", e);
    for (int i = 0; i < n; i++) p[i] = i;
    increment<<<(n + 255) / 256, 256>>>(p, n);
    if ((e = cudaGetLastError()) != cudaSuccess) return fail("launch", e);
    if ((e = cudaDeviceSynchronize()) != cudaSuccess) return fail("synchronize", e);
    int bad = 0;
    for (int i = 0; i < n; i++) bad += p[i] != i + 1;
    cudaFree(p);
    int dev = 0;
    cudaDeviceProp prop;
    cudaGetDevice(&dev);
    cudaGetDeviceProperties(&prop, dev);
    printf("cuda_uvm: %s n=%d mismatches=%d device=\"%s\" sm_%d%d\n", bad ? "FAIL" : "OK", n,
           bad, prop.name, prop.major, prop.minor);
    return bad ? 1 : 0;
}
