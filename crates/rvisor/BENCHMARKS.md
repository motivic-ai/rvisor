# `rvisor` CLI benchmarks

## `rvisor shell` keystroke echo round trip

### What it measures

`crates/rvisor/benches/shell_echo.rs`: one byte written to a pseudo-terminal master, carried by
`rvisor shell` (running on the slave in raw mode) to the in-process simulator's console over
`rvisor-console/1` on loopback, echoed by the simulated shell, and read back from the master.
3,000 round trips each, one byte in flight at a time, in one process and one run, beside two
baselines:

- `pty echo (no process)`: a pseudo-terminal in cooked mode echoing by itself, no process
  behind it (the kernel's pty cost alone).
- `sdk (no client)`: the same round trip through `rvisor_sdk::ConsoleSession` in the
  benchmark process, without the CLI and without a terminal (simulator + loopback TCP).

The difference between the last row and the middle one is the client: two pty hops, the
stdin thread's read and frame write, the main thread's frame read and stdout write.

### Command

```sh
cargo bench -p rvisor --bench shell_echo            # 3000 round trips
cargo bench -p rvisor --bench shell_echo -- 10000   # another count
```

### Run

- Commit `77b6b60` (branch `devex-shell`), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench`
  profile (optimised).
- x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under WSL2
  (Linux 6.18.58). Shared host, heavily loaded by other builds: load average 106 on 32 threads
  during the runs.
- 3 runs back to back.

```text
== run 1
pty echo (no process)  n=3000   p50=    20.2 us  p99=   215.9 us  max=  4288.9 us
sdk (no client)        n=3000   p50=    28.2 us  p99=   240.4 us  max=  8858.8 us
rvisor shell on a pty  n=3000   p50=   117.6 us  p99=  5476.3 us  max= 16586.5 us
== run 2
pty echo (no process)  n=3000   p50=    11.3 us  p99=   224.0 us  max= 10165.5 us
sdk (no client)        n=3000   p50=    26.8 us  p99=   819.0 us  max= 18009.1 us
rvisor shell on a pty  n=3000   p50=    61.4 us  p99=   329.1 us  max= 42078.7 us
== run 3
pty echo (no process)  n=3000   p50=     9.9 us  p99=   148.5 us  max= 24152.5 us
sdk (no client)        n=3000   p50=    25.7 us  p99=   123.8 us  max=  1318.1 us
rvisor shell on a pty  n=3000   p50=    66.1 us  p99=  3632.8 us  max= 20317.4 us
```

| row | p50 (3 runs) | p99 (3 runs) |
|---|---|---|
| pty echo (no process) | 9.9 – 20.2 us | 148.5 – 224.0 us |
| sdk (no client) | 25.7 – 28.2 us | 123.8 – 819.0 us |
| rvisor shell on a pty | 61.4 – 117.6 us | 329.1 – 5,476.3 us |

### What was decided

Nothing was compared: only one client design was built (a blocking thread per direction plus a
signal thread; no single poll loop), so this is a measurement of it, not a choice between
designs. What it shows: on loopback the client adds tens of microseconds at the median to a
keystroke's round trip, against the milliseconds of a network hop between two machines, so it
is not where a remote shell's echo latency will come from. The p99 spread (0.3 to 5.5 ms) is
as wide as the host's load makes it and decides nothing.

Not measured: a real guest behind the real API and worker (control's server side is not on
`main`), a second machine, macOS.
