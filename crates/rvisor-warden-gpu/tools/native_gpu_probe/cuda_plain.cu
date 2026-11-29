// Device memory without unified memory: cudaMalloc, cudaMemcpy in, a kernel, cudaMemcpy
// out. Prints one result line; exit 0 only if every element was incremented.
#include <cstdio>
#include <cuda_runtime.h>
#include <vector>

__global__ void increment(int *p, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) p[i] += 1;
}

static int fail(const char *what, cudaError_t e) {
    printf("cuda_plain: FAIL %s: %d %s\n", what, (int)e, cudaGetErrorString(e));
    return 1;
}

int main() {
    const int n = 1 << 22;
    const size_t bytes = n * sizeof(int);
    std::vector<int> host(n);
    for (int i = 0; i < n; i++) host[i] = i;
    int *dev = nullptr;
    cudaError_t e = cudaMalloc(&dev, bytes);
    if (e != cudaSuccess) return fail("cudaMalloc", e);
    if ((e = cudaMemcpy(dev, host.data(), bytes, cudaMemcpyHostToDevice)) != cudaSuccess)
        return fail("cudaMemcpy to device", e);
    increment<<<(n + 255) / 256, 256>>>(dev, n);
    if ((e = cudaGetLastError()) != cudaSuccess) return fail("launch", e);
    if ((e = cudaMemcpy(host.data(), dev, bytes, cudaMemcpyDeviceToHost)) != cudaSuccess)
        return fail("cudaMemcpy to host", e);
    int bad = 0;
    for (int i = 0; i < n; i++) bad += host[i] != i + 1;
    cudaFree(dev);
    printf("cuda_plain: %s n=%d mismatches=%d\n", bad ? "FAIL" : "OK", n, bad);
    return bad ? 1 : 0;
}
