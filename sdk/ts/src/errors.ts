export class RvisorError extends Error {
  constructor(message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = "RvisorError";
  }
}

export class TransportError extends RvisorError {
  constructor(message: string, options?: ErrorOptions) {
    super(message, options);
    this.name = "TransportError";
  }
}

export class RvisorTimeoutError extends TransportError {
  readonly timeoutMs: number;

  constructor(timeoutMs: number, options?: ErrorOptions) {
    super(`Request timed out after ${timeoutMs}ms`, options);
    this.name = "RvisorTimeoutError";
    this.timeoutMs = timeoutMs;
  }
}

export interface ApiErrorOptions {
  status: number;
  message: string;
  code?: string;
  requestId?: string;
  retryAfterS?: number;
  body?: string;
}

export class ApiError extends RvisorError {
  readonly status: number;
  readonly code?: string;
  readonly apiMessage: string;
  readonly requestId?: string;
  readonly retryAfterS?: number;
  readonly body?: string;

  constructor(opts: ApiErrorOptions) {
    let detail = `HTTP ${opts.status}`;
    if (opts.code) {
      detail += ` (${opts.code})`;
    }
    if (opts.message) {
      detail += `: ${opts.message}`;
    }
    super(detail);
    this.name = "ApiError";
    this.status = opts.status;
    this.code = opts.code;
    this.apiMessage = opts.message;
    this.requestId = opts.requestId;
    this.retryAfterS = opts.retryAfterS;
    this.body = opts.body;
  }
}

export class NotFoundError extends ApiError {
  constructor(opts: ApiErrorOptions) {
    super(opts);
    this.name = "NotFoundError";
  }
}

export class ConflictError extends ApiError {
  constructor(opts: ApiErrorOptions) {
    super(opts);
    this.name = "ConflictError";
  }
}
