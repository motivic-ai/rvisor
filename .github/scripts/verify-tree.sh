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

git -c core.quotePath=false ls-files -s |
  awk -F'\t' '{ split($1, f, " "); if (f[1] != "160000" && f[1] != "120000") print f[2] "\t" $2 }' > "$tmp/want"
cut -f2 "$tmp/want" | while IFS= read -r path; do [ -f "$path" ] && printf '%s\n' "$path"; done > "$tmp/present"
git hash-object --stdin-paths < "$tmp/present" > "$tmp/hashes" 2> "$tmp/errors"
paste "$tmp/hashes" "$tmp/present" > "$tmp/have"
awk -F'\t' 'NR == FNR { have[$2] = $1; next }
  { read = ($2 in have) ? have[$2] : "nothing"; if (read != $1) print $1 "\t" read "\t" $2 }' \
  "$tmp/have" "$tmp/want" > "$tmp/differ"

echo "$(wc -l < "$tmp/differ" | tr -d ' ') of $(wc -l < "$tmp/want" | tr -d ' ') tracked files differ from the index${1:+ after a page-cache drop}"
cat "$tmp/errors"
head -n 40 "$tmp/differ" | while IFS=$'\t' read -r blob read path; do
  echo "DIFFER $path: index $blob, $(git cat-file -s "$blob") bytes; read $read," \
    "$(stat -c %s "$path" 2> /dev/null || echo no) bytes, $(tr -d '\000' 2> /dev/null < "$path" | wc -c | tr -d ' ') of them not NUL"
  fincore "$path" 2> /dev/null | tail -n 1
done
[ ! -s "$tmp/differ" ] && [ ! -s "$tmp/errors" ]
