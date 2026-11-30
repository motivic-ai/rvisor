# PyTorch on the GPU: a few hundred matmuls, a small conv net forward pass, and the same
# matmuls issued from a thread pool on per-thread streams. Every result is compared
# with the CPU's within a tolerance. Prints one result line; exit 0 only if all match.
import sys
from concurrent.futures import ThreadPoolExecutor

import torch

MATMULS = 300
THREADS = 4
RTOL = 1e-3


def rel(gpu, cpu):
    return ((gpu.cpu() - cpu).abs().max() / cpu.abs().max().clamp_min(1e-30)).item()


def matmuls(xs, w, n, dev, stream=None):
    with torch.cuda.stream(stream):
        xs = [x.to(dev) for x in xs]
        w = w.to(dev)
        acc = torch.zeros(w.shape, device=dev)
        for i in range(n):
            acc += xs[i % len(xs)] @ w
    if stream is not None:
        stream.synchronize()
    return acc


def convnet():
    return torch.nn.Sequential(
        torch.nn.Conv2d(3, 16, 3),
        torch.nn.ReLU(),
        torch.nn.Conv2d(16, 32, 3),
        torch.nn.ReLU(),
        torch.nn.AdaptiveAvgPool2d(1),
        torch.nn.Flatten(),
        torch.nn.Linear(32, 10),
    )


def main():
    if not torch.cuda.is_available():
        print("torch_work: FAIL cuda not available")
        return 1
    torch.backends.cuda.matmul.allow_tf32 = False
    torch.backends.cudnn.allow_tf32 = False
    torch.manual_seed(0)
    xs = [torch.randn(256, 256) for _ in range(8)]
    w = torch.randn(256, 256) / 16
    worst = {}

    worst["matmul"] = rel(matmuls(xs, w, MATMULS, "cuda"), matmuls(xs, w, MATMULS, "cpu"))

    net = convnet().eval()
    img = torch.randn(8, 3, 32, 32)
    with torch.no_grad():
        cpu = net(img)
        gpu = net.to("cuda")(img.to("cuda"))
    worst["conv"] = rel(gpu, cpu)

    per = MATMULS // THREADS
    want = matmuls(xs, w, per, "cpu")
    with ThreadPoolExecutor(THREADS) as pool:
        got = list(pool.map(lambda _: matmuls(xs, w, per, "cuda", torch.cuda.Stream()), range(THREADS)))
    worst["threads"] = max(rel(g, want) for g in got)

    ok = all(v <= RTOL for v in worst.values())
    detail = " ".join(f"{k}_maxrel={v:.2e}" for k, v in worst.items())
    print(
        f"torch_work: {'OK' if ok else 'FAIL'} matmuls={MATMULS} threads={THREADS} {detail} "
        f"torch={torch.__version__} cuda_runtime={torch.version.cuda} "
        f'device="{torch.cuda.get_device_name(0)}"'
    )
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
