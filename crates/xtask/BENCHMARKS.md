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
