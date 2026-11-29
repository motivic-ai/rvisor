# xtask measurements

## Static musl `busybox` fixture (M2 first acceptance)

`cargo xtask fixtures` installs `target/fixtures/{aarch64,x86_64}-linux-musl/busybox`, the binary the
kernel swath's M2 acceptance boots (`sh -c 'sleep 1; echo ok'`).

### Decision

Download Alpine's prebuilt `busybox-static` rather than build busybox from source.

- Source: `https://dl-cdn.alpinelinux.org/alpine/v3.21/main/<arch>/busybox-static-1.37.0-r14.apk`.
  v3.21 reached end of life on 2026-11-01 and its last busybox upload is from 2025-11-23, so the URL
  stays put. Alpine deletes superseded revisions from live branches (`-r13` on v3.21 returns 404),
  which is why the pin is on a frozen branch and not on `latest-stable`.
- Each apk is pinned by sha256 in `crates/xtask/src/main.rs`; a mismatch fails the command and the
  download is deleted. The verified apk is cached in `target/fixtures/downloads/`, so later runs need
  no network. `bin/busybox.static` is extracted with `tar` (no root, no `apk`), checked to be a
  little-endian ELF64 of the right `e_machine` with no `PT_INTERP` and no `PT_DYNAMIC`, then renamed
  into place.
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
