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
| Binaries passed | 14 / 17 (82.4%) | 8 / 17 (47.1%) | 6 / 17 (35.3%) |
| Binaries failed / crashed / timed out | 0 / 0 / 3 | 4 / 0 / 5 | 9 / 0 / 2 |
| Binaries skipped / error | 0 / 0 | 0 / 0 | 0 / 0 |
| Subtests passed | 3628 / 4323 (83.9%) | 2804 / 4323 (64.9%) | 3693 / 4323 (85.4%) |
| Subtests failed / skipped / crashed | 0 / 258 / 3 | 81 / 81 / 5 | 115 / 165 / 2 |
| Subtests not run | 434 | 1352 | 348 |
| Of the subtests passing natively | 3628 / 3628 (100.0%) | 2765 / 3628 (76.2%) | 3565 / 3628 (98.3%) |
| Wall time | 37.23s | 39.26s | 35.68s |

## Breakdown by Tier

| Tier | native | runsc | rvisor |
|---|---|---|---|
| `single-thread` | 8/9 bins (1564/1737 sub) | 4/9 bins (1541/1737 sub) | 2/9 bins (1527/1737 sub) |
| `threaded` | 6/8 bins (2064/2586 sub) | 4/8 bins (1263/2586 sub) | 4/8 bins (2166/2586 sub) |

## Per-Binary Comparison

| Binary | Tier | native | runsc | rvisor |
|---|---|---|---|---|
| `socket_blocking_local_test` | `threaded` | `passed` (18/18) | `passed` (18/18) | `passed` (18/18) |
| `socket_capability_test` | `single-thread` | `passed` (1/2, 1 skip) | `passed` (2/2) | `failed` (0/2, 2 fail) |
| `socket_domain_test` | `single-thread` | `passed` (612/636, 24 skip) | `failed` (588/636, 24 fail) | `failed` (588/636, 24 fail) |
| `socket_ip_tcp_loopback_test` | `single-thread` | `passed` (306/318, 12 skip) | `failed` (294/318, 12 fail) | `failed` (294/318, 12 fail) |
| `socket_ip_udp_loopback_test` | `single-thread` | `passed` (536/552, 16 skip) | `failed` (524/552, 12 fail) | `failed` (524/552, 12 fail) |
| `socket_ipv4_udp_unbound_loopback_test` | `single-thread` | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) | `timed_out` (48/92, 1 fail) |
| `socket_ipv6_udp_unbound_loopback_test` | `single-thread` | `passed` (4/4) | `passed` (4/4) | `passed` (4/4) |
| `socket_netlink_route_test` | `single-thread` | `passed` (44/120, 76 skip) | `timed_out` (68/120, 3 fail) | `failed` (57/120, 54 fail) |
| `socket_netlink_uevent_test` | `single-thread` | `passed` (3/3) | `passed` (3/3) | `passed` (3/3) |
| `socket_non_stream_blocking_local_test` | `threaded` | `passed` (25/25) | `passed` (25/25) | `passed` (25/25) |
| `socket_test` | `single-thread` | `passed` (10/10) | `passed` (10/10) | `failed` (9/10, 1 fail) |
| `socket_unix_dgram_local_test` | `threaded` | `timed_out` (362/672, 1 fail) | `timed_out` (298/672, 25 fail) | `timed_out` (362/672, 1 fail) |
| `socket_unix_pair_test` | `threaded` | `passed` (824/949, 125 skip) | `timed_out` (165/949, 1 fail) | `failed` (849/949, 2 fail) |
| `socket_unix_seqpacket_local_test` | `threaded` | `passed` (348/348) | `passed` (348/348) | `passed` (348/348) |
| `socket_unix_stream_test` | `threaded` | `passed` (216/216) | `passed` (216/216) | `passed` (216/216) |
| `tcp_socket_test` | `threaded` | `timed_out` (107/194, 1 fail) | `timed_out` (36/194, 1 fail) | `failed` (188/194, 4 fail) |
| `udp_socket_test` | `threaded` | `passed` (164/164) | `failed` (157/164, 7 fail) | `failed` (160/164, 4 fail) |
