// The kernel ckpt.c launches before and after a checkpoint cycle (built to PTX by
// native_gpu_probe.sh and loaded through CKPT_PTX).
extern "C" __global__ void add_one(unsigned char *p, size_t n) {
    size_t i = (size_t)blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) p[i] += 1;
}
