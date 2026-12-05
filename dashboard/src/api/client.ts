import { RvisorClient } from '@rvisor/sdk';
import type {
  BillingLedgerResponse,
  BillingUsageSummary,
  CloneSnapshotRequest,
  CreateSandboxRequest,
  DataDictScanResponse,
  DataObjectsListResponse,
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
  FsLsResponse,
  FsOpResponse,
  FsStat,
  FunctionListResponse,
  FunctionPool,
  HealthResponse,
  JobDiffResponse,
  LogsResponse,
  NamedImage,
  NamedImageListResponse,
  NamedSnapshotListResponse,
  PutSecretRequest,
  RollbackJobResponse,
  SandboxRecord,
  SandboxListResponse,
  SecretListResponse,
  SecretMetadata,
  Snapshot,
  TerminateSandboxResponse,
  TunnelListResponse,
  UsageQueryResponse,
  VariantPoolListResponse,
} from '@rvisor/sdk';
import { isReservedNamespace } from '../utils/format';
import { DemoDashboardApi } from './demoStore';
import type {
  DashboardApi,
  FleetSnapshot,
  LineageNode,
  MetricsOverlay,
  SnapshotCreateOptions,
  VolumeRecord,
  WorkerNode,
} from './types';

function encodeBase64Utf8(input: string): string {
  const bytes = new TextEncoder().encode(input);
  let binary = '';
  for (let i = 0; i < bytes.length; i++) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary);
}

export interface LiveApiOptions {
  baseUrl?: string;
  apiKey?: string;
  fetch?: typeof globalThis.fetch;
}

export class LiveDashboardApi implements DashboardApi {
  readonly mode = 'live' as const;
  readonly sdk: RvisorClient;
  private readonly baseUrl: string;

  constructor(opts: LiveApiOptions = {}) {
    const resolvedBase =
      opts.baseUrl ??
      (typeof window !== 'undefined' && window.location?.origin
        ? window.location.origin
        : 'http://127.0.0.1:8080');
    this.baseUrl = resolvedBase.replace(/\/$/, '');
    this.sdk = new RvisorClient({
      baseUrl: this.baseUrl,
      apiKey: opts.apiKey,
      fetch: opts.fetch,
      defaultTimeoutMs: 12_000,
    });
  }

  async healthz(): Promise<HealthResponse> {
    return this.sdk.healthz();
  }

  async listSandboxes(): Promise<SandboxListResponse> {
    return this.sdk.listSandboxes({ limit: 200 });
  }

  async createSandbox(req: CreateSandboxRequest): Promise<SandboxRecord> {
    const sb = await this.sdk.createSandbox(req);
    return sb.record;
  }

  async terminateJob(jobId: string): Promise<TerminateSandboxResponse> {
    return this.sdk.api.terminateJob(jobId, { wait: true });
  }

  async pauseJob(jobId: string): Promise<Snapshot> {
    return this.sdk.api.snapshotJob(jobId, { mode: 'stop' });
  }

  async resumeJob(jobId: string, snapshotId?: string): Promise<SandboxRecord> {
    return this.sdk.api.resumeJob(jobId, { snapshot_id: snapshotId, wait: true });
  }

  async snapshotJob(jobId: string, opts: SnapshotCreateOptions): Promise<Snapshot> {
    return this.sdk.api.snapshotJob(jobId, {
      mode: opts.mode,
      name: opts.name,
      ...(opts.gpu ? { gpu: true } : {}),
    });
  }

  async cloneSnapshot(snapshotId: string, req?: CloneSnapshotRequest): Promise<SandboxRecord> {
    return this.sdk.api.cloneSnapshot(snapshotId, req);
  }

  async rollbackJob(jobId: string, snapshotId: string): Promise<RollbackJobResponse> {
    return this.sdk.api.rollbackJob(jobId, { snapshot_id: snapshotId });
  }

  async exportJobImage(jobId: string, req: ExportJobImageRequest): Promise<NamedImage> {
    return this.sdk.api.exportJobImage(jobId, req);
  }

  async diffJob(
    jobId: string,
    opts?: { since?: string; includePatch?: boolean },
  ): Promise<JobDiffResponse> {
    return this.sdk.api.diffJob(jobId, {
      since: opts?.since,
      include_patch: opts?.includePatch,
    });
  }

  async listTunnels(jobId: string): Promise<TunnelListResponse> {
    return this.sdk.tunnels.list(jobId);
  }

  async getJobLogs(jobId: string, tail = 500): Promise<LogsResponse> {
    return this.sdk.api.getJobLogs(jobId, { tail });
  }

  async getJobMetrics(jobId: string): Promise<MetricsOverlay> {
    const response = await this.sdk.api.getJobMetrics(jobId);
    return { response };
  }

  async getLineage(jobId: string): Promise<LineageNode[]> {
    const [sb, snaps] = await Promise.all([
      this.sdk.api.getJob(jobId),
      this.sdk.api.listNamedSnapshots({ limit: 100 }).catch(() => ({ items: [] })),
    ]);
    const nodes: LineageNode[] = [
      { id: `img:${sb.image}`, kind: 'image', label: sb.image, createdUnixMs: sb.created_unix_ms - 1000 },
      {
        id: sb.id,
        kind: 'sandbox',
        label: sb.name || sb.id,
        parentId: `img:${sb.image}`,
        createdUnixMs: sb.created_unix_ms,
        state: sb.state,
      },
    ];
    for (const snap of snaps.items) {
      if (snap.source_job_id === jobId || snap.snapshot_id === sb.last_snapshot_id) {
        nodes.push({
          id: snap.snapshot_id,
          kind: 'snapshot',
          label: snap.name || snap.snapshot_id,
          parentId: sb.id,
          createdUnixMs: snap.created_unix_ms,
          gpu: snap.labels?.gpu === 'true',
        });
      }
    }
    return nodes;
  }

  async execJob(jobId: string, req: ExecSandboxRequest): Promise<ExecSandboxResponse> {
    return this.sdk.api.execJob(jobId, req);
  }

  async execStart(jobId: string, req: ExecStartRequest): Promise<ExecStartedResponse> {
    return this.sdk.api.execStart(jobId, req);
  }

  async execOutput(jobId: string, execId: string): Promise<ExecOutputResponse> {
    return this.sdk.api.execOutput(jobId, execId);
  }

  async execStdin(jobId: string, execId: string, input: string, eof = false): Promise<ExecStdinResponse> {
    return this.sdk.api.execStdin(jobId, execId, {
      data_b64: encodeBase64Utf8(input),
      eof,
    });
  }

  async execKill(jobId: string, execId: string, signal = 15): Promise<ExecKillResponse> {
    return this.sdk.api.execKill(jobId, execId, { signal });
  }

  getAttachWebSocketUrl(jobId: string): string {
    const wsBase = this.baseUrl.replace(/^http:/i, 'ws:').replace(/^https:/i, 'wss:');
    return `${wsBase}/v1/jobs/${encodeURIComponent(jobId)}/attach`;
  }

  async fsLs(jobId: string, path: string): Promise<FsLsResponse> {
    return this.sdk.api.fsLs(jobId, { path });
  }

  async fsStat(jobId: string, path: string): Promise<FsStat> {
    return this.sdk.api.fsStat(jobId, { path });
  }

  async fsReadFile(jobId: string, path: string): Promise<string> {
    const bytes = await this.sdk.api.fsReadFile(jobId, { path, max_bytes: 512 * 1024 });
    return new TextDecoder('utf-8', { fatal: false }).decode(bytes);
  }

  async fsWriteFile(jobId: string, path: string, content: string): Promise<FsOpResponse> {
    const payload = new TextEncoder().encode(content);
    return this.sdk.api.fsWriteFile(jobId, payload, { path, atomic: true, create_parents: true });
  }

  async fsMkdir(jobId: string, path: string): Promise<FsOpResponse> {
    return this.sdk.api.fsMkdir(jobId, { path, parents: true });
  }

  async fsRm(jobId: string, path: string, recursive = false): Promise<DeleteResponse> {
    return this.sdk.api.fsRm(jobId, { path, recursive, force: true });
  }

  async listFunctions(): Promise<FunctionListResponse> {
    return this.sdk.functions.list({ limit: 100 });
  }

  async scaleFunction(name: string, minReplicas: number, maxReplicas: number): Promise<FunctionPool> {
    return this.sdk.functions.update(name, {
      min_replicas: minReplicas,
      max_replicas: maxReplicas,
    });
  }

  async listFunctionVariants(name: string): Promise<VariantPoolListResponse> {
    return this.sdk.listFunctionVariants(name);
  }

  async listDataObjects(namespace: string, prefix?: string): Promise<DataObjectsListResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved (rvisor.* namespaces cannot be inspected).`);
    }
    return this.sdk.api.listDataObjects({ namespace, prefix, limit: 100 });
  }

  async scanDataDict(
    namespace: string,
    name: string,
    opts?: { prefix?: string; after?: string; limit?: number },
  ): Promise<DataDictScanResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved.`);
    }
    return this.sdk.api.scanDataDict(namespace, name, {
      prefix: opts?.prefix,
      after: opts?.after,
      limit: opts?.limit ?? 50,
      preview_bytes: 256,
    });
  }

  async peekDataQueue(
    namespace: string,
    name: string,
    opts?: { afterSeq?: number; limit?: number },
  ): Promise<DataQueuePeekResponse> {
    if (isReservedNamespace(namespace)) {
      throw new Error(`Namespace "${namespace}" is reserved.`);
    }
    return this.sdk.api.peekDataQueue(namespace, name, {
      after_seq: opts?.afterSeq,
      limit: opts?.limit ?? 50,
      preview_bytes: 256,
    });
  }

  async listNamedImages(): Promise<NamedImageListResponse> {
    return this.sdk.api.listNamedImages({ limit: 100 });
  }

  async listNamedSnapshots(): Promise<NamedSnapshotListResponse> {
    return this.sdk.api.listNamedSnapshots({ limit: 100 });
  }

  async listVolumes(): Promise<VolumeRecord[]> {
    try {
      const resp = await this.sdk.transport.request<{ items?: VolumeRecord[] }>('GET', '/v1/volumes');
      return resp.items ?? [];
    } catch {
      return [];
    }
  }

  async listSecrets(): Promise<SecretListResponse> {
    return this.sdk.secrets.list({ limit: 100 });
  }

  async putSecret(name: string, req: PutSecretRequest): Promise<SecretMetadata> {
    return this.sdk.secrets.put(name, req);
  }

  async deleteSecret(name: string): Promise<DeleteResponse> {
    return this.sdk.secrets.delete(name);
  }

  async listWorkers(): Promise<FleetSnapshot> {
    try {
      const resp = await this.sdk.transport.request<FleetSnapshot>('GET', '/v1/workers');
      return {
        workers: resp.workers ?? [],
        upgrade: resp.upgrade ?? {
          active: false,
          fromVersion: '',
          toVersion: '',
          completedWorkers: 0,
          totalWorkers: 0,
          etaSec: 0,
        },
      };
    } catch {
      return {
        workers: [],
        upgrade: {
          active: false,
          fromVersion: '',
          toVersion: '',
          completedWorkers: 0,
          totalWorkers: 0,
          etaSec: 0,
        },
      };
    }
  }

  async drainWorker(workerId: string): Promise<WorkerNode> {
    return this.sdk.transport.request<WorkerNode>(
      'POST',
      `/v1/workers/${encodeURIComponent(workerId)}/drain`,
    );
  }

  async uncordonWorker(workerId: string): Promise<WorkerNode> {
    return this.sdk.transport.request<WorkerNode>(
      'POST',
      `/v1/workers/${encodeURIComponent(workerId)}/uncordon`,
    );
  }

  async getBillingUsage(): Promise<BillingUsageSummary> {
    return this.sdk.billing.usage();
  }

  async listBillingLedger(cursor?: string): Promise<BillingLedgerResponse> {
    return this.sdk.billing.ledger({ cursor, limit: 50 });
  }

  async getUsage(): Promise<UsageQueryResponse> {
    return this.sdk.api.getUsage();
  }
}

export function createDashboardApi(mode: 'live' | 'demo', opts?: LiveApiOptions): DashboardApi {
  return mode === 'live' ? new LiveDashboardApi(opts) : new DemoDashboardApi();
}
