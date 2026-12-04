import type {
  CreateJobGroupRequest,
  DeleteResponse,
  JobGroup,
  JobGroupListResponse,
  ListJobGroupsQuery,
  RequestOptions,
} from "./generated.ts";
import type { FetchTransport } from "./transport.ts";

export const DEFAULT_GROUP_MASTER_PORT = 29_500;
export const GROUP_MESH_DNS_SUFFIX = "mesh.rvisor.internal";

export function groupMasterAddr(groupName: string): string {
  return `rank-0.${groupName}.${GROUP_MESH_DNS_SUFFIX}`;
}

export function rendezvousEnv(
  groupId: string,
  groupName: string,
  rank: number,
  worldSize: number,
  masterPort: number = DEFAULT_GROUP_MASTER_PORT,
): Record<string, string> {
  return {
    RVISOR_GROUP_ID: groupId,
    RVISOR_RANK: String(rank),
    RVISOR_WORLD_SIZE: String(worldSize),
    RVISOR_MASTER_ADDR: groupMasterAddr(groupName),
    RVISOR_MASTER_PORT: String(masterPort),
  };
}

export class JobGroupHandle {
  readonly id: string;
  record: JobGroup;
  private readonly transport: FetchTransport;

  constructor(transport: FetchTransport, record: JobGroup) {
    this.transport = transport;
    this.id = record.id;
    this.record = record;
  }

  async refresh(options?: RequestOptions): Promise<JobGroup> {
    this.record = await this.transport.request<JobGroup>(
      "GET",
      `/v1/job-groups/${encodeURIComponent(this.id)}`,
      options,
    );
    return this.record;
  }

  async delete(options?: RequestOptions): Promise<DeleteResponse> {
    return this.transport.request<DeleteResponse>(
      "DELETE",
      `/v1/job-groups/${encodeURIComponent(this.id)}`,
      options,
    );
  }

  rendezvousEnv(rank: number): Record<string, string> {
    return rendezvousEnv(
      this.id,
      this.record.name,
      rank,
      this.record.world_size,
      this.record.master_port,
    );
  }
}

export class JobGroupClient {
  private readonly transport: FetchTransport;

  constructor(transport: FetchTransport) {
    this.transport = transport;
  }

  async create(
    req: CreateJobGroupRequest,
    options?: RequestOptions,
  ): Promise<JobGroupHandle> {
    const record = await this.transport.request<JobGroup>(
      "POST",
      "/v1/job-groups",
      {
        ...options,
        body: req,
      },
    );
    return new JobGroupHandle(this.transport, record);
  }

  async get(groupId: string, options?: RequestOptions): Promise<JobGroupHandle> {
    const record = await this.transport.request<JobGroup>(
      "GET",
      `/v1/job-groups/${encodeURIComponent(groupId)}`,
      options,
    );
    return new JobGroupHandle(this.transport, record);
  }

  async list(
    query?: ListJobGroupsQuery,
    options?: RequestOptions,
  ): Promise<JobGroupListResponse> {
    return this.transport.request<JobGroupListResponse>(
      "GET",
      "/v1/job-groups",
      {
        ...options,
        query: query as
          | Record<string, string | number | boolean | undefined>
          | undefined,
      },
    );
  }

  async delete(
    groupId: string,
    options?: RequestOptions,
  ): Promise<DeleteResponse> {
    return this.transport.request<DeleteResponse>(
      "DELETE",
      `/v1/job-groups/${encodeURIComponent(groupId)}`,
      options,
    );
  }
}
