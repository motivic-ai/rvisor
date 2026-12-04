# `image_baker` — Polyglot Multi-Stage Cached Image Baker

End-to-end Python SDK example demonstrating rvisor's language-agnostic `ImageRecipe` DAG builder, typed BuildKit `CacheMount` / `BindMount` / `TmpfsMount` primitives, and optional composable language presets (`presets.rust`, `presets.node_bun`, `presets.python_uv`) — with zero language-specific server logic.

## Architecture

```
                     ┌───────────────────────────────────────────┐
                     │        rvisor-image Build Context         │
                     │  (Dockerfile + Cargo/Bun/Python sources)  │
                     └──────┬──────────────┬──────────────┬──────┘
                            │              │              │
                            ▼              ▼              ▼
             ┌──────────────────┐  ┌──────────────┐  ┌──────────────────┐
             │  1. rust-helper  │  │ 2. web-assets│  │    3. py-app     │
             │  presets.rust()  │  │  node_bun()  │  │   python_uv()    │
             │                  │  │              │  │                  │
             │ Caches:          │  │ Cache:       │  │ Cache:           │
             │ • cargo-registry │  │ • baker-bun  │  │ • baker-uv       │
             │ • cargo-git      │  │              │  │ Bind:            │
             │ • cargo-target   │  │ Output:      │  │ • requirements   │
             │   (locked)       │  │ /web/dist    │  │ Output:          │
             │ Output:          │  │              │  │ site-packages +  │
             │ /out/rv-hasher   │  │              │  │ /app             │
             └────────┬─────────┘  └──────┬───────┘  └────────┬─────────┘
                      │                   │                   │
                      │  COPY --from=...  │  COPY --from=...  │  COPY --from=...
                      ▼                   ▼                   ▼
             ┌──────────────────────────────────────────────────────────┐
             │              4. runtime (python:3.12-slim)               │
             │  • /usr/local/bin/rv-hasher   (Rust helper binary)       │
             │  • /app/static                (Bun frontend bundle)      │
             │  • /usr/local/lib/.../site-packages + /app (Python app)  │
             │  • Non-root USER 1000:1000, ENTRYPOINT + CMD             │
             └────────────────────────────┬─────────────────────────────┘
                                          │
                                          ▼
                            ┌───────────────────────────┐
                            │   Boot rvisor Sandbox &   │
                            │   Verify Polyglot Image   │
                            └───────────────────────────┘
```

## Run

```bash
# 1. Print the canonical BuildKit multi-stage Dockerfile
PYTHONPATH=python/src python3 examples/image_baker/bake.py --emit-dockerfile

# 2. Run the offline deterministic demo (cold bake -> warm cached bake -> sandbox verification)
PYTHONPATH=python/src python3 examples/image_baker/bake.py --demo

# 3. Machine-readable JSON output
PYTHONPATH=python/src python3 examples/image_baker/bake.py --demo --json

# 4. Live mode against a running rvisor control plane
export RVISOR_API_URL=http://127.0.0.1:8080
export RVISOR_API_KEY=...
PYTHONPATH=python/src python3 examples/image_baker/bake.py --name polyglot-app
```
