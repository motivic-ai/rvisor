import type {
  BillingLedgerResponse,
  BillingUsageSummary,
  CloneSnapshotRequest,
  CreateSandboxRequest,
  DataDictEntry,
  DataDictScanResponse,
  DataObjectsListResponse,
  DataQueuePeekItem,
  DataQueuePeekResponse,
  DeleteResponse,
  ExecKillResponse,
  ExecOutputResponse,
  ExecSandboxRequest,
  ExecSandboxResponse,
  ExecStartRequest,
  ExecStartedResponse,
  ExecStdinResponse,
  ExportJobImageRequest,
  FsDirEntry,
  FsLsResponse,
  FsOpResponse,
  FsStat,
  FunctionListResponse,
  FunctionPool,
  HealthResponse,
  JobDiffResponse,
  JobMetricsPoint,
  LogsResponse,
  NamedImage,
  NamedImageListResponse,
  NamedSnapshot,
  NamedSnapshotListResponse,
  PutSecretRequest,
  RollbackJobResponse,
  SandboxRecord,
  SandboxListResponse,
  SandboxLogEntry,
  SecretListResponse,
  SecretMetadata,
  Snapshot,
  TerminateSandboxResponse,
  Tunnel,
  TunnelListResponse,
  UsageQueryResponse,
  VariantPoolListResponse,
} from '@rvisor/sdk';
import { isReservedNamespace } from '../utils/format';
import type {
  DashboardApi,
  FleetSnapshot,
  LineageNode,
  MetricsOverlay,
  SnapshotCreateOptions,
  VolumeRecord,
  WorkerNode,
} from './types';

interface DemoFsNode {
  kind: 'directory' | 'regular';
  content?: string;
  mtimeNs: number;
  mode: number;
}

interface DemoExecRecord {
  execId: string;
  pid: number;
  state: 'running' | 'exited' | 'failed';
  stdout: string;
  stderr: string;
}

const BASE_TS = 1_765_000_000_000;

function encodeB64(text: string): string {
  if (typeof btoa === 'function') {
    return btoa(unescape(encodeURIComponent(text)));
  }
  return text;
}

function normalizePath(raw: string): string {
  const cleaned = raw.replace(/\/+/g, '/').replace(/\/$/, '');
  return cleaned === '' ? '/' : cleaned.startsWith('/') ? cleaned : `/${cleaned}`;
}

function parentDir(path: string): string {
  const norm = normalizePath(path);
  if (norm === '/') return '/';
  const idx = norm.lastIndexOf('/');
  return idx <= 0 ? '/' : norm.slice(0, idx);
}

function baseName(path: string): string {
  const norm = normalizePath(path);
  if (norm === '/') return '/';
  return norm.slice(norm.lastIndexOf('/') + 1);
}

function makeSeedMetrics(jobId: string): MetricsOverlay {
  if (jobId === 'job-01j9k4-vivid-dev') {
    return {
      response: {
        job_id: jobId,
        attempt: 1,
        status: 'runtime_has_no_cgroup',
        interval_ms: 1000,
        peaks_sampled: false,
        allocated_cpu_millis: 4000,
        allocated_memory_mib: 8192,
        points: [],
      },
    };
  }
  if (jobId === 'job-01j9k5-batch-eval') {
    return {
      response: {
        job_id: jobId,
        attempt: 1,
        status: 'not_placed',
        interval_ms: 1000,
        peaks_sampled: false,
        allocated_cpu_millis: 2000,
        allocated_memory_mib: 4096,
        points: [],
      },
    };
  }

  const points: JobMetricsPoint[] = [];
  const gpuUtilByTs: Record<number, number> = {};
  const netMbpsByTs: Record<number, number> = {};
  let cpuUsec = 2_400_000;
  const isGpu = jobId === 'job-01j9k1-infer-h100';

  for (let i = 0; i < 24; i++) {
    // Inject a realistic missed-interval gap at index 14 so gap-breaking is visible.
    if (i === 14 || i === 15) continue;
    const t = BASE_TS - (24 - i) * 2000;
    const wave = Math.sin(i * 0.45) * 0.35 + 0.55;
    cpuUsec += Math.round((isGpu ? 1_450_000 : 820_000) * wave);
    const memBase = isGpu ? 11_800 : 1_420;
    const memCur = Math.round((memBase + Math.sin(i * 0.3) * 180 + i * 14) * 1024 * 1024);
    const memPeak = Math.round(memCur * 1.14);
    points.push({
      t_unix_ms: t,
      cpu_usec_total: cpuUsec,
      memory_bytes: memCur,
      memory_peak_bytes: memPeak,
    });
    gpuUtilByTs[t] = isGpu ? Math.round(58 + Math.sin(i * 0.4) * 24) : 0;
    netMbpsByTs[t] = Math.round((12 + Math.cos(i * 0.5) * 8 + (isGpu ? 48 : 6)) * 10) / 10;
  }

  return {
    response: {
      job_id: jobId,
      attempt: 1,
      status: 'points',
      interval_ms: 2000,
      peaks_sampled: true,
      allocated_cpu_millis: isGpu ? 8000 : 4000,
      allocated_memory_mib: isGpu ? 32768 : 4096,
      points,
    },
    gpuUtilByTs,
    netMbpsByTs,
  };
}

export class DemoDashboardApi implements DashboardApi {
  readonly mode = 'demo' as const;
  private seq = 100;
  private sandboxes: SandboxRecord[];
  private logsByJob: Record<string, SandboxLogEntry[]>;
  private tunnelsByJob: Record<string, Tunnel[]>;
  private fsByJob: Record<string, Record<string, DemoFsNode>>;
  private execsByJob: Record<string, Record<string, DemoExecRecord>>;
  private lineageByJob: Record<string, LineageNode[]>;
  private functions: FunctionPool[];
  private images: NamedImage[];
  private snapshots: NamedSnapshot[];
  private volumes: VolumeRecord[];
  private secrets: SecretMetadata[];
  private fleet: FleetSnapshot;
  private dictEntries: Record<string, DataDictEntry[]>;
  private queueItems: Record<string, DataQueuePeekItem[]>;

  constructor() {
    this.sandboxes = [
      {
        id: 'job-01j9k1-infer-h100',
        name: 'vllm-qwen-72b',
        state: 'running',
        image: 'ghcr.io/rvisor/vllm-cuda:2.4',
        vcpus: 8,
        ram_mib: 32768,
        tier: 'on-demand',
        runtime: 'warden',
        preemption: 'move',
        placed_region: 'us-east-1',
        last_snapshot_id: 'snap-01j9k1-warm',
        created_unix_ms: BASE_TS - 420_000,
        updated_unix_ms: BASE_TS - 4_000,
        auto_pause: false,
        auto_resume: true,
      },
      {
        id: 'job-01j9k2-agent-code',
        name: 'swe-agent-runner',
        state: 'running',
        image: 'ghcr.io/rvisor/python-dev:3.12',
        vcpus: 4,
        ram_mib: 4096,
        tier: 'spot',
        runtime: 'warden',
        preemption: 'stop',
        placed_region: 'us-west-2',
        last_snapshot_id: 'snap-01j9k2-base',
        created_unix_ms: BASE_TS - 960_000,
        updated_unix_ms: BASE_TS - 12_000,
        auto_pause: true,
        auto_resume: true,
      },
      {
        id: 'job-01j9k3-ckpt-web',
        name: 'preview-frontend',
        state: 'stopped',
        image: 'ghcr.io/rvisor/node-22:latest',
        vcpus: 2,
        ram_mib: 2048,
        tier: 'spot',
        runtime: 'warden',
        preemption: 'stop',
        placed_region: 'eu-central-1',
        last_snapshot_id: 'snap-01j9k3-idle',
        created_unix_ms: BASE_TS - 3_600_000,
        updated_unix_ms: BASE_TS - 180_000,
        auto_pause: true,
        auto_resume: true,
      },
      {
        id: 'job-01j9k4-vivid-dev',
        name: 'kernel-build-vm',
        state: 'running',
        image: 'ghcr.io/rvisor/ubuntu-24.04:vivid',
        vcpus: 4,
        ram_mib: 8192,
        tier: 'on-demand',
        runtime: 'vivid',
        preemption: 'terminate',
        placed_region: 'us-east-1',
        created_unix_ms: BASE_TS - 720_000,
        updated_unix_ms: BASE_TS - 9_000,
      },
      {
        id: 'job-01j9k5-batch-eval',
        name: 'nightly-eval-shard-04',
        state: 'pending',
        image: 'ghcr.io/rvisor/eval-harness:0.9',
        vcpus: 2,
        ram_mib: 4096,
        tier: 'batch',
        runtime: 'warden',
        preemption: 'stop',
        created_unix_ms: BASE_TS - 35_000,
        updated_unix_ms: BASE_TS - 5_000,
      },
    ];

    this.logsByJob = {
      'job-01j9k1-infer-h100': [
        { timestamp_unix_ms: BASE_TS - 28_000, stream: 'stdout', line: '\u001b[36m[warden]\u001b[0m restored from snap-01j9k1-warm in 184ms' },
        { timestamp_unix_ms: BASE_TS - 24_000, stream: 'stdout', line: '\u001b[32mINFO\u001b[0m vLLM engine ready on :8000 (tensor_parallel=1, kv_cache=22.4 GiB)' },
        { timestamp_unix_ms: BASE_TS - 18_000, stream: 'stdout', line: '\u001b[35mMETRIC\u001b[0m ttft_p50=38ms decode_tok_s=142.8 active_reqs=6' },
        { timestamp_unix_ms: BASE_TS - 11_000, stream: 'stderr', line: '\u001b[33mWARN\u001b[0m cuda graph capture fallback for batch_size=32' },
        { timestamp_unix_ms: BASE_TS - 4_000, stream: 'stdout', line: '\u001b[32mINFO\u001b[0m POST /v1/chat/completions 200 412ms tokens=614' },
      ],
      'job-01j9k2-agent-code': [
        { timestamp_unix_ms: BASE_TS - 30_000, stream: 'stdout', line: '\u001b[36m[warden]\u001b[0m mounted workspace /workspace (rw)' },
        { timestamp_unix_ms: BASE_TS - 20_000, stream: 'stdout', line: '\u001b[32mPASS\u001b[0m pytest tests/test_planner.py (18 passed in 1.42s)' },
        { timestamp_unix_ms: BASE_TS - 8_000, stream: 'stderr', line: '\u001b[31mERR\u001b[0m flaky socket timeout on upstream fixture — retrying (1/3)' },
        { timestamp_unix_ms: BASE_TS - 3_000, stream: 'stdout', line: '\u001b[32mPASS\u001b[0m retry succeeded; patch ready for verification' },
      ],
    };

    this.tunnelsByJob = {
      'job-01j9k1-infer-h100': [
        {
          id: 'tun-vnc-01',
          job_id: 'job-01j9k1-infer-h100',
          port: 6080,
          auth: 'token',
          url: 'https://tun-vnc-01.edge.rvisor.local',
          token: 'demo-vnc-token',
          generation: 1,
          created_unix_ms: BASE_TS - 300_000,
        },
      ],
      'job-01j9k2-agent-code': [
        {
          id: 'tun-vnc-02',
          job_id: 'job-01j9k2-agent-code',
          port: 6080,
          auth: 'token',
          url: 'https://tun-vnc-02.edge.rvisor.local',
          token: 'demo-vnc-token-2',
          generation: 1,
          created_unix_ms: BASE_TS - 240_000,
        },
      ],
    };

    this.fsByJob = {
      'job-01j9k1-infer-h100': this.createSeedFs(),
      'job-01j9k2-agent-code': this.createSeedFs(),
    };

    this.execsByJob = {};

    this.lineageByJob = {
      'job-01j9k1-infer-h100': [
        { id: 'img-vllm-2.4', kind: 'image', label: 'vllm-cuda:2.4', createdUnixMs: BASE_TS - 86_400_000 },
        { id: 'job-01j9k1-infer-h100', kind: 'sandbox', label: 'vllm-qwen-72b', parentId: 'img-vllm-2.4', createdUnixMs: BASE_TS - 420_000, state: 'running' },
        {
          id: 'snap-01j9k1-warm',
          kind: 'snapshot',
          label: 'warm-kv-ready',
          parentId: 'job-01j9k1-infer-h100',
          createdUnixMs: BASE_TS - 220_000,
          gpu: true,
          gpuMeta: {
            vendor: 'nvidia',
            gpu_class: 'H100-SXM5-80GB',
            driver_version: '560.35.03',
            compute_capability: '9.0',
            runtime_version: 'cuda-12.6',
          },
          sizeBytes: 4_820_000_000,
        },
        { id: 'job-01j9k1-clone-a', kind: 'clone', label: 'canary-replica-a', parentId: 'snap-01j9k1-warm', createdUnixMs: BASE_TS - 95_000, state: 'running' },
      ],
    };

    this.functions = [
      {
        name: 'embed-batch-v2',
        revision: 14,
        image: 'ghcr.io/rvisor/embed-worker:2.1',
        vcpus: 4,
        ram_mib: 8192,
        min_replicas: 3,
        max_replicas: 24,
        concurrency: 16,
        active_replicas: 5,
        init_snapshot: true,
        init_snapshot_id: 'snap-init-embed-r14',
        created_unix_ms: BASE_TS - 604_800_000,
        updated_unix_ms: BASE_TS - 120_000,
      },
      {
        name: 'pdf-ocr-pipeline',
        revision: 7,
        image: 'ghcr.io/rvisor/ocr-worker:1.8',
        vcpus: 2,
        ram_mib: 4096,
        min_replicas: 1,
        max_replicas: 12,
        concurrency: 4,
        active_replicas: 2,
        init_snapshot: true,
        init_snapshot_id: 'snap-init-ocr-r7',
        created_unix_ms: BASE_TS - 259_200_000,
        updated_unix_ms: BASE_TS - 600_000,
      },
      {
        name: 'chat-gateway',
        revision: 9,
        image: 'ghcr.io/rvisor/vllm-cuda:2.4',
        vcpus: 8,
        ram_mib: 32768,
        min_replicas: 2,
        max_replicas: 16,
        concurrency: 32,
        active_replicas: 4,
        init_snapshot: true,
        base_snapshot_id: 'snap-01j9k1-warm',
        default_variant: 'stable',
        variant_rules: [
          { kind: 'header_exact', header_name: 'x-rvisor-track', value: 'canary', variant: 'canary' },
          { kind: 'path_prefix', prefix: '/v2/', strip_prefix: false, variant: 'fast-fp8' },
        ],
        variants: [
          {
            variant: 'stable',
            function_name: 'chat-gateway',
            service_id: 'svc-chat-gw',
            init_snapshot: true,
            init_snapshot_id: 'snap-chat-stable',
            env: { MODEL: 'qwen-72b-bf16' },
            gpu_kind: 'H100-80G',
            gpu_count: 1,
            created_unix_ms: BASE_TS - 86_400_000,
            updated_unix_ms: BASE_TS - 30_000,
          },
          {
            variant: 'canary',
            function_name: 'chat-gateway',
            service_id: 'svc-chat-gw',
            init_snapshot: true,
            init_snapshot_id: 'snap-chat-canary',
            env: { MODEL: 'qwen-72b-fp8' },
            gpu_kind: 'H100-80G',
            gpu_count: 1,
            created_unix_ms: BASE_TS - 43_200_000,
            updated_unix_ms: BASE_TS - 12_000,
          },
          {
            variant: 'fast-fp8',
            function_name: 'chat-gateway',
            service_id: 'svc-chat-gw',
            init_snapshot: false,
            env: { MODEL: 'qwen-32b-fp8' },
            gpu_kind: 'L40S-48G',
            gpu_count: 1,
            created_unix_ms: BASE_TS - 21_600_000,
            updated_unix_ms: BASE_TS - 10_000,
          },
        ],
        created_unix_ms: BASE_TS - 86_400_000,
        updated_unix_ms: BASE_TS - 10_000,
      },
    ];

    this.images = [
      {
        name: 'vllm-cuda-2.4',
        image_id: 'img-9a71f3b2',
        description: 'CUDA 12.6 + vLLM 0.7 + FlashAttention 3',
        labels: { arch: 'x86_64', cuda: '12.6' },
        created_unix_ms: BASE_TS - 432_000_000,
        updated_unix_ms: BASE_TS - 86_400_000,
      },
      {
        name: 'python-dev-3.12',
        image_id: 'img-4c88d10a',
        description: 'Python 3.12 + uv + git + ripgrep',
        labels: { arch: 'arm64', base: 'ubuntu-24.04' },
        created_unix_ms: BASE_TS - 864_000_000,
        updated_unix_ms: BASE_TS - 172_800_000,
      },
    ];

    this.snapshots = [
      {
        name: 'warm-kv-ready',
        snapshot_id: 'snap-01j9k1-warm',
        source_job_id: 'job-01j9k1-infer-h100',
        description: 'Warm GPU checkpoint post model load',
        labels: { gpu: 'true', region: 'us-east-1' },
        created_unix_ms: BASE_TS - 220_000,
        updated_unix_ms: BASE_TS - 220_000,
      },
      {
        name: 'agent-clean-repo',
        snapshot_id: 'snap-01j9k2-base',
        source_job_id: 'job-01j9k2-agent-code',
        description: 'Pre-indexed repo + virtualenv',
        labels: { gpu: 'false', region: 'us-west-2' },
        created_unix_ms: BASE_TS - 640_000,
        updated_unix_ms: BASE_TS - 640_000,
      },
    ];

    this.volumes = [
      {
        id: 'vol-01j9m1-weights',
        name: 'hf-model-cache',
        region: 'us-east-1',
        sizeGib: 500,
        usedGib: 342,
        attachedJobId: 'job-01j9k1-infer-h100',
        mode: 'ro',
        updatedUnixMs: BASE_TS - 90_000,
      },
      {
        id: 'vol-01j9m2-datasets',
        name: 'eval-corpus-v4',
        region: 'us-west-2',
        sizeGib: 200,
        usedGib: 84,
        attachedJobId: 'job-01j9k2-agent-code',
        mode: 'rw',
        updatedUnixMs: BASE_TS - 320_000,
      },
    ];

    this.secrets = [
      {
        name: 'OPENAI_API_KEY',
        version: 3,
        description: 'Egress MITM token for OpenAI API',
        allowed_hosts: ['api.openai.com'],
        created_unix_ms: BASE_TS - 1_200_000_000,
        updated_unix_ms: BASE_TS - 86_400_000,
      },
      {
        name: 'HF_HUB_TOKEN',
        version: 2,
        description: 'Hugging Face model mirror pull token',
        allowed_hosts: ['huggingface.co', 'cdn-lfs.huggingface.co'],
        created_unix_ms: BASE_TS - 900_000_000,
        updated_unix_ms: BASE_TS - 43_200_000,
      },
    ];

    this.fleet = {
      upgrade: {
        active: true,
        fromVersion: '0.18.3',
        toVersion: '0.18.4-opal',
        completedWorkers: 3,
        totalWorkers: 4,
        etaSec: 140,
      },
      workers: [
        {
          id: 'wrk-use1-h100-01',
          region: 'us-east-1',
          az: 'us-east-1a',
          arch: 'x86_64',
          state: 'ready',
          reclaimable: false,
          cpuTag: 'epyc-9654-avx512',
          vividView: 'view=kvm-host-passthrough',
          vcpusUsed: 44,
          vcpusTotal: 96,
          ramUsedGib: 312,
          ramTotalGib: 768,
          runningJobs: 14,
          version: '0.18.4-opal',
          gpus: [
            {
              index: 0,
              model: 'H100-80G',
              vramTotalGib: 80,
              vramUsedGib: 68,
              migEnabled: false,
              slots: [
                { id: 'g0-s0', label: 'H100 #0', state: 'used', jobId: 'job-01j9k1-infer-h100' },
              ],
            },
            {
              index: 1,
              model: 'H100-80G',
              vramTotalGib: 80,
              vramUsedGib: 40,
              migEnabled: true,
              slots: [
                { id: 'g1-m0', label: '1g.10gb', state: 'mig', jobId: 'job-01j9k1-clone-a' },
                { id: 'g1-m1', label: '1g.10gb', state: 'mig', jobId: 'job-01j9k2-agent-code' },
                { id: 'g1-m2', label: '2g.20gb', state: 'used', jobId: 'embed-batch-v2' },
                { id: 'g1-m3', label: '3g.40gb', state: 'free' },
              ],
            },
          ],
        },
        {
          id: 'wrk-use1-cpu-02',
          region: 'us-east-1',
          az: 'us-east-1b',
          arch: 'x86_64',
          state: 'upgrading',
          reclaimable: true,
          cpuTag: 'epyc-9654-avx512',
          vividView: 'view=kvm-v3',
          vcpusUsed: 18,
          vcpusTotal: 64,
          ramUsedGib: 96,
          ramTotalGib: 256,
          runningJobs: 9,
          version: '0.18.3',
          gpus: [],
        },
        {
          id: 'wrk-usw2-arm-01',
          region: 'us-west-2',
          az: 'us-west-2a',
          arch: 'arm64',
          state: 'ready',
          reclaimable: true,
          cpuTag: 'graviton4-neoverse-v2',
          vividView: 'view=kvm-sve2',
          vcpusUsed: 32,
          vcpusTotal: 64,
          ramUsedGib: 128,
          ramTotalGib: 256,
          runningJobs: 19,
          version: '0.18.4-opal',
          gpus: [],
        },
        {
          id: 'wrk-euc1-l40s-01',
          region: 'eu-central-1',
          az: 'eu-central-1a',
          arch: 'x86_64',
          state: 'ready',
          reclaimable: false,
          cpuTag: 'xeon-8488c-amx',
          vividView: 'view=kvm-host-passthrough',
          vcpusUsed: 22,
          vcpusTotal: 48,
          ramUsedGib: 112,
          ramTotalGib: 192,
          runningJobs: 8,
          version: '0.18.4-opal',
          gpus: [
            {
              index: 0,
              model: 'L40S-48G',
              vramTotalGib: 48,
              vramUsedGib: 24,
              migEnabled: false,
              slots: [
                { id: 'eu-g0-0', label: 'L40S #0', state: 'used', jobId: 'chat-gateway-fp8' },
                { id: 'eu-g0-1', label: 'L40S #1', state: 'free' },
              ],
            },
          ],
        },
      ],
    };

    this.dictEntries = {
      'default/session-cache': [
        {
          key: 'user:42:prompt_hash',
          key_b64: encodeB64('user:42:prompt_hash'),
          version: 18,
          value_len: 44,
          preview_utf8: '{"model":"qwen-72b","cached_tokens":14208}',
          preview_b64: encodeB64('{"model":"qwen-72b","cached_tokens":14208}'),
        },
        {
          key: 'user:42:rate_bucket',
          key_b64: encodeB64('user:42:rate_bucket'),
          version: 91,
          value_len: 29,
          preview_utf8: '{"remaining":118,"ttl_s":42}',
          preview_b64: encodeB64('{"remaining":118,"ttl_s":42}'),
        },
        {
          key: 'project:routing:canary',
          key_b64: encodeB64('project:routing:canary'),
          version: 4,
          value_len: 22,
          preview_utf8: '{"weight_pct":15.0}',
          preview_b64: encodeB64('{"weight_pct":15.0}'),
        },
      ],
    };

    this.queueItems = {
      'default/embed-jobs': [
        {
          seq: 4812,
          state: 'in_flight',
          attempts: 1,
          age_ms: 420,
          expire_at_unix_ms: BASE_TS + 29_580,
          visible_at_unix_ms: BASE_TS + 14_580,
          consumer_id: 'job-01j9k1-infer-h100',
          body_len: 86,
          preview_utf8: '{"doc_id":"doc-9921","chunks":32,"priority":"high"}',
          preview_b64: encodeB64('{"doc_id":"doc-9921","chunks":32,"priority":"high"}'),
        },
        {
          seq: 4813,
          state: 'waiting',
          attempts: 0,
          age_ms: 190,
          expire_at_unix_ms: BASE_TS + 59_810,
          visible_at_unix_ms: BASE_TS,
          consumer_id: '',
          body_len: 79,
          preview_utf8: '{"doc_id":"doc-9922","chunks":16,"priority":"normal"}',
          preview_b64: encodeB64('{"doc_id":"doc-9922","chunks":16,"priority":"normal"}'),
        },
        {
          seq: 4814,
          state: 'waiting',
          attempts: 2,
          age_ms: 4_850,
          expire_at_unix_ms: BASE_TS + 55_150,
          visible_at_unix_ms: BASE_TS,
          consumer_id: '',
          body_len: 82,
          preview_utf8: '{"doc_id":"doc-9917","chunks":64,"retry":"backoff"}',
          preview_b64: encodeB64('{"doc_id":"doc-9917","chunks":64,"retry":"backoff"}'),
        },
      ],
    };
  }

  private createSeedFs(): Record<string, DemoFsNode> {
    const nowNs = BASE_TS * 1_000_000;
    return {
      '/': { kind: 'directory', mtimeNs: nowNs, mode: 0o755 },
      '/workspace': { kind: 'directory', mtimeNs: nowNs, mode: 0o755 },
      '/workspace/README.md': {
        kind: 'regular',
        content: '# rvisor sandbox workspace\n\nLive filesystem inspection via sb.fs.*.\n',
        mtimeNs: nowNs,
        mode: 0o644,
      },
      '/workspace/config.toml': {
        kind: 'regular',
        content: '[model]\nname = "qwen-72b"\nmax_tokens = 8192\nquantization = "fp8"\n',
        mtimeNs: nowNs,
        mode: 0o644,
      },
      '/workspace/scripts': { kind: 'directory', mtimeNs: nowNs, mode: 0o755 },
      '/workspace/scripts/healthcheck.py': {
        kind: 'regular',
        content: 'import urllib.request\nprint(urllib.request.urlopen("http://127.0.0.1:8000/health").status)\n',
        mtimeNs: nowNs,
        mode: 0o755,
      },
    };
  }

  private ensureFs(jobId: string): Record<string, DemoFsNode> {
    if (!this.fsByJob[jobId]) {
      this.fsByJob[jobId] = this.createSeedFs();
    }
    return this.fsByJob[jobId];
  }

  private summarizeSandboxes(): SandboxListResponse {
    const summary = { total: this.sandboxes.length, pending: 0, running: 0, stopped: 0, exited: 0 };
    for (const sb of this.sandboxes) {
      summary[sb.state] += 1;
    }
    return { items: [...this.sandboxes], summary };
  }

  async healthz(): Promise<HealthResponse> {
    return { status: 'ok', version: '0.18.4-demo' };
  }

  async listSandboxes(): Promise<SandboxListResponse> {
    return this.summarizeSandboxes();
  }

  async createSandbox(req: CreateSandboxRequest): Promise<SandboxRecord> {
    this.seq += 1;
    const now = Date.now();
    const id = `job-01j9k${this.seq}-${(req.name || 'sandbox').replace(/[^a-z0-9-]/gi, '').slice(0, 12).toLowerCase()}`;
    const sb: SandboxRecord = {
      id,
      name: req.name || `sandbox-${this.seq}`,
      state: 'running',
      image: req.image,
      vcpus: req.vcpus ?? 2,
      ram_mib: req.ram_mib ?? 2048,
      tier: req.tier ?? 'on-demand',
      runtime: req.runtime ?? 'warden',
      preemption: req.preemption ?? 'stop',
      placed_region: req.regions?.[0] ?? 'us-east-1',
      created_unix_ms: now,
      updated_unix_ms: now,
    };
    this.sandboxes = [sb, ...this.sandboxes];
    this.logsByJob[id] = [
      { timestamp_unix_ms: now, stream: 'stdout', line: `\u001b[36m[warden]\u001b[0m created sandbox ${id} (${sb.image})` },
    ];
    this.lineageByJob[id] = [
      { id: `img-${this.seq}`, kind: 'image', label: sb.image, createdUnixMs: now - 5_000 },
      { id, kind: 'sandbox', label: sb.name || id, parentId: `img-${this.seq}`, createdUnixMs: now, state: 'running' },
    ];
    return sb;
  }

  async terminateJob(jobId: string): Promise<TerminateSandboxResponse> {
    const sb = this.sandboxes.find((s) => s.id === jobId);
    if (sb) {
      sb.state = 'exited';
      sb.exit_code = 0;
      sb.exit_reason = 'killed';
      sb.updated_unix_ms = Date.now();
    }
    return { id: jobId, state: 'exited', exit_code: 0 };
  }

  async pauseJob(jobId: string): Promise<Snapshot> {
    const snap = await this.snapshotJob(jobId, { mode: 'stop', name: `pause-${this.seq + 1}` });
    const sb = this.sandboxes.find((s) => s.id === jobId);
    if (sb) {
      sb.state = 'stopped';
      sb.last_snapshot_id = snap.id;
      sb.updated_unix_ms = Date.now();
    }
    return snap;
  }

  async resumeJob(jobId: string, snapshotId?: string): Promise<SandboxRecord> {
    const sb = this.sandboxes.find((s) => s.id === jobId);
    if (!sb) throw new Error(`Sandbox not found: ${jobId}`);
    sb.state = 'running';
    if (snapshotId) sb.last_snapshot_id = snapshotId;
    sb.updated_unix_ms = Date.now();
    return { ...sb };
  }

  async snapshotJob(jobId: string, opts: SnapshotCreateOptions): Promise<Snapshot> {
    this.seq += 1;
    const now = Date.now();
    const id = `snap-01j9s${this.seq}`;
    const gpuMeta = opts.gpu
      ? {
          vendor: 'nvidia',
          gpu_class: 'H100-SXM5-80GB',
          driver_version: '560.35.03',
          compute_capability: '9.0',
          runtime_version: 'cuda-12.6',
        }
      : undefined;
    const snap: Snapshot = {
      id,
      job_id: jobId,
      mode: opts.mode,
      gpu: Boolean(opts.gpu),
      gpu_meta: gpuMeta,
      size_bytes: opts.gpu ? 4_200_000_000 : 380_000_000,
      created_unix_ms: now,
      name: opts.name || `ckpt-${this.seq}`,
    };
    this.snapshots = [
      {
        name: snap.name ?? id,
        snapshot_id: id,
        source_job_id: jobId,
        description: opts.gpu ? 'GPU checkpoint' : 'CPU/RAM checkpoint',
        labels: { gpu: String(Boolean(opts.gpu)) },
        created_unix_ms: now,
        updated_unix_ms: now,
      },
      ...this.snapshots,
    ];
    const sb = this.sandboxes.find((s) => s.id === jobId);
    if (sb) {
      sb.last_snapshot_id = id;
      if (opts.mode === 'stop') sb.state = 'stopped';
    }
    const existing = this.lineageByJob[jobId] ?? [
      { id: jobId, kind: 'sandbox', label: sb?.name || jobId, createdUnixMs: now - 10_000, state: sb?.state },
    ];
    this.lineageByJob[jobId] = [
      ...existing,
      {
        id,
        kind: 'snapshot',
        label: snap.name || id,
        parentId: jobId,
        createdUnixMs: now,
        gpu: Boolean(opts.gpu),
        gpuMeta,
        sizeBytes: snap.size_bytes,
      },
    ];
    return snap;
  }

  async cloneSnapshot(snapshotId: string, req?: CloneSnapshotRequest): Promise<SandboxRecord> {
    this.seq += 1;
    const now = Date.now();
    const id = `job-01j9c${this.seq}-clone`;
    const sb: SandboxRecord = {
      id,
      name: req?.name || `clone-${snapshotId.slice(-5)}`,
      state: 'running',
      image: 'snapshot://' + snapshotId,
      vcpus: req?.vcpus ?? 4,
      ram_mib: req?.ram_mib ?? 4096,
      tier: req?.tier ?? 'spot',
      runtime: 'warden',
      preemption: 'stop',
      placed_region: 'us-east-1',
      last_snapshot_id: snapshotId,
      created_unix_ms: now,
      updated_unix_ms: now,
    };
    this.sandboxes = [sb, ...this.sandboxes];
    for (const [jobKey, nodes] of Object.entries(this.lineageByJob)) {
      if (nodes.some((n) => n.id === snapshotId)) {
        this.lineageByJob[jobKey] = [
          ...nodes,
          { id, kind: 'clone', label: sb.name || id, parentId: snapshotId, createdUnixMs: now, state: 'running' },
        ];
      }
    }
    return sb;
  }

  async rollbackJob(jobId: string, snapshotId: string): Promise<RollbackJobResponse> {
    await this.resumeJob(jobId, snapshotId);
    const snapNode = (this.lineageByJob[jobId] ?? []).find((n) => n.id === snapshotId);
    const restoredGpu = Boolean(snapNode?.gpu);
    const logs = this.logsByJob[jobId] ?? [];
    logs.push({
      timestamp_unix_ms: Date.now(),
      stream: 'stdout',
      line: `\u001b[35m[rollback]\u001b[0m rolled back ${jobId} to ${snapshotId} (gpu=${restoredGpu})`,
    });
    this.logsByJob[jobId] = logs;
    return {
      job_id: jobId,
      snapshot_id: snapshotId,
      sandbox_epoch: this.seq + 1,
      restored_gpu: restoredGpu,
    };
  }

  async exportJobImage(jobId: string, req: ExportJobImageRequest): Promise<NamedImage> {
    this.seq += 1;
    const now = Date.now();
    const img: NamedImage = {
      name: req.tag ? `${req.name}:${req.tag}` : req.name,
      image_id: `img-exp-${this.seq}`,
      description: `Exported from ${jobId}`,
      labels: { source_job_id: jobId },
      created_unix_ms: now,
      updated_unix_ms: now,
    };
    this.images = [img, ...this.images];
    return img;
  }

  async diffJob(jobId: string): Promise<JobDiffResponse> {
    return {
      job_id: jobId,
      added: [
        { path: '/workspace/artifacts/eval.json', kind: 'regular', size: 2048, mode: 0o644, delta_bytes: 2048 },
      ],
      modified: [
        { path: '/workspace/config.toml', kind: 'regular', size: 128, old_size: 96, mode: 0o644, delta_bytes: 32 },
      ],
      deleted: [],
      total_delta_bytes: 2080,
      patch_truncated: false,
    };
  }

  async listTunnels(jobId: string): Promise<TunnelListResponse> {
    return { items: this.tunnelsByJob[jobId] ?? [] };
  }

  async getJobLogs(jobId: string): Promise<LogsResponse> {
    return {
      job_id: jobId,
      entries: this.logsByJob[jobId] ?? [
        { timestamp_unix_ms: BASE_TS - 10_000, stream: 'stdout', line: `\u001b[36m[warden]\u001b[0m sandbox ${jobId} initialized` },
      ],
    };
  }

  async getJobMetrics(jobId: string): Promise<MetricsOverlay> {
    return makeSeedMetrics(jobId);
  }

  async getLineage(jobId: string): Promise<LineageNode[]> {
    const sb = this.sandboxes.find((s) => s.id === jobId);
    return (
      this.lineageByJob[jobId] ?? [
        { id: `img-${jobId}`, kind: 'image', label: sb?.image || 'ubuntu:24.04', createdUnixMs: BASE_TS - 86_400_000 },
        { id: jobId, kind: 'sandbox', label: sb?.name || jobId, parentId: `img-${jobId}`, createdUnixMs: sb?.created_unix_ms ?? BASE_TS, state: sb?.state },
      ]
    );
  }

  async execJob(_jobId: string, req: ExecSandboxRequest): Promise<ExecSandboxResponse> {
    const cmdStr = req.command.join(' ');
    return {
      exit_code: 0,
      stdout: `$ ${cmdStr}\nok (demo exec)\n`,
      stderr: '',
      timed_out: false,
      duration_ms: 14,
    };
  }

  async execStart(jobId: string, req: ExecStartRequest): Promise<ExecStartedResponse> {
    this.seq += 1;
    const execId = `exec-${this.seq}`;
    const cmd = req.command.join(' ');
    const jobExecs = this.execsByJob[jobId] ?? {};
    jobExecs[execId] = {
      execId,
      pid: 1000 + this.seq,
      state: 'running',
      stdout: `[exec ${execId}] started: ${cmd}\n`,
      stderr: '',
    };
    this.execsByJob[jobId] = jobExecs;
    return { exec_id: execId, pid: 1000 + this.seq, state: 'running' };
  }

  async execOutput(jobId: string, execId: string): Promise<ExecOutputResponse> {
    const rec = this.execsByJob[jobId]?.[execId];
    const stdout = rec?.stdout ?? '';
    const stderr = rec?.stderr ?? '';
    return {
      exec_id: execId,
      stdout,
      stdout_offset: 0,
      stdout_next_offset: stdout.length,
      stderr,
      stderr_offset: 0,
      stderr_next_offset: stderr.length,
      done: rec ? rec.state !== 'running' : true,
    };
  }

  async execStdin(jobId: string, execId: string, input: string, eof = false): Promise<ExecStdinResponse> {
    const rec = this.execsByJob[jobId]?.[execId];
    if (rec) {
      rec.stdout += `> ${input}\n`;
      if (eof) rec.state = 'exited';
    }
    return { exec_id: execId, bytes_written: input.length, eof };
  }

  async execKill(jobId: string, execId: string, signal = 15): Promise<ExecKillResponse> {
    const rec = this.execsByJob[jobId]?.[execId];
    if (rec) {
      rec.state = 'exited';
      rec.stderr += `[killed signal=${signal}]\n`;
    }
    return { exec_id: execId, signaled: true, signal };
  }

  getAttachWebSocketUrl(jobId: string): string {
    return `ws://127.0.0.1:8080/v1/jobs/${encodeURIComponent(jobId)}/attach`;
  }

  async fsLs(jobId: string, path: string): Promise<FsLsResponse> {
    const norm = normalizePath(path);
    const fs = this.ensureFs(jobId);
    const entries: FsDirEntry[] = [];
    let ino = 1;
    for (const [fullPath, node] of Object.entries(fs)) {
      if (fullPath === '/') continue;
      if (parentDir(fullPath) === norm) {
        entries.push({
          name: baseName(fullPath),
          kind: node.kind,
          ino: ino++,
          size: node.content ? node.content.length : 0,
          mode: node.mode,
          mtime_ns: node.mtimeNs,
        });
      }
    }
    entries.sort((a, b) => (a.kind === b.kind ? a.name.localeCompare(b.name) : a.kind === 'directory' ? -1 : 1));
    return { path: norm, entries };
  }

  async fsStat(jobId: string, path: string): Promise<FsStat> {
    const norm = normalizePath(path);
    const node = this.ensureFs(jobId)[norm];
    if (!node) throw new Error(`ENOENT: ${norm}`);
    return {
      kind: node.kind,
      size: node.content ? node.content.length : 0,
      mode: node.mode,
      uid: 0,
      gid: 0,
      nlink: 1,
      ino: 1,
      atime_ns: node.mtimeNs,
      mtime_ns: node.mtimeNs,
      ctime_ns: node.mtimeNs,
    };
  }

  async fsReadFile(jobId: string, path: string): Promise<string> {
    const norm = normalizePath(path);
    const node = this.ensureFs(jobId)[norm];
    if (!node || node.kind !== 'regular') throw new Error(`Not a file: ${norm}`);
    return node.content ?? '';
  }

  async fsWriteFile(jobId: string, path: string, content: string): Promise<FsOpResponse> {
    const norm = normalizePath(path);
    const fs = this.ensureFs(jobId);
    fs[norm] = { kind: 'regular', content, mtimeNs: Date.now() * 1_000_000, mode: 0o644 };
    return { ok: true, path: norm };
  }

  async fsMkdir(jobId: string, path: string): Promise<FsOpResponse> {
    const norm = normalizePath(path);
    const fs = this.ensureFs(jobId);
    fs[norm] = { kind: 'directory', mtimeNs: Date.now() * 1_000_000, mode: 0o755 };
    return { ok: true, path: norm };
  }

  async fsRm(jobId: string, path: string, recursive = false): Promise<DeleteResponse> {
    const norm = normalizePath(path);
    const fs = this.ensureFs(jobId);
    for (const key of Object.keys(fs)) {
      if (key === norm || (recursive && key.startsWith(`${norm}/`))) {
        delete fs[key];
      }
    }
    return { deleted: true, id: norm };
  }

  async listFunctions(): Promise<FunctionListResponse> {
    return { items: this.functions.map((f) => ({ ...f })) };
  }

  async scaleFunction(name: string, minReplicas: number, maxReplicas: number): Promise<FunctionPool> {
    const fn = this.functions.find((f) => f.name === name);
    if (!fn) throw new Error(`Function not found: ${name}`);
    fn.min_replicas = Math.max(0, minReplicas);
    fn.max_replicas = Math.max(fn.min_replicas, maxReplicas);
    fn.active_replicas = Math.min(fn.max_replicas, Math.max(fn.min_replicas, fn.active_replicas));
    fn.updated_unix_ms = Date.now();
    return { ...fn };
  }

  async listFunctionVariants(name: string): Promise<VariantPoolListResponse> {
    const fn = this.functions.find((f) => f.name === name);
    return { function_name: name, items: fn?.variants ?? [] };
  }

  async listDataObjects(namespace: string, prefix?: string): Promise<DataObjectsListResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved (rvisor.* namespaces cannot be inspected).`);
    }
    const items = [
      { object_id: 1001, kind: 'dict' as const, consistency: 'regional' as const, name: 'session-cache', count: this.dictEntries['default/session-cache'].length },
      { object_id: 1002, kind: 'queue' as const, consistency: 'regional' as const, name: 'embed-jobs', count: this.queueItems['default/embed-jobs'].length },
      { object_id: 1003, kind: 'counter' as const, consistency: 'global' as const, name: 'token-meter', count: 1 },
    ].filter((item) => (!prefix ? true : item.name.startsWith(prefix)));
    return { namespace, done: true, items };
  }

  async scanDataDict(
    namespace: string,
    name: string,
    opts?: { prefix?: string; after?: string; limit?: number },
  ): Promise<DataDictScanResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved.`);
    }
    const all = this.dictEntries[`${namespace}/${name}`] ?? this.dictEntries['default/session-cache'];
    const filtered = all.filter((e) => (!opts?.prefix ? true : (e.key ?? '').startsWith(opts.prefix)));
    const startIdx = opts?.after ? filtered.findIndex((e) => e.key === opts.after) + 1 : 0;
    const limit = opts?.limit ?? 50;
    const slice = filtered.slice(startIdx, startIdx + limit);
    const hasMore = startIdx + limit < filtered.length;
    return {
      namespace,
      name,
      object_id: 1001,
      done: !hasMore,
      dict_version: 113,
      live_len: all.length,
      next_cursor_b64: hasMore ? slice[slice.length - 1]?.key_b64 : undefined,
      items: slice,
    };
  }

  async peekDataQueue(
    namespace: string,
    name: string,
    opts?: { afterSeq?: number; limit?: number },
  ): Promise<DataQueuePeekResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved.`);
    }
    const all = this.queueItems[`${namespace}/${name}`] ?? this.queueItems['default/embed-jobs'];
    const filtered = opts?.afterSeq ? all.filter((m) => m.seq > opts.afterSeq!) : all;
    const limit = opts?.limit ?? 50;
    const items = filtered.slice(0, limit);
    const inFlight = all.filter((m) => m.state === 'in_flight').length;
    const queued = all.filter((m) => m.state === 'waiting').length;
    return {
      namespace,
      name,
      object_id: 1002,
      done: filtered.length <= limit,
      queued,
      in_flight: inFlight,
      next_after_seq: filtered.length > limit ? items[items.length - 1]?.seq : undefined,
      items,
    };
  }

  async listNamedImages(): Promise<NamedImageListResponse> {
    return { items: [...this.images] };
  }

  async listNamedSnapshots(): Promise<NamedSnapshotListResponse> {
    return { items: [...this.snapshots] };
  }

  async listVolumes(): Promise<VolumeRecord[]> {
    return [...this.volumes];
  }

  async listSecrets(): Promise<SecretListResponse> {
    // Write-only: metadata only, never values.
    return { items: this.secrets.map((s) => ({ ...s })) };
  }

  async putSecret(name: string, req: PutSecretRequest): Promise<SecretMetadata> {
    // Deliberately discard req.value — secrets are strictly write-only.
    void req.value;
    const now = Date.now();
    const existing = this.secrets.find((s) => s.name === name);
    if (existing) {
      existing.version += 1;
      existing.description = req.description ?? existing.description;
      existing.allowed_hosts = req.allowed_hosts ?? existing.allowed_hosts;
      existing.updated_unix_ms = now;
      return { ...existing };
    }
    const created: SecretMetadata = {
      name,
      version: 1,
      description: req.description,
      allowed_hosts: req.allowed_hosts,
      created_unix_ms: now,
      updated_unix_ms: now,
    };
    this.secrets = [created, ...this.secrets];
    return { ...created };
  }

  async deleteSecret(name: string): Promise<DeleteResponse> {
    this.secrets = this.secrets.filter((s) => s.name !== name);
    return { deleted: true, id: name };
  }

  async listWorkers(): Promise<FleetSnapshot> {
    return {
      upgrade: { ...this.fleet.upgrade },
      workers: this.fleet.workers.map((w) => ({ ...w, gpus: w.gpus.map((g) => ({ ...g, slots: [...g.slots] })) })),
    };
  }

  async drainWorker(workerId: string): Promise<WorkerNode> {
    const worker = this.fleet.workers.find((w) => w.id === workerId);
    if (!worker) throw new Error(`Worker not found: ${workerId}`);
    worker.state = 'draining';
    return { ...worker };
  }

  async uncordonWorker(workerId: string): Promise<WorkerNode> {
    const worker = this.fleet.workers.find((w) => w.id === workerId);
    if (!worker) throw new Error(`Worker not found: ${workerId}`);
    worker.state = 'ready';
    return { ...worker };
  }

  async getBillingUsage(): Promise<BillingUsageSummary> {
    return {
      project_id: 'proj-01j9-opal',
      period_start_unix_ms: BASE_TS - 86_400_000 * 7,
      period_end_unix_ms: BASE_TS,
      cpu_ms: 48_240_000,
      memory_mib_ms: 196_608_000_000,
      gpu_ms: 14_400_000,
      egress_bytes: 18_420_000_000,
      storage_gib_hours: 1_240,
      total_cost_micros: 142_850_000,
      credit_balance_micros: 857_150_000,
    };
  }

  async listBillingLedger(): Promise<BillingLedgerResponse> {
    return {
      items: [
        { id: 'deb-9041', job_id: 'job-01j9k1-infer-h100', resource: 'gpu:H100-80G', quantity: 4.0, unit: 'gpu-hr', amount_micros: 11_600_000, timestamp_unix_ms: BASE_TS - 120_000 },
        { id: 'deb-9040', job_id: 'job-01j9k2-agent-code', resource: 'cpu:spot', quantity: 12.5, unit: 'vcpu-hr', amount_micros: 312_500, timestamp_unix_ms: BASE_TS - 640_000 },
        { id: 'deb-9039', job_id: 'embed-batch-v2', resource: 'ram:on-demand', quantity: 64.0, unit: 'gib-hr', amount_micros: 640_000, timestamp_unix_ms: BASE_TS - 1_800_000 },
        { id: 'deb-9038', resource: 'storage:volumes', quantity: 700, unit: 'gib-hr', amount_micros: 175_000, timestamp_unix_ms: BASE_TS - 3_600_000 },
      ],
    };
  }

  async getUsage(): Promise<UsageQueryResponse> {
    const buckets = Array.from({ length: 12 }, (_, idx) => ({
      hour_start_unix_ms: BASE_TS - (12 - idx) * 3_600_000,
      group_value: idx % 2 === 0 ? 'chat-gateway' : 'embed-batch-v2',
      alloc_cpu_core_sec: 12_400 + idx * 900,
      alloc_mem_gib_sec: 48_000 + idx * 3_100,
      obs_cpu_core_sec: 8_200 + Math.round(Math.sin(idx) * 2_400) + idx * 600,
      obs_mem_gib_sec: 34_200 + idx * 2_200,
      interval_count: 1800,
    }));
    return {
      project_id: 1,
      from_ms: BASE_TS - 12 * 3_600_000,
      to_ms: BASE_TS,
      totals: {
        alloc_cpu_core_sec: buckets.reduce((a, b) => a + b.alloc_cpu_core_sec, 0),
        alloc_mem_gib_sec: buckets.reduce((a, b) => a + b.alloc_mem_gib_sec, 0),
        obs_cpu_core_sec: buckets.reduce((a, b) => a + b.obs_cpu_core_sec, 0),
        obs_mem_gib_sec: buckets.reduce((a, b) => a + b.obs_mem_gib_sec, 0),
        interval_count: 21_600,
      },
      buckets,
      hot_cache_hits: 12,
      parquet_segments_read: 0,
    };
  }
}
