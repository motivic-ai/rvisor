# Network Swath Status & Architecture

**Crates owned:** `rvisor-kernel-net`, `rvisor-worker-switch`, `rvisor-infra-edge`
**Related cross-swath issues:** `#11` (`[to:storage]` `rvisor-ring`), `#12` (`[to:control]` worker/log/API/membership), `#13` (`[to:kernel]` table/frames/fs/snapshot)

## Current Status

| Package | Crate | Status | Notes |
|---|---|---|---|
| **T1** Stack evaluation | `rvisor-kernel-net` | In flight (`net-t1-eval`) | Empirical benchmark of `smoltcp 0.14`, Fuchsia `netstack3-core`, and a custom table-backed extent-buffered sharded TCP/IP stack against M6 kill criteria on 32-thread x86-64 Linux |
| **T3** `AF_UNIX` + cycle collector | `rvisor-kernel-net` | In flight (`net-t3-t4-unix-netlink`) | Stream/dgram/seqpacket, abstract/path/unbound, `SCM_RIGHTS`/`SCM_CREDENTIALS`, GC preserving blocked-`recvmsg` sockets, table-handle lock ordering |
| **T4** Route netlink & interfaces | `rvisor-kernel-net` | In flight (`net-t3-t4-unix-netlink`) | `lo`/`eth0` table, SandboxId->IPv6 derivation, `NETLINK_ROUTE` (`RTM_GETLINK`/`ADDR`/`ROUTE`), Rule 6 `sockopt/` build-time codegen |
| **T5 / T6 / L4** Virtual NIC & worker switch | `rvisor-worker-switch` | In flight (`net-t6-switch`) | Virtual NIC frame protocol (64 KiB GSO, publishable `consumer_idx`), local fast-path + UDP tunnels, inner GSO/GRO, tenant isolation, egress validation & DNS/SNI policy, move cutover, `run_cli` entrypoint for `rvisor-worker --personality switch` |
| **T7 / T10 / L10** Stateless edge & port blocks | `rvisor-infra-edge` | In flight (`net-t7-t10-edge`) | Stateless L3/L4 ingress & egress-return router, ICMP error quoting, non-first-fragment drop on shared egress, port-block allocator + 3-strategy benchmark, shared-IPv4 SNI TCP proxy with PROXY v2 & bounded drain, resumable exec/PTY router, cross-region hairpin relay |
| **T9** TLS 1.3 warden/worker split | `rvisor-kernel-net` | In flight (`net-t9-tls-eval`) | Empirical verification of `rustls 0.23` secret extraction & `KeyUpdate` vs minimal RFC 8446 server handshake + serializable TLS 1.3 record layer + rate-limited remote worker signer |
| **T2 / T8** Core TCP/IP stack, NAT, snapshots | `rvisor-kernel-net` | Queued (Wave 2, after T1) | Full TCP (SACK, TS/PAWS, WSCALE, CUBIC, RACK/loss recovery), UDP, ICMPv4/v6, egress port-block NAT, durable vs transient snapshots, clone resets + epoll epoch wake, gVisor packet-level TCP conformance suite |

## What Other Swaths Can Rely On

### Addressing Conventions
- **Private sandbox IPv6 (bijective, zero allocation, stable across moves, changes on clone):**
  - 128-bit address = configurable `/48` private prefix + 16-bit `shard` + 64-bit `sequence` (from the 80-bit `JobId`).
  - Default private prefix: `fd72:7673:0000::/48` (configurable per deployment).
- **Warden control endpoint IPv6 (exec/PTY, isolated from guest filters and other sandboxes):**
  - Separate `/48` control prefix (default `fd72:7673:0001::/48`) + same 80-bit `JobId`.
  - Routed exclusively from authenticated edges; dropped by switches if originated by any sandbox.
- **Local IPv4 inside each sandbox:**
  - Fixed local IPv4 address (`100.64.0.2/32`, configurable) translated beside the sandbox onto its assigned egress port block(s) for internet-bound IPv4 flows.
  - Inbound flows accepted on a dedicated public address reply from that address directly (never translated through an egress block).

### Cross-Swath Alignments Confirmed
- **Storage (`#11`, `rvisor-ring`):** Aligned on 64 KiB+ variable-length frames, wire version N/N-1, `consumer_idx`/`producer_idx`, standby attach without mutating indices until commit, `drain_unconsumed_from(consumer_idx)`, `eventfd` wake doorbell, and 100% safe wrapper API so `rvisor-kernel-net` and `rvisor-worker-switch` stay `#![forbid(unsafe_code)]`.
- **Control (`#12`, `worker`/`log`/`membership`):** Aligned on `rvisor_worker_switch::run_cli` for `--personality switch`, worker-authoritative registration + state export/import + rate-limited TLS remote signer, `rvisor-infra-log` location lookup + `egress_block_used` exit flag, and `rvisor-infra-membership` worker departure feed.
- **Kernel (`#13`, `table`/`frames`/`task`/`fs`/`snapshot`):** Aligned on per-file-kind ops table, `SCM_RIGHTS` GC hooks preserving blocked `recvmsg` pins, deferred epoll/async wakes + clone `sandbox_epoch` eager TCP reset, 4 KiB extent-backed socket buffers, and `Durable` vs `Transient` snapshot hooks.

### Trust Boundaries & Security Invariants
- **Worker-authoritative switch registration:** Only `rvisor-worker` registers sandbox identity, `network_id`, egress port blocks, dedicated ingress IPs, egress policy, and lease deadlines with `rvisor-worker-switch`. Wardens supply nothing the switch trusts.
- **Tenant isolation:** Source switch drops cross-network packets silently (no ICMP existence oracle); destination switch re-checks tunnel header `network_id`.
- **Egress spoofing prevention:** Switch drops any outbound public IPv4 packet whose `(src_ip, src_port / icmp_id)` falls outside the sandbox's worker-registered egress blocks (or dedicated ingress IP).
- **TLS key & secret separation:** Certificate private keys remain inside `rvisor-worker` (cached from `rvisor-infra-api`) behind a dedicated per-sandbox rate-limited signing queue. Session traffic secrets live inside the warden's serializable TLS 1.3 record layer, travel **only** in transient manifests (live moves / blue-green upgrades), and are stripped/zeroed in durable manifests.
- **Zero double-processed packets on move/upgrade:** Warden parks its RX ring at a batch boundary with its `consumer_idx` published; source switch drains from that index and forwards stragglers while replying `Moved`; target switch buffers until attach.

### Entrypoints for Gate G1 / Local Stack
- `rvisor-worker-switch` exposes `pub fn run_cli(args: &[String]) -> Result<(), String>` for `rvisor-worker --personality switch` in the single static worker bundle.
- `rvisor-infra-edge` exposes `pub fn run_cli(args: &[String]) -> Result<(), String>` for local and regional edge runs.
- Neither daemon requires root, host network namespaces, or veth devices; all local integration tests bind ephemeral `127.0.0.1:0` ports and unique temporary directories.

## Decisions & Measurements

*(Updated as Wave 1 empirical evaluations T1, T9, T10, and Wave 1/2 benchmarks complete.)*
