#!/usr/bin/env bash
# Compares the bytes of every tracked file with the blob the index names, and exits 1 naming
# each file that differs. A restored runner once read source files as zeros minutes after the
# checkout had written them (#2472).
#   verify-tree.sh [--drop]
# --drop first drops the clean page cache, so the files are read from the disk again: a file
# that differs only before the drop was lost in memory, one that still differs is wrong on disk.
set -uo pipefail
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ "${1:-}" = --drop ]; then
  sudo sh -c 'echo 3 > /proc/sys/vm/drop_caches'
fi

git -c core.quotePath=false ls-files -s | awk '$1 != "160000" && $1 != "120000"' > "$tmp/index"
cut -f2 "$tmp/index" > "$tmp/paths"
awk '{ print $2 }' "$tmp/index" > "$tmp/want"
git hash-object --stdin-paths < "$tmp/paths" > "$tmp/have" 2> "$tmp/errors"
paste "$tmp/want" "$tmp/have" "$tmp/paths" | awk -F'\t' '$1 != $2 { print $1 "\t" $3 }' > "$tmp/differ"

echo "$(wc -l < "$tmp/differ" | tr -d ' ') of $(wc -l < "$tmp/paths" | tr -d ' ') tracked files differ from the index${1:+ after a page-cache drop}"
cat "$tmp/errors"
while IFS=$'\t' read -r blob path; do
  echo "DIFFER $path: index $(git cat-file -s "$blob") bytes, disk $(stat -c %s "$path" 2> /dev/null || echo missing) bytes," \
    "$(tr -d '\000' < "$path" 2> /dev/null | wc -c | tr -d ' ') of them not NUL"
  fincore "$path" 2> /dev/null | tail -n 1
done < <(head -n 40 "$tmp/differ")
[ ! -s "$tmp/differ" ] && [ ! -s "$tmp/errors" ]
