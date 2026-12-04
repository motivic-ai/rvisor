import type {
  DeleteResponse,
  FsLsResponse,
  FsMkdirRequest,
  FsMvRequest,
  FsOpResponse,
  FsStat,
  FsWatchEvent,
  RequestOptions,
} from "./generated.ts";
import type { FetchTransport } from "./transport.ts";

export interface FsStatOptions extends RequestOptions {
  followSymlinks?: boolean;
  asRoot?: boolean;
}

export interface FsLsOptions extends RequestOptions {
  asRoot?: boolean;
}

export interface FsMkdirOptions extends RequestOptions {
  mode?: number;
  parents?: boolean;
  asRoot?: boolean;
}

export interface FsRmOptions extends RequestOptions {
  recursive?: boolean;
  force?: boolean;
  asRoot?: boolean;
}

export interface FsMvOptions extends RequestOptions {
  replace?: boolean;
  asRoot?: boolean;
}

export interface FsReadOptions extends RequestOptions {
  offset?: number;
  maxBytes?: number;
  asRoot?: boolean;
}

export interface FsWriteOptions extends RequestOptions {
  atomic?: boolean;
  mode?: number;
  createParents?: boolean;
  asRoot?: boolean;
}

export interface FsWatchOptions extends RequestOptions {
  recursive?: boolean;
  asRoot?: boolean;
}

export class SandboxFs {
  private readonly transport: FetchTransport;
  private readonly jobId: string;

  constructor(transport: FetchTransport, jobId: string) {
    this.transport = transport;
    this.jobId = jobId;
  }

  private basePath(): string {
    return `/v1/sandboxes/${encodeURIComponent(this.jobId)}/fs`;
  }

  async stat(path: string, options?: FsStatOptions): Promise<FsStat> {
    return this.transport.request<FsStat>("GET", `${this.basePath()}/stat`, {
      ...options,
      query: {
        path,
        follow_symlinks: options?.followSymlinks,
        as_root: options?.asRoot,
      },
    });
  }

  async ls(path: string, options?: FsLsOptions): Promise<FsLsResponse> {
    return this.transport.request<FsLsResponse>("GET", `${this.basePath()}/ls`, {
      ...options,
      query: {
        path,
        as_root: options?.asRoot,
      },
    });
  }

  async mkdir(path: string, options?: FsMkdirOptions): Promise<FsOpResponse> {
    const body: FsMkdirRequest = {
      path,
      mode: options?.mode,
      parents: options?.parents,
      as_root: options?.asRoot,
    };
    return this.transport.request<FsOpResponse>("POST", `${this.basePath()}/mkdir`, {
      ...options,
      body,
    });
  }

  async rm(path: string, options?: FsRmOptions): Promise<DeleteResponse> {
    return this.transport.request<DeleteResponse>("DELETE", this.basePath(), {
      ...options,
      query: {
        path,
        recursive: options?.recursive,
        force: options?.force,
        as_root: options?.asRoot,
      },
    });
  }

  async mv(src: string, dst: string, options?: FsMvOptions): Promise<FsOpResponse> {
    const body: FsMvRequest = {
      src,
      dst,
      replace: options?.replace,
      as_root: options?.asRoot,
    };
    return this.transport.request<FsOpResponse>("POST", `${this.basePath()}/mv`, {
      ...options,
      body,
    });
  }

  async readBytes(path: string, options?: FsReadOptions): Promise<Uint8Array> {
    return this.transport.requestBytes("GET", `${this.basePath()}/file`, {
      ...options,
      query: {
        path,
        offset: options?.offset,
        max_bytes: options?.maxBytes,
        as_root: options?.asRoot,
      },
    });
  }

  async writeBytes(
    path: string,
    data: Uint8Array | string,
    options?: FsWriteOptions,
  ): Promise<FsOpResponse> {
    const bytes = typeof data === "string" ? new TextEncoder().encode(data) : data;
    return this.transport.sendBytes<FsOpResponse>(
      "PUT",
      `${this.basePath()}/file`,
      bytes,
      {
        ...options,
        query: {
          path,
          atomic: options?.atomic ?? true,
          mode: options?.mode,
          create_parents: options?.createParents,
          as_root: options?.asRoot,
        },
      },
    );
  }

  watch(
    path: string,
    options?: FsWatchOptions,
  ): AsyncGenerator<FsWatchEvent, void, undefined> {
    return this.transport.streamNdjson<FsWatchEvent>(
      "GET",
      `${this.basePath()}/watch`,
      {
        ...options,
        timeoutMs: options?.timeoutMs ?? 0,
        query: {
          path,
          recursive: options?.recursive,
          as_root: options?.asRoot,
        },
      },
    );
  }
}
