# `rvisor-common`

Lightweight, `#![forbid(unsafe_code)]`, zero-proc-macro shared leaf crate providing pure-Rust utilities across rvisor crates so `rvisor-protocol` stays strictly wire contracts.

Owned by the `control` swath; shared contract crate (changes go through `[contract]` PRs).

## Strict Leaf & Dependency Rules

- **Zero workspace crate dependencies:** `rvisor-common` MUST NOT depend on any other workspace crate (`rvisor-protocol`, `rvisor-kernel-*`, `rvisor-infra-*`, etc.). Every tier may depend on `rvisor-common` without introducing cycles.
- **No `unsafe`:** Keep `#![forbid(unsafe_code)]` at the crate root.
- **No proc-macros:** External dependencies are limited to lightweight, vetted, non-proc-macro crates (`crc32c`, `lexopt`, `serde` without derive, `serde_json`). Do not pull in `serde/derive`, `clap`, `tokio`, or other heavy/proc-macro crates.

## Module Layout

- `src/hex.rs`: Lowercase/uppercase hex encoding and fixed-size array decoding.
- `src/base64.rs`: Standard and URL-safe (no-padding) base64 encoders/decoders.
- `src/crc32c.rs`: Hardware-accelerated CRC32C checksum helpers (wrapping `crc32c`).
- `src/clock.rs`: Injectable `Clock` trait with `SystemClock` and deterministic `ManualClock` for tests.
- `src/bin.rs`: Bounds-checked little-endian binary reader and writer primitives.
- `src/fs.rs`: Crash-safe atomic file writes (temp-file + rename) and `--addr-file` writer helper.
- `src/json.rs`: Bounded RFC 8259 JSON parsing and ergonomic object accessors built on `serde_json`.
- `src/http1.rs`: Strict blocking HTTP/1.1 request/response framing, query string parsing, and percent-encoding.
- `src/id.rs`: Canonical `#2906` hyphenated opaque resource ID prefixes, 20-char lowercase Crockford base32 codec, strict parser/validator, and uniform `Idempotency-Key` validation.
- `src/cli.rs`: Uniform daemon CLI parsing helpers built on `lexopt` (`--flag=value`, `-V`/`--version`, `-h`/`--help`).

## Verification

```sh
cargo xtask test rvisor-common
cargo xtask check
```
