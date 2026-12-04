import { NotFoundError } from "./errors.ts";
import type {
  CloneSnapshotRequest,
  CreateSandboxRequest,
  DeleteResponse,
  ExecSandboxRequest,
  ExecSandboxResponse,
  ForkSandboxRequest,
  GetSandboxLogsQuery,
  PutTunnelRequest,
  RequestOptions,
  ResumeSandboxRequest,
  Sandbox as SandboxRecord,
  SandboxLogEntry,
  SandboxLogsResponse,
  Snapshot,
  SnapshotSandboxRequest,
  TerminateSandboxRequest,
  TerminateSandboxResponse,
  Tunnel,
  TunnelListResponse,
} from "./generated.ts";
import type { RvisorClient } from "./client.ts";

export class Sandbox {
  readonly id: string;
  record: SandboxRecord;
  private readonly client: RvisorClient;

  constructor(client: RvisorClient, record: SandboxRecord) {
    this.client = client;
    this.id = record.id;
    this.record = record;
  }

  static async create(
    client: RvisorClient,
    req: CreateSandboxRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await client.api.createSandbox(req, options);
    return new Sandbox(client, record);
  }

  async refresh(options?: RequestOptions): Promise<SandboxRecord> {
    this.record = await this.client.api.getSandbox(this.id, options);
    return this.record;
  }

  async exec(
    req: ExecSandboxRequest,
    options?: RequestOptions,
  ): Promise<ExecSandboxResponse> {
    return this.client.api.execSandbox(this.id, req, options);
  }

  async logs(
    query?: GetSandboxLogsQuery,
    options?: RequestOptions,
  ): Promise<SandboxLogsResponse> {
    return this.client.api.getSandboxLogs(this.id, query, options);
  }

  streamLogs(
    query?: GetSandboxLogsQuery,
    options?: RequestOptions,
  ): AsyncGenerator<SandboxLogEntry, void, undefined> {
    return this.client.transport.streamLogs(this.id, query, options);
  }

  async snapshot(
    req: SnapshotSandboxRequest,
    options?: RequestOptions,
  ): Promise<Snapshot> {
    return this.client.api.snapshotSandbox(this.id, req, options);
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
    this.record = await this.client.api.resumeSandbox(this.id, req, options);
    return this.record;
  }

  async fork(
    req?: ForkSandboxRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await this.client.api.forkSandbox(this.id, req, options);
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
    return this.client.api.terminateSandbox(this.id, req, options);
  }

  async delete(options?: RequestOptions): Promise<DeleteResponse> {
    return this.client.api.deleteSandbox(this.id, options);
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
