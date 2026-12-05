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
  GetJobMetricsQuery,
  HealthResponse,
  ImageBuild,
  ImageBuildContext,
  IngressCert,
  IngressCertListResponse,
  IngressRoute,
  IngressRouteListResponse,
  IssuedServiceToken,
  JobMetricsResponse,
  ListCronTriggersQuery,
  ListFunctionsQuery,
  ListJobsQuery,
  ListSandboxesQuery,
  ListWorkflowRunsQuery,
  ListWorkflowsQuery,
  ProjectQuotaSnapshot,
  PutAliasRequest,
  PutIngressRouteRequest,
  PutTunnelRequest,
  RequestOptions,
  RollbackFunctionRequest,
  SandboxListResponse,
  ServiceTokenListResponse,
  SetInitSnapshotRequest,
  StartWorkflowRunRequest,
  Tunnel,
  TunnelListResponse,
  UpdateCronTriggerRequest,
  UpdateFunctionRequest,
  UpdateWorkflowRequest,
  UpsertVariantPoolRequest,
  VariantPool,
  VariantPoolListResponse,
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

  async quotas(options?: RequestOptions): Promise<ProjectQuotaSnapshot> {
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

  async listJobs(
    query?: ListJobsQuery,
    options?: RequestOptions,
  ): Promise<SandboxListResponse> {
    return this.api.listJobs(query, options);
  }

  async getJob(
    id: string,
    options?: SandboxFromIdOptions,
  ): Promise<Sandbox> {
    return Sandbox.fromId(this, id, options);
  }

  async getSandbox(
    id: string,
    options?: SandboxFromIdOptions,
  ): Promise<Sandbox> {
    return Sandbox.fromId(this, id, options);
  }

  async getJobMetrics(
    jobId: string,
    query?: GetJobMetricsQuery,
    options?: RequestOptions,
  ): Promise<JobMetricsResponse> {
    return this.api.getJobMetrics(jobId, query, options);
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

  async listFunctionVariants(
    name: string,
    options?: RequestOptions,
  ): Promise<VariantPoolListResponse> {
    return this.api.listFunctionVariants(name, options);
  }

  async getFunctionVariant(
    name: string,
    variant: string,
    options?: RequestOptions,
  ): Promise<VariantPool> {
    return this.api.getFunctionVariant(name, variant, options);
  }

  async putFunctionVariant(
    name: string,
    variant: string,
    req?: UpsertVariantPoolRequest,
    options?: RequestOptions,
  ): Promise<VariantPool> {
    return this.api.putFunctionVariant(name, variant, req, options);
  }

  async deleteFunctionVariant(
    name: string,
    variant: string,
    options?: RequestOptions,
  ): Promise<DeleteResponse> {
    return this.api.deleteFunctionVariant(name, variant, options);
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
      setInitSnapshot: (
        name: string,
        req: SetInitSnapshotRequest,
        options?: RequestOptions,
      ): Promise<FunctionPool> =>
        this.api.setFunctionInitSnapshot(name, req, options),
      listVariants: (
        name: string,
        options?: RequestOptions,
      ): Promise<VariantPoolListResponse> =>
        this.api.listFunctionVariants(name, options),
      getVariant: (
        name: string,
        variant: string,
        options?: RequestOptions,
      ): Promise<VariantPool> =>
        this.api.getFunctionVariant(name, variant, options),
      putVariant: (
        name: string,
        variant: string,
        req?: UpsertVariantPoolRequest,
        options?: RequestOptions,
      ): Promise<VariantPool> =>
        this.api.putFunctionVariant(name, variant, req, options),
      deleteVariant: (
        name: string,
        variant: string,
        options?: RequestOptions,
      ): Promise<DeleteResponse> =>
        this.api.deleteFunctionVariant(name, variant, options),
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
        jobId: string,
        port: number,
        req: PutTunnelRequest,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.putTunnel(jobId, port, req, options),
      list: (
        jobId: string,
        options?: RequestOptions,
      ): Promise<TunnelListResponse> => this.api.listTunnels(jobId, options),
      get: (
        jobId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.getTunnel(jobId, port, options),
      delete: (
        jobId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<DeleteResponse> =>
        this.api.deleteTunnel(jobId, port, options),
      rotate: (
        jobId: string,
        port: number,
        options?: RequestOptions,
      ): Promise<Tunnel> => this.api.rotateTunnel(jobId, port, options),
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
