import { RvisorTimeoutError } from "./errors.ts";
import type {
  ExecKillRequest,
  ExecKillResponse,
  ExecOutputResponse,
  ExecStartRequest,
  ExecStartedResponse,
  ExecStateKind,
  ExecStatusResponse,
  ExecStdinRequest,
  ExecStdinResponse,
  RequestOptions,
} from "./generated.ts";
import type { FetchTransport } from "./transport.ts";

export interface ExecOutputOptions extends RequestOptions {
  stdoutOffset?: number;
  stderrOffset?: number;
  maxBytes?: number;
}

export interface ExecWaitOptions extends RequestOptions {
  pollIntervalMs?: number;
}

export interface ExecStreamChunkEvent {
  type: "chunk";
  exec_id: string;
  stream: "stdout" | "stderr";
  offset: number;
  data: string;
}

export interface ExecStreamTruncatedEvent {
  type: "truncated";
  exec_id: string;
  stream: "stdout" | "stderr";
  dropped_until: number;
}

export interface ExecStreamDoneEvent {
  type: "done";
  exec_id: string;
  state: ExecStateKind;
  exit_code?: number;
  signal?: number;
  error_code?: number;
  error_message?: string;
}

export type ExecStreamEvent =
  | ExecStreamChunkEvent
  | ExecStreamTruncatedEvent
  | ExecStreamDoneEvent;

export class ExecHandle {
  readonly jobId: string;
  readonly execId: string;
  pid?: number;
  state: ExecStateKind;
  private readonly transport: FetchTransport;

  constructor(
    transport: FetchTransport,
    jobId: string,
    started: ExecStartedResponse,
  ) {
    this.transport = transport;
    this.jobId = jobId;
    this.execId = started.exec_id;
    this.pid = started.pid;
    this.state = started.state;
  }

  static async start(
    transport: FetchTransport,
    jobId: string,
    req: ExecStartRequest,
    options?: RequestOptions,
  ): Promise<ExecHandle> {
    const path = `/v1/jobs/${encodeURIComponent(jobId)}/exec/start`;
    const started = await transport.request<ExecStartedResponse>("POST", path, {
      ...options,
      body: req,
    });
    return new ExecHandle(transport, jobId, started);
  }

  private execPath(): string {
    return `/v1/jobs/${encodeURIComponent(this.jobId)}/exec/${encodeURIComponent(this.execId)}`;
  }

  async poll(options?: RequestOptions): Promise<ExecStatusResponse> {
    const status = await this.transport.request<ExecStatusResponse>(
      "GET",
      this.execPath(),
      options,
    );
    this.state = status.state;
    if (status.pid !== undefined) {
      this.pid = status.pid;
    }
    return status;
  }

  async wait(options?: ExecWaitOptions): Promise<ExecStatusResponse> {
    const pollIntervalMs = options?.pollIntervalMs ?? 50;
    const timeoutMs = options?.timeoutMs;
    const deadline =
      timeoutMs !== undefined && timeoutMs > 0 ? Date.now() + timeoutMs : undefined;

    while (true) {
      if (options?.signal?.aborted) {
        throw options.signal.reason ?? new Error("ExecHandle.wait aborted");
      }
      const status = await this.poll(options);
      if (status.state !== "running") {
        return status;
      }
      if (deadline !== undefined && Date.now() >= deadline) {
        throw new RvisorTimeoutError(timeoutMs ?? 0);
      }
      const remaining =
        deadline !== undefined ? Math.max(1, deadline - Date.now()) : pollIntervalMs;
      await sleepWithSignal(Math.min(pollIntervalMs, remaining), options?.signal);
    }
  }

  async output(options?: ExecOutputOptions): Promise<ExecOutputResponse> {
    return this.transport.request<ExecOutputResponse>(
      "GET",
      `${this.execPath()}/output`,
      {
        ...options,
        query: {
          stdout_offset: options?.stdoutOffset,
          stderr_offset: options?.stderrOffset,
          max_bytes: options?.maxBytes,
        },
      },
    );
  }

  async stdin(
    req: ExecStdinRequest,
    options?: RequestOptions,
  ): Promise<ExecStdinResponse> {
    return this.transport.request<ExecStdinResponse>(
      "POST",
      `${this.execPath()}/stdin`,
      {
        ...options,
        body: req,
      },
    );
  }

  async kill(
    signal?: number,
    options?: RequestOptions,
  ): Promise<ExecKillResponse> {
    const body: ExecKillRequest = signal !== undefined ? { signal } : {};
    return this.transport.request<ExecKillResponse>(
      "POST",
      `${this.execPath()}/kill`,
      {
        ...options,
        body,
      },
    );
  }

  stream(
    options?: RequestOptions,
  ): AsyncGenerator<ExecStreamEvent, void, undefined> {
    return this.transport.streamNdjson<ExecStreamEvent>(
      "GET",
      `${this.execPath()}/stream`,
      {
        ...options,
        timeoutMs: options?.timeoutMs ?? 0,
      },
    );
  }
}

function sleepWithSignal(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    if (signal?.aborted) {
      reject(signal.reason ?? new Error("Aborted"));
      return;
    }
    const onAbort = (): void => {
      clearTimeout(timer);
      reject(signal?.reason ?? new Error("Aborted"));
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}
