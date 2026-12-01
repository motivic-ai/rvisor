export type ViewName = 'sandboxes' | 'workers' | 'quotas';

export type SandboxState = 'running' | 'pending' | 'placed' | 'stopped' | 'exited';

export type SortSpec = 'id:asc' | 'id:desc' | 'state:asc' | 'state:desc';

export interface DashboardUrlState {
  view: ViewName;
  q: string;
  states: Set<string>;
  sort: SortSpec;
  id: string | null;
  t0: string | null;
  t1: string | null;
}

export interface SandboxExit {
  reason: string;
  exit_code: number;
  exited_at_unix_ms?: number;
  exit_count?: number;
}

export interface RawSandbox {
  job_id: string;
  state?: string;
  runtime?: string;
  tenant_id?: number | null;
  worker_id?: number | null;
  attempt?: number | null;
  epoch?: number | null;
  control_endpoint?: string | null;
  exit?: SandboxExit | null;
}

export interface SandboxSummary {
  total: number;
  pending: number;
  placed: number;
  running: number;
  exited: number;
  shard_count: number;
}

export interface SandboxesResponse {
  surface?: string;
  sandboxes: RawSandbox[];
  summary: SandboxSummary;
}

export type SandboxDetail = Record<string, unknown>;

export interface WorkerInfo {
  worker_id: number;
  state: string;
  endpoint?: string;
  arch?: string;
  lease_term?: number;
  draining?: boolean;
  reclaimable?: boolean;
  region_id?: string;
  az_id?: string;
  vpc_id?: string;
  cpus?: number;
  mem_mb?: number;
  cpu_millis_total?: number;
  cpu_millis_available?: number;
  memory_mib_total?: number;
  memory_mib_available?: number;
  active_sandboxes?: number;
  identity?: string;
}

export interface WorkersSummary {
  total: number;
  ready: number;
  draining: number;
  reclaimable: number;
}

export interface WorkersResponse {
  surface?: string;
  workers: WorkerInfo[];
  summary: WorkersSummary;
}

export interface QuotaTierConfigured {
  max_concurrent_jobs?: number;
  max_create_rate_per_sec?: number;
  burst?: number;
  max_memory_mib?: number;
}

export interface QuotaShardUsage {
  active_jobs: number;
  active_memory_mib: number;
}

export interface QuotaTierUsage {
  configured?: QuotaTierConfigured;
  per_shard_max_concurrent_jobs?: number;
  per_shard_max_memory_mib?: number;
  active_jobs?: number;
  active_memory_mib?: number;
  per_shard?: Record<string, QuotaShardUsage>;
}

export interface TenantQuota {
  tenant_id: number;
  name?: string;
  quota_mode?: string;
  enabled?: boolean;
  shard_count?: number;
  home_shard?: number | null;
  on_demand?: QuotaTierUsage;
  spot?: QuotaTierUsage;
  batch?: QuotaTierUsage;
}

export interface QuotasResponse {
  surface?: string;
  quotas: TenantQuota[];
}

export type MetricsNoSamplesReason =
  | 'never_sampled'
  | 'expired'
  | 'runtime_has_no_cgroup'
  | 'worker_gone';

export interface SandboxMetricPoint {
  t_unix_ms: number;
  cpu_usec_total: number;
  memory_bytes: number;
  memory_peak_bytes: number;
}

export interface SandboxMetricRequested {
  cpu_millis: number;
  memory_mib: number;
}

export interface SandboxMetricsResponse {
  attempt: number;
  interval_ms: number;
  points: SandboxMetricPoint[];
  requested: SandboxMetricRequested;
  no_samples: MetricsNoSamplesReason | null;
}
