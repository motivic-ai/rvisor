import assert from "node:assert/strict";
import http from "node:http";
import type { AddressInfo } from "node:net";
import { after, before, describe, test } from "node:test";

import {
  DEFAULT_GROUP_MASTER_PORT,
  RvisorClient,
  Sandbox,
  bucketMount,
  egressSecret,
  rendezvousEnv,
} from "../src/index.ts";

describe("TypeScript SDK Wave 2B surfaces", () => {
  let server: http.Server;
  let baseUrl: string;
  let activeHandler: (
    req: http.IncomingMessage,
    res: http.ServerResponse,
    rawBody: Buffer,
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
        activeHandler(req, res, Buffer.concat(chunks));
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

  test("SandboxFs CRUD, raw readBytes/writeBytes (atomic), and NDJSON/SSE watch with AbortSignal", async () => {
    const calls: string[] = [];
    let watchClosed = false;

    activeHandler = (req, res, rawBody) => {
      const url = new URL(req.url ?? "/", baseUrl);
      calls.push(`${req.method} ${url.pathname}${url.search}`);

      if (req.method === "GET" && url.pathname.endsWith("/fs/stat")) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            kind: "regular",
            size: 11,
            mode: 0o644,
            uid: 0,
            gid: 0,
            nlink: 1,
            ino: 42,
            atime_ns: 100,
            mtime_ns: 200,
            ctime_ns: 200,
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname.endsWith("/fs/ls")) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            path: "/workspace",
            entries: [
              {
                name: "hello.txt",
                kind: "regular",
                ino: 42,
                size: 11,
                mode: 0o644,
                mtime_ns: 200,
              },
            ],
          }),
        );
        return;
      }
      if (req.method === "POST" && url.pathname.endsWith("/fs/mkdir")) {
        const body = JSON.parse(rawBody.toString("utf8")) as { path: string };
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true, path: body.path }));
        return;
      }
      if (req.method === "POST" && url.pathname.endsWith("/fs/mv")) {
        const body = JSON.parse(rawBody.toString("utf8")) as { dst: string };
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ ok: true, path: body.dst }));
        return;
      }
      if (req.method === "DELETE" && url.pathname.endsWith("/fs")) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            deleted: true,
            id: url.searchParams.get("path") ?? "",
          }),
        );
        return;
      }
      if (req.method === "PUT" && url.pathname.endsWith("/fs/file")) {
        assert.equal(req.headers["content-type"], "application/octet-stream");
        assert.equal(rawBody.toString("utf8"), "hello world");
        assert.equal(url.searchParams.get("atomic"), "true");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({ ok: true, path: url.searchParams.get("path") }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname.endsWith("/fs/file")) {
        res.writeHead(200, { "content-type": "application/octet-stream" });
        res.end(Buffer.from("hello world", "utf8"));
        return;
      }
      if (req.method === "GET" && url.pathname.endsWith("/fs/watch")) {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write(
          `data: ${JSON.stringify({ watch_id: 1, seq: 1, kind: "created", path: "/workspace/a.txt", is_dir: false })}\n\n`,
        );
        res.on("close", () => {
          watchClosed = true;
        });
        return;
      }
      res.writeHead(404);
      res.end();
    };

    const client = new RvisorClient({ baseUrl });
    const sbx = new Sandbox(client, {
      id: "sbx-01JW2BFS0000000000001",
      state: "running",
      image: "alpine:3.20",
      vcpus: 1,
      ram_mib: 512,
      tier: "on-demand",
      runtime: "warden",
      preemption: "terminate",
      created_unix_ms: 1733340000000,
      updated_unix_ms: 1733340000000,
    });

    const mk = await sbx.fs.mkdir("/workspace", { parents: true });
    assert.equal(mk.ok, true);

    const wr = await sbx.fs.writeBytes("/workspace/hello.txt", "hello world", {
      atomic: true,
      createParents: true,
    });
    assert.equal(wr.path, "/workspace/hello.txt");

    const raw = await sbx.fs.readBytes("/workspace/hello.txt");
    assert.equal(new TextDecoder().decode(raw), "hello world");

    const st = await sbx.fs.stat("/workspace/hello.txt", {
      followSymlinks: true,
    });
    assert.equal(st.kind, "regular");
    assert.equal(st.size, 11);

    const listed = await sbx.fs.ls("/workspace");
    assert.equal(listed.entries.length, 1);
    assert.equal(listed.entries[0]?.name, "hello.txt");

    const moved = await sbx.fs.mv(
      "/workspace/hello.txt",
      "/workspace/moved.txt",
      { replace: true },
    );
    assert.equal(moved.path, "/workspace/moved.txt");

    const removed = await sbx.fs.rm("/workspace/moved.txt", { force: true });
    assert.equal(removed.deleted, true);

    const ac = new AbortController();
    const events: string[] = [];
    await assert.rejects(async () => {
      for await (const ev of sbx.fs.watch("/workspace", {
        recursive: true,
        signal: ac.signal,
      })) {
        events.push(`${ev.kind}:${ev.path}`);
        ac.abort();
      }
    });
    assert.deepEqual(events, ["created:/workspace/a.txt"]);
    await new Promise((r) => setTimeout(r, 30));
    assert.equal(watchClosed, true);
    assert.ok(calls.some((c) => c.startsWith("PUT /v1/jobs/")));
  });

  test("ExecHandle start, poll, wait, output, kill, and NDJSON stream with AbortSignal", async () => {
    let pollCount = 0;

    activeHandler = (req, res, rawBody) => {
      const url = new URL(req.url ?? "/", baseUrl);
      if (req.method === "POST" && url.pathname.endsWith("/exec/start")) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          command: string[];
          detached?: boolean;
        };
        assert.deepEqual(body.command, ["sh", "-c", "echo hi"]);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            exec_id: "exec-01J001",
            pid: 123,
            state: "running",
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname.endsWith("/exec/exec-01J001")) {
        pollCount += 1;
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify(
            pollCount < 2
              ? {
                  exec_id: "exec-01J001",
                  state: "running",
                  pid: 123,
                  stdout_bytes: 3,
                  stderr_bytes: 0,
                  stdout_dropped_bytes: 0,
                  stderr_dropped_bytes: 0,
                }
              : {
                  exec_id: "exec-01J001",
                  state: "exited",
                  exit_code: 0,
                  stdout_bytes: 3,
                  stderr_bytes: 0,
                  stdout_dropped_bytes: 0,
                  stderr_dropped_bytes: 0,
                },
          ),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname.endsWith("/exec/exec-01J001/output")
      ) {
        assert.equal(url.searchParams.get("stdout_offset"), "0");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            exec_id: "exec-01J001",
            stdout: "hi\n",
            stdout_offset: 0,
            stdout_next_offset: 3,
            stderr: "",
            stderr_offset: 0,
            stderr_next_offset: 0,
            done: true,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname.endsWith("/exec/exec-01J001/kill")
      ) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          signal?: number;
        };
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            exec_id: "exec-01J001",
            signaled: true,
            signal: body.signal ?? 15,
          }),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname.endsWith("/exec/exec-01J001/stream")
      ) {
        res.writeHead(200, { "content-type": "application/x-ndjson" });
        res.write(
          `${JSON.stringify({ type: "chunk", exec_id: "exec-01J001", stream: "stdout", offset: 0, data: "hi\n" })}\n`,
        );
        res.end(
          `${JSON.stringify({ type: "done", exec_id: "exec-01J001", state: "exited", exit_code: 0 })}\n`,
        );
        return;
      }
      res.writeHead(404);
      res.end();
    };

    const client = new RvisorClient({ baseUrl });
    const sbx = new Sandbox(client, {
      id: "sbx-01JW2BEX0000000000001",
      state: "running",
      image: "alpine:3.20",
      vcpus: 1,
      ram_mib: 512,
      tier: "on-demand",
      runtime: "warden",
      preemption: "terminate",
      created_unix_ms: 1733340000000,
      updated_unix_ms: 1733340000000,
    });

    const handle = await sbx.execStart({
      command: ["sh", "-c", "echo hi"],
      detached: true,
      stream: true,
    });
    assert.equal(handle.execId, "exec-01J001");
    assert.equal(handle.pid, 123);

    const finalStatus = await handle.wait({ pollIntervalMs: 5 });
    assert.equal(finalStatus.state, "exited");
    assert.equal(finalStatus.exit_code, 0);
    assert.equal(pollCount, 2);

    const out = await handle.output({ stdoutOffset: 0, maxBytes: 4096 });
    assert.equal(out.stdout, "hi\n");
    assert.equal(out.done, true);

    const killed = await handle.kill(9);
    assert.equal(killed.signaled, true);
    assert.equal(killed.signal, 9);

    const streamed: string[] = [];
    for await (const ev of handle.stream()) {
      streamed.push(ev.type);
    }
    assert.deepEqual(streamed, ["chunk", "done"]);
  });

  test("JobGroupClient CRUD and rendezvousEnv helper matching rvisor-protocol", async () => {
    const mockGroup = {
      id: "group-01JGRP0000000000001",
      name: "train-8xh100",
      world_size: 4,
      placement: "gang",
      locality: "same_az",
      anti_affinity_host: true,
      fate_sharing: "terminate_group",
      gpu_affinity: {
        min_interconnect: "nvswitch",
        require_same_az: true,
        require_single_nvlink_island: true,
      },
      master_addr: "rank-0.train-8xh100.mesh.rvisor.internal",
      master_port: DEFAULT_GROUP_MASTER_PORT,
      members: [
        {
          rank: 0,
          job_id: "sbx-01JMEM0",
          alias: "rank-0",
          state: "running",
        },
      ],
      created_unix_ms: 1733340000000,
      updated_unix_ms: 1733340000000,
    };

    activeHandler = (req, res) => {
      const url = new URL(req.url ?? "/", baseUrl);
      if (req.method === "POST" && url.pathname === "/v1/job-groups") {
        assert.equal(req.headers["idempotency-key"], "idem-grp-1");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(mockGroup));
        return;
      }
      if (req.method === "GET" && url.pathname === "/v1/job-groups") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ items: [mockGroup] }));
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname === "/v1/job-groups/group-01JGRP0000000000001"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(mockGroup));
        return;
      }
      if (
        req.method === "DELETE" &&
        url.pathname === "/v1/job-groups/group-01JGRP0000000000001"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            deleted: true,
            id: "group-01JGRP0000000000001",
          }),
        );
        return;
      }
      res.writeHead(404);
      res.end();
    };

    const client = new RvisorClient({ baseUrl });
    const grp = await client.groups.create(
      {
        name: "train-8xh100",
        image: "pytorch:2.5",
        world_size: 4,
        placement: "gang",
        locality: "same_az",
        anti_affinity_host: true,
        fate_sharing: "terminate_group",
        gpu_affinity: {
          min_interconnect: "nvswitch",
          require_same_az: true,
        },
      },
      { idempotencyKey: "idem-grp-1" },
    );
    assert.equal(grp.id, "group-01JGRP0000000000001");
    assert.deepEqual(grp.rendezvousEnv(2), {
      RVISOR_GROUP_ID: "group-01JGRP0000000000001",
      RVISOR_RANK: "2",
      RVISOR_WORLD_SIZE: "4",
      RVISOR_MASTER_ADDR: "rank-0.train-8xh100.mesh.rvisor.internal",
      RVISOR_MASTER_PORT: "29500",
    });
    assert.deepEqual(
      rendezvousEnv("group-01JGRP0000000000001", "train-8xh100", 0, 4),
      grp.rendezvousEnv(0),
    );

    const listed = await client.groups.list({ limit: 10 });
    assert.equal(listed.items.length, 1);

    const fetched = await client.groups.get(grp.id);
    assert.equal(fetched.record.name, "train-8xh100");

    const deleted = await grp.delete();
    assert.equal(deleted.deleted, true);
  });

  test("SecretsClient, egressSecret/bucketMount builders, auto_resume, regions fallback, and BillingClient", async () => {
    const seen: string[] = [];
    let sandboxState = "stopped";

    activeHandler = (req, res, rawBody) => {
      const url = new URL(req.url ?? "/", baseUrl);
      seen.push(`${req.method} ${url.pathname}`);

      if (req.method === "PUT" && url.pathname === "/v1/secrets/openai-key") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            name: "openai-key",
            version: 1,
            allowed_hosts: ["api.openai.com"],
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340000000,
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname === "/v1/secrets") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            items: [
              {
                name: "openai-key",
                version: 1,
                created_unix_ms: 1733340000000,
                updated_unix_ms: 1733340000000,
              },
            ],
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname === "/v1/secrets/openai-key") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            name: "openai-key",
            version: 1,
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340000000,
          }),
        );
        return;
      }
      if (
        req.method === "DELETE" &&
        url.pathname === "/v1/secrets/openai-key"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify({ deleted: true, id: "openai-key" }));
        return;
      }
      if (req.method === "POST" && url.pathname === "/v1/sandboxes") {
        const body = JSON.parse(rawBody.toString("utf8")) as Record<
          string,
          unknown
        >;
        assert.equal(body["auto_pause"], true);
        assert.equal(body["auto_resume"], true);
        assert.equal(body["region_fallback"], true);
        assert.deepEqual(body["regions"], ["us-east-1", "us-west-2"]);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "sbx-01JW2BREG000000000001",
            state: sandboxState,
            image: "alpine:3.20",
            vcpus: 1,
            ram_mib: 512,
            tier: "on-demand",
            runtime: "warden",
            preemption: "stop",
            auto_pause: true,
            auto_resume: true,
            regions: ["us-east-1", "us-west-2"],
            region_fallback: true,
            placed_region: "us-west-2",
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340000000,
          }),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname === "/v1/jobs/sbx-01JW2BREG000000000001"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "sbx-01JW2BREG000000000001",
            state: sandboxState,
            image: "alpine:3.20",
            vcpus: 1,
            ram_mib: 512,
            tier: "on-demand",
            runtime: "warden",
            preemption: "stop",
            auto_resume: true,
            placed_region: "us-west-2",
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340000000,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/jobs/sbx-01JW2BREG000000000001/resume"
      ) {
        sandboxState = "running";
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "sbx-01JW2BREG000000000001",
            state: "running",
            image: "alpine:3.20",
            vcpus: 1,
            ram_mib: 512,
            tier: "on-demand",
            runtime: "warden",
            preemption: "stop",
            auto_resume: true,
            placed_region: "us-west-2",
            created_unix_ms: 1733340000000,
            updated_unix_ms: 1733340005000,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/jobs/sbx-01JW2BREG000000000001/exec"
      ) {
        assert.equal(sandboxState, "running");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            exit_code: 0,
            stdout: "ok\n",
            stderr: "",
            timed_out: false,
            duration_ms: 5,
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname === "/v1/billing/usage") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            project_id: "proj-01",
            period_start_unix_ms: 1733300000000,
            period_end_unix_ms: 1733386400000,
            cpu_ms: 120000,
            memory_mib_ms: 61440000,
            gpu_ms: 0,
            egress_bytes: 1048576,
            storage_gib_hours: 1.5,
            total_cost_micros: 42000,
            credit_balance_micros: 958000,
          }),
        );
        return;
      }
      if (req.method === "GET" && url.pathname === "/v1/billing/ledger") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            items: [
              {
                id: "deb-01",
                job_id: "sbx-01JW2BREG000000000001",
                resource: "cpu",
                quantity: 120,
                unit: "vcpu_s",
                amount_micros: 42000,
                timestamp_unix_ms: 1733340000000,
              },
            ],
          }),
        );
        return;
      }
      res.writeHead(404);
      res.end();
    };

    const client = new RvisorClient({ baseUrl });

    const sec = await client.secrets.put("openai-key", {
      value: "sk-test",
      allowed_hosts: ["api.openai.com"],
    });
    assert.equal(sec.version, 1);
    assert.equal((await client.secrets.get("openai-key")).name, "openai-key");
    assert.equal((await client.secrets.list()).items.length, 1);

    const sbx = await client.createSandbox({
      image: "alpine:3.20",
      idle_timeout_ms: 300_000,
      auto_pause: true,
      auto_resume: true,
      regions: ["us-east-1", "us-west-2"],
      region_fallback: true,
      egress_secrets: [
        egressSecret("openai-key", {
          allowedHosts: ["api.openai.com"],
          scope: "headers",
        }),
      ],
      env_secrets: ["db-password"],
      bucket_mounts: [
        bucketMount("s3", "my-datasets", "/mnt/data", {
          prefix: "v1/",
          mode: "ro",
          region: "us-west-2",
        }),
      ],
    } as never);
    assert.equal(sbx.record.placed_region, "us-west-2");

    // Auto-resume via Sandbox.fromId
    const resumed = await Sandbox.fromId(client, sbx.id, { autoResume: true });
    assert.equal(resumed.record.state, "running");

    // Auto-resume via sb.exec when stopped
    sandboxState = "stopped";
    resumed.record.state = "stopped";
    const execRes = await resumed.exec(
      { command: ["echo", "ok"] },
      { autoResume: true },
    );
    assert.equal(execRes.stdout, "ok\n");

    const delSec = await client.secrets.delete("openai-key");
    assert.equal(delSec.deleted, true);

    const usage = await client.billing.usage({
      start_unix_ms: 1733300000000,
      end_unix_ms: 1733386400000,
    });
    assert.equal(usage.project_id, "proj-01");
    assert.equal(usage.total_cost_micros, 42000);

    const ledger = await client.billing.ledger({ limit: 50 });
    assert.equal(ledger.items.length, 1);
    assert.equal(ledger.items[0]?.id, "deb-01");
    assert.ok(seen.includes("POST /v1/jobs/sbx-01JW2BREG000000000001/resume"));
  });

  test("Wave 4 job routes: rollback, image export, diff, GPU snapshot, listJobs, batch clone, function variants", async () => {
    const seen: string[] = [];

    activeHandler = (req, res, rawBody) => {
      const url = new URL(req.url ?? "/", baseUrl);
      seen.push(`${req.method} ${url.pathname}${url.search}`);

      if (req.method === "GET" && url.pathname === "/v1/jobs") {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            items: [
              {
                id: "job-01JW40000000000000001",
                state: "running",
                image: "pytorch:2.5-cuda12",
                vcpus: 4,
                ram_mib: 8192,
                tier: "on-demand",
                runtime: "warden",
                preemption: "stop",
                created_unix_ms: 1733340000000,
                updated_unix_ms: 1733340000000,
              },
            ],
            summary: { total: 1, pending: 0, running: 1, stopped: 0, exited: 0 },
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/jobs/job-01JW40000000000000001/snapshot"
      ) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          mode: string;
          gpu?: boolean;
          name?: string;
        };
        assert.equal(body.mode, "fork");
        assert.equal(body.gpu, true);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "snap-gpu-01",
            job_id: "job-01JW40000000000000001",
            mode: "fork",
            gpu: true,
            gpu_meta: {
              vendor: "nvidia",
              gpu_class: "h100-sxm5-80gb",
              driver_version: "560.35.03",
              compute_capability: "9.0",
              runtime_version: "cuda-12.6",
            },
            size_bytes: 536870912,
            created_unix_ms: 1733340001000,
            name: body.name,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/jobs/job-01JW40000000000000001/rollback"
      ) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          snapshot_id: string;
        };
        assert.equal(body.snapshot_id, "snap-gpu-01");
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            job_id: "job-01JW40000000000000001",
            snapshot_id: "snap-gpu-01",
            sandbox_epoch: 3,
            restored_gpu: true,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/jobs/job-01JW40000000000000001/image"
      ) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          name: string;
          tag?: string;
        };
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            name: body.name,
            image_id: "img-01JW4EXPORT",
            labels: {},
            created_unix_ms: 1733340002000,
            updated_unix_ms: 1733340002000,
          }),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname === "/v1/jobs/job-01JW40000000000000001/diff"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            job_id: "job-01JW40000000000000001",
            added: [
              {
                path: "/workspace/weights.safetensors",
                kind: "regular",
                size: 4096,
                mode: 0o644,
                delta_bytes: 4096,
              },
            ],
            modified: [],
            deleted: [],
            total_delta_bytes: 4096,
            patch: "--- /dev/null\n+++ /workspace/weights.safetensors\n",
            patch_truncated: false,
          }),
        );
        return;
      }
      if (
        req.method === "POST" &&
        url.pathname === "/v1/snapshots/snap-gpu-01/clone"
      ) {
        const body = JSON.parse(rawBody.toString("utf8")) as {
          count?: number;
        };
        assert.equal(body.count, 3);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            id: "job-01JW4CLONE01",
            state: "running",
            image: "pytorch:2.5-cuda12",
            vcpus: 4,
            ram_mib: 8192,
            tier: "on-demand",
            runtime: "warden",
            preemption: "stop",
            created_unix_ms: 1733340003000,
            updated_unix_ms: 1733340003000,
          }),
        );
        return;
      }
      if (
        req.method === "PUT" &&
        url.pathname === "/v1/functions/inference-fn/variants/v2-h100"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            variant: "v2-h100",
            function_name: "inference-fn",
            service_id: "svc-inf-v2",
            init_snapshot: true,
            init_snapshot_id: "snap-gpu-01",
            env: { MODEL_REV: "v2" },
            gpu_kind: "h100",
            gpu_count: 1,
            created_unix_ms: 1733340004000,
            updated_unix_ms: 1733340004000,
          }),
        );
        return;
      }
      if (
        req.method === "GET" &&
        url.pathname === "/v1/functions/inference-fn/variants"
      ) {
        res.writeHead(200, { "content-type": "application/json" });
        res.end(
          JSON.stringify({
            function_name: "inference-fn",
            items: [
              {
                variant: "v2-h100",
                function_name: "inference-fn",
                service_id: "svc-inf-v2",
                init_snapshot: true,
                init_snapshot_id: "snap-gpu-01",
                env: { MODEL_REV: "v2" },
                gpu_kind: "h100",
                gpu_count: 1,
                created_unix_ms: 1733340004000,
                updated_unix_ms: 1733340004000,
              },
            ],
          }),
        );
        return;
      }
      res.writeHead(404);
      res.end();
    };

    const client = new RvisorClient({ baseUrl });
    const jobs = await client.listJobs({ state: "running" });
    assert.equal(jobs.items.length, 1);
    assert.equal(jobs.items[0]?.runtime, "warden");

    const sbx = new Sandbox(client, jobs.items[0]!);
    const snap = await sbx.snapshot({ mode: "fork", gpu: true, name: "ckpt-1" });
    assert.equal(snap.job_id, "job-01JW40000000000000001");
    assert.equal(snap.gpu, true);
    assert.equal(snap.gpu_meta?.gpu_class, "h100-sxm5-80gb");

    const rb = await sbx.rollback(snap.id);
    assert.equal(rb.restored_gpu, true);
    assert.equal(rb.sandbox_epoch, 3);

    const img = await sbx.image({ name: "my-ckpt", tag: "v1" });
    assert.equal(img.image_id, "img-01JW4EXPORT");

    const diff = await sbx.diff({ since: snap.id, include_patch: true });
    assert.equal(diff.added.length, 1);
    assert.equal(diff.total_delta_bytes, 4096);

    const cloned = await client.cloneSnapshot(snap.id, { count: 3 });
    assert.equal(cloned.id, "job-01JW4CLONE01");

    const variant = await client.putFunctionVariant("inference-fn", "v2-h100", {
      init_snapshot: true,
      init_snapshot_id: snap.id,
      gpu_kind: "h100",
      gpu_count: 1,
    });
    assert.equal(variant.function_name, "inference-fn");

    const variants = await client.listFunctionVariants("inference-fn");
    assert.equal(variants.items.length, 1);
    assert.equal(variants.items[0]?.variant, "v2-h100");

    assert.ok(seen.includes("POST /v1/jobs/job-01JW40000000000000001/rollback"));
    assert.ok(seen.includes("POST /v1/jobs/job-01JW40000000000000001/image"));
    assert.ok(
      seen.some((c) =>
        c.startsWith("GET /v1/jobs/job-01JW40000000000000001/diff?"),
      ),
    );
  });
});
