# Root-disk lifecycle workload

The part of the root-disk comparison (issue #1971) that goes through the public Python SDK: start a
sandbox from an image that holds a file corpus, read it, write to its root, change it, snapshot it,
restore clones, and check inside the guest that each clone has the parent's tree and that no clone
sees another's writes. Everything a row claims was checked by a probe in the guest against the
corpus manifest. No result is recorded by this directory yet.

## Run

Linux, from the repository root, after `cargo xtask fixtures` and a release build of the stack:

```sh
cargo build --release -p rvisor -p rvisor-image -p rvisor-worker -p rvisor-warden \
  -p rvisor-infra-api -p rvisor-infra-scheduler -p rvisor-infra-data
cargo run --release -p rvisor-image --example root-disk-corpus -- files-1000 --out target/corpus
crates/rvisor-bench/root_lifecycle/run.sh target/release target/fixtures/x86_64-linux-musl \
  target/root-lifecycle-files-1000 target/corpus/files-1000.tar target/corpus/files-1000.manifest.json 3
```

`run.sh` wraps the corpus as an image layout (below), starts a fresh local stack with one real
worker, imports the layout into the stack's blob directory with `rvisor-image import --format oci`,
runs `workload.py` and prints `report.py`'s table. It leaves `rows.jsonl`, `manifest.json`,
`import.txt`, `prepare.txt` (seconds to build the layout and to import) and the stack's logs in the
output directory. Exit status 1 if any check failed. The stack's state, blobs included, goes to a
new directory under `TMPDIR` (a socket path has to stay short) and is removed at exit: point
`TMPDIR` at a disk with room for the corpus.

Tests: `PYTHONDONTWRITEBYTECODE=1 python3 -B -m unittest discover -s crates/rvisor-bench/root_lifecycle`.
The driver's tests run the real probe against directory trees and need Linux; elsewhere they skip.
`cargo xtask e2e` runs them too, which is how CI does.

## The corpus and the image (`layout.py`)

The trees are storage's: `rvisor-image`'s `root-disk-corpus` example writes a root filesystem tar
and a manifest (`rvisor-root-disk-corpus/1`) for `files-<n>` and `payload`, and this workload reads
only that manifest: the first, middle and last file and the sample, each with path, size, SHA-256,
mode, owner, time and link count. Where the manifest also gives a file's second name (`link_name`)
and a symlink (`symlink`), those are checked too: the two names for being one inode, the symlink
for its target text and, when it leads to a file the manifest describes, for that file's content
read through it. Where the manifest does not give them, the row says `unavailable`. The file the
symlink leads to is never one of the files a repeat changes.

A corpus holds nothing a guest can run, so `layout.py` writes an OCI image layout of two layers:
the corpus tar, byte for byte, as the first (its layer digest is the manifest's `tar_sha256`, and a
tar that does not match its manifest is refused), and a second with the static busybox the probe
runs with and `dev`, `proc`, `sys`, `root` and `tmp`. It prints the ingest budgets a tree of that
size needs.

## What one repeat does

| step | timed as | checked |
|---|---|---|
| create a sandbox from the image and run the probe once | `create`, `create_to_first_exec` | the probe answers |
| read the first, middle and last file | `first_corpus_bytes` | content digest, mode, owner, size, link count and time against the manifest |
| read every file the manifest describes | `sample` | the same, the symlink's target and the content read through it, and that a file's two names are one inode |
| create, write, flush, append, read back and remove a file in `/` | | `root_is_writable`, with the root's line of the guest's mount table; a read-only root is a failed row |
| a new file, an unlink, a rename, a partial overwrite, a hardlink, a mode and time change, on five described files that are plain, writable and not one of the corpus's one-off names | `mutate` | `parent_has_its_changes`: the state the client expects for every touched path. The client has no file content, so for the partial overwrite the probe checks the bytes on both sides of it and reports the new digest, which the clones are then held to |
| `snapshot(mode="fork")`, the parent keeps running | `snapshot_fork` | |
| two clones from that snapshot | `restore`, `restore_to_first_exec` | `clone_has_parent_tree` (the sample and the changes; one inode for the corpus's two names and for the two the hardlink step left), `root_is_writable` |
| a second set of changes in clone A | | `clone_a_has_its_changes`; `unchanged_by_sibling_writes` in the parent and in clone B |
| `snapshot(mode="stop")` of the parent, one restore from it | `snapshot_stop`, `restore` | `stop_restore_has_parent_tree` (as for a clone, the inodes included), `root_is_writable` |

The probe starts two processes per file it describes, so `sample` and the checks time the guest's
process starts as much as its disk; the phases to read across layouts are the SDK calls and
`first_corpus_bytes`.

Files a runtime may place in the root itself (`/etc/resolv.conf`, `/etc/hosts`, `/etc/hostname`) are
reported for the parent and each clone in an `injected` row and are not judged.

## What it cannot do yet

These are rows of kind `unavailable`, each with its reason, and never a pass. If the SDK gains the
call, the row turns into a failed check until the workload exercises it.

- `directory_snapshot` and `filesystem_capture`: the SDK snapshots a whole sandbox, memory included.
- `sdk_image_build`: an image recipe is assembled by the SDK and never submitted (#1366, #1659). The
  corpus therefore enters the stack through `rvisor-image import`, and that time is in `prepare.txt`,
  not in a row.
- `xattr_check`: the corpus puts an xattr on some files and the guest's busybox has no `getfattr`.
- `restore_on_fresh_worker`: the SDK cannot name the worker a restore lands on, and the local
  stack's workers share one blob directory.
- A Vivid row: `--runtime` is passed through to the SDK, and the SDK does not offer `vivid` yet
  (#1917). The layout label printed on every row is `rvisor-warden image root` until then;
  those rows are the control for the workload, not a root-disk result.
