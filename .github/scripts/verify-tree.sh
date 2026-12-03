#!/usr/bin/env bash
# Diagnostic for #2472, not for merging: compares the bytes of every tracked file with the blob
# the index names and describes each file that differs. Always exits 0 so later points still run.
#   verify-tree.sh LABEL [drop|sync-drop]
# drop: first drop the clean page cache, so the files are read from the disk again.
# sync-drop: write dirty pages out first, then drop.
set -uo pipefail
label=$1
mode=${2:-}
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

case "$mode" in
  sync-drop) sync; sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches' ;;
  drop) sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches' ;;
esac

echo "VERIFY $label${mode:+ ($mode)} $(date -u +%T) $(awk '/^(MemFree|Cached|Dirty|Writeback):/ { printf "%s %d MiB  ", $1, $2 / 1024 }' /proc/meminfo)"
git -c core.quotePath=false ls-files -s | awk '$1 != "160000" && $1 != "120000"' > "$tmp/index"
cut -f2 "$tmp/index" > "$tmp/paths"
awk '{ print $2 }' "$tmp/index" > "$tmp/want"
git hash-object --stdin-paths < "$tmp/paths" > "$tmp/have" 2> "$tmp/errors"
paste "$tmp/want" "$tmp/have" "$tmp/paths" | awk -F'\t' '$1 != $2 { print $1 "\t" $3 }' > "$tmp/differ"
echo "VERIFY $label${mode:+ ($mode)}: $(wc -l < "$tmp/differ") of $(wc -l < "$tmp/paths") tracked files differ from the index, $(wc -l < "$tmp/errors") read errors"
head -n 20 "$tmp/errors"
while IFS=$'\t' read -r blob path; do
  want=$(git cat-file -s "$blob")
  have=$(stat -c %s "$path" 2> /dev/null || echo missing)
  nonnul=$(tr -d '\000' < "$path" 2> /dev/null | wc -c)
  echo "DIFFER $path: index $want bytes, disk $have bytes, $nonnul of them not NUL, $(stat -c 'mtime %y ctime %z' "$path" 2> /dev/null)"
  fincore "$path" 2> /dev/null | tail -n 1
  sudo filefrag -v "$path" 2> /dev/null | sed -n '4,8p'
done < <(head -n 40 "$tmp/differ")
if [ "$label" = after-checkout ]; then
  uname -r
  findmnt -no SOURCE,FSTYPE,OPTIONS / || true
  lsblk -D 2> /dev/null || true
  for q in /sys/block/*/queue; do
    echo "$q: write_cache=$(cat "$q/write_cache" 2> /dev/null) discard_max_bytes=$(cat "$q/discard_max_bytes" 2> /dev/null)"
  done
fi
sudo dmesg 2> /dev/null | grep -i -E 'ext4|xfs|btrfs|i/o error|blk_update|discard|buffer i/o|corrupt' | grep -v -i 'command line' | tail -n 20
exit 0
