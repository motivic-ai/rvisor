import { NotFoundError } from "./errors.ts";
import { ExecHandle } from "./exec.ts";
import { SandboxFs } from "./fs.ts";
import type {
  CloneSnapshotRequest,
  CreateSandboxRequest,
  DeleteResponse,
  DiffJobQuery,
  ExecSandboxRequest,
  ExecSandboxResponse,
  ExecStartRequest,
  ExportJobImageRequest,
  ForkSandboxRequest,
  GetJobLogsQuery,
  GetJobMetricsQuery,
  JobDiffResponse,
  JobMetricsResponse,
  LogsResponse,
  NamedImage,
  PutTunnelRequest,
  RequestOptions,
  ResumeSandboxRequest,
  RollbackJobRequest,
  RollbackJobResponse,
  Sandbox as SandboxRecord,
  SandboxLogEntry,
  Snapshot,
  SnapshotJobRequest,
  TerminateSandboxRequest,
  TerminateSandboxResponse,
  Tunnel,
  TunnelListResponse,
} from "./generated.ts";
import type { RvisorClient } from "./client.ts";

export interface SandboxFromIdOptions extends RequestOptions {
  autoResume?: boolean;
}

export interface SandboxExecOptions extends RequestOptions {
  autoResume?: boolean;
}

export class Sandbox {
  readonly id: string;
  readonly fs: SandboxFs;
  record: SandboxRecord;
  private readonly client: RvisorClient;

  constructor(client: RvisorClient, record: SandboxRecord) {
    this.client = client;
    this.id = record.id;
    this.record = record;
    this.fs = new SandboxFs(client.transport, record.id);
  }

  static async create(
    client: RvisorClient,
    req: CreateSandboxRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await client.api.createSandbox(req, options);
    return new Sandbox(client, record);
  }

  static async fromId(
    client: RvisorClient,
    id: string,
    options?: SandboxFromIdOptions,
  ): Promise<Sandbox> {
    const record = await client.api.getJob(id, options);
    const sbx = new Sandbox(client, record);
    if (options?.autoResume && sbx.record.state === "stopped") {
      await sbx.resume({ wait: true }, options);
    }
    return sbx;
  }

  async refresh(options?: RequestOptions): Promise<SandboxRecord> {
    this.record = await this.client.api.getJob(this.id, options);
    return this.record;
  }

  private async maybeAutoResume(options?: SandboxExecOptions): Promise<void> {
    const shouldResume = options?.autoResume ?? this.record.auto_resume ?? false;
    if (shouldResume && this.record.state === "stopped") {
      await this.resume({ wait: true }, options);
    }
  }

  async exec(
    req: ExecSandboxRequest,
    options?: SandboxExecOptions,
  ): Promise<ExecSandboxResponse> {
    await this.maybeAutoResume(options);
    return this.client.api.execJob(this.id, req, options);
  }

  async execStart(
    req: ExecStartRequest,
    options?: SandboxExecOptions,
  ): Promise<ExecHandle> {
    await this.maybeAutoResume(options);
    return ExecHandle.start(this.client.transport, this.id, req, options);
  }

  async logs(
    query?: GetJobLogsQuery,
    options?: RequestOptions,
  ): Promise<LogsResponse> {
    return this.client.api.getJobLogs(this.id, query, options);
  }

  streamLogs(
    query?: GetJobLogsQuery,
    options?: RequestOptions,
  ): AsyncGenerator<SandboxLogEntry, void, undefined> {
    return this.client.transport.streamLogs(this.id, query, options);
  }

  async metrics(
    query?: GetJobMetricsQuery,
    options?: RequestOptions,
  ): Promise<JobMetricsResponse> {
    return this.client.api.getJobMetrics(this.id, query, options);
  }

  async snapshot(
    req: SnapshotJobRequest,
    options?: RequestOptions,
  ): Promise<Snapshot> {
    return this.client.api.snapshotJob(this.id, req, options);
  }

  async rollback(
    snapshotIdOrReq: string | RollbackJobRequest,
    options?: RequestOptions,
  ): Promise<RollbackJobResponse> {
    const req: RollbackJobRequest =
      typeof snapshotIdOrReq === "string"
        ? { snapshot_id: snapshotIdOrReq }
        : snapshotIdOrReq;
    return this.client.api.rollbackJob(this.id, req, options);
  }

  async image(
    req: ExportJobImageRequest,
    options?: RequestOptions,
  ): Promise<NamedImage> {
    return this.client.api.exportJobImage(this.id, req, options);
  }

  async diff(
    query?: DiffJobQuery,
    options?: RequestOptions,
  ): Promise<JobDiffResponse> {
    return this.client.api.diffJob(this.id, query, options);
  }

  async clone(
    snapshotId: string,
    req?: CloneSnapshotRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await this.client.api.cloneSnapshot(snapshotId, req, options);
    return new Sandbox(this.client, record);
  }

  async resume(
    req?: ResumeSandboxRequest,
    options?: RequestOptions,
  ): Promise<SandboxRecord> {
    this.record = await this.client.api.resumeJob(this.id, req, options);
    return this.record;
  }

  async fork(
    req?: ForkSandboxRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await this.client.api.forkJob(this.id, req, options);
    return new Sandbox(this.client, record);
  }

  async tunnel(
    port: number,
    req: PutTunnelRequest,
    options?: RequestOptions,
  ): Promise<Tunnel> {
    return this.client.api.putTunnel(this.id, port, req, options);
  }

  async tunnels(options?: RequestOptions): Promise<TunnelListResponse> {
    return this.client.api.listTunnels(this.id, options);
  }

  async untunnel(
    port: number,
    options?: RequestOptions,
  ): Promise<DeleteResponse> {
    return this.client.api.deleteTunnel(this.id, port, options);
  }

  async rotateTunnel(port: number, options?: RequestOptions): Promise<Tunnel> {
    return this.client.api.rotateTunnel(this.id, port, options);
  }

  async terminate(
    req?: TerminateSandboxRequest,
    options?: RequestOptions,
  ): Promise<TerminateSandboxResponse> {
    return this.client.api.terminateJob(this.id, req, options);
  }

  async delete(options?: RequestOptions): Promise<DeleteResponse> {
    return this.client.api.deleteJob(this.id, options);
  }

  async [Symbol.asyncDispose](): Promise<void> {
    try {
      await this.delete();
    } catch (err) {
      if (err instanceof NotFoundError) {
        return;
      }
      throw err;
    }
  }
}
