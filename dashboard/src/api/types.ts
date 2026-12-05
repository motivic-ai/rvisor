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
  JobMetricsResponse,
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
  SnapshotGpuMeta,
  SnapshotMode,
  TerminateSandboxResponse,
  TunnelListResponse,
  UsageQueryResponse,
  VariantPoolListResponse,
} from '@rvisor/sdk';

export type ConsoleMode = 'live' | 'demo';

export type NavView =
  | 'sandboxes'
  | 'apps'
  | 'data'
  | 'assets'
  | 'fleet'
  | 'billing';

export type WorkbenchTab =
  | 'terminal'
  | 'logs'
  | 'metrics'
  | 'filesystem'
  | 'desktop'
  | 'lineage';

export interface GpuSliceSlot {
  id: string;
  label: string;
  state: 'free' | 'used' | 'mig';
  jobId?: string;
}

export interface GpuCardTelemetry {
  index: number;
  model: string;
  vramTotalGib: number;
  vramUsedGib: number;
  migEnabled: boolean;
  slots: GpuSliceSlot[];
}

export interface WorkerNode {
  id: string;
  region: string;
  az: string;
  arch: 'x86_64' | 'arm64';
  state: 'ready' | 'draining' | 'cordoned' | 'upgrading';
  reclaimable: boolean;
  cpuTag: string;
  vividView?: string;
  vcpusUsed: number;
  vcpusTotal: number;
  ramUsedGib: number;
  ramTotalGib: number;
  runningJobs: number;
  version: string;
  gpus: GpuCardTelemetry[];
}

export interface RollingUpgradeStatus {
  active: boolean;
  fromVersion: string;
  toVersion: string;
  completedWorkers: number;
  totalWorkers: number;
  etaSec: number;
}

export interface FleetSnapshot {
  workers: WorkerNode[];
  upgrade: RollingUpgradeStatus;
}

export interface VolumeRecord {
  id: string;
  name: string;
  region: string;
  sizeGib: number;
  usedGib: number;
  attachedJobId?: string;
  mode: 'ro' | 'rw';
  updatedUnixMs: number;
}

export interface LineageNode {
  id: string;
  kind: 'image' | 'sandbox' | 'snapshot' | 'clone';
  label: string;
  parentId?: string;
  createdUnixMs: number;
  gpu?: boolean;
  gpuMeta?: SnapshotGpuMeta;
  sizeBytes?: number;
  state?: string;
}

export interface ExecSessionInfo {
  execId: string;
  command: string[];
  state: 'running' | 'exited' | 'failed';
  pid?: number;
  exitCode?: number;
  stdout: string;
  stderr: string;
}

export interface SnapshotCreateOptions {
  mode: SnapshotMode;
  name?: string;
  gpu?: boolean;
}

export interface MetricsOverlay {
  response: JobMetricsResponse;
  gpuUtilByTs?: Record<number, number>;
  netMbpsByTs?: Record<number, number>;
}

export interface DashboardApi {
  readonly mode: ConsoleMode;
  healthz(): Promise<HealthResponse>;
  listSandboxes(): Promise<SandboxListResponse>;
  createSandbox(req: CreateSandboxRequest): Promise<SandboxRecord>;
  terminateJob(jobId: string): Promise<TerminateSandboxResponse>;
  pauseJob(jobId: string): Promise<Snapshot>;
  resumeJob(jobId: string, snapshotId?: string): Promise<SandboxRecord>;
  snapshotJob(jobId: string, opts: SnapshotCreateOptions): Promise<Snapshot>;
  cloneSnapshot(snapshotId: string, req?: CloneSnapshotRequest): Promise<SandboxRecord>;
  rollbackJob(jobId: string, snapshotId: string): Promise<RollbackJobResponse>;
  exportJobImage(jobId: string, req: ExportJobImageRequest): Promise<NamedImage>;
  diffJob(jobId: string, opts?: { since?: string; includePatch?: boolean }): Promise<JobDiffResponse>;
  listTunnels(jobId: string): Promise<TunnelListResponse>;
  getJobLogs(jobId: string, tail?: number): Promise<LogsResponse>;
  getJobMetrics(jobId: string): Promise<MetricsOverlay>;
  getLineage(jobId: string): Promise<LineageNode[]>;
  execJob(jobId: string, req: ExecSandboxRequest): Promise<ExecSandboxResponse>;
  execStart(jobId: string, req: ExecStartRequest): Promise<ExecStartedResponse>;
  execOutput(jobId: string, execId: string): Promise<ExecOutputResponse>;
  execStdin(jobId: string, execId: string, input: string, eof?: boolean): Promise<ExecStdinResponse>;
  execKill(jobId: string, execId: string, signal?: number): Promise<ExecKillResponse>;
  getAttachWebSocketUrl(jobId: string): string;
  fsLs(jobId: string, path: string): Promise<FsLsResponse>;
  fsStat(jobId: string, path: string): Promise<FsStat>;
  fsReadFile(jobId: string, path: string): Promise<string>;
  fsWriteFile(jobId: string, path: string, content: string): Promise<FsOpResponse>;
  fsMkdir(jobId: string, path: string): Promise<FsOpResponse>;
  fsRm(jobId: string, path: string, recursive?: boolean): Promise<DeleteResponse>;
  listFunctions(): Promise<FunctionListResponse>;
  scaleFunction(name: string, minReplicas: number, maxReplicas: number): Promise<FunctionPool>;
  listFunctionVariants(name: string): Promise<VariantPoolListResponse>;
  listDataObjects(namespace: string, prefix?: string): Promise<DataObjectsListResponse>;
  scanDataDict(namespace: string, name: string, opts?: { prefix?: string; after?: string; limit?: number }): Promise<DataDictScanResponse>;
  peekDataQueue(namespace: string, name: string, opts?: { afterSeq?: number; limit?: number }): Promise<DataQueuePeekResponse>;
  listNamedImages(): Promise<NamedImageListResponse>;
  listNamedSnapshots(): Promise<NamedSnapshotListResponse>;
  listVolumes(): Promise<VolumeRecord[]>;
  listSecrets(): Promise<SecretListResponse>;
  putSecret(name: string, req: PutSecretRequest): Promise<SecretMetadata>;
  deleteSecret(name: string): Promise<DeleteResponse>;
  listWorkers(): Promise<FleetSnapshot>;
  drainWorker(workerId: string): Promise<WorkerNode>;
  uncordonWorker(workerId: string): Promise<WorkerNode>;
  getBillingUsage(): Promise<BillingUsageSummary>;
  listBillingLedger(cursor?: string): Promise<BillingLedgerResponse>;
  getUsage(): Promise<UsageQueryResponse>;
}
