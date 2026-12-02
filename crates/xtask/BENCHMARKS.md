# xtask measurements

## Static musl `busybox` fixture (M2 first acceptance)

`cargo xtask fixtures` installs `target/fixtures/{aarch64,x86_64}-linux-musl/busybox`, the binary the
kernel swath's M2 acceptance boots (`sh -c 'sleep 1; echo ok'`).

### Decision

Download Alpine's prebuilt `busybox-static` rather than build busybox from source.

- Source: Alpine v3.21's `busybox-static-1.37.0-r15.apk`, unmodified, fetched first from the
  pre-release `fixtures-busybox-1.37.0-r15` of this repository
  (`https://github.com/motivic-ai/rvisor/releases/download/fixtures-busybox-1.37.0-r15/<arch>-busybox-static-1.37.0-r15.apk`)
  and, if that fails, from Alpine
  (`https://dl-cdn.alpinelinux.org/alpine/v3.21/main/<arch>/busybox-static-1.37.0-r15.apk`). The
  pre-release also holds the BusyBox 1.37.0 source, Alpine's recipe and patches at the commit the
  packages name, and the licence.
- Why two sources: this record first pinned `-r14` on Alpine alone, reasoning that v3.21 was past its
  end of life (2026-11-01) and so the URL would stay put. That was wrong. Alpine deletes a superseded
  revision, and it rebuilt the package as `-r15` on 2026-12-01; `-r14` then returned 404 and the
  fixtures step failed on every runner without a cached copy (#2405, #2407).
- The sizes and times below were measured with `-r14` at commit `961d658`; `-r15` is 640,197 bytes
  (x86_64) and 661,748 bytes (aarch64).
- Each apk is pinned by sha256 in `crates/xtask/src/main.rs`; a source whose bytes do not match is
  passed over and its download deleted, and the command fails when no source yields the pinned bytes.
  An attempt at a source is cut off at one minute (`curl --max-time 60`) and a source gets at most
  two attempts, so a source that hangs leaves the other time within CI's fixtures step. The
  verified apk is cached in `target/fixtures/downloads/`, so later runs need no network and write
  nothing there (a cache seeded read-only works). A cached file that does not match is removed and
  replaced under a lock file beside it, with the check that decides the removal made under the
  lock, so two runs sharing the cache cannot remove each other's download. `bin/busybox.static` is
  extracted with `tar` (no root, no `apk`), checked to be a little-endian ELF64 of the right
  `e_machine` with no `PT_INTERP` and no `PT_DYNAMIC`, then renamed into place.
- Both binaries are `ET_EXEC` (non-PIE), fully static against musl.
- Building from source needs a musl C toolchain with Linux headers for each arch. Ubuntu's
  `musl-tools` has no kernel headers (the build stops at `linux/kd.h`) and there is no packaged
  aarch64 musl cross compiler, so a source build would mean fetching and pinning a toolchain per arch
  as well. The download is one command per arch, about 0.65 MB, and under a second.

| | Alpine `busybox-static` (chosen) | busybox 1.37.0 source, `musl-gcc` |
|---|---|---|
| download | 639,939 B (x86_64) + 661,558 B (aarch64) | 2,565,764 B tarball + a toolchain per arch |
| cold time, both arches | 0.47–0.56 s | x86_64 only: 2.07 s download + 16.51 s `make -j32` |
| cached time | 0.12–0.19 s for the whole `fixtures` command | not measured |
| aarch64 on an x86-64 host | same download | no toolchain on this host; not measured |

The source-build column was measured by hand (`make defconfig`, `CONFIG_STATIC=y`, `CONFIG_TC` off,
`CC="musl-gcc -idirafter <linux headers shim>"`) and is not committed code, so it is a claim, not a
settled number. The decision rests on simplicity, not on that column.

### Measurement

- Commit: `961d658`. `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo xtask` dev profile (the work is
  `curl`, `sha256sum` and `tar`). GNU tar 1.35, curl 8.5.0.
- Machine: AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78.5 GiB RAM, Linux 6.18.58.1 x86_64 under
  WSL2, shared with other agents. Download times depend on the network to `dl-cdn.alpinelinux.org`.
- Command, run three times back to back:

```sh
rm -rf target/fixtures; time cargo xtask fixtures --arch all                  # cold, everything
rm -rf target/fixtures/downloads target/fixtures/*/busybox
time cargo xtask fixtures --arch all                                          # cold, busybox only
time cargo xtask fixtures --arch all                                          # cached
time unshare -rn cargo xtask fixtures --arch all                              # cached, no network
```

Raw output:

```
run 1 cold (clean target/fixtures): 1.33 s
run 1 cold busybox only (spinloops cached): 0.56 s
run 1 cached: 0.19 s
run 1 offline cached (unshare -rn): 0.17 s
run 2 cold (clean target/fixtures): 0.97 s
run 2 cold busybox only (spinloops cached): 0.49 s
run 2 cached: 0.18 s
run 2 offline cached (unshare -rn): 0.17 s
run 3 cold (clean target/fixtures): 1.08 s
run 3 cold busybox only (spinloops cached): 0.47 s
run 3 cached: 0.14 s
run 3 offline cached (unshare -rn): 0.12 s
```

Resulting files (sha256):

```
6fd7ea97062beb51fa785ba858f823e1dfe4daf6bfa91ff4d5359b1061988c69  downloads/aarch64-busybox-static-1.37.0-r14.apk
feef45f02f31ee30b6b47eed9b643a0f99e63a21a08a90e7c680066a712405bd  downloads/x86_64-busybox-static-1.37.0-r14.apk
e383c8bc25a1137b8ee88718cc6df1f1e84c54521d6045fc837385995dcdf031  aarch64-linux-musl/busybox (1,115,944 B)
2571bdcaa3bc1bcc0b5d01c71d1c3b9ed21981f6bf1e98c458a86551cbd4545c  x86_64-linux-musl/busybox (1,034,152 B)
```

Not run here: the arm64 binary was verified statically (ELF headers) but not executed; CI runs it on
`ubuntu-24.04-arm`. macOS hosts (bsdtar, `shasum`) are not verified.

## Ubuntu 24.04 base root filesystem fixture (`fixtures --ubuntu`)

`cargo xtask fixtures --ubuntu [--arch arm64|x86_64|all]` installs, per architecture, in
`target/fixtures/{aarch64,x86_64}-linux-gnu/`:

- `ubuntu-base.tar.gz`, the pinned upstream tarball. This is the fixture: it carries root ownership,
  setuid and setgid bits and every mode.
- `ubuntu-rootfs/`, that tarball unpacked without root, with `ubuntu-rootfs.dropped` (what the tree
  does not carry) and `ubuntu-rootfs.sha256` (the digest of the tarball it came from).

It is opt-in: without `--ubuntu` nothing is downloaded or unpacked.

### Decision

Canonical's `ubuntu-base` tarball from `cdimage.ubuntu.com`, release 24.04.5.

- Source: `https://cdimage.ubuntu.com/ubuntu-base/releases/24.04/release/ubuntu-base-24.04.5-base-{amd64,arm64}.tar.gz`.
  One HTTPS GET per architecture, no registry token and no pull limit. The digests in
  `crates/xtask/src/main.rs` are the ones in that directory's `SHA256SUMS` (which Canonical signs in
  `SHA256SUMS.gpg`; the signature was not checked here).
- 24.04.5 is the last point release Canonical plans for 24.04, so a later release is unlikely to displace it. On 2026-11-29 the
  directory lists 24.04.3, 24.04.4 and 24.04.5 and no longer lists 24.04, 24.04.1 or 24.04.2 (the
  22.04 directory still lists all six of its releases), which is why the pin is not on an earlier
  one.
- cdimage drops old point releases, so this URL can go away too. When it does, a machine without the
  tarball cached fails at the download, before anything is unpacked: curl prints
  `curl: (22) The requested URL returned error: 404` and the command ends with
  ``error: `download https://cdimage.ubuntu.com/.../ubuntu-base-24.04.5-base-amd64.tar.gz` failed (exit status: 22)``
  (the same error a removed point release gives today, for example 24.04.1). A machine that has
  the tarball keeps working: it is checked against the pinned digest on every run and never
  downloaded again. That is also the offline path: copy the file, from any source, to
  `target/fixtures/<arch>-linux-gnu/ubuntu-base.tar.gz` and the digest decides whether it is used.
  Moving the pin is two digests and the file name in `fetch_ubuntu`.
- Not chosen, an OCI layer pulled by digest (`docker.io/library/ubuntu`): content-addressed, but it
  needs a token exchange and anonymous pulls are limited per address, which CI runners share.
  `rvisor-image pull ubuntu:24.04` (storage) covers the registry path where a test wants it.
- Not chosen, Canonical's OCI root tarballs (`partner-images.canonical.com/oci/noble/<serial>/`): the
  directory keeps a few weeks of serials (the oldest on 2026-11-29 is `20261104`), so a pinned URL
  does not last.
- Not chosen, `docker export`: needs a docker daemon, and the bytes depend on the image tag of the
  day unless pinned by digest, which is the OCI case above.

Unpacking is done by `crates/xtask/src/untar.rs` (about 230 lines, no dependency; `gzip -dc` does
the decompression) and not by the host's `tar`:

- It creates a file only inside a directory it created itself, with `create_dir` and `O_EXCL`, so a
  member cannot land outside the tree through `..`, an absolute name, or a symbolic link unpacked
  earlier; such an archive is refused. Symbolic links are stored as they are (20 of the 197 in the
  amd64 tarball are absolute, for example `etc/alternatives/awk -> /usr/bin/mawk`) and are never
  followed.
- The result does not depend on the host's `tar` or on the caller's umask. GNU tar 1.35 run as a
  user with `-p --no-same-owner` keeps the setuid bit, which leaves `su`, `mount`, `passwd` and
  others setuid to whoever unpacked them; this unpacker clears setuid and setgid.
- What an unprivileged unpack cannot reproduce is listed, not silently lost: owners other than
  `0:0`, cleared mode bits, extended attributes, device nodes and fifos (skipped). For this tarball
  that is 26 lines, the same for both architectures: 12 owners (group `shadow`, `utmp`, `staff`,
  `mail`, user `_apt`), 12 setuid or setgid files and 2 setgid directories. The archive has no device
  nodes, no fifos and no extended attributes. Every file in the tree is owned by the user who ran
  the command.
- The tree is unpacked beside its destination and renamed into place; a tree whose recorded digest
  is not the pinned one is replaced. A run that finds the tree already current after its own unpack
  (another run installed it meanwhile) discards its copy. A run killed mid-unpack leaves its
  `.ubuntu-rootfs.tmp-<pid>-<n>` directory beside the tree; nothing removes it, delete it by hand.

Checked against GNU tar on this host, for both tarballs: `tar -xpzf <tarball> --no-same-owner` into
an empty directory, then `diff -r --no-dereference` against `ubuntu-rootfs/` reports no difference,
and a listing of every entry's type, mode, size, link target and whole-second modification time
(`find -printf '%p %y %m %s %l %T@'`, modification times of symbolic links left out) differs in
exactly the 14 entries whose setuid or setgid bit was cleared. Sub-second modification times and the
modification times of symbolic links are not kept.

Storage's importer reads the same tarballs (its draft PR #392 at `edda4a2`, release build):
`rvisor-image import <tarball> --format rootfs --blob-dir <dir> -- /bin/bash` exits 0 for both;
amd64 gives 3,415 inodes and 169 data blobs, arm64 3,412 inodes and 744 data blobs, and
`rvisor-image ls` shows `/usr/bin/su` as `104755 0 0` and `/etc/shadow` as `100640 0 42`.

### Sizes

| | amd64 | arm64 |
|---|---|---|
| `ubuntu-base.tar.gz` | 30,028,293 B | 29,936,675 B |
| sha256 | `e77b6f10…47a0c86` | `a91d5a93…5914f2` |
| tar members | 3,416 (2,561 files, 656 directories, 197 symbolic links, 2 hard links) | 3,413 (2,562, 655, 194, 2) |
| `ubuntu-rootfs/` apparent size | 78,158,870 B | 100,787,686 B |
| `ubuntu-rootfs/` on disk (`du -sm`, ext4) | 84 MiB | 106 MiB |

### Measurement

- Commit: `93c4c4a`. `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo xtask` dev profile. curl 8.5.0,
  gzip 1.12.
- Machine: x86-64, 16 cores / 32 threads, ~78 GiB RAM, Linux 6.18.58.1 under WSL2, ext4. Shared with
  other agents' builds: the load average was 95 to 100 during these runs, so these are upper bounds
  for a busy host, and the spread is wide. Download times depend on the network to
  `cdimage.ubuntu.com`.
- Commands, run three times back to back with `target/debug/xtask` already built:

```sh
rm -rf target/fixtures/aarch64-linux-gnu target/fixtures/x86_64-linux-gnu
time cargo xtask fixtures --arch all --ubuntu                # cold: download + unpack, both arches
rm -rf target/fixtures/aarch64-linux-gnu/ubuntu-rootfs target/fixtures/x86_64-linux-gnu/ubuntu-rootfs
time cargo xtask fixtures --arch all --ubuntu                # unpack only, tarballs kept
time cargo xtask fixtures --arch all --ubuntu                # cached
time unshare -rn cargo xtask fixtures --arch all --ubuntu    # cached, no network
time cargo xtask fixtures --arch all                         # cached, without --ubuntu
```

Raw output (all exit 0):

```
run 1 cold (download + unpack, both arches): 15.62 s
run 1 unpack only (tarballs kept): 6.99 s
run 1 cached: 0.32 s
run 1 cached, no network (unshare -rn): 0.35 s
run 1 cached, without --ubuntu: 0.23 s
run 2 cold (download + unpack, both arches): 25.30 s
run 2 unpack only (tarballs kept): 8.98 s
run 2 cached: 0.20 s
run 2 cached, no network (unshare -rn): 0.25 s
run 2 cached, without --ubuntu: 0.21 s
run 3 cold (download + unpack, both arches): 13.58 s
run 3 unpack only (tarballs kept): 4.81 s
run 3 cached: 0.33 s
run 3 cached, no network (unshare -rn): 0.29 s
run 3 cached, without --ubuntu: 0.24 s
```

| both architectures, 60 MB | min–max of 3 |
|---|---|
| cold (download + unpack) | 13.58–25.30 s |
| unpack only | 4.81–8.98 s |
| cached (hashes both tarballs, reads both stamps) | 0.20–0.33 s |
| cached, no network | 0.25–0.35 s |
| without `--ubuntu` | 0.21–0.24 s |

For scale, measured once each on the same host before the commit (not part of the committed
command, so a note and not a settled number): `gzip -dc` of both tarballs to `/dev/null` took 2.25,
5.27 and 3.62 s, and GNU tar extracting both took 5.04 s. The unpacker is within the noise of GNU
tar here; nothing was decided on speed.

Also checked at this commit: a stamp that does not match replaces the tree (a marker file planted in
the old tree is gone afterwards); a corrupted tarball with no network fails with curl's error, exit
1, and leaves no temporary file; with network it is downloaded again and the digest matches.

### The tree runs

On the same host, from `target/fixtures/x86_64-linux-gnu/ubuntu-rootfs`, each printing
`PRETTY_NAME="Ubuntu 24.04.5 LTS"`, `GNU bash, version 5.2.21(1)-release (x86_64-pc-linux-gnu)` and
uid `0`, exit 0:

```sh
unshare -Ur chroot target/fixtures/x86_64-linux-gnu/ubuntu-rootfs \
  /bin/bash -c 'head -1 /etc/os-release; bash --version | head -1; id -u'

# OCI bundle whose config.json has "root": {"path": "<the tree>", "readonly": true} and the same args
runsc --root="$PWD/state" --platform=systrap --rootless --ignore-cgroups --network=none \
  run --bundle "$PWD/bundle" <id>
```

`runsc` is `release-20261123.2`. It needs absolute `--root` and `--bundle` paths: with relative ones
the same command fails with "the sandbox exited before the container started".

Not run here: the arm64 tree was unpacked and compared with GNU tar on this x86-64 host but nothing
in it was executed; CI runs its `bash` under `sudo chroot` on `ubuntu-24.04-arm`. macOS hosts (case-insensitive file systems, BSD `gzip`) are not verified.
`rvisor-warden --rootfs` on this tree is not run here (kernel PR #299 is open).

## Scheduler hook chain scaling benchmark (`cargo xtask bench hooks`, Step 16)

`cargo xtask bench hooks [args...]` (wired in PR #998, commit `0e160d84`) delegates directly to
`cargo bench -p rvisor-infra-scheduler --bench hook_chain [-- args...]`, running the committed
`--release` / `bench` profile benchmark in `crates/rvisor-infra-scheduler/benches/hook_chain.rs`.

### Decision

Keep `cargo xtask bench hooks` as a direct wrapper around `cargo bench -p rvisor-infra-scheduler --bench hook_chain`
with no extra harness layer, and track the 3-trial baseline below for regression comparison. No scheduler
implementation change was decided from this run; this records the reproducible baseline through the
`cargo xtask` entrypoint.

### Measurement

- Commit: `7582ab67b` (`rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`).
- Build profile: `xtask` (`dev` profile) invoking `cargo bench -p rvisor-infra-scheduler --bench hook_chain`
  (`bench` profile, `[optimized]`).
- Machine: AMD Ryzen 9 9950X3D (16 cores / 32 threads), ~78 GiB RAM, Linux 6.18.58.1 x86_64 under
  WSL2 (load average `0.91 1.82 2.73` at start).
- Command, run three times back to back:

```sh
for i in 1 2 3; do echo "=== TRIAL $i ==="; cargo xtask bench hooks; done
```

#### 3-trial min–max spread

**[1] Native `HookChain` evaluation scaling (ns/op, batched 2000 ops/sample)**

| `N` | Fallthrough p50 | Fallthrough p99 | EarlyMatch p50 | EarlyMatch p99 | Marginal / hook |
|---:|---:|---:|---:|---:|---:|
| 0 | 16.4–17.1 ns | 16.6–27.8 ns | 16.4–17.0 ns | 21.1–25.6 ns | 0.00 ns/hk |
| 1 | 17.7–18.4 ns | 22.6–26.5 ns | 18.2–18.7 ns | 23.7–28.8 ns | 1.26–1.37 ns/hk |
| 2 | 18.6–19.1 ns | 23.4–24.2 ns | 18.2–18.7 ns | 23.1–24.0 ns | 0.99–1.11 ns/hk |
| 4 | 20.1–20.6 ns | 25.3–25.6 ns | 18.2–18.7 ns | 22.9–23.9 ns | 0.88–0.92 ns/hk |
| 8 | 22.9–23.5 ns | 27.8–28.8 ns | 18.3–18.8 ns | 23.3–27.2 ns | 0.81–0.82 ns/hk |
| 16 | 29.2–29.5 ns | 34.2–39.0 ns | 18.3–18.8 ns | 18.6–25.4 ns | 0.78–0.80 ns/hk |
| 32 | 41.4–41.8 ns | 50.3–57.6 ns | 18.6–18.9 ns | 19.0–24.2 ns | 0.77–0.78 ns/hk |

**[2] Wasmtime `WasmHook` chain evaluation scaling (Fuel ON, ns/op, batched 500 ops/sample)**

| `N` | Fallthrough p50 | Fallthrough p99 | EarlyMatch p50 | EarlyMatch p99 | Marginal / hook |
|---:|---:|---:|---:|---:|---:|
| 0 | 16.8–17.2 ns | 16.9–17.3 ns | 16.8–17.2 ns | 16.8–17.2 ns | 0.00 ns/hk |
| 1 | 34.9–36.4 ns | 35.1–58.0 ns | 55.1–56.3 ns | 56.5–78.3 ns | 18.11–19.58 ns/hk |
| 2 | 53.5–56.3 ns | 53.8–76.9 ns | 55.9–56.4 ns | 56.6–112.2 ns | 18.34–19.74 ns/hk |
| 4 | 95.3–95.4 ns | 118.0–122.2 ns | 55.8–56.5 ns | 78.2–82.1 ns | 19.56–19.64 ns/hk |
| 8 | 207.2–220.3 ns | 234.7–236.5 ns | 56.0–56.7 ns | 56.1–81.2 ns | 23.79–25.40 ns/hk |

**[3] Declarative whole-chain CAS swap & concurrent reader scaling**

| Metric | 3-trial min–max |
|---|---|
| CAS whole-chain swap (4 hooks + SHA-256 hash) p50 | 322.7–326.8 ns |
| CAS whole-chain swap (4 hooks + SHA-256 hash) p99 | 437.9–574.4 ns |
| CAS whole-chain swap throughput | 3,059,788–3,098,757 swaps/s |
| Concurrent readers = 1 (4 native hooks + 96–97 live swaps) | 50.35–51.49 M evals/s |
| Concurrent readers = 2 (4 native hooks + 96 live swaps) | 18.83–21.62 M evals/s |
| Concurrent readers = 4 (4 native hooks + 94–96 live swaps) | 13.24–17.14 M evals/s |
| Concurrent readers = 8 (4 native hooks + 94–95 live swaps) | 8.54–9.67 M evals/s |

#### Raw output (all 3 trials exited 0)

```text
=== TRIAL 1 ===
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.5 ns |     22.1 ns |     16.5 ns |     21.1 ns |      0.00 ns/hk
     1 |     17.8 ns |     23.8 ns |     18.2 ns |     28.8 ns |      1.32 ns/hk
     2 |     18.6 ns |     23.8 ns |     18.3 ns |     23.1 ns |      1.05 ns/hk
     4 |     20.1 ns |     25.4 ns |     18.2 ns |     22.9 ns |      0.89 ns/hk
     8 |     23.0 ns |     28.4 ns |     18.4 ns |     24.1 ns |      0.82 ns/hk
    16 |     29.3 ns |     36.1 ns |     18.4 ns |     23.1 ns |      0.80 ns/hk
    32 |     41.4 ns |     50.3 ns |     18.6 ns |     23.3 ns |      0.78 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.9 ns |     16.9 ns |     16.9 ns |     16.9 ns |      0.00 ns/hk
     1 |     36.4 ns |     58.0 ns |     55.5 ns |     71.0 ns |     19.58 ns/hk
     2 |     56.3 ns |     76.9 ns |     56.1 ns |    112.2 ns |     19.74 ns/hk
     4 |     95.4 ns |    118.9 ns |     55.8 ns |     81.9 ns |     19.64 ns/hk
     8 |    207.2 ns |    236.5 ns |     56.1 ns |     81.2 ns |     23.79 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  325.8 ns | p99=  574.4 ns |   3069274 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 97):  50.92 M evals/s (10200576 ops in 200.3 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  18.83 M evals/s (3769856 ops in 200.2 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 95):  14.87 M evals/s (2982912 ops in 200.5 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 95):   8.54 M evals/s (1718784 ops in 201.2 ms)

=== TRIAL 2 ===
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.4 ns |     16.6 ns |     16.4 ns |     21.4 ns |      0.00 ns/hk
     1 |     17.7 ns |     22.6 ns |     18.2 ns |     23.7 ns |      1.37 ns/hk
     2 |     18.6 ns |     23.4 ns |     18.2 ns |     23.1 ns |      1.11 ns/hk
     4 |     20.1 ns |     25.3 ns |     18.2 ns |     22.9 ns |      0.92 ns/hk
     8 |     22.9 ns |     27.8 ns |     18.3 ns |     23.3 ns |      0.82 ns/hk
    16 |     29.2 ns |     34.2 ns |     18.3 ns |     18.6 ns |      0.80 ns/hk
    32 |     41.4 ns |     57.6 ns |     18.6 ns |     24.2 ns |      0.78 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     16.8 ns |     16.9 ns |     16.8 ns |     16.8 ns |      0.00 ns/hk
     1 |     34.9 ns |     35.1 ns |     55.1 ns |     78.3 ns |     18.11 ns/hk
     2 |     53.5 ns |     53.8 ns |     55.9 ns |     78.3 ns |     18.34 ns/hk
     4 |     95.3 ns |    122.2 ns |     56.0 ns |     82.1 ns |     19.63 ns/hk
     8 |    208.0 ns |    234.9 ns |     56.0 ns |     56.1 ns |     23.90 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  326.8 ns | p99=  437.9 ns |   3059788 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 96):  51.49 M evals/s (10309120 ops in 200.2 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  21.62 M evals/s (4329984 ops in 200.3 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 94):  13.24 M evals/s (2654208 ops in 200.5 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 94):   8.63 M evals/s (1733888 ops in 201.0 ms)

=== TRIAL 3 ===
=== rvisor-infra-scheduler Netfilter HookChain release benchmark (#687 Sec 5) ===

[1] Native HookChain Evaluation Scaling (ns/op, batched 2000 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     17.1 ns |     27.8 ns |     17.0 ns |     25.6 ns |      0.00 ns/hk
     1 |     18.4 ns |     26.5 ns |     18.7 ns |     25.2 ns |      1.26 ns/hk
     2 |     19.1 ns |     24.2 ns |     18.7 ns |     24.0 ns |      0.99 ns/hk
     4 |     20.6 ns |     25.6 ns |     18.7 ns |     23.9 ns |      0.88 ns/hk
     8 |     23.5 ns |     28.8 ns |     18.8 ns |     27.2 ns |      0.81 ns/hk
    16 |     29.5 ns |     39.0 ns |     18.8 ns |     25.4 ns |      0.78 ns/hk
    32 |     41.8 ns |     53.0 ns |     18.9 ns |     19.0 ns |      0.77 ns/hk

[2] Wasmtime WasmHook Chain Evaluation Scaling (Fuel ON, ns/op, batched 500 ops/sample)
     N |  Fallthrough p50 | p99 |   EarlyMatch p50 | p99 |  Marginal/hook
     0 |     17.2 ns |     17.3 ns |     17.2 ns |     17.2 ns |      0.00 ns/hk
     1 |     36.1 ns |     36.2 ns |     56.3 ns |     56.5 ns |     18.95 ns/hk
     2 |     54.3 ns |     54.4 ns |     56.4 ns |     56.6 ns |     18.54 ns/hk
     4 |     95.4 ns |    118.0 ns |     56.5 ns |     78.2 ns |     19.56 ns/hk
     8 |    220.3 ns |    234.7 ns |     56.7 ns |     56.9 ns |     25.40 ns/hk

[3] Declarative Whole-Chain CAS Swap & Concurrent Reader Scaling
  CAS whole-chain swap (4 hooks + SHA-256 hash): p50=  322.7 ns | p99=  438.7 ns |   3098757 swaps/s
  Concurrent readers=1 (4 native hooks + live swaps= 96):  50.35 M evals/s (10081280 ops in 200.2 ms)
  Concurrent readers=2 (4 native hooks + live swaps= 96):  20.22 M evals/s (4050944 ops in 200.3 ms)
  Concurrent readers=4 (4 native hooks + live swaps= 96):  17.14 M evals/s (3435776 ops in 200.4 ms)
  Concurrent readers=8 (4 native hooks + live swaps= 95):   9.67 M evals/s (1942272 ops in 200.8 ms)
```

Not run here: arm64 Linux and bare-metal Linux (without WSL2 virtualization) were not measured on this host.

## Vivid x86-64 guest kernel and root filesystem fixture (`fixtures --vivid`, 2026-12-01)

What it is: Linux 6.1.193 built from `allnoconfig` plus `fixtures/vivid/x86_64.config` (`vmlinux`, `bzImage`), and a 64 MiB ext4 root filesystem written without root privileges (`mke2fs -d`) from the pinned static busybox, under `target/fixtures/x86_64-vivid/`. The 6.1 series is the one the Firecracker reference in #1353 was measured on (#1388).

Why this is recorded: how long the builder takes decides whether it can run inside an ordinary test step. Nothing else is decided from these numbers.

- Commit: the one that adds this revision of the record (its parent is `ad913c44`). `xtask` dev profile; the kernel build is `make -j96`.
- Toolchain: `rustc 1.100.0`, `gcc 13.3.0`, GNU ld 2.42, `mke2fs` and `debugfs` 1.47.0.
- Machine: x86-64 cloud VM, Intel Xeon 6975P-C, 96 cores online, ~743 GiB RAM, Ubuntu 24.04.5, Linux 7.0. Shared host: load average 5.81 before the first cold run, 15.14 before the second, and 21.60 before the warm run.

```sh
rm -rf target/fixtures/downloads/linux-6.1.193.tar.xz target/fixtures/build/linux-6.1.193 \
       target/fixtures/build/x86_64-vivid-kernel* target/fixtures/x86_64-vivid
/usr/bin/time -p cargo xtask fixtures --vivid --arch x86_64    # cold: download, extract, configure, build, mke2fs
/usr/bin/time -p cargo xtask fixtures --vivid --arch x86_64    # warm: stamp and artifact digests verified
```

```text
cold 1: real 21.06  user 253.69  sys 57.12   (exit 0)
cold 2: real 22.55  user 253.92  sys 57.34   (exit 0)
warm:   real 0.15   user 0.10    sys 0.04    (exit 0)
```

Both cold builds gave the same artifacts: `vmlinux` `4153ee05...9ddc` (18,724,856 bytes), `bzImage` `359d7cf0...f5f6` (2,950,144 bytes), `kernel.config` `8961af5f...71d9` (44,730 bytes), `rootfs.ext4` `11a4acc7...887e` (67,108,864 bytes), `MANIFEST` `fe779ad0...0c44` (528 bytes). The kernel banner carries `rvisor@fixture` and a fixed date, no host or user name. The root filesystem is reproducible because the builder sets owner and all four inode times with `debugfs` after `mke2fs -d`, which on its own copies the build user's ids and the staging tree's change times.

What remains on disk after a successful `--vivid` build (`du -sh`):
- `target/fixtures/downloads/linux-6.1.193.tar.xz`: `130M` (136,154,460 bytes)
- `target/fixtures/downloads/x86_64-busybox-static-1.37.0-r14.apk`: `628K` (639,939 bytes)
- `target/fixtures/x86_64-vivid/`: `26M` (the five artifacts plus `.vivid-build-stamp`, 583 bytes; `rootfs.ext4` is sparse on disk)
- `target/fixtures/.vivid.lock`: 0 bytes (flock lockfile serializing concurrent `--vivid` runs)

The per-run kernel object tree, unpacked kernel source tree, and rootfs staging directory under `target/fixtures/build/` are removed on both success and failure (leaving no Vivid build directories under `target/fixtures/build/`). A later cache miss re-extracts the kernel source from the cached archive under `target/fixtures/downloads/`.

Decided: about five CPU-minutes cold (including archive extraction on every cold build) and a seventh of a second warm (hashing the artifacts against the stamp), so the builder is cheap enough to cache by the digest of its pins and fragment, and too slow on a small runner to rebuild in every test step. It stays out of the default test step (#1388).

Not run: a host with fewer cores (the cold wall time here is with 96), arm64 (the next section), macOS.

## Vivid arm64 guest kernel and root filesystem fixture (`fixtures --vivid --arch arm64`, 2026-12-02)

What it is: the same Linux 6.1.193 built from `allnoconfig` plus `fixtures/vivid/arm64.config` (`Image`), and the same 64 MiB root filesystem with the pinned arm64 static busybox, under `target/fixtures/arm64-vivid/`. Here it is cross-compiled on x86-64 (`ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-`).

Why this is recorded: the same question as for x86-64, whether the builder can run inside an ordinary test step. Nothing else is decided from these numbers.

- Commit: `a6b0ceec` on `main` `3f9251f7`; the commit that adds this revision of the record changes nothing else. `xtask` dev profile; the kernel build is `make -j96`.
- Toolchain: `rustc 1.100.0`, host `gcc 13.3.0`, `aarch64-linux-gnu-gcc 13.3.0` (Ubuntu `gcc-aarch64-linux-gnu`), GNU ld 2.42, `mke2fs` and `debugfs` 1.47.0.
- Machine: x86-64 cloud VM, Intel Xeon 6975P-C, 96 cores online, 743 GiB RAM, Ubuntu 24.04.5, Linux 7.0. Shared host: load average 5.22 before the first cold run, 14.02 before the second, and 20.50 before the warm run.

```sh
rm -rf target/fixtures/arm64-vivid
/usr/bin/time -p cargo xtask fixtures --vivid --arch arm64    # cold: extract, configure, build, mke2fs
rm -rf target/fixtures/arm64-vivid
/usr/bin/time -p cargo xtask fixtures --vivid --arch arm64    # cold again
/usr/bin/time -p cargo xtask fixtures --vivid --arch arm64    # warm: stamp and artifact digests verified
```

Unlike the x86-64 record above, the source archive and the busybox package were already under `target/fixtures/downloads/`, so "cold" here has no download in it. As there, the musl gate fixtures the command builds first were already built.

```text
cold 1: real 20.14  user 298.93  sys 57.02   (exit 0)
cold 2: real 19.91  user 298.31  sys 57.55   (exit 0)
warm:   real 0.14   user 0.08    sys 0.06    (exit 0)
```

Both cold builds gave the same artifacts: `Image` `8e60e957...adf5` (6,205,448 bytes), `kernel.config` `3439b973...6916` (47,899 bytes), `rootfs.ext4` `f4277b76...3832` (67,108,864 bytes), `MANIFEST` `993113f2...74a8` (446 bytes). The kernel banner is `Linux version 6.1.193 (rvisor@fixture) (aarch64-linux-gnu-gcc (Ubuntu 13.3.0-6ubuntu2~24.04.1) 13.3.0, GNU ld (GNU Binutils for Ubuntu) 2.42) # SMP Mon Nov 23 00:00:00 UTC 2026`: no host or user name, and it names the compiler, so a build with another compiler, the native one on aarch64 included, is a different `Image`.

On disk afterwards (`du -sh`): `target/fixtures/arm64-vivid/` `12M` (the four artifacts plus `.vivid-build-stamp`, 501 bytes; `rootfs.ext4` is sparse), `target/fixtures/downloads/aarch64-busybox-static-1.37.0-r14.apk` `648K`, and nothing under `target/fixtures/build/`.

Decided: about six CPU-minutes cold and a seventh of a second warm, the same order as x86-64, so the same answer: cache it by the digest of its pins and fragment, and keep it out of the default test step (#1388).

Not run: the native build on an aarch64 Linux host (the builder then passes no `CROSS_COMPILE` and does not look for the cross toolchain; nothing else differs), a host with fewer cores, macOS.
