import { BillingClient } from "./billing.ts";
import { GeneratedApiClient } from "./generated.ts";
import type {
  AliasBinding,
  AliasListResponse,
  CloneSnapshotRequest,
  CreateCronTriggerRequest,
  CreateFunctionRequest,
  CreateImageBuildContextRequest,
  CreateImageBuildRequest,
  CreateIngressCertRequest,
  CreateSandboxRequest,
  CreateServiceTokenRequest,
  CreateWorkflowRequest,
  CronTrigger,
  CronTriggerListResponse,
  DeleteResponse,
  FunctionAdmissionRequest,
  FunctionAdmissionResponse,
  FunctionListResponse,
  FunctionPool,
  HealthResponse,
  ImageBuild,
  ImageBuildContext,
  IngressCert,
  IngressCertListResponse,
  IngressRoute,
  IngressRouteListResponse,
  IssuedServiceToken,
  ListCronTriggersQuery,
  ListFunctionsQuery,
  ListSandboxesQuery,
  ListWorkflowRunsQuery,
  ListWorkflowsQuery,
  PutAliasRequest,
  PutIngressRouteRequest,
  PutTunnelRequest,
  QuotasResponse,
  RequestOptions,
  RollbackFunctionRequest,
  SandboxListResponse,
  ServiceTokenListResponse,
  StartWorkflowRunRequest,
  Tunnel,
  TunnelListResponse,
  UpdateCronTriggerRequest,
  UpdateFunctionRequest,
  UpdateWorkflowRequest,
  Workflow,
  WorkflowListResponse,
  WorkflowRun,
  WorkflowRunListResponse,
} from "./generated.ts";
import { JobGroupClient } from "./groups.ts";
import { Sandbox } from "./sandbox.ts";
import type { SandboxFromIdOptions } from "./sandbox.ts";
import { SecretsClient } from "./secrets.ts";
import { FetchTransport } from "./transport.ts";
import type { FetchTransportConfig } from "./transport.ts";

export interface RvisorClientConfig extends FetchTransportConfig {}

export class RvisorClient {
  readonly transport: FetchTransport;
  readonly api: GeneratedApiClient;
  readonly groups: JobGroupClient;
  readonly secrets: SecretsClient;
  readonly billing: BillingClient;

  constructor(config: RvisorClientConfig) {
    this.transport = new FetchTransport(config);
    this.api = new GeneratedApiClient(this.transport);
    this.groups = new JobGroupClient(this.transport);
    this.secrets = new SecretsClient(this.transport);
    this.billing = new BillingClient(this.transport);
  }

  async healthz(options?: RequestOptions): Promise<HealthResponse> {
    return this.api.healthz(options);
  }

  async quotas(options?: RequestOptions): Promise<QuotasResponse> {
    return this.api.getQuotas(options);
  }

  async createSandbox(
    req: CreateSandboxRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    return Sandbox.create(this, req, options);
  }

  async listSandboxes(
    query?: ListSandboxesQuery,
    options?: RequestOptions,
  ): Promise<SandboxListResponse> {
    return this.api.listSandboxes(query, options);
  }

  async getSandbox(
    id: string,
    options?: SandboxFromIdOptions,
  ): Promise<Sandbox> {
    return Sandbox.fromId(this, id, options);
  }

  async cloneSnapshot(
    snapshotId: string,
    req?: CloneSnapshotRequest,
    options?: RequestOptions,
  ): Promise<Sandbox> {
    const record = await this.api.cloneSnapshot(snapshotId, req, options);
    return new Sandbox(this, record);
  }

  async deleteSnapshot(
    snapshotId: string,
    options?: RequestOptions,
  ): Promise<DeleteResponse> {
    return this.api.deleteSnapshot(snapshotId, options);
  }

  get functions() {
    return {
      create: (
        req: CreateFunctionRequest,
        options?: RequestOptions,
      ): Promise<FunctionPool> => this.api.createFunction(req, options),
      list: (
        query?: ListFunctionsQuery,
        options?: RequestOptions,
      ): Promise<FunctionListResponse> => this.api.listFunctions(query, options),
      get: (name: string, options?: RequestOptions): Promise<FunctionPool> =>
        this.api.getFunction(name, options),
      update: (
        name: string,
        req: UpdateFunctionRequest,
        options?: RequestOptions,
      ): Promise<FunctionPool> => this.api.updateFunction(name, req, options),
      delete: (
        name: string,
        options?: RequestOptions,
      ): Promise<DeleteResponse> => this.api.deleteFunction(name, options),
      rollback: (
        name: string,
        req: RollbackFunctionRequest,
        options?: RequestOptions,
      ): Promise<FunctionPool> => this.api.rollbackFunction(name, req, options),
      admissions: (
        name: string,
        req: FunctionAdmissionRequest,
        options?: RequestOptions,
      ): Promise<FunctionAdmissionResponse> =>
        this.api.admitFunction(name, req, options),
    };
  }

  get workflows() {
    return {
      create: (
        req: CreateWorkflowRequest,
        options?: RequestOptions,
      ): Promise<Workflow> => this.api.createWorkflow(req, options),
      list: (
        query?: ListWorkflowsQuery,
        options?: RequestOptions,
      ): Promise<WorkflowListResponse> => this.api.listWorkflows(query, options),
      get: (name: string, options?: RequestOptions): Promise<Workflow> =>
        this.api.getWorkflow(name, options),
      update: (
        name: string,
        req: UpdateWorkflowRequest,
        options?: RequestOptions,
      ): Promise<Workflow> => this.api.updateWorkflow(name, req, options),
      delete: (
        name: string,
        options?: RequestOptions,
      ): Promise<DeleteResponse> => this.api.deleteWorkflow(name, options),
      startRun: (
        name: string,
        req?: StartWorkflowRunRequest,
        options?: RequestOptions,
      ): Promise<WorkflowRun> => this.api.startWorkflowRun(name, req, options),
      listRuns: (
        name: string,
        query?: ListWorkflowRunsQuery,
        options?: RequestOptions,
      ): Promise<WorkflowRunListResponse> =>
        this.api.listWorkflowRuns(name, query, options),
      getRun: (
        name: string,
        runId: string,
        options?: RequestOptions,
      ): Promise<WorkflowRun> => this.api.getWorkflowRun(name, runId, options),
    };
  }

  get cron() {
    return {
      create: (
        req: CreateCronTriggerRequest,
        options?: RequestOptions,
      ): Promise<CronTrigger> => this.api.createCronTrigger(req, options),
      list: (
        query?: ListCronTriggersQuery,
        options?: RequestOptions,
      ): Promise<CronTriggerListResponse> =>
        this.api.listCronTriggers(query, options),
      get: (id: string, options?: RequestOptions): Promise<CronTrigger> =>
        this.api.getCronTrigger(id, options),
      update: (
        id: string,
        req: UpdateCronTriggerRequest,
        options?: RequestOptions,
      ): Promise<CronTrigger> => this.api.updateCronTrigger(id, req, options),
      delete: (id: string, options?: RequestOptions): Promise<DeleteResponse> =>
        this.api.deleteCronTrigger(id, options),
    };
  }

  get imageBuilds() {
    return {
      createContext: (
        req: CreateImageBuildContextRequest,
        options?: RequestOptions,
      ): Promise<ImageBuildContext> =>
        this.api.createImageBuildContext(req, options),
      create: (
        req: CreateImageBuildRequest,
        options?: RequestOptions,
      ): Promise<ImageBuild> => this.api.createImageBuild(req, options),
      get: (id: string, options?: RequestOptions): Promise<ImageBuild> =>
        this.api.getImageBuild(id, options),
    };
  }

  get tunnels() {
    return {
      put: (
        sandboxId: string,
        port: number,
        req: PutTunnelRequest,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.putTunnel(sandboxId, port, req, options),
      list: (
        sandboxId: string,
        options?: RequestOptions,
      ): Promise<TunnelListResponse> => this.api.listTunnels(sandboxId, options),
      get: (
        sandboxId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.getTunnel(sandboxId, port, options),
      delete: (
        sandboxId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<DeleteResponse> =>
        this.api.deleteTunnel(sandboxId, port, options),
      rotate: (
        sandboxId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.rotateTunnel(sandboxId, port, options),
    };
  }

  get aliases() {
    return {
      list: (options?: RequestOptions): Promise<AliasListResponse> =>
        this.api.listAliases(options),
      put: (
        alias: string,
        req: PutAliasRequest,
        options?: RequestOptions,
      ): Promise<AliasBinding> => this.api.putAlias(alias, req, options),
      delete: (
        alias: string,
        options?: RequestOptions,
      ): Promise<DeleteResponse> => this.api.deleteAlias(alias, options),
    };
  }

  get ingress() {
    return {
      listRoutes: (
        options?: RequestOptions,
      ): Promise<IngressRouteListResponse> => this.api.listIngressRoutes(options),
      putRoute: (
        hostname: string,
        req: PutIngressRouteRequest,
        options?: RequestOptions,
      ): Promise<IngressRoute> =>
        this.api.putIngressRoute(hostname, req, options),
      deleteRoute: (
        hostname: string,
        options?: RequestOptions,
      ): Promise<DeleteResponse> =>
        this.api.deleteIngressRoute(hostname, options),
      listCerts: (options?: RequestOptions): Promise<IngressCertListResponse> =>
        this.api.listIngressCerts(options),
      createCert: (
        req: CreateIngressCertRequest,
        options?: RequestOptions,
      ): Promise<IngressCert> => this.api.createIngressCert(req, options),
      getCert: (id: string, options?: RequestOptions): Promise<IngressCert> =>
        this.api.getIngressCert(id, options),
    };
  }

  get tokens() {
    return {
      list: (options?: RequestOptions): Promise<ServiceTokenListResponse> =>
        this.api.listServiceTokens(options),
      create: (
        req: CreateServiceTokenRequest,
        options?: RequestOptions,
      ): Promise<IssuedServiceToken> =>
        this.api.createServiceToken(req, options),
      delete: (id: string, options?: RequestOptions): Promise<DeleteResponse> =>
        this.api.deleteServiceToken(id, options),
    };
  }
}
