import type {
  BucketMountMode,
  BucketProvider,
  CloudBucketMount,
  DeleteResponse,
  ListSecretsQuery,
  PutSecretRequest,
  RequestOptions,
  SecretListResponse,
  SecretMetadata,
  SecretMount,
  SecretSubstitutionScope,
} from "./generated.ts";
import type { FetchTransport } from "./transport.ts";

export interface EgressSecretOptions {
  allowedHosts?: string[];
  placeholder?: string;
  scope?: SecretSubstitutionScope;
  envVar?: string;
}

export function egressSecret(
  name: string,
  options?: EgressSecretOptions,
): SecretMount {
  const mount: SecretMount = {
    name,
    mode: "egress",
  };
  if (options?.allowedHosts !== undefined) {
    mount.allowed_hosts = options.allowedHosts;
  }
  if (options?.placeholder !== undefined) {
    mount.placeholder = options.placeholder;
  }
  if (options?.scope !== undefined) {
    mount.scope = options.scope;
  }
  if (options?.envVar !== undefined) {
    mount.env_var = options.envVar;
  }
  return mount;
}

export interface BucketMountOptions {
  prefix?: string;
  mode?: BucketMountMode;
  endpoint?: string;
  region?: string;
  credentialsSecret?: string;
}

export function bucketMount(
  provider: BucketProvider,
  bucket: string,
  mountPath: string,
  options?: BucketMountOptions,
): CloudBucketMount {
  const mount: CloudBucketMount = {
    provider,
    bucket,
    mount_path: mountPath,
  };
  if (options?.prefix !== undefined) {
    mount.prefix = options.prefix;
  }
  if (options?.mode !== undefined) {
    mount.mode = options.mode;
  }
  if (options?.endpoint !== undefined) {
    mount.endpoint = options.endpoint;
  }
  if (options?.region !== undefined) {
    mount.region = options.region;
  }
  if (options?.credentialsSecret !== undefined) {
    mount.credentials_secret = options.credentialsSecret;
  }
  return mount;
}

export class SecretsClient {
  private readonly transport: FetchTransport;

  constructor(transport: FetchTransport) {
    this.transport = transport;
  }

  async put(
    name: string,
    req: PutSecretRequest,
    options?: RequestOptions,
  ): Promise<SecretMetadata> {
    return this.transport.request<SecretMetadata>(
      "PUT",
      `/v1/secrets/${encodeURIComponent(name)}`,
      {
        ...options,
        body: req,
      },
    );
  }

  async get(name: string, options?: RequestOptions): Promise<SecretMetadata> {
    return this.transport.request<SecretMetadata>(
      "GET",
      `/v1/secrets/${encodeURIComponent(name)}`,
      options,
    );
  }

  async list(
    query?: ListSecretsQuery,
    options?: RequestOptions,
  ): Promise<SecretListResponse> {
    return this.transport.request<SecretListResponse>("GET", "/v1/secrets", {
      ...options,
      query: query as
        | Record<string, string | number | boolean | undefined>
        | undefined,
    });
  }

  async delete(
    name: string,
    options?: RequestOptions,
  ): Promise<DeleteResponse> {
    return this.transport.request<DeleteResponse>(
      "DELETE",
      `/v1/secrets/${encodeURIComponent(name)}`,
      options,
    );
  }
}
