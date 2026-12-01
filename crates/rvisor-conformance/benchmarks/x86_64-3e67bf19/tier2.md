# Conformance Pass Matrix (`native` | `runsc` | `rvisor`)

- **Binary version:** `v1`
- **Host:** `linux` `x86_64` (kernel `6.18.58.1-microsoft-standard-WSL2`), 32 CPU threads
- **`native`:** measured (platform=host)
- **`runsc`:** measured (platform=systrap, runsc version release-20261123.2)
- **`rvisor`:** measured (platform=systrap, warden-mode=direct, rvisor-warden v1)

## Summary

| Metric | native | runsc | rvisor |
|---|---|---|---|
| Runner / Status | platform=host | platform=systrap, runsc version release-20261123.2 | platform=systrap, warden-mode=direct, rvisor-warden v1 |
| Binaries passed | 4 / 7 (57.1%) | 4 / 7 (57.1%) | 4 / 7 (57.1%) |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 1 / 0 / 2 | 1 / 0 / 2 |
| Binaries skipped / error | 0 / 0 | 0 / 0 | 0 / 0 |
| Subtests passed | 171 / 277 (61.7%) | 231 / 277 (83.4%) | 226 / 277 (81.6%) |
| Subtests failed / skipped / crashed | 0 / 6 / 3 | 1 / 5 / 2 | 6 / 5 / 2 |
| Subtests not run | 97 | 38 | 38 |
| Of the subtests passing natively | 171 / 171 (100.0%) | 168 / 171 (98.2%) | 169 / 171 (98.8%) |
| Wall time | 25.03s | 25.03s | 25.03s |

## Breakdown by Tier

| Tier | native | runsc | rvisor |
|---|---|---|---|
| `threaded` | 4/7 bins (171/277 sub) | 4/7 bins (231/277 sub) | 4/7 bins (226/277 sub) |

## Per-Binary Comparison

| Binary | Tier | native | runsc | rvisor |
|---|---|---|---|---|
| `epoll_test` | `threaded` | `passed` (36/36) | `failed` (35/36, 1 fail) | `passed` (36/36) |
| `eventfd_test` | `threaded` | `passed` (9/11, 2 skip) | `passed` (8/11, 3 skip) | `passed` (8/11, 3 skip) |
| `futex_test` | `threaded` | `timed_out` (30/67, 1 fail) | `timed_out` (29/67, 1 fail) | `timed_out` (29/67, 1 fail) |
| `poll_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) |
| `ppoll_test` | `threaded` | `timed_out` (7/9, 1 fail) | `timed_out` (7/9, 1 fail) | `timed_out` (7/9, 1 fail) |
| `pty_test` | `threaded` | `timed_out` (61/126, 1 fail) | `passed` (124/126, 2 skip) | `failed` (118/126, 6 fail) |
| `tgkill_test` | `threaded` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) |
