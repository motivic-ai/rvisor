pub(crate) fn print_usage() {
    eprintln!(
        "Usage: rvisor-bench <subcommand> [options]\n\
         \x20      rvisor-bench -V | --version\n\n\
         Subcommands:\n\
         \x20 list                      List available benchmarks and scoreboards\n\
         \x20 join [options]            Run the worker join scoreboard (--live, --ssh, --json, --save, --compare)\n\
         \x20 drain [options]           Run the spot worker drain scoreboard (--sim, --live, --worker, --jobs, --notice-ms, --json, --save, --compare)\n\
         \x20 runtime [options]         Run the 3-column runtime scoreboard (native | runsc | rvisor)\n\
         \x20 workloads [options]       Run real-workload rows (busybox, glibc, bash prompt) in the same 3 columns\n\
         \x20 gpu [options]             Run the 3-column GPU scoreboard (native | runsc --nvproxy | rvisor-warden)\n\
         \x20 gpu-snapshot [options]    Run the Step 13 GPU snapshot, UUID-remap clone, UVM refusal & handover scoreboard\n\
         \x20 gpu-parity [options]      Run the 3-column GPU checkpoint/restore parity scoreboard (native | runsc | warden)\n\
         \x20 create [options]          Run the end-to-end create scoreboard through the control plane\n\
         \x20 snapshot [options]        Run the 3-column snapshot size-scaling and multi-clone PSS density scoreboard\n\
         \x20 cutover [options]         Run the hermetic live-worker upgrade cutover benchmark (SCM_RIGHTS vs execve+memfd)\n\
         \x20 null-worker [options]     Run the protocol null worker (package N5)\n\
         \x20 loadgen [options]         Run the control-plane load generator (package N5)\n\
         \x20 chatter [options]         Emit a paced, self-describing log stream to stdout"
    );
}

pub(crate) fn print_join_usage() {
    eprintln!(
        "Usage: rvisor-bench join [options]\n\n\
         Options:\n\
         \x20 --local                   Local target (default)\n\
         \x20 --ssh <target>            Remote SSH target label\n\
         \x20 --live                    Measure live loopback null-worker spawn -> join -> first admit\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

pub(crate) fn print_drain_usage() {
    eprintln!(
        "Usage: rvisor-bench drain [options]\n\n\
         Options:\n\
         \x20 --sim                     Run local NullWorkerState protocol drain simulation\n\
         \x20 --live                    Measure live loopback worker drain over rvisor-protocol\n\
         \x20 --worker <null|real>      Worker kind for --live (default: null)\n\
         \x20 --jobs <n>                Active jobs (default: 100 for --sim/null, 8 for --live --worker real)\n\
         \x20 --gpu-checkpointable-jobs <n>\n\
         \x20                           Checkpointable compute-only GPU sandboxes in --sim mode (default: 0)\n\
         \x20 --gpu-non-checkpointable-jobs <n>\n\
         \x20                           Non-checkpointable GPU sandboxes (UVM/MIG/graphics) in --sim mode (default: 0)\n\
         \x20 --gpu-vram-mib <mib>      Simulated VRAM per checkpointable GPU sandbox in MiB (default: 256)\n\
         \x20 --gpu-checkpoint-bw-mib-s <mib/s>\n\
         \x20                           Simulated GPU VRAM checkpoint bandwidth in MiB/s (default: 2048)\n\
         \x20 --with-gpu                Convenience flag: sets 2 checkpointable + 2 non-checkpointable GPU jobs if both are 0\n\
         \x20 --notice-ms <ms>          Spot reclaim notice window in ms (default: 30000)\n\
         \x20 --grace-ms <ms>           Terminate grace window in ms (default: 5000)\n\
         \x20 --bin-dir <dir>           Directory with rvisor-worker and rvisor-warden (default: own dir)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for --worker real (default: systrap on x86-64, ptrace on arm64)\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

pub(crate) fn print_runtime_usage() {
    eprintln!(
        "Usage: rvisor-bench runtime [options]\n\n\
         Options:\n\
         \x20 --startup-iters <n>       Start-up latency iterations per runner (default: 10)\n\
         \x20 --syscall-iters <n>       getpid() loop iterations (default: 200000)\n\
         \x20 --pagefault-pages <n>     4 KiB anonymous pages touched (default: 1024)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary (--run <elf>)\n\
         \x20 --rvisor-platforms <list> Comma-separated RVISOR_PLATFORM values, one rvisor column each\n\
         \x20 --probe-bin <path>        Prebuilt static probe binary\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

pub(crate) fn print_workloads_usage() {
    eprintln!(
        "Usage: rvisor-bench workloads [options]\n\n\
         Options:\n\
         \x20 --iters <n>               Measured runs per cell, one sandbox each, after one warm-up (default: 10)\n\
         \x20 --busybox <path>          Static busybox (default: target/fixtures/<arch>-linux-musl/busybox)\n\
         \x20 --ubuntu-rootfs <dir>     Ubuntu root (default: target/fixtures/<arch>-linux-gnu/ubuntu-rootfs)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary (--rootfs <dir> --run <path>)\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path"
    );
}

pub(crate) fn print_create_usage() {
    eprintln!(
        "Usage: rvisor-bench create [options]\n\n\
         Options:\n\
         \x20 --creates <n>             Measured creates per column per trial (default: 100)\n\
         \x20 --warmup <n>              Unmeasured warm-up runs per column (default: 5)\n\
         \x20 --trials <n>              Back-to-back trials (default: 3)\n\
         \x20 --pool-size <n>           Pre-started warden pool for the pooled row, 0 skips it (default: 4)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for rvisor wardens (default: systrap on x86-64)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --restores <n>            runsc checkpoint+restore cycles per trial beside the clone/resume rows (default: 100, the same n as --creates)\n\
         \x20 --skip-snapshot           Skip the clone, stop, resume and runsc checkpoint/restore rows\n\
         \x20 --bin-dir <dir>           Directory with scheduler/api/worker/warden binaries (default: own dir)"
    );
}

pub(crate) fn print_snapshot_usage() {
    eprintln!(
        "Usage: rvisor-bench snapshot [options]\n\n\
         Options:\n\
         \x20 --sizes <csv>             Comma-separated dirty memory sizes (default: 4m,64m,256m)\n\
         \x20 --clones <csv>            Comma-separated concurrent clone counts for density (default: 1,4,8)\n\
         \x20 --density-size <size>     Dirty memory size per clone for density (default: 16m)\n\
         \x20 --skip-density            Skip Part B (multi-clone density)\n\
         \x20 --verify-scan             Run full-scan verified restore (ready + full-scan + mincore residency)\n\
         \x20 --work-dir <dir>          Base directory for temporary checkpoints/blobs (default: system temp; e.g. /dev/shm for tmpfs)\n\
         \x20 --platform <name>         RVISOR_PLATFORM for rvisor wardens (default: systrap on x86-64, auto on arm64)\n\
         \x20 --runsc-bin <path>        Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>   runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc              Skip runsc column\n\
         \x20 --skip-rvisor             Skip rvisor column\n\
         \x20 --warden-bin <path>       Path to rvisor-warden binary\n\
         \x20 --bin-dir <dir>           Directory with scheduler/api/worker/warden binaries (default: own dir)\n\
         \x20 --probe-bin <path>        Prebuilt static probe binary\n\
         \x20 --json                    Emit compact JSON report\n\
         \x20 --save <path>             Save JSON report to path\n\
         \x20 --compare <path>          Compare against saved JSON baseline"
    );
}

pub(crate) fn print_null_worker_usage() {
    eprintln!(
        "Usage: rvisor-bench null-worker --control-plane <host:port> [options]\n\n\
         Options:\n\
         \x20 --control-plane <host:port>  Control-plane TCP endpoint (required)\n\
         \x20 --listen <host:port>         Local listen address (default: 127.0.0.1:0)\n\
         \x20 --capacity <n>               Max concurrent active sandboxes (default: 1024)\n\
         \x20 --identity <name>            Worker identity string\n\
         \x20 --startup-delay-ms <ms>      Async delay before SpawnReadyEvent (default: 0)\n\
         \x20 --reclaimable                Advertise worker as reclaimable/spot\n\
         \x20 --reclaim-notice-ms <ms>     Reclaim notice window in ms (default: 0)\n\
         \x20 --cpu-millis <n>             Enforced CPU budget in millicores\n\
         \x20 --memory-mib <n>             Enforced memory budget in MiB\n\
         \x20 --exit-retry-ms <ms>         ExitReport retry interval in ms (default: 1000)\n\
         \x20 --tombstone-ttl-ms <ms>      Cancel tombstone TTL in ms (default: 300000)"
    );
}

pub(crate) fn print_loadgen_usage() {
    eprintln!(
        "Usage: rvisor-bench loadgen --target <http://host:port> --requests <n> --concurrency <c> [options]\n\n\
         Options:\n\
         \x20 --target <http://host:port>  Target API endpoint (required)\n\
         \x20 --requests <n>               Number of distinct sandbox creates (required)\n\
         \x20 --concurrency <c>            Concurrent worker threads (required)\n\
         \x20 --retries <r>                Deliberate duplicate retries (default: 0)\n\
         \x20 --terminate                  Also terminate each created sandbox\n\
         \x20 --tier <on-demand|spot>      Job tier (default: on-demand)\n\
         \x20 --json                       Emit compact JSON report"
    );
}

pub(crate) fn print_chatter_usage() {
    eprintln!(
        "Usage: rvisor-bench chatter --bytes-per-sec <R> [options]\n\n\
         Options:\n\
         \x20 --bytes-per-sec <R>                  Target output rate in bytes/sec (required, > 0)\n\
         \x20 --seconds <T>                        Stop after T seconds (optional)\n\
         \x20 --bytes <N>                          Stop after writing at least N bytes (optional)\n\
         \x20 --body <build|traceback|json|progress|mixed>\n\
         \x20                                      Body generator kind (default: mixed)\n\
         \x20 --seed <S>                           Deterministic generator seed (default: 1)\n\n\
         When stdout is blocked, the summary is written once the pipe drains or closes."
    );
}

pub(crate) fn print_cutover_usage() {
    eprintln!(
        "Usage: rvisor-bench cutover [options]\n\n\
         Options:\n\
         \x20 --fds <csv>               Comma-separated active FD counts (default: 1,16,64,256)\n\
         \x20 --iters <n>               Measured iterations per FD count (default: 10)\n\
         \x20 --warmup <n>              Unmeasured warm-up iterations per FD count (default: 1)\n\
         \x20 --json                    Emit compact JSON report"
    );
}

pub(crate) fn print_gpu_usage() {
    eprintln!(
        "Usage: rvisor-bench gpu [options]\n\n\
         Options:\n\
         \x20 --iters <n>                 Measured runs per workload/column (default: 3, must be >= 1)\n\
         \x20 --warmup <n>                Unmeasured warm-up runs per workload/column (default: 1)\n\
         \x20 --workloads <csv>           Comma-separated workloads: nvidia-smi,cuda_plain,cuda_uvm,torch,ckpt_cycle\n\
         \x20 --runsc-bin <path>          Path to runsc binary (auto-detected from PATH)\n\
         \x20 --runsc-platform <name>     runsc --platform value (default: systrap)\n\
         \x20 --skip-runsc                Skip runsc --nvproxy column\n\
         \x20 --warden-bin <path>         Path to rvisor-warden binary (default: sibling of current exe)\n\
         \x20 --broker-bin <path>         Path to rvisor-warden-gpuio binary (default: sibling of current exe)\n\
         \x20 --rvisor-platform <name>    rvisor-warden --platform value (default: systrap on x86_64, ptrace on arm64)\n\
         \x20 --image <blob-id>           RVIM image blob ID hex (requires --blob-dir; assembled automatically if omitted)\n\
         \x20 --blob-dir <dir>            Blob directory for --image\n\
         \x20 --rootfs <dir>              Rootfs directory for rvisor-warden --rootfs\n\
         \x20 --driver-layer <dir>        Host NVIDIA userspace layer for --nvidia-driver-layer\n\
         \x20 --guest-uuid <uuid|none>    Virtual GPU UUID inside sandbox via guest-uuid= (default: GPU-11111111-2222-3333-4444-555555555555)\n\
         \x20 --guest-pci <addr|none>     Virtual PCI bus address dddd:bb:ss.f via guest-pci= (default: 0000:00:00.0)\n\
         \x20 --torch-python <path>       Python with CUDA-enabled PyTorch (or TORCH_PYTHON env)\n\
         \x20 --cold                      Do not hold /dev/nvidia0 open during the run\n\
         \x20 --require-gpu               Exit non-zero if no /dev/nvidiactl or nvidia module is present\n\
         \x20 --self-test                 Deterministic offline self-test (no GPU, runsc, or root needed)\n\
         \x20 --json                      Emit compact JSON report\n\
         \x20 --save <path>               Save JSON report to path\n\
         \x20 --compare <path>            Compare against saved JSON baseline"
    );
}

pub(crate) const GPU_PARITY_USAGE: &str = "Usage: rvisor-bench gpu-parity [options]\n\n\
     Options:\n\
     \x20 --vram-sizes <csv>       Device memory sizes (default: 1GiB,4GiB)\n\
     \x20 --runs <n>               Repeats per column and size (default: 3)\n\
     \x20 --columns <csv>          Columns to run: native,runsc,warden (default: all)\n\
     \x20 --warden <path>          Path to rvisor-warden\n\
     \x20 --gpuio-broker <path>    Path to rvisor-warden-gpuio\n\
     \x20 --cuda-checkpoint <path> Path to the driver's cuda-checkpoint tool\n\
     \x20 --runsc <path>           Path to runsc\n\
     \x20 --keep-cache             Keep the snapshot files' page cache before a clone or restore\n\
     \x20 --clone                  Clone on the source GPU while it serves (warden column only, incompatible with --restore-fault)\n\
     \x20                         Drops the snapshot files' page cache before the clone unless --keep-cache is set\n\
     \x20 --restore-fault <stall-broker|terminate>\n\
     \x20                         Inject a fault during restore (requires --columns warden)\n\
     \x20 --restore-fault-after <seconds>\n\
     \x20                         Delay before injecting --restore-fault (1 to 599 seconds, default: 30)\n\
     \x20 --restore-fault-reply-within <seconds>\n\
     \x20                         Maximum seconds from --restore-fault to its reply (positive integer, optional)\n\
     \x20 --json <path>            Write every repeat as JSON to <path>\n\
     \x20 -h, --help               Show this help message";

pub(crate) fn print_gpu_snapshot_usage() {
    eprintln!(
        "Usage: rvisor-bench gpu-snapshot [options]\n\n\
         Options:\n\
         \x20 --vram-sizes <csv>          Comma-separated VRAM sizes (default: 64MiB,256MiB,1GiB)\n\
         \x20 --runs <n>                  Measured runs per scenario/size (default: 3, must be >= 1)\n\
         \x20 --warden <path>             Path to rvisor-warden binary\n\
         \x20 --gpuio-broker <path>       Path to rvisor-warden-gpuio binary\n\
         \x20 --cuda-probe <path>         Path to CUDA probe binary for snapshot & clone scenarios\n\
         \x20 --uvm-probe <path>          Path to CUDA+UVM probe binary for refusal & handover scenarios\n\
         \x20 --gpu-uuids <csv>           Optional comma-separated GPU UUIDs (source,target)\n\
         \x20 --json [path]               Write JSON report to <path>, or print JSON to stdout if omitted\n\
         \x20 --save <path>               Save JSON report to <path>\n\
         \x20 --compare <path>            Compare against saved JSON baseline\n\
         \x20 --max-regression-pct <pct>  Max allowed p50 latency regression % for --compare (default: 15.0)\n\
         \x20 --allow-unavailable         Exit 0 with truthful N/A cells when host prerequisites are missing\n\
         \x20 --require-native            Exit non-zero if any native prerequisite is missing (default)\n\
         \x20 --self-test                 Deterministic offline verification (no GPU, runsc, or root needed)\n\
         \x20 -h, --help                  Show this help message"
    );
}
