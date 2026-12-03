# `rvisor-image`

OCI / `docker save` image ingest, `RVIM` format and reader, Dockerfile build plans and step
executor, and build-context upload ingestion.

## Interim `serve-contexts` HTTP example

The interim HTTP/1.1 server for build-context upload benchmarking (issue #1581) lives as an
example target under `examples/serve-contexts/` over `rvisor_image::context_upload`, keeping
`zstd` and `rustix` in `[dev-dependencies]` so they do not propagate into crates that depend on
`rvisor-image` (`rvisor-warden`, `rvisor-worker`, `rvisor`).

Build and run:

```sh
cargo build --release -p rvisor-image --example serve-contexts
target/release/examples/serve-contexts --store <dir> --listen <addr>
```

Once bound it prints `listening=<ip:port>` on stdout and serves against `<dir>` until killed.
It is not a production control-plane service and is expected to be replaced by whatever transport
and endpoint design issue #1366 settles on.

## Root disks (`vivid_disk`, `ext4_writer`)

`build_root_disk` has two writers behind `RootDiskOptions.writer`: the e2fsprogs tools over a
staged tree (the default), and `ext4_writer`, which lays the file system out itself. They give the
same tree and other bytes, and `root_disk_key` carries the choice. A change to what the native
writer lays out changes the bytes under one key: change the `native-ext4-v2` tag with it.

What holds the native writer:

- `e2fsck -fn` on most of the disks its tests build. It is necessary and not enough: it reads an attribute
  block entry by entry where the kernel searches it in sorted order, and it checks a hash tree's
  ranges without looking a name up through it. The order of a block's attributes is held by a
  unit test, and the directory hash by one against `debugfs`.
- `debugfs -R "dx_hash -h 4 -s <uuid> <name>"` is the unsigned half-MD4. This `debugfs` (1.47.0)
  does not know the name `half_md4_unsigned` and prints another hash for it without an error.
- `debugfs ea_get` returns a POSIX ACL with id 0 where an entry has none; `getxattr` gives
  0xffffffff there.
- A relative path that climbs above the current directory by more components than the place it
  is resolved from has leads to the same file from both, so a test of relative paths needs a
  directory deeper than the current one.
- `benches/root_disk_control.rs` runs both writers in one invocation; its record is in
  `BENCHMARKS.md`.

## A shared lower and a private upper (`build_root_lower`, `build_root_upper`, `erofs_writer`)

The other shape of a Vivid root: one read-only EROFS image per image, the same file for every job,
and per job an empty ext4 with `/upper` and `/work` for overlayfs. `erofs_writer` writes
uncompressed EROFS with 4 KiB blocks and 64-byte inodes: all metadata first, then each regular
file as one run of blocks (`FLAT_PLAIN`, which Linux 6.1 also maps under `dax=always`).

The guest's init creates nothing in the image (#2149), so the two builders make what it mounts
over: a lower's root has `dev`, `proc`, `run` and `sys` (the builder adds those the image lacks
as empty `0755 root:root` directories and leaves one the image has, of any kind, alone), and the
upper has real `upper` and `work`. A change to what a lower holds for the same image moves the
version in `ROOT_LOWER_KEY_DOMAIN`.

A worker keeps lowers in one directory through `ensure_root_lower` (unbounded) or
`ensure_root_lower_with_options` (taking `RootLowerCacheOptions { max_bytes }`), which names a
lower `<hex of root_lower_key>.erofs` and returns its path and the file open. The worker
hard-links the path into the job's directory and gives the monitor that name (`rvisor-worker`
forbids `unsafe` and cannot pass a descriptor), so removing the cache's name cannot fail a job
that has its link. A hard link needs the two directories on one file system. If a hard link fails
with `NotFound` after an eviction, call `ensure_root_lower*` again. Every hand-out (hit or build)
refreshes `<key>.lock`'s mtime so `<key>.erofs` stays immutable after build (including when marked
mode `0444` by a worker); cache hits do not scan the directory. A build holds `<key>.lock`, which
stays, removes the temporary files a crash left for its key, and syncs the file before the rename,
so a name found after a crash is a whole lower; the rename is not synced, and a lower built just
before a crash can be gone. After releasing its key lock, a build sweeps abandoned crash temporaries
(`.<other_key>.erofs.tmp-*`) for other keys whose lock can be acquired with `try_lock` (leaving
live builds alone), and when `max_bytes` is `Some(budget)` evicts the least recently handed-out
unpinned lowers (`nlink == 1`, ordered by `(max(lock_mtime, erofs_mtime), key)`, never evicting the
newly built lower or any key whose lock is held) until total `<key>.erofs` bytes are at or below
`budget` or no evictable lowers remain. `evict_root_lowers(cache_dir, max_bytes)` runs the same sweep and
eviction pass on demand and returns `EvictRootLowersStats`. A regular file found under the name is
used when its superblock has the key's UUID and gives the file's length; any other file, a link or
a FIFO is built over, and a directory is an error. Later damage to a lower's contents is not
detected. A directory filled by `build_root_lower`, which does not sync, is emptied once before
this function takes it over. Clear the whole directory only while no worker runs, and do not write
in it or delete single files from it.

What the format asks that a listing does not show:

- The last name of a directory block ends at a zero byte or at the block boundary. Linux reads
  the directory through its page cache, where the rest of a short final page is zero. This writer
  counts a trailing zero in a partial block so a raw-image reader can find the end of the name
  without zero-filling the block.
- `.` and `..` are entries among the others and sorted with them by byte: `!` and `-` come first.
- Data kept after an inode ends in the block the inode's attributes end in, and an inode does not
  cross a block.
- The superblock has block 0 to itself, because its checksum covers the rest of that block.
- An attribute has a name index or no guest can read it: `user.`, `trusted.`, `security.` and the
  two POSIX ACLs have one. Any other name is left out and counted (`skipped_xattr_count`), as
  unpacking onto a file system that cannot hold an attribute leaves it out.
- A directory is at most 4 GiB less one byte: `erofs_readdir` of Linux 6.1 computes with 32 bits.

What checks it: the reader in `tests/root_lower.rs`, written from `fs/erofs` of Linux 6.1, finds
names by the kernel's two binary searches and runs on every Linux host. `fsck.erofs` and
`dump.erofs` run where erofs-utils is installed and the tests print `SKIPPED` where it is not,
which includes CI's image today. A guest sees a lower's attributes only when its kernel has
`CONFIG_EROFS_FS_XATTR`, with `_POSIX_ACL` and `_SECURITY` for those two kinds
(`fixtures/vivid/*.config`); without it the lower mounts and shows none.
