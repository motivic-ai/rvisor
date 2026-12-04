import {
  ApiError,
  ConflictError,
  NotFoundError,
  RvisorTimeoutError,
  TransportError,
} from "./errors.ts";
import { IDEMPOTENCY_KEY_HEADER } from "./generated.ts";
import type {
  GetSandboxLogsQuery,
  HttpRequestParams,
  HttpTransport,
  RequestOptions,
  SandboxLogEntry,
  SandboxLogsResponse,
} from "./generated.ts";

export interface FetchTransportConfig {
  baseUrl: string;
  apiKey?: string;
  defaultTimeoutMs?: number;
  fetch?: typeof globalThis.fetch;
  headers?: Record<string, string>;
}

export class FetchTransport implements HttpTransport {
  readonly baseUrl: string;
  private readonly apiKey?: string;
  private readonly defaultTimeoutMs: number;
  private readonly fetchImpl: typeof globalThis.fetch;
  private readonly defaultHeaders: Record<string, string>;

  constructor(config: FetchTransportConfig) {
    this.baseUrl = config.baseUrl.replace(/\/+$/, "");
    this.apiKey = config.apiKey;
    this.defaultTimeoutMs = config.defaultTimeoutMs ?? 30_000;
    this.fetchImpl = config.fetch ?? globalThis.fetch;
    this.defaultHeaders = { ...(config.headers ?? {}) };
  }

  private buildUrl(
    path: string,
    query?: Record<string, string | number | boolean | undefined>,
  ): string {
    let url = `${this.baseUrl}${path}`;
    if (query) {
      const sp = new URLSearchParams();
      for (const [k, v] of Object.entries(query)) {
        if (v !== undefined) {
          sp.append(k, String(v));
        }
      }
      const qs = sp.toString();
      if (qs.length > 0) {
        url += `?${qs}`;
      }
    }
    return url;
  }

  private buildHeaders(params?: HttpRequestParams): Record<string, string> {
    const headers: Record<string, string> = {
      Accept: "application/json",
      ...this.defaultHeaders,
      ...(params?.headers ?? {}),
    };
    if (this.apiKey) {
      headers["Authorization"] = `Bearer ${this.apiKey}`;
    }
    if (params?.idempotencyKey) {
      headers[IDEMPOTENCY_KEY_HEADER] = params.idempotencyKey;
    }
    return headers;
  }

  private async openFetch(
    method: string,
    url: string,
    headers: Record<string, string>,
    body: BodyInit | undefined,
    params?: HttpRequestParams,
  ): Promise<{ resp: Response; cleanup: () => void }> {
    const timeoutMs = params?.timeoutMs ?? this.defaultTimeoutMs;
    const controller = new AbortController();
    let timedOut = false;
    const onExternalAbort = (): void => {
      controller.abort(params?.signal?.reason);
    };
    if (params?.signal) {
      if (params.signal.aborted) {
        controller.abort(params.signal.reason);
      } else {
        params.signal.addEventListener("abort", onExternalAbort, { once: true });
      }
    }
    const timer =
      timeoutMs > 0
        ? setTimeout(() => {
            timedOut = true;
            controller.abort();
          }, timeoutMs)
        : undefined;

    const cleanup = (): void => {
      if (timer !== undefined) {
        clearTimeout(timer);
      }
      if (params?.signal) {
        params.signal.removeEventListener("abort", onExternalAbort);
      }
    };

    try {
      const resp = await this.fetchImpl(url, {
        method,
        headers,
        body,
        signal: controller.signal,
      });
      return { resp, cleanup };
    } catch (err) {
      cleanup();
      if (timedOut) {
        throw new RvisorTimeoutError(timeoutMs, { cause: err });
      }
      throw new TransportError(
        err instanceof Error ? err.message : String(err),
        { cause: err },
      );
    }
  }

  private async throwApiError(resp: Response): Promise<never> {
    const raw = await resp.text();
    let code: string | undefined;
    let message = raw || resp.statusText;
    let requestId: string | undefined;
    let retryAfterS: number | undefined;

    try {
      const parsed: unknown = JSON.parse(raw);
      if (parsed !== null && typeof parsed === "object") {
        const obj = parsed as Record<string, unknown>;
        if (typeof obj["error"] === "string") {
          code = obj["error"];
        }
        if (typeof obj["message"] === "string" && obj["message"].length > 0) {
          message = obj["message"];
        }
        if (typeof obj["request_id"] === "string") {
          requestId = obj["request_id"];
        }
        if (typeof obj["retry_after_s"] === "number") {
          retryAfterS = obj["retry_after_s"];
        }
      }
    } catch {
      // Non-JSON error body; keep raw text as message.
    }

    if (retryAfterS === undefined) {
      const ra = resp.headers.get("retry-after");
      if (ra !== null && /^\d+$/.test(ra)) {
        retryAfterS = Number.parseInt(ra, 10);
      }
    }

    const opts = {
      status: resp.status,
      message,
      code,
      requestId,
      retryAfterS,
      body: raw,
    };
    if (resp.status === 404) {
      throw new NotFoundError(opts);
    }
    if (resp.status === 409) {
      throw new ConflictError(opts);
    }
    throw new ApiError(opts);
  }

  async request<T>(
    method: string,
    path: string,
    params?: HttpRequestParams,
  ): Promise<T> {
    const url = this.buildUrl(path, params?.query);
    const headers = this.buildHeaders(params);
    let body: string | undefined;
    if (params?.body !== undefined) {
      headers["Content-Type"] = "application/json";
      body = JSON.stringify(params.body);
    }

    const { resp, cleanup } = await this.openFetch(method, url, headers, body, params);
    try {
      if (!resp.ok) {
        await this.throwApiError(resp);
      }
      const text = await resp.text();
      if (text.length === 0) {
        return {} as T;
      }
      return JSON.parse(text) as T;
    } finally {
      cleanup();
    }
  }

  async requestBytes(
    method: string,
    path: string,
    params?: HttpRequestParams,
  ): Promise<Uint8Array> {
    const url = this.buildUrl(path, params?.query);
    const headers = this.buildHeaders({
      ...params,
      headers: {
        Accept: "application/octet-stream",
        ...(params?.headers ?? {}),
      },
    });
    const { resp, cleanup } = await this.openFetch(
      method,
      url,
      headers,
      undefined,
      params,
    );
    try {
      if (!resp.ok) {
        await this.throwApiError(resp);
      }
      const buf = await resp.arrayBuffer();
      return new Uint8Array(buf);
    } finally {
      cleanup();
    }
  }

  async sendBytes<T>(
    method: string,
    path: string,
    payload: Uint8Array,
    params?: HttpRequestParams,
  ): Promise<T> {
    const url = this.buildUrl(path, params?.query);
    const headers = this.buildHeaders({
      ...params,
      headers: {
        "Content-Type": "application/octet-stream",
        ...(params?.headers ?? {}),
      },
    });
    const { resp, cleanup } = await this.openFetch(
      method,
      url,
      headers,
      payload as unknown as BodyInit,
      params,
    );
    try {
      if (!resp.ok) {
        await this.throwApiError(resp);
      }
      const text = await resp.text();
      if (text.length === 0) {
        return {} as T;
      }
      return JSON.parse(text) as T;
    } finally {
      cleanup();
    }
  }

  async *streamNdjson<T>(
    method: string,
    path: string,
    params?: HttpRequestParams,
  ): AsyncGenerator<T, void, undefined> {
    const url = this.buildUrl(path, params?.query);
    const headers = this.buildHeaders({
      ...params,
      headers: {
        Accept: "application/x-ndjson, text/event-stream, application/json",
        ...(params?.headers ?? {}),
      },
    });
    let body: string | undefined;
    if (params?.body !== undefined) {
      headers["Content-Type"] = "application/json";
      body = JSON.stringify(params.body);
    }

    const { resp, cleanup } = await this.openFetch(
      method,
      url,
      headers,
      body,
      params,
    );
    let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
    let streamCompleted = false;
    try {
      if (!resp.ok) {
        await this.throwApiError(resp);
      }
      if (!resp.body) {
        streamCompleted = true;
        return;
      }

      reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      while (true) {
        const { value, done } = await reader.read();
        if (done) {
          streamCompleted = true;
          break;
        }
        buffer += decoder.decode(value, { stream: true });
        let nl = buffer.indexOf("\n");
        while (nl !== -1) {
          const rawLine = buffer.slice(0, nl).trim();
          buffer = buffer.slice(nl + 1);
          nl = buffer.indexOf("\n");
          const item = parseJsonStreamLine<T>(rawLine);
          if (item !== undefined) {
            yield item;
          }
        }
      }
      const tail = (buffer + decoder.decode()).trim();
      const lastItem = parseJsonStreamLine<T>(tail);
      if (lastItem !== undefined) {
        yield lastItem;
      }
    } finally {
      if (reader !== undefined) {
        if (!streamCompleted) {
          await reader.cancel().catch(() => {});
        }
        reader.releaseLock();
      }
      cleanup();
    }
  }

  async *streamLogs(
    sandboxId: string,
    query?: GetSandboxLogsQuery,
    options?: RequestOptions,
  ): AsyncGenerator<SandboxLogEntry, void, undefined> {
    const path = `/v1/sandboxes/${encodeURIComponent(sandboxId)}/logs`;
    const mergedQuery: Record<string, string | number | boolean | undefined> = {
      ...(query as Record<string, string | number | boolean | undefined> | undefined),
      follow: query?.follow ?? true,
    };
    const url = this.buildUrl(path, mergedQuery);
    const headers = this.buildHeaders({
      ...options,
      headers: {
        Accept: "application/x-ndjson, text/event-stream, application/json",
        ...(options?.headers ?? {}),
      },
    });

    const { resp, cleanup } = await this.openFetch("GET", url, headers, undefined, options);
    let reader: ReadableStreamDefaultReader<Uint8Array> | undefined;
    let streamCompleted = false;
    try {
      if (!resp.ok) {
        await this.throwApiError(resp);
      }

      const contentType = resp.headers.get("content-type") ?? "";
      if (contentType.includes("application/json") || !resp.body) {
        const payload = (await resp.json()) as SandboxLogsResponse;
        for (const entry of payload.entries ?? []) {
          yield entry;
        }
        streamCompleted = true;
        return;
      }

      reader = resp.body.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      while (true) {
        const { value, done } = await reader.read();
        if (done) {
          streamCompleted = true;
          break;
        }
        buffer += decoder.decode(value, { stream: true });
        let nl = buffer.indexOf("\n");
        while (nl !== -1) {
          const rawLine = buffer.slice(0, nl).trim();
          buffer = buffer.slice(nl + 1);
          nl = buffer.indexOf("\n");
          const entry = parseStreamLogLine(rawLine);
          if (entry !== undefined) {
            yield entry;
          }
        }
      }
      const tail = (buffer + decoder.decode()).trim();
      const lastEntry = parseStreamLogLine(tail);
      if (lastEntry !== undefined) {
        yield lastEntry;
      }
    } finally {
      if (reader !== undefined) {
        if (!streamCompleted) {
          await reader.cancel().catch(() => {});
        }
        reader.releaseLock();
      }
      cleanup();
    }
  }
}

function parseJsonStreamLine<T>(rawLine: string): T | undefined {
  if (rawLine.length === 0 || rawLine.startsWith(":") || rawLine.startsWith("event:")) {
    return undefined;
  }
  const line = rawLine.startsWith("data:") ? rawLine.slice(5).trim() : rawLine;
  if (line.length === 0) {
    return undefined;
  }
  return JSON.parse(line) as T;
}

function parseStreamLogLine(rawLine: string): SandboxLogEntry | undefined {
  if (rawLine.length === 0 || rawLine.startsWith(":")) {
    return undefined;
  }
  const line = rawLine.startsWith("data:") ? rawLine.slice(5).trim() : rawLine;
  if (line.length === 0) {
    return undefined;
  }
  try {
    const parsed = JSON.parse(line) as Partial<SandboxLogEntry>;
    if (typeof parsed.line === "string") {
      return {
        timestamp_unix_ms: parsed.timestamp_unix_ms ?? 0,
        stream: parsed.stream ?? "stdout",
        line: parsed.line,
      };
    }
  } catch {
    return { timestamp_unix_ms: 0, stream: "stdout", line };
  }
  return undefined;
}
