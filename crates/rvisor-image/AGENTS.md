# `rvisor-image`

OCI / `docker save` image ingest, `RVIM` format and reader, Dockerfile build plans and step
executor, and build-context upload ingestion.

## Interim `serve-contexts` HTTP process

`rvisor-image serve-contexts --store <dir> --listen <addr>` (implemented in
`src/context_server.rs` over `rvisor_image::context_upload`) is an **interim** single-process
blocking HTTP/1.1 server built to benchmark build-context upload transports (streamed tar vs.
per-file digest upload) for issue #1581 against a real `LocalDirStore`.

It is not a production control-plane service and is expected to be replaced by whatever transport
and endpoint design issue #1366 settles on.
