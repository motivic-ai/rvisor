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
| Binaries passed | 9 / 11 (81.8%) | 8 / 11 (72.7%) | 6 / 11 (54.5%) |
| Binaries failed / crashed / timed out | 0 / 0 / 2 | 1 / 0 / 2 | 3 / 0 / 2 |
| Binaries skipped / error | 0 / 0 | 0 / 0 | 0 / 0 |
| Subtests passed | 369 / 521 (70.8%) | 396 / 521 (76.0%) | 364 / 521 (69.9%) |
| Subtests failed / skipped / crashed | 0 / 35 / 2 | 4 / 4 / 2 | 38 / 1 / 2 |
| Subtests not run | 115 | 115 | 116 |
| Of the subtests passing natively | 369 / 369 (100.0%) | 365 / 369 (98.9%) | 360 / 369 (97.6%) |
| Wall time | 25.05s | 25.11s | 25.08s |

## Breakdown by Tier

| Tier | native | runsc | rvisor |
|---|---|---|---|
| `single-thread` | 5/5 bins (95/108 sub) | 5/5 bins (106/108 sub) | 4/5 bins (96/108 sub) |
| `threaded` | 4/6 bins (274/413 sub) | 3/6 bins (290/413 sub) | 2/6 bins (268/413 sub) |

## Per-Binary Comparison

| Binary | Tier | native | runsc | rvisor |
|---|---|---|---|---|
| `dup_test` | `single-thread` | `passed` (10/11, 1 skip) | `passed` (11/11) | `passed` (11/11) |
| `exec_test` | `threaded` | `passed` (60/78, 18 skip) | `failed` (74/78, 4 fail) | `failed` (56/78, 21 fail) |
| `fork_test` | `threaded` | `passed` (25/26, 1 skip) | `passed` (26/26) | `failed` (21/26, 5 fail) |
| `mkdir_test` | `single-thread` | `passed` (7/7) | `passed` (7/7) | `passed` (7/7) |
| `open_test` | `threaded` | `passed` (41/41) | `passed` (41/41) | `passed` (41/41) |
| `pipe_test` | `threaded` | `timed_out` (82/160, 1 fail) | `timed_out` (82/160, 1 fail) | `timed_out` (82/160, 1 fail) |
| `read_test` | `single-thread` | `passed` (8/8) | `passed` (8/8) | `passed` (8/8) |
| `rename_test` | `threaded` | `passed` (41/44, 3 skip) | `passed` (43/44, 1 skip) | `passed` (44/44) |
| `stat_test` | `single-thread` | `passed` (47/59, 12 skip) | `passed` (57/59, 2 skip) | `failed` (47/59, 12 fail) |
| `unlink_test` | `single-thread` | `passed` (23/23) | `passed` (23/23) | `passed` (23/23) |
| `wait_test` | `threaded` | `timed_out` (25/64, 1 fail) | `timed_out` (24/64, 1 fail) | `timed_out` (24/64, 1 fail) |
