# `@rvisor/sdk`

Zero-dependency TypeScript SDK for the `rvisor` public `/v1/*` API. Works natively in Node 18+/24+, Bun, Deno, and Cloudflare Workers / edge runtimes using standard `fetch`.

## Quickstart

```ts
import { RvisorClient, Sandbox } from "@rvisor/sdk";

const client = new RvisorClient({
  baseUrl: process.env.RVISOR_API_URL ?? "http://127.0.0.1:8080",
  apiKey: process.env.RVISOR_API_KEY,
});

await using sbx = await Sandbox.create(client, {
  image: "alpine:3.20",
  vcpus: 1,
  ram_mib: 512,
  wait: true,
});

const result = await sbx.exec({ command: ["echo", "hello from rvisor"] });
console.log(result.stdout);

const tunnel = await sbx.tunnel(8080, { auth: "token" });
console.log(tunnel.url);
```

## Running Tests

```bash
node --experimental-strip-types --test sdk/ts/tests/*.test.ts
```
