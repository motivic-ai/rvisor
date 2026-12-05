import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { dirname, resolve } from "node:path";
import { after, before, describe, test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  ApiError,
  ConflictError,
  HTTP_ENDPOINTS,
  NotFoundError,
  RVRP_METHODS,
  RVRP_PROTOCOL_VERSION,
  RvisorClient,
  RvisorTimeoutError,
  Sandbox,
} from "../src/index.ts";
import type { GeneratedApiClient, RequestOptions } from "../src/index.ts";

interface ConformanceCase {
  id: string;
  operation: string;
  path_params: Record<string, string | number>;
  query: Record<string, string | number | boolean>;
  idempotency_key?: string;
  request_body: unknown;
  response_format?: "json" | "bytes" | "ndjson";
  expect_method: string;
  expect_path: string;
  expect_query: Record<string, string>;
  expect_headers: Record<string, string>;
  expect_empty_body?: boolean;
  mock_status: number;
  mock_response: unknown;
  expect_error?: {
    status: number;
    code: string;
  };
}

interface ConformanceSpec {
  version: number;
  schema: string;
  cases: ConformanceCase[];
}

interface CapturedRequest {
  method: string;
  pathname: string;
  query: Record<string, string>;
  headers: http.IncomingHttpHeaders;
  rawBody: string;
}

const __dirname = dirname(fileURLToPath(import.meta.url));
const specPath = resolve(__dirname, "../../../conformance/sdk_conformance.json");
const spec = JSON.parse(readFileSync(specPath, "utf8")) as ConformanceSpec;

function invokeOperation(
  api: GeneratedApiClient,
  c: ConformanceCase,
): Promise<unknown> {
  const opts: RequestOptions | undefined = c.idempotency_key
    ? { idempotencyKey: c.idempotency_key }
    : undefined;
  const p = c.path_params;
  const body = c.request_body as never;
  const q = Object.keys(c.query).length > 0 ? (c.query as never) : undefined;

  switch (c.operation) {
    case "create_sandbox":
      return api.createSandbox(body, opts);
    case "list_sandboxes":
      return api.listSandboxes(q, opts);
    case "list_jobs":
      return api.listJobs(q, opts);
    case "get_job":
      return api.getJob(String(p["job_id"]), opts);
    case "delete_job":
      return api.deleteJob(String(p["job_id"]), opts);
    case "terminate_job":
      return api.terminateJob(String(p["job_id"]), body, opts);
    case "resume_job":
      return api.resumeJob(String(p["job_id"]), body, opts);
    case "snapshot_job":
      return api.snapshotJob(String(p["job_id"]), body, opts);
    case "rollback_job":
      return api.rollbackJob(String(p["job_id"]), body, opts);
    case "export_job_image":
      return api.exportJobImage(String(p["job_id"]), body, opts);
    case "diff_job":
      return api.diffJob(String(p["job_id"]), q, opts);
    case "clone_snapshot":
      return api.cloneSnapshot(String(p["snapshot_id"]), body, opts);
    case "fork_job":
      return api.forkJob(String(p["job_id"]), body, opts);
    case "get_job_logs":
      return api.getJobLogs(String(p["job_id"]), q, opts);
    case "exec_job":
      return api.execJob(String(p["job_id"]), body, opts);
    case "put_tunnel":
      return api.putTunnel(String(p["job_id"]), Number(p["port"]), body, opts);
    case "rotate_tunnel":
      return api.rotateTunnel(String(p["job_id"]), Number(p["port"]), opts);
    case "get_quotas":
      return api.getQuotas(opts);
    case "create_function":
      return api.createFunction(body, opts);
    case "update_function":
      return api.updateFunction(String(p["name"]), body, opts);
    case "admit_function":
      return api.admitFunction(String(p["name"]), body, opts);
    case "create_workflow":
      return api.createWorkflow(body, opts);
    case "start_workflow_run":
      return api.startWorkflowRun(String(p["name"]), body, opts);
    case "create_cron_trigger":
      return api.createCronTrigger(body, opts);
    case "get_cron_trigger":
      return api.getCronTrigger(String(p["id"]), opts);
    case "create_job_group":
      return api.createJobGroup(body, opts);
    case "fs_stat":
      return api.fsStat(String(p["job_id"]), q, opts);
    case "exec_start":
      return api.execStart(String(p["job_id"]), body, opts);
    case "put_secret":
      return api.putSecret(String(p["name"]), body, opts);
    case "get_billing_usage":
      return api.getBillingUsage(q, opts);
    case "put_named_image":
      return api.putNamedImage(String(p["name"]), body, opts);
    case "put_function_variant":
      return api.putFunctionVariant(String(p["name"]), String(p["variant"]), body, opts);
    case "set_function_init_snapshot":
      return api.setFunctionInitSnapshot(String(p["name"]), body, opts);
    case "fs_read_file":
      return api.fsReadFile(String(p["job_id"]), q, opts);
    case "exec_stdin":
      return api.execStdin(String(p["job_id"]), String(p["exec_id"]), body, opts);
    case "issue_data_grant":
      return api.issueDataGrant(String(p["job_id"]), body, opts);
    case "create_mesh":
      return api.createMesh(body, opts);
    case "get_usage":
      return api.getUsage(q, opts);
    case "get_history_job":
      return api.getHistoryJob(String(p["job_id"]), opts);
    case "list_data_objects":
      return api.listDataObjects(q, opts);
    case "scan_data_dict":
      return api.scanDataDict(String(p["namespace"]), String(p["name"]), q, opts);
    case "peek_data_queue":
      return api.peekDataQueue(String(p["namespace"]), String(p["name"]), q, opts);
    case "get_job_metrics":
      return api.getJobMetrics(String(p["job_id"]), q, opts);
    default:
      throw new Error(`Unhandled conformance operation: ${c.operation}`);
  }
}

describe("TypeScript SDK cross-SDK conformance", () => {
  let server: http.Server;
  let baseUrl: string;
  let activeHandler: (
    req: http.IncomingMessage,
    res: http.ServerResponse,
    rawBody: string,
  ) => void;

  before(async () => {
    activeHandler = (_req, res) => {
      res.writeHead(500);
      res.end();
    };
    server = http.createServer((req, res) => {
      const chunks: Buffer[] = [];
      req.on("data", (chunk: Buffer) => chunks.push(chunk));
      req.on("end", () => {
        activeHandler(req, res, Buffer.concat(chunks).toString("utf8"));
      });
    });
    await new Promise<void>((resolveListen) => {
      server.listen(0, "127.0.0.1", () => resolveListen());
    });
    const addr = server.address() as AddressInfo;
    baseUrl = `http://127.0.0.1:${addr.port}`;
  });

  after(async () => {
    await new Promise<void>((resolveClose, rejectClose) => {
      server.close((err) => (err ? rejectClose(err) : resolveClose()));
    });
  });

  for (const c of spec.cases) {
    test(`conformance case: ${c.id}`, async () => {
      let captured: CapturedRequest | undefined;
      activeHandler = (req, res, rawBody) => {
        const parsedUrl = new URL(req.url ?? "/", baseUrl);
        const queryObj: Record<string, string> = {};
        parsedUrl.searchParams.forEach((v, k) => {
          queryObj[k] = v;
        });
        captured = {
          method: req.method ?? "",
          pathname: parsedUrl.pathname,
          query: queryObj,
          headers: req.headers,
          rawBody,
        };
        if (c.response_format === "bytes") {
          res.writeHead(c.mock_status, {
            "content-type": "application/octet-stream",
          });
          res.end(Buffer.from(String(c.mock_response), "utf8"));
        } else {
          res.writeHead(c.mock_status, { "content-type": "application/json" });
          res.end(JSON.stringify(c.mock_response));
        }
      };

      const client = new RvisorClient({
        baseUrl,
        apiKey: "test-api-key",
      });

      if (c.expect_error) {
        await assert.rejects(
          () => invokeOperation(client.api, c),
          (err: unknown) => {
            assert.ok(err instanceof ApiError);
            assert.equal(err.status, c.expect_error?.status);
            assert.equal(err.code, c.expect_error?.code);
            if (c.expect_error?.status === 404) {
              assert.ok(err instanceof NotFoundError);
            }
            if (c.expect_error?.status === 409) {
              assert.ok(err instanceof ConflictError);
            }
            return true;
          },
        );
      } else {
        const result = await invokeOperation(client.api, c);
        if (c.response_format === "bytes") {
          assert.ok(result instanceof Uint8Array);
          assert.equal(new TextDecoder().decode(result), String(c.mock_response));
        } else {
          assert.deepEqual(result, c.mock_response);
        }
      }

      assert.ok(captured !== undefined, "mock server should receive request");
      assert.equal(captured.method, c.expect_method);
      assert.equal(captured.pathname, c.expect_path);
      assert.deepEqual(captured.query, c.expect_query);
      assert.equal(captured.headers["authorization"], "Bearer test-api-key");
      for (const [hk, hv] of Object.entries(c.expect_headers)) {
        assert.equal(captured.headers[hk.toLowerCase()], hv);
      }
      if (c.expect_empty_body) {
        assert.equal(captured.rawBody, "");
      } else if (c.request_body !== null) {
        assert.deepEqual(JSON.parse(captured.rawBody), c.request_body);
      }
    });
  }

  test("Sandbox handle lifecycle, NDJSON log streaming, and AsyncDisposable", async () => {
    const seen: string[] = [];
    activeHandler = (req, res) => {
      const url = new URL(req.url ?? "/", baseUrl);
      seen.push(`${req.method} ${url.pathname}`);
      if (req.method === "POST" && url.pathname === "/v1/sandboxes") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "sbx-01JHANDLE000000000001",
            state: "running",
            image: "alpine:3.20",
            vcpus: 1,
            ram_mib: 512,
            tier: "on-demand",
            runtime: "warden",
            preemption: "terminate",
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340000000,
          }),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname === "/v1/jobs/sbx-01JHANDLE000000000001/logs"
      ) {
        res.writeHead(200, { "content-type": "application/x-ndjson" });
        res.write(
          `${JSON.stringify({ timestamp_unix_ms: 1, stream: "stdout", line: "line-1" })}\n`,
        );
        res.end(
          `${JSON.stringify({ timestamp_unix_ms: 2, stream: "stderr", line: "line-2" })}\n`,
        );
        return;
      }
      if (
        req.method === "DELETE" &&
        url.pathname === "/v1/jobs/sbx-01JHANDLE000000000001"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({ deleted: true, id: "sbx-01JHANDLE000000000001" }),
        );
        return;
      }
      res.writeHead(404, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "not_found", message: "not found" }));
    };

    const client = new RvisorClient({ baseUrl });
    const sbx = await Sandbox.create(client, { image: "alpine:3.20", wait: true });
    assert.equal(sbx.id, "sbx-01JHANDLE000000000001");

    const lines: string[] = [];
    for await (const entry of sbx.streamLogs()) {
      lines.push(`${entry.stream}:${entry.line}`);
    }
    assert.deepEqual(lines, ["stdout:line-1", "stderr:line-2"]);

    await sbx[Symbol.asyncDispose]();
    assert.deepEqual(seen, [
      "POST /v1/sandboxes",
      "GET /v1/jobs/sbx-01JHANDLE000000000001/logs",
      "DELETE /v1/jobs/sbx-01JHANDLE000000000001",
    ]);
  });

  test("transport timeout throws RvisorTimeoutError", async () => {
    activeHandler = (_req, res) => {
      setTimeout(() => {
        if (!res.writableEnded) {
          res.writeHead(200, { "content-type": "application/json" });
          res.end(JSON.stringify({ status: "ok" }));
        }
      }, 250);
    };

    const client = new RvisorClient({ baseUrl, defaultTimeoutMs: 30 });
    await assert.rejects(
      () => client.healthz(),
      (err: unknown) => {
        assert.ok(err instanceof RvisorTimeoutError);
        assert.equal(err.timeoutMs, 30);
        return true;
      },
    );
  });

  test("streamLogs honors mid-stream AbortSignal and cancels reader on early break", async () => {
    let closedEarly = false;
    activeHandler = (_req, res) => {
      res.writeHead(200, { "content-type": "application/x-ndjson" });
      res.write(`${JSON.stringify({ stream: "stdout", line: "first" })}\n`);
      res.on("close", () => {
        closedEarly = true;
      });
    };

    const client = new RvisorClient({ baseUrl, defaultTimeoutMs: 5000 });
    const sbx = new Sandbox(client, {
      id: "job-0000000000000001",
      state: "running",
      image: "alpine:3.20",
      vcpus: 1,
      ram_mib: 512,
      runtime: "warden",
      tier: "on-demand",
      preemption: "move",
      created_unix_ms: 1733340000000,
      updated_unix_ms: 1733340000000,
    });
    // Early break should cancel reader and close underlying connection.
    const seenEarly: string[] = [];
    for await (const entry of sbx.streamLogs()) {
      seenEarly.push(entry.line);
      break;
    }
    assert.deepEqual(seenEarly, ["first"]);
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(closedEarly, true);

    // Mid-stream AbortSignal should abort an active read cleanly.
    const ac = new AbortController();
    const seenAbort: string[] = [];
    await assert.rejects(async () => {
      for await (const entry of sbx.streamLogs(
        { follow: true },
        { signal: ac.signal, timeoutMs: 0 },
      )) {
        seenAbort.push(entry.line);
        ac.abort();
      }
    });
    assert.deepEqual(seenAbort, ["first"]);
  });

  test("generated schema metadata includes HTTP endpoints and RVRP constants", () => {
    assert.equal(HTTP_ENDPOINTS.length, 106);
    assert.equal(RVRP_PROTOCOL_VERSION, 2);
    assert.equal(RVRP_METHODS.CreateSandbox, 1);
    assert.equal(RVRP_METHODS.SnapshotSandbox, 7);
  });
});
