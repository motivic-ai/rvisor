# `rvisor-image`

OCI / `docker save` image ingest, `RVIM` format and reader, Dockerfile build plans and step
executor, and build-context upload ingestion.

## Interim `serve-contexts` HTTP example

The interim HTTP/1.1 server for build-context upload benchmarking (issue #1581) lives as an
example target under `examples/serve-contexts/` over `rvisor_image::context_upload`, keeping
`zstd` and `rustix` in `[dev-dependencies]` so they do not propagate into crates that depend on
`rvisor-image` (`rvisor-warden`, `rvisor-worker`, `rvisor`).

Build and run:

```sh
cargo build --release -p rvisor-image --example serve-contexts
target/release/examples/serve-contexts --store <dir> --listen <addr>
```

Once bound it prints `listening=<ip:port>` on stdout and serves against `<dir>` until killed.
It is not a production control-plane service and is expected to be replaced by whatever transport
and endpoint design issue #1366 settles on.
